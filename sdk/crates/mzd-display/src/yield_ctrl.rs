// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation cooperative DRM master yield & reclaim state machine for `CAP_REVERSE_RENDER = 0`
//! Guests (`EvtYieldDrmMaster` -> `CmdDrmYielded` -> `CmdClaimDrmMaster` -> `reclaim_master()`).

use crate::error::DisplayError;
use mzd_protocol::{AckStatus, HalAck, HalClient, HalCommand, MzdStateShm};
use std::time::{Duration, Instant};

/// Grace period after `CmdDrmYielded` ACK before reclaiming when `MzdFlags::DRM_FAILOVER` has
/// not yet flipped in `state.shm` (prevents racing Layer 1 during Reverse / boot-prompt handoff).
const FAILOVER_ARM_GRACE: Duration = Duration::from_millis(250);

/// Timeout after which an unacked `CmdDrmYielded` or `CmdClaimDrmMaster` transitions back to
/// `Yielded` so the Guest never deadlocks on a dropped ACK.
const ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// Common DRM master handover interface implemented by both [`crate::Display`] and
/// [`crate::GlDisplay`].
pub trait DrmMasterControl {
    /// Returns `true` while this display surface currently holds DRM master.
    fn is_master(&self) -> bool;
    /// Relinquish DRM master cleanly upon `EvtYieldDrmMaster` (idempotent if already dropped).
    fn drop_master(&mut self) -> Result<(), DisplayError>;
    /// Reclaim DRM master after Layer 1 ACKs `CmdClaimDrmMaster` `Ok` (idempotent if already held).
    fn reclaim_master(&mut self) -> Result<(), DisplayError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YieldPhase {
    Holding,
    WaitingYieldAck {
        ack_id: u32,
        yielded_at: Instant,
    },
    Yielded {
        acked_at: Instant,
        saw_failover: bool,
    },
    WaitingClaimAck {
        ack_id: u32,
        sent_at: Instant,
    },
    Reclaiming {
        since: Instant,
    },
}

/// Reusable, zero-allocation cooperative DRM yield/reclaim state machine for `CAP_REVERSE_RENDER = 0`
/// Guests using either [`crate::Display`] or [`crate::GlDisplay`].
///
/// # Typical Main-Loop Usage
///
/// ```no_run
/// use mzd_display::{CooperativeDrmYield, Display};
/// use mzd_protocol::{HalClient, HalEvent, HalFrame, StateShmReader};
///
/// # fn example(
/// #     display: &mut Display,
/// #     hal: &mut HalClient,
/// #     shm: &StateShmReader,
/// # ) -> Result<(), mzd_display::DisplayError> {
/// let mut drm_yield = CooperativeDrmYield::new();
/// let mut next_cmd_id = 1u32;
///
/// if let Some(frame) = hal.try_recv()? {
///     match frame {
///         HalFrame::Event(HalEvent::YieldDrmMaster { .. }) => {
///             let id = next_cmd_id;
///             next_cmd_id = next_cmd_id.wrapping_add(1).max(1);
///             drm_yield.on_yield_requested(display, hal, id)?;
///         }
///         HalFrame::Ack { id, ack } => {
///             let _reclaimed = drm_yield.on_ack(id, &ack, display)?;
///         }
///         _ => {}
///     }
/// }
/// if let Some(snap) = shm.try_read() {
///     let id = next_cmd_id;
///     if drm_yield.poll_reclaim(&snap, display, hal, id)? {
///         next_cmd_id = next_cmd_id.wrapping_add(1).max(1);
///     }
/// }
/// if !drm_yield.is_yielded() {
///     // Safe to render & present!
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct CooperativeDrmYield {
    phase: YieldPhase,
}

impl Default for CooperativeDrmYield {
    fn default() -> Self {
        Self::new()
    }
}

impl CooperativeDrmYield {
    /// Create a new controller starting in the DRM-master-held state (`is_yielded() == false`).
    #[inline]
    pub const fn new() -> Self {
        Self {
            phase: YieldPhase::Holding,
        }
    }

    /// Create a controller starting in the already-yielded state (`is_yielded() == true`),
    /// waiting for Layer 1 to clear `MzdFlags::DRM_FAILOVER` and `MzdFlags::REVERSE_ACTIVE`
    /// before sending `CmdClaimDrmMaster` and calling `reclaim_master()`.
    ///
    /// Use this when a Guest cold-boots while `state.shm` already reports `is_drm_failover() &&
    /// is_reverse()`.
    #[inline]
    pub fn new_yielded() -> Self {
        Self {
            phase: YieldPhase::Yielded {
                acked_at: Instant::now(),
                saw_failover: true,
            },
        }
    }

    /// Returns `true` while DRM master is yielded or reclaim is still in flight.
    ///
    /// Skip display presentation (`present_*` / `begin_flip` / `swap_buffers`) whenever this
    /// returns `true`.
    #[inline]
    pub const fn is_yielded(&self) -> bool {
        !matches!(self.phase, YieldPhase::Holding)
    }

    /// Handle an incoming `HalEvent::YieldDrmMaster`: drops DRM master on `display` and sends
    /// `HalCommand::DrmYielded` with `want_ack = true` using `cmd_id`.
    ///
    /// Safe to invoke repeatedly if Layer 1 re-issues `EvtYieldDrmMaster` while already yielded.
    pub fn on_yield_requested<D: DrmMasterControl>(
        &mut self,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
    ) -> Result<(), DisplayError> {
        self.on_yield_requested_at(display, hal, cmd_id, Instant::now())
    }

    /// Poll `state.shm` to request `HalCommand::ClaimDrmMaster` once Layer 1 clears both
    /// `MzdFlags::DRM_FAILOVER` and `MzdFlags::REVERSE_ACTIVE`, and retry transient
    /// `reclaim_master()` errors cleanly.
    ///
    /// Returns `Ok(true)` iff `HalCommand::ClaimDrmMaster` was sent using `cmd_id` on this call
    /// (indicating the caller should advance its command ID counter).
    pub fn poll_reclaim<D: DrmMasterControl>(
        &mut self,
        snap: &MzdStateShm,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
    ) -> Result<bool, DisplayError> {
        self.poll_reclaim_at(snap, display, hal, cmd_id, Instant::now())
    }

    /// Process an incoming `HalFrame::Ack { id, ack }`.
    ///
    /// When the ACK matches an in-flight `CmdClaimDrmMaster` and `ack.status == AckStatus::Ok`,
    /// immediately calls `display.reclaim_master()`. Returns `Ok(true)` when DRM master has been
    /// reclaimed (signaling the caller to redraw/restore CRTC scanout). If `reclaim_master()`
    /// fails transiently, stays yielded so subsequent [`Self::poll_reclaim`] ticks retry cleanly.
    pub fn on_ack<D: DrmMasterControl>(
        &mut self,
        id: u32,
        ack: &HalAck,
        display: &mut D,
    ) -> Result<bool, DisplayError> {
        self.on_ack_at(id, ack, display, Instant::now())
    }

    fn on_yield_requested_at<D: DrmMasterControl>(
        &mut self,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
        now: Instant,
    ) -> Result<(), DisplayError> {
        display.drop_master()?;
        // Transition out of `Holding` immediately after `drop_master()` succeeds so `is_yielded()`
        // stays accurate even if `hal.send_cmd` fails.
        self.phase = YieldPhase::Yielded {
            acked_at: now,
            saw_failover: false,
        };
        hal.send_cmd(cmd_id, true, HalCommand::DrmYielded)?;
        self.phase = YieldPhase::WaitingYieldAck {
            ack_id: cmd_id,
            yielded_at: now,
        };
        Ok(())
    }

    fn poll_reclaim_at<D: DrmMasterControl>(
        &mut self,
        snap: &MzdStateShm,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
        now: Instant,
    ) -> Result<bool, DisplayError> {
        match self.phase {
            YieldPhase::Holding => Ok(false),
            YieldPhase::WaitingYieldAck { yielded_at, .. } => {
                if snap.is_drm_failover() {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: true,
                    };
                } else if now.saturating_duration_since(yielded_at) >= ACK_TIMEOUT {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: false,
                    };
                }
                Ok(false)
            }
            YieldPhase::WaitingClaimAck { sent_at, .. } => {
                if now.saturating_duration_since(sent_at) >= ACK_TIMEOUT {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                    };
                }
                Ok(false)
            }
            YieldPhase::Reclaiming { since } => {
                if snap.is_drm_failover() || snap.is_reverse() {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                    };
                    return Ok(false);
                }
                match display.reclaim_master() {
                    Ok(()) => {
                        self.phase = YieldPhase::Holding;
                        Ok(false)
                    }
                    Err(err) => {
                        if now.saturating_duration_since(since) >= ACK_TIMEOUT {
                            self.phase = YieldPhase::Yielded {
                                acked_at: now,
                                saw_failover: false,
                            };
                        }
                        Err(err)
                    }
                }
            }
            YieldPhase::Yielded {
                acked_at,
                ref mut saw_failover,
            } => {
                if snap.is_drm_failover() {
                    *saw_failover = true;
                    return Ok(false);
                }
                if snap.is_reverse() {
                    return Ok(false);
                }
                if !*saw_failover && now.saturating_duration_since(acked_at) < FAILOVER_ARM_GRACE {
                    return Ok(false);
                }
                hal.send_cmd(cmd_id, true, HalCommand::ClaimDrmMaster)?;
                self.phase = YieldPhase::WaitingClaimAck {
                    ack_id: cmd_id,
                    sent_at: now,
                };
                Ok(true)
            }
        }
    }

    fn on_ack_at<D: DrmMasterControl>(
        &mut self,
        id: u32,
        ack: &HalAck,
        display: &mut D,
        now: Instant,
    ) -> Result<bool, DisplayError> {
        match self.phase {
            YieldPhase::WaitingYieldAck { ack_id, .. } if id == ack_id => {
                self.phase = YieldPhase::Yielded {
                    acked_at: now,
                    saw_failover: false,
                };
                Ok(false)
            }
            YieldPhase::WaitingClaimAck { ack_id, .. } if id == ack_id => {
                if ack.status == AckStatus::Ok {
                    match display.reclaim_master() {
                        Ok(()) => {
                            self.phase = YieldPhase::Holding;
                            Ok(true)
                        }
                        Err(err) => {
                            self.phase = YieldPhase::Reclaiming { since: now };
                            Err(err)
                        }
                    }
                } else {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: false,
                    };
                    Ok(false)
                }
            }
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{HalFrame, HalServer, MzdFlags};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct MockDisplay {
        master: bool,
        drops: u32,
        reclaims: u32,
        fail_reclaims: u32,
    }

    impl MockDisplay {
        fn new() -> Self {
            Self {
                master: true,
                drops: 0,
                reclaims: 0,
                fail_reclaims: 0,
            }
        }
    }

    impl DrmMasterControl for MockDisplay {
        fn is_master(&self) -> bool {
            self.master
        }

        fn drop_master(&mut self) -> Result<(), DisplayError> {
            self.master = false;
            self.drops += 1;
            Ok(())
        }

        fn reclaim_master(&mut self) -> Result<(), DisplayError> {
            if self.fail_reclaims > 0 {
                self.fail_reclaims -= 1;
                return Err(DisplayError::Drm("transient EBUSY".to_owned()));
            }
            self.master = true;
            self.reclaims += 1;
            Ok(())
        }
    }

    struct LoopbackHal {
        dir: PathBuf,
        _srv: HalServer,
        peer: mzd_protocol::HalConn,
        cli: HalClient,
    }

    impl LoopbackHal {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("mzd-yield-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("hal.sock");
            let srv = HalServer::bind(&sock).unwrap();
            let cli = HalClient::connect(&sock).unwrap();
            cli.set_nonblocking(true).unwrap();
            let peer = srv
                .accept_nonblocking()
                .unwrap()
                .expect("accepted hal peer");
            Self {
                dir,
                _srv: srv,
                peer,
                cli,
            }
        }
    }

    impl Drop for LoopbackHal {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn snap_with_flags(flags: u32) -> MzdStateShm {
        MzdStateShm {
            flags,
            ..MzdStateShm::default()
        }
    }

    #[test]
    fn cooperative_yield_reverse_hold_and_reclaim_lifecycle() {
        let mut lb = LoopbackHal::new("lifecycle");
        let mut disp = MockDisplay::new();
        let mut ctrl = CooperativeDrmYield::new();
        let t0 = Instant::now();

        assert!(!ctrl.is_yielded());
        assert!(disp.is_master());

        // 1. EvtYieldDrmMaster -> drops master and sends CmdDrmYielded.
        ctrl.on_yield_requested_at(&mut disp, &lb.cli, 10, t0)
            .unwrap();
        assert!(ctrl.is_yielded());
        assert!(!disp.is_master());
        assert_eq!(disp.drops, 1);
        assert_eq!(
            lb.peer.recv().unwrap(),
            HalFrame::Command {
                id: 10,
                want_ack: true,
                cmd: HalCommand::DrmYielded,
            }
        );

        // 2. ACK CmdDrmYielded.
        let ok = HalAck {
            status: AckStatus::Ok,
            detail: String::new(),
            persisted: false,
        };
        assert!(!ctrl
            .on_ack_at(10, &ok, &mut disp, t0 + Duration::from_millis(5))
            .unwrap());
        assert!(ctrl.is_yielded());

        // 3. While Reverse & DRM_FAILOVER are active, poll_reclaim holds off.
        let rev_failover = snap_with_flags(MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER);
        assert!(!ctrl
            .poll_reclaim_at(
                &rev_failover,
                &mut disp,
                &lb.cli,
                11,
                t0 + Duration::from_millis(20)
            )
            .unwrap());

        // Failover clears first while Reverse is still engaged -> must still wait!
        let rev_only = snap_with_flags(MzdFlags::REVERSE_ACTIVE);
        assert!(!ctrl
            .poll_reclaim_at(
                &rev_only,
                &mut disp,
                &lb.cli,
                11,
                t0 + Duration::from_millis(40)
            )
            .unwrap());

        // 4. Both clear after failover was observed -> immediately claims DRM master (no 250 ms wait!).
        let clear = snap_with_flags(0);
        assert!(ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                11,
                t0 + Duration::from_millis(50)
            )
            .unwrap());
        assert_eq!(
            lb.peer.recv().unwrap(),
            HalFrame::Command {
                id: 11,
                want_ack: true,
                cmd: HalCommand::ClaimDrmMaster,
            }
        );
        // Duplicate poll while WaitingClaimAck does NOT re-send.
        assert!(!ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                12,
                t0 + Duration::from_millis(60)
            )
            .unwrap());
        assert_eq!(lb.peer.try_recv().unwrap(), None);

        // 5. ACK ClaimDrmMaster Ok -> reclaims master and returns Holding.
        assert!(ctrl
            .on_ack_at(11, &ok, &mut disp, t0 + Duration::from_millis(70))
            .unwrap());
        assert!(!ctrl.is_yielded());
        assert!(disp.is_master());
        assert_eq!(disp.reclaims, 1);
    }

    #[test]
    fn duplicate_yield_and_ack_retry_and_transient_reclaim_recovery() {
        let mut lb = LoopbackHal::new("retry");
        let mut disp = MockDisplay::new();
        let mut ctrl = CooperativeDrmYield::new();
        let t0 = Instant::now();
        let ok = HalAck {
            status: AckStatus::Ok,
            detail: String::new(),
            persisted: false,
        };
        let busy = HalAck {
            status: AckStatus::InhibitedByReverse,
            detail: "reverse active".to_owned(),
            persisted: false,
        };

        // First yield + duplicate yield before ACK.
        ctrl.on_yield_requested_at(&mut disp, &lb.cli, 1, t0)
            .unwrap();
        let _ = lb.peer.recv().unwrap();
        ctrl.on_yield_requested_at(&mut disp, &lb.cli, 2, t0 + Duration::from_millis(10))
            .unwrap();
        assert_eq!(
            lb.peer.recv().unwrap(),
            HalFrame::Command {
                id: 2,
                want_ack: true,
                cmd: HalCommand::DrmYielded,
            }
        );
        // Stale ACK id=1 ignored; ACK id=2 transitions to Yielded.
        assert!(!ctrl
            .on_ack_at(1, &ok, &mut disp, t0 + Duration::from_millis(15))
            .unwrap());
        assert!(!ctrl
            .on_ack_at(2, &ok, &mut disp, t0 + Duration::from_millis(20))
            .unwrap());

        // Never observed DRM_FAILOVER -> 250 ms grace holds off early claim.
        let clear = snap_with_flags(0);
        assert!(!ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                3,
                t0 + Duration::from_millis(100)
            )
            .unwrap());
        // After 250 ms grace -> claims!
        assert!(ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                3,
                t0 + Duration::from_millis(300)
            )
            .unwrap());
        let _ = lb.peer.recv().unwrap();

        // Busy ACK -> backs off 250 ms and retries ClaimDrmMaster with new cmd_id.
        assert!(!ctrl
            .on_ack_at(3, &busy, &mut disp, t0 + Duration::from_millis(310))
            .unwrap());
        assert!(ctrl.is_yielded());
        assert!(!ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                4,
                t0 + Duration::from_millis(400)
            )
            .unwrap());
        assert!(ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                4,
                t0 + Duration::from_millis(600)
            )
            .unwrap());
        assert_eq!(
            lb.peer.recv().unwrap(),
            HalFrame::Command {
                id: 4,
                want_ack: true,
                cmd: HalCommand::ClaimDrmMaster,
            }
        );

        // Transient reclaim_master() error on ACK Ok -> stays yielded, next poll retries & succeeds!
        disp.fail_reclaims = 1;
        assert!(ctrl
            .on_ack_at(4, &ok, &mut disp, t0 + Duration::from_millis(610))
            .is_err());
        assert!(ctrl.is_yielded());
        assert!(!disp.is_master());

        assert!(!ctrl
            .poll_reclaim_at(
                &clear,
                &mut disp,
                &lb.cli,
                5,
                t0 + Duration::from_millis(620)
            )
            .unwrap());
        assert!(!ctrl.is_yielded());
        assert!(disp.is_master());
        assert_eq!(disp.reclaims, 1);
    }

    #[test]
    fn cold_boot_yielded_waits_for_reverse_exit_then_claims() {
        let mut lb = LoopbackHal::new("cold-boot-yielded");
        let mut disp = MockDisplay::new();
        disp.master = false;
        let mut ctrl = CooperativeDrmYield::new_yielded();
        let t0 = Instant::now();
        assert!(ctrl.is_yielded());

        let rev = snap_with_flags(MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER);
        assert!(!ctrl
            .poll_reclaim_at(&rev, &mut disp, &lb.cli, 1, t0)
            .unwrap());

        let clear = snap_with_flags(0);
        assert!(ctrl
            .poll_reclaim_at(&clear, &mut disp, &lb.cli, 2, t0)
            .unwrap());
        assert_eq!(
            lb.peer.recv().unwrap(),
            HalFrame::Command {
                id: 2,
                want_ack: true,
                cmd: HalCommand::ClaimDrmMaster,
            }
        );
        let ok = HalAck {
            status: AckStatus::Ok,
            detail: String::new(),
            persisted: false,
        };
        assert!(ctrl.on_ack_at(2, &ok, &mut disp, t0).unwrap());
        assert!(!ctrl.is_yielded());
        assert!(disp.is_master());
    }
}
