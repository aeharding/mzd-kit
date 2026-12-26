// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic Audio Normalizer (Bose/External TAU + Standard Line DSP, EQ, & Auto Mic Bias).

use crate::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, HwBusCommand, SoundSelectStatusSnapshot,
    TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_DISCONNECTED, TAU_CONNECT_STANDBY,
};
use crate::prefs::HwPrefs;
use mzd_protocol::{
    AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, HalEvent, VolumeEventOrigin,
    VolumeUiEvent, AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
    PROMPT_MIN_VOLUME as PROTO_PROMPT_MIN_VOL, STICKY_LATCH_MS as PROTO_STICKY_LATCH_MS,
};
use std::collections::{BTreeMap, VecDeque};

pub const AMP_MAX_VOLUME: u8 = AMP_MAX_VOLUME_BOSE;
pub const MUTE_TYPE_SOFT: u8 = 0x01;
pub const MUTE_TYPE_EVENT: u8 = 0x02;

pub const AUDIO_SRC_NONE: u8 = 0x00;
pub const AUDIO_SRC_FM: u8 = 0x03;
pub const AUDIO_SRC_CMUMEDIA: u8 = 0x10;
pub const AUDIO_SRC_BTHF: u8 = 0x13;
pub const AUDIO_SRC_RINGTONE_PROMPT: u8 = 0x18;
pub const LAST_MODE_SRC_CARPLAY: u8 = 0x23;

/// Minimum spacing (`60 ms`) between consecutive CAN0 audio control frames (`0x0187` EventMute ON
/// -> `0x01B4` SourceSelect CMUMEDIA -> `0x0187` EventMute OFF [-> `0x0187` SoftMute OFF]) so
/// Renesas VIP's 10 ms CAN0 TX loop drains every frame onto Private CAN0 without `EventMute OFF`
/// overwriting `RAM[0x1bde]` (matches Stock `ControlLogic.lua` 50 ms spacing + 10 ms margin).
pub const TAU_ROUTE_CMD_SPACING_MS: u64 = 60;
/// Bounded closed-loop retry offsets (ms from Attempt #1 start) when neither `0x019D`
/// (`SoundSelect_Status` `active_src == 0x10 CMUMEDIA`) nor a post-route non-zero `0x019B`
/// volume ACK confirms TAU accepted `CMUMEDIA`. Cancelled immediately on confirmation.
pub const TAU_ROUTE_RETRY_OFFSETS_MS: [u64; 4] = [600, 1_400, 2_600, 4_200];
/// Minimum post-ACC elapsed time (`200 ms`) required to trust a post-ACC `0x0195` (`TAU_Status`
/// `connect_standby == 1`) when no preceding `Standby`/`Disconnected` (`0`/`2`) or `bose=false`
/// boot transient was observed (guards against stale pre-ACC VIP snapshots).
pub const TAU_PREWAKE_MIN_CONNECT_ELAPSED_MS: u64 = 200;
/// Wait timeout for `0x0242` (`LastModeStatus`) / `0x0195` ready after VBS Ready before falling
/// back cleanly.
pub const TAU_LAST_MODE_WAIT_TIMEOUT_MS: u64 = 600;
/// Calm settle (`100 ms`) after post-ACC `0x019c` (`AmpTrim { bose_amp: true }`) arrives so
/// TAU & Bose MS-CAN handshake is 100% ready before emitting `CMUMEDIA` routing.
pub const TAU_POST_BOSE_WAKE_SETTLE_MS: u64 = 100;
/// Minimum post-ACC elapsed time (`400 ms`) required to trust a post-ACC `AmpTrim { bose_amp: true }`
/// when no preceding `bose=false` boot transient was observed (guards against stale pre-ACC echoes).
pub const TAU_PREWAKE_BOSE_MIN_ELAPSED_MS: u64 = 400;
/// Bounded fallback deadline (`1,200 ms`) after Door-Open Pre-Wake / Quiesce ACC-ON when Bose is
/// expected (`bose_expected == true`) and `0x019c` does not arrive (e.g. bench / no-CAN / slow amp).
pub const TAU_PREWAKE_BOSE_FALLBACK_MS: u64 = 1_200;
/// Bounded settle (`900 ms`) after Door-Open Pre-Wake / Quiesce ACC-ON when non-Bose is expected
/// (`bose_expected == false`) so internal TAU finishes cold power-on before `CMUMEDIA` routing.
pub const TAU_PREWAKE_NONBOSE_SETTLE_MS: u64 = 900;
/// Post-ACC transient suppression window (`2,000 ms`) during which a `T_acc + ~225 ms`
/// `AmpTrim { bose_amp: false }` boot blip is deferred when Bose is expected (prevents spurious
/// `bose_amp=false` UI / `SET_NAV_SPLIT` bounce; falls back cleanly to non-Bose if unrefuted at 2 s).
pub const TAU_BOSE_TRANSIENT_SUPPRESS_MS: u64 = 2_000;
/// Sticky volume-knob latch window (`2500 ms`) after a prompt/call ends.
pub const STICKY_LATCH_MS: u64 = PROTO_STICKY_LATCH_MS as u64;
/// Minimum audible step for Nav/Voice/Call prompts (`4`).
pub const PROMPT_MIN_VOLUME: u8 = PROTO_PROMPT_MIN_VOL;
/// Initial TAU `0x019b` boot-burst deglitching window (`500 ms`): swallows double-`0x019b`
/// boot reports so the volume overlay NEVER pops up unsolicited at boot.
pub const AMP_BOOT_SETTLE_MS: u64 = 500;
/// Post-focus-switch grace window (`600 ms`) during which Bose TAU `0x019b` stream-sync frames
/// triggered by `set_focus(Voice/Nav/Call)` stay `user_initiated = false` (`HardwareSync`) so
/// tapping Siri or starting a Nav prompt never pops up the Volume HUD.
pub const FOCUS_SWITCH_AMP_GRACE_MS: u64 = 600;
/// Pending EQ TX settle window (`450 ms`): protects freshly transmitted `0x0189` EQ updates
/// against stale in-flight TAU `0x019c` status echoes snapping UI sliders back to prior values.
pub const EQ_TX_SETTLE_MS: u64 = 450;

/// Single-source-of-truth wrapper around [`AudioEqParam::bounds`] & [`AudioEqParam::is_bose_only`].
pub const fn eq_param_bounds(param: AudioEqParam) -> (i8, i8, bool) {
    let (min, max) = param.bounds();
    (min, max, param.is_bose_only())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedLastMode {
    pub ent_muted: bool,
    pub active_src: u8,
    pub prev_src: u8,
    pub broadcast_src: u8,
    pub current_src: u8,
}

/// Decision returned when feeding a hardware `0x019c` (`AmpTrim { bose_amp }`) event into
/// [`TauRouteGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmpTrimDecision {
    /// Apply `set_bose_amp(bose_amp)` and publish `HalEvent::Audio` normally.
    Apply,
    /// Defer a transient post-ACC `bose=false` boot blip while the Bose external amp is still
    /// powering up on MS-CAN (`T_acc + ~225 ms` on real cars). `first_deferred` is `true` only on
    /// the first suppressed blip in the current ACC wake window for deduplicated flight logging.
    DeferredPrewakeBoot { first_deferred: bool },
}

/// Underlying entertainment input, independent of temporary call/voice/navigation focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MediaInput {
    #[default]
    Cmu,
    Fm,
}

impl MediaInput {
    pub(crate) fn source(self) -> u8 {
        match self {
            Self::Cmu => AUDIO_SRC_CMUMEDIA,
            Self::Fm => AUDIO_SRC_FM,
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Cmu => Self::Fm,
            Self::Fm => Self::Cmu,
        }
    }
}

/// Reason why [`TauRouteGate::poll_route_detailed`] emitted routing commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TauRouteReason {
    /// Normal `acc=true` cold boot (`MSG_VBS_READY + LastMode` or `600 ms` fallback).
    ColdBoot,
    /// Explicit guest request to switch between CMU media and the tuner.
    MediaChange,
    /// Post-PreWake / Post-Quiesce ACC-ON wake window satisfied (`AmpTrim { bose_amp: true }` +
    /// `100 ms` settle, `0x0195` `Connected` + `100 ms` settle, `1,200 ms` Bose fallback, or
    /// `900 ms` non-Bose settle).
    PrewakeAccWake { bose_confirmed: bool },
    /// One-shot self-healing re-route after a late post-route `AmpTrim { bose_amp: true }`.
    LateBoseReroute,
    /// Bounded closed-loop retry (`attempt = 2..=5`) after neither `0x019D` (`active_src == 0x10`)
    /// nor a post-route non-zero `0x019B` volume ACK confirmed TAU accepted `CMUMEDIA`.
    ClosedLoopRetry { attempt: u8 },
}

/// Emission bundle returned by [`TauRouteGate::poll_route_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TauRouteEmission {
    pub cmds: Vec<HwBusCommand>,
    pub reason: TauRouteReason,
    /// 1-based attempt number (`1` = initial / late-Bose route, `2..=5` = closed-loop retry).
    pub attempt: u8,
    /// `true` on the first spaced step (`t + 0 ms`) of an attempt.
    pub seq_started: bool,
    /// `true` on the final spaced step of an attempt (sets `routed = true` & triggers stream sync).
    pub seq_completed: bool,
    /// Resolved `off_src` for flight-recorder logging.
    pub off_src: u8,
    /// Whether `SoftMute OFF` (`0x0187 [0xA0, 0x24, 0x01, 0x01]`) is scheduled in this sequence.
    pub soft_unmute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScheduledTauTx {
    due_ms: u64,
    cmd: HwBusCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveRouteMeta {
    reason: TauRouteReason,
    attempt: u8,
    off_src: u8,
    soft_unmute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AccWakeWindow {
    started_ms: u64,
    bose_expected: bool,
    saw_bose_boot_transient: bool,
    pending_bose_false_drop: bool,
    bose_ready_at_ms: Option<u64>,
    saw_tau_not_ready: bool,
    tau_ready_at_ms: Option<u64>,
}

impl AccWakeWindow {
    const fn route_ready_at_ms(self) -> u64 {
        if self.bose_expected {
            let fallback = self.started_ms.saturating_add(TAU_PREWAKE_BOSE_FALLBACK_MS);
            if let Some(bose_ms) = self.bose_ready_at_ms {
                if self.saw_tau_not_ready && self.tau_ready_at_ms.is_none() {
                    fallback
                } else {
                    let ready_ms = match self.tau_ready_at_ms {
                        Some(t) if t > bose_ms => t,
                        _ => bose_ms,
                    };
                    ready_ms.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS)
                }
            } else {
                fallback
            }
        } else {
            let fallback = self
                .started_ms
                .saturating_add(TAU_PREWAKE_NONBOSE_SETTLE_MS);
            if let Some(tau_ms) = self.tau_ready_at_ms {
                let candidate = tau_ms.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS);
                if candidate < fallback {
                    candidate
                } else {
                    fallback
                }
            } else {
                fallback
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrevMediaState {
    media_change: Option<MediaInput>,
    route_confirmed: bool,
    source_select_sent: bool,
    media_select_ms: Option<u64>,
}

/// Observe-only boot & post-ACC closed-loop wake gate for external amp `CMUMEDIA` routing:
/// - Normal `acc=true` cold boot: waits for `0x0242` (or `600 ms` fallback) and any explicit
///   `0x0195` `Standby`/`Disconnected` readiness transition.
/// - Door-Open Stealth Pre-Wake / Quiesce recovery: waits for Bose amp wake (`0x019C bose=true`)
///   + `0x0195` readiness (`+100 ms` settle) or bounded fallback (`1,200 ms` Bose / `900 ms` non-Bose).
/// - Emits `EventMute ON (0x0187)` -> `60 ms` -> `SourceSelect CMUMEDIA (0x01B4)` -> `60 ms` ->
///   `EventMute OFF (0x0187)` [-> `60 ms` -> `SoftMute OFF (0x0187)`] via a non-blocking
///   tick-scheduled TX queue so VIP's 10 ms CAN0 TX loop drains every frame cleanly.
/// - Tracks closed-loop confirmation via `0x019D` (`active_src == 0x10 CMUMEDIA`) OR post-route
///   non-zero `0x019B` volume ACK, retrying up to 4 bounded times (`+600`, `+1400`, `+2600`,
///   `+4200 ms`) and cancelling immediately on confirmation (never leaving `EventMute ON` open!).
///
/// Never emits bus commands while `audio_allowed == false` (stealth pre-wake / ACC-OFF).
#[derive(Debug, Default, Clone)]
pub struct TauRouteGate {
    pub routed: bool,
    wait_started_ms: Option<u64>,
    routed_at_ms: Option<u64>,
    cached_last_mode: Option<CachedLastMode>,
    acc_wake: Option<AccWakeWindow>,
    reroute_at_ms: Option<u64>,
    late_bose_reroute_used: bool,
    last_tau_status: Option<TauStatusSnapshot>,
    last_sound_select: Option<SoundSelectStatusSnapshot>,
    route_confirmed: bool,
    source_select_sent: bool,
    // None retains the original boot and post-wake CMU routing policy.
    media_change: Option<MediaInput>,
    media_select_ms: Option<u64>,
    prev_media_state: Option<PrevMediaState>,
    first_attempt_started_ms: Option<u64>,
    active_meta: Option<ActiveRouteMeta>,
    pending_tx: VecDeque<ScheduledTauTx>,
    next_retry_idx: usize,
    next_retry_at_ms: Option<u64>,
    last_route_tx_ms: Option<u64>,
}

impl TauRouteGate {
    pub fn on_vbs_ready(&mut self, now_ms: u64) {
        self.wait_started_ms.get_or_insert(now_ms);
    }

    pub fn on_last_mode(&mut self, lm: CachedLastMode) {
        self.cached_last_mode = Some(lm);
    }

    pub fn last_tau_status(&self) -> Option<TauStatusSnapshot> {
        self.last_tau_status
    }

    pub fn last_sound_select(&self) -> Option<SoundSelectStatusSnapshot> {
        self.last_sound_select
    }

    pub const fn is_route_confirmed(&self) -> bool {
        self.route_confirmed
    }

    pub const fn is_tau_connected(&self) -> bool {
        match self.last_tau_status {
            Some(s) => s.is_connected(),
            None => false,
        }
    }

    pub fn has_pending_tx(&self) -> bool {
        !self.pending_tx.is_empty()
    }

    /// Ingest a decoded `0x0195` (`TAU_Status`, CAN0 `0x411`) snapshot.
    /// Returns `true` iff any tracked status field changed (for deduplicated flight logging).
    pub fn on_tau_status(&mut self, snap: TauStatusSnapshot, now_ms: u64) -> bool {
        let changed = self.last_tau_status.map_or(true, |prev| {
            prev.connect_standby != snap.connect_standby
                || prev.tau_type != snap.tau_type
                || prev.dest_code != snap.dest_code
                || prev.xm_config != snap.xm_config
                || prev.rses_connect != snap.rses_connect
                || prev.aux_connect != snap.aux_connect
                || prev.dab_config != snap.dab_config
        });
        self.last_tau_status = Some(snap);

        if let Some(w) = self.acc_wake.as_mut() {
            match snap.connect_standby {
                Some(TAU_CONNECT_STANDBY | TAU_CONNECT_DISCONNECTED) => {
                    w.saw_tau_not_ready = true;
                }
                Some(TAU_CONNECT_CONNECTED) => {
                    let qualifies = w.saw_tau_not_ready
                        || w.saw_bose_boot_transient
                        || now_ms
                            >= w.started_ms
                                .saturating_add(TAU_PREWAKE_MIN_CONNECT_ELAPSED_MS);
                    if qualifies {
                        w.tau_ready_at_ms.get_or_insert(now_ms);
                    }
                }
                _ => {}
            }
        }
        changed
    }

    /// Ingest a decoded `0x019D` (`SoundSelect_Status`, CAN0 `0x419`) frame.
    /// Returns `(status_changed, newly_confirmed)`:
    /// - When `active_src == AUDIO_SRC_CMUMEDIA (0x10)` arrives AFTER `SourceSelect` was sent,
    ///   marks `route_confirmed = true` and cancels all future retries (while preserving any
    ///   in-flight `EventMute OFF` step so TAU can never remain event-muted).
    pub fn on_sound_select_status(&mut self, snap: SoundSelectStatusSnapshot) -> (bool, bool) {
        self.on_sound_select_status_at(snap, 0)
    }

    pub(crate) fn on_sound_select_status_at(
        &mut self,
        snap: SoundSelectStatusSnapshot,
        now_ms: u64,
    ) -> (bool, bool) {
        let changed = self.last_sound_select.map_or(true, |prev| {
            prev.active_src != snap.active_src
                || prev.interrupt_idx != snap.interrupt_idx
                || prev.ducking_state != snap.ducking_state
        });
        self.last_sound_select = Some(snap);

        let newly_confirmed = self.confirm_source(snap.active_src, now_ms);
        (changed, newly_confirmed)
    }

    pub(crate) fn media_input(&self) -> MediaInput {
        self.media_change.unwrap_or_default()
    }

    pub(crate) fn changing_input(&self) -> bool {
        self.media_change.is_some() && self.has_pending_tx()
    }

    /// During an explicit switch, only a new source reply can confirm the input.
    /// A cached snapshot, amplifier volume, or source-change ACK is insufficient.
    pub(crate) fn confirm_source(&mut self, src: u8, now_ms: u64) -> bool {
        if self.media_change.is_some() && src != self.media_input().source() {
            self.route_confirmed = false;
            return false;
        }
        if self.source_select_sent
            && !self.route_confirmed
            && src == self.media_input().source()
            && self
                .media_change
                .map_or(true, |_| self.media_select_ms.is_some_and(|t| t < now_ms))
        {
            self.route_confirmed = true;
            self.next_retry_at_ms = None;
            true
        } else {
            false
        }
    }

    /// Confirm closed-loop routing from a post-`SourceSelect` non-zero `0x019B` (`AmpStatus2`)
    /// volume frame (`volume > 0 && event_mute != Some(true)`).
    /// Returns `true` iff `route_confirmed` just transitioned `false -> true`.
    pub fn on_amp_status2_ack(&mut self, st: AmpStatus2Snapshot) -> bool {
        if self.source_select_sent
            && !self.route_confirmed
            && st.volume.is_some_and(|v| v > 0)
            && st.event_mute != Some(true)
            && self.media_change.is_none()
        {
            self.route_confirmed = true;
            self.next_retry_at_ms = None;
            return true;
        }
        false
    }

    /// Arm a post-PreWake / post-Quiesce ACC-ON wake window where TAU and the Bose external amp
    /// may have been powered off and are now cold-booting on MS-CAN.
    ///
    /// Preserves `wait_started_ms` and `cached_last_mode` (VIP already delivered `0x0144`/`0x0242`
    /// during Pre-Wake), resets `routed = false` and closed-loop confirmation state so `CMUMEDIA`
    /// is NOT fired at `T_acc + 0 ms`, and arms bounded wait/settle timers until TAU/Bose are awake.
    pub fn on_acc_wake(&mut self, now_ms: u64, bose_expected: bool) {
        self.media_change = None;
        self.media_select_ms = None;
        self.prev_media_state = None;
        self.routed = false;
        self.routed_at_ms = None;
        self.reroute_at_ms = None;
        self.late_bose_reroute_used = false;
        self.route_confirmed = false;
        self.source_select_sent = false;
        self.first_attempt_started_ms = None;
        self.active_meta = None;
        self.pending_tx.clear();
        self.next_retry_idx = 0;
        self.next_retry_at_ms = None;
        self.last_route_tx_ms = None;
        self.acc_wake = Some(AccWakeWindow {
            started_ms: now_ms,
            bose_expected,
            saw_bose_boot_transient: false,
            pending_bose_false_drop: false,
            bose_ready_at_ms: None,
            saw_tau_not_ready: false,
            tau_ready_at_ms: None,
        });
    }

    /// Cancel any in-flight spaced TX queue, pending retries, transient `bose=false` drop, or
    /// late-Bose re-route when ACC drops OFF / SafeShutdown begins so an aborted ACC-ON pulse
    /// cannot mutate amp profile or emit stale routing while ACC is OFF.
    pub fn on_acc_off(&mut self) {
        self.source_select_sent = false;
        self.media_change = None;
        self.media_select_ms = None;
        self.prev_media_state = None;
        self.reroute_at_ms = None;
        self.pending_tx.clear();
        self.active_meta = None;
        self.next_retry_at_ms = None;
        if let Some(w) = self.acc_wake.as_mut() {
            w.pending_bose_false_drop = false;
        }
    }

    /// Ingest a hardware `0x019c` (`AmpTrim { bose_amp }`) event:
    /// - During the `2,000 ms` post-ACC wake window when Bose is expected and not yet confirmed,
    ///   defers transient `bose=false` blips (`T_acc + ~225 ms` while Bose amp is still booting)
    ///   instead of flipping `bose_amp = false`.
    /// - Records qualifying post-ACC `bose=true` readiness (after a `bose=false` transient OR
    ///   `>= 400 ms` post-ACC) to trigger routing `+100 ms` later.
    /// - Schedules at most ONE self-healing `CMUMEDIA` re-route (`+100 ms` settle) if `bose=true`
    ///   arrives AFTER routing had already started (e.g. slow >1.2 s Bose cold boot or `false -> true`
    ///   profile flip).
    pub fn on_amp_trim(
        &mut self,
        bose_amp: bool,
        current_bose: bool,
        audio_allowed: bool,
        now_ms: u64,
    ) -> AmpTrimDecision {
        if !bose_amp {
            if let Some(w) = self.acc_wake.as_mut() {
                if audio_allowed
                    && w.bose_expected
                    && w.bose_ready_at_ms.is_none()
                    && now_ms < w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS)
                {
                    let first_deferred = !w.saw_bose_boot_transient;
                    w.saw_bose_boot_transient = true;
                    w.pending_bose_false_drop = true;
                    return AmpTrimDecision::DeferredPrewakeBoot { first_deferred };
                }
                w.pending_bose_false_drop = false;
            }
            return AmpTrimDecision::Apply;
        }

        // `bose_amp == true`
        let route_already_started = self.routed || self.first_attempt_started_ms.is_some();
        if let Some(w) = self.acc_wake.as_mut() {
            w.pending_bose_false_drop = false;
            let qualifies = w.saw_bose_boot_transient
                || now_ms >= w.started_ms.saturating_add(TAU_PREWAKE_BOSE_MIN_ELAPSED_MS);
            if qualifies {
                w.bose_expected = true;
                let first_bose_ready = w.bose_ready_at_ms.is_none();
                w.bose_ready_at_ms.get_or_insert(now_ms);
                if route_already_started
                    && audio_allowed
                    && (first_bose_ready || !current_bose)
                    && !self.late_bose_reroute_used
                {
                    self.reroute_at_ms = Some(now_ms.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS));
                    self.late_bose_reroute_used = true;
                }
            }
        } else if !current_bose
            && route_already_started
            && audio_allowed
            && !self.late_bose_reroute_used
        {
            self.reroute_at_ms = Some(now_ms.saturating_add(TAU_POST_BOSE_WAKE_SETTLE_MS));
            self.late_bose_reroute_used = true;
        }
        AmpTrimDecision::Apply
    }

    /// Returns `true` once the `2,000 ms` post-ACC suppression window elapses with an earlier
    /// `AmpTrim { bose_amp: false }` still unrefuted (allowing clean fallback to non-Bose if a
    /// storage card is moved to a non-Bose vehicle).
    pub fn poll_bose_transient_expiry(&mut self, now_ms: u64, audio_allowed: bool) -> bool {
        if !audio_allowed {
            return false;
        }
        let Some(w) = self.acc_wake.as_mut() else {
            return false;
        };
        if w.pending_bose_false_drop
            && now_ms >= w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS)
        {
            w.pending_bose_false_drop = false;
            w.bose_expected = false;
            return true;
        }
        false
    }

    /// Next monotonic deadline (ms) at which [`Self::poll_route_detailed`] or
    /// [`Self::poll_bose_transient_expiry`] will have work to execute, or `None` when idle.
    pub fn next_deadline_ms(&self, audio_allowed: bool) -> Option<u64> {
        if !audio_allowed {
            return None;
        }
        let mut earliest: Option<u64> = None;
        let mut consider = |dl: u64| {
            earliest = Some(earliest.map_or(dl, |cur| cur.min(dl)));
        };

        if let Some(front) = self.pending_tx.front() {
            consider(front.due_ms);
        } else if !self.routed {
            if let Some(wait_t0) = self.wait_started_ms {
                let need_lm_or_tau_wait = self.cached_last_mode.is_none()
                    || (self.acc_wake.is_none()
                        && self.last_tau_status.is_some_and(|s| s.is_not_ready()));
                let lm_ready_at = if need_lm_or_tau_wait {
                    wait_t0.saturating_add(TAU_LAST_MODE_WAIT_TIMEOUT_MS)
                } else {
                    0
                };
                if let Some(w) = self.acc_wake {
                    consider(w.route_ready_at_ms().max(lm_ready_at));
                } else if need_lm_or_tau_wait {
                    consider(lm_ready_at);
                }
            }
        } else {
            if let Some(reroute_at) = self.reroute_at_ms {
                consider(reroute_at);
            }
            if !self.route_confirmed {
                if let Some(retry_at) = self.next_retry_at_ms {
                    consider(retry_at);
                }
            }
        }

        if let Some(w) = self.acc_wake {
            if w.pending_bose_false_drop {
                consider(w.started_ms.saturating_add(TAU_BOSE_TRANSIENT_SUPPRESS_MS));
            }
        }

        earliest
    }

    pub fn cached_last_mode(&self) -> Option<CachedLastMode> {
        self.cached_last_mode
    }

    pub fn has_last_mode(&self) -> bool {
        self.cached_last_mode.is_some()
    }

    pub fn has_pending_bose_transient(&self) -> bool {
        self.acc_wake.is_some_and(|w| w.pending_bose_false_drop)
    }

    pub fn routed_at_ms(&self) -> Option<u64> {
        self.routed_at_ms
    }

    /// Returns `true` during:
    /// - the post-ACC TAU/Bose wake settle window before `CMUMEDIA` routing completes (bounded by
    ///   `TAU_BOSE_TRANSIENT_SUPPRESS_MS` = `2,000 ms`),
    /// - any actively in-flight spaced `0x0187 -> 0x01B4 -> 0x0187` sequence,
    /// - the `AMP_BOOT_SETTLE_MS` (`500 ms`) window immediately following any route/retry TX, OR
    /// - an active unconfirmed post-ACC closed-loop retry epoch (bounded to `4.2 s`).
    ///
    /// Suppresses unsolicited Volume HUD popups from booting placeholder (`vol=0`) or initial
    /// Bose sync (`vol=11`) `0x019b` / `0x01aa` echoes across initial route AND retries.
    pub fn in_post_acc_settle(&self, now_ms: u64) -> bool {
        let in_pre_route_acc_wake = !self.routed
            && self.acc_wake.is_some_and(|w| {
                now_ms.saturating_sub(w.started_ms) < TAU_BOSE_TRANSIENT_SUPPRESS_MS
            });
        let in_active_sequence = !self.pending_tx.is_empty();
        let in_post_tx_settle = self
            .last_route_tx_ms
            .or(self.routed_at_ms)
            .is_some_and(|t0| now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS);
        let in_unconfirmed_acc_retry =
            self.acc_wake.is_some() && !self.route_confirmed && self.next_retry_at_ms.is_some();
        in_pre_route_acc_wake || in_active_sequence || in_post_tx_settle || in_unconfirmed_acc_retry
    }

    fn resolve_route_params(&self) -> (u8, bool, Option<(u8, u8, u8)>) {
        match self.cached_last_mode {
            Some(lm) => {
                let off = if lm.current_src == AUDIO_SRC_CMUMEDIA {
                    AUDIO_SRC_NONE
                } else {
                    lm.current_src
                };
                let set_lm = if lm.active_src == LAST_MODE_SRC_CARPLAY {
                    None
                } else {
                    Some((LAST_MODE_SRC_CARPLAY, lm.active_src, lm.broadcast_src))
                };
                (off, lm.ent_muted, set_lm)
            }
            None => (AUDIO_SRC_NONE, false, None),
        }
    }

    fn start_spaced_sequence(
        &mut self,
        now_ms: u64,
        reason: TauRouteReason,
        attempt: u8,
        include_last_mode: bool,
        include_status_query: bool,
    ) -> TauRouteEmission {
        let (off_src, ent_muted, set_last_mode) = match self.media_change {
            // A source switch must never clear the driver's soft mute or rewrite LastMode.
            Some(input) => (input.other().source(), false, None),
            None => self.resolve_route_params(),
        };
        self.pending_tx.clear();
        if include_status_query {
            // `0x01D5 [0x95, 0x01]` is a VIP-internal read-only snapshot query (zero CAN0 TX).
            self.pending_tx.push_back(ScheduledTauTx {
                due_ms: now_ms,
                cmd: HwBusCommand::TauQueryStatus,
            });
        }
        // Step 0 (`t + 0 ms`): EventMute ON (`0x0187 [A0,24,02,02]`)
        self.pending_tx.push_back(ScheduledTauTx {
            due_ms: now_ms,
            cmd: HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_EVENT,
            },
        });
        // Step 1 (`t + 60 ms`): SourceSelect (`0x01B4 [A0,68,on_src,off_src]`)
        let t_src = now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
        self.pending_tx.push_back(ScheduledTauTx {
            due_ms: t_src,
            cmd: HwBusCommand::TauSourceSelect {
                new_src: self.media_input().source(),
                old_src: off_src,
            },
        });
        // Step 2 (`t + 120 ms`): EventMute OFF (`0x0187 [A0,24,01,02]`)
        let t_unmute = t_src.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
        self.pending_tx.push_back(ScheduledTauTx {
            due_ms: t_unmute,
            cmd: HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_EVENT,
            },
        });
        // Optional Step 3 (`t + 180 ms`): SoftMute OFF (`0x0187 [A0,24,01,01]`) when Stock
        // `0x0242` reported `ent_muted == true` — spaced 60 ms after EventMute OFF so both
        // `0x0187` frames drain cleanly onto Private CAN0 without overwriting `RAM[0x1bde]`.
        let mut final_ms = t_unmute;
        if ent_muted {
            final_ms = t_unmute.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
            self.pending_tx.push_back(ScheduledTauTx {
                due_ms: final_ms,
                cmd: HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
            });
        }
        if include_last_mode {
            if let Some((active, prev, broadcast)) = set_last_mode {
                // `0x0240` updates VIP-internal LastMode RAM (not CAN0 `0x31A`/`0x31B`).
                self.pending_tx.push_back(ScheduledTauTx {
                    due_ms: final_ms,
                    cmd: HwBusCommand::TauSetLastMode {
                        active,
                        prev,
                        broadcast,
                    },
                });
            }
        }

        let meta = ActiveRouteMeta {
            reason,
            attempt,
            off_src,
            soft_unmute: ent_muted,
        };
        self.active_meta = Some(meta);
        self.drain_due_steps(now_ms, true)
            .expect("t+0 step is immediately due")
    }

    fn drain_due_steps(&mut self, now_ms: u64, seq_started: bool) -> Option<TauRouteEmission> {
        let mut cmds = Vec::new();
        while let Some(&front) = self.pending_tx.front() {
            if front.due_ms > now_ms {
                break;
            }
            let item = self.pending_tx.pop_front().unwrap();
            if matches!(item.cmd, HwBusCommand::TauSourceSelect { .. }) {
                self.source_select_sent = true;
                self.media_select_ms = Some(now_ms);
                self.prev_media_state = None;
            }
            cmds.push(item.cmd);
            // Never collapse a delayed explicit source switch and its EventMute OFF
            // into one batch after a reactor stall.
            if self.media_change.is_some() {
                if let Some(next) = self.pending_tx.front_mut() {
                    next.due_ms = now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS);
                }
                break;
            }
        }
        if cmds.is_empty() {
            return None;
        }
        self.last_route_tx_ms = Some(now_ms);
        let seq_completed = self.pending_tx.is_empty();
        let meta = self.active_meta.unwrap_or(ActiveRouteMeta {
            reason: TauRouteReason::ColdBoot,
            attempt: 1,
            off_src: AUDIO_SRC_NONE,
            soft_unmute: false,
        });
        if seq_completed {
            self.routed = true;
            self.routed_at_ms = Some(now_ms);
            self.active_meta = None;
            if !self.route_confirmed {
                if let Some(&offset) = TAU_ROUTE_RETRY_OFFSETS_MS.get(self.next_retry_idx) {
                    let base = self.first_attempt_started_ms.unwrap_or(now_ms);
                    let target = base
                        .saturating_add(offset)
                        .max(now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS));
                    self.next_retry_at_ms = Some(target);
                } else {
                    self.next_retry_at_ms = None;
                }
            } else {
                self.next_retry_at_ms = None;
            }
        }
        Some(TauRouteEmission {
            cmds,
            reason: meta.reason,
            attempt: meta.attempt,
            seq_started,
            seq_completed,
            off_src: meta.off_src,
            soft_unmute: meta.soft_unmute,
        })
    }

    pub(crate) fn cmu_already_selected(&self) -> bool {
        match self.media_change {
            // No FM switch has been requested since startup, or the guest
            // cancelled the initial mute bracket before any mux command.
            None => true,
            Some(MediaInput::Fm) => {
                !self.source_select_sent
                    && self.has_pending_tx()
                    && self.prev_media_state.is_some_and(|prev| {
                        prev.media_change.is_none()
                            || (prev.media_change == Some(MediaInput::Cmu) && prev.route_confirmed)
                    })
            }
            Some(MediaInput::Cmu) => self.route_confirmed && !self.has_pending_tx(),
        }
    }

    /// A new request may retry an explicit source whose previous reply was lost.
    pub(crate) fn retry_unconfirmed_input(&mut self, input: MediaInput, now_ms: u64) {
        if self.media_change == Some(input)
            && !self.route_confirmed
            && !self.has_pending_tx()
            && self.next_retry_at_ms.is_none()
        {
            self.first_attempt_started_ms = Some(now_ms);
            self.next_retry_idx = 0;
            self.next_retry_at_ms = Some(now_ms.saturating_add(TAU_ROUTE_CMD_SPACING_MS));
        }
    }

    pub(crate) fn fm_confirmation_lost(&self, now_ms: u64) -> bool {
        self.media_input() == MediaInput::Fm
            && !self.route_confirmed
            && !self.has_pending_tx()
            && self.next_retry_at_ms.is_none()
            && self
                .media_select_ms
                .is_some_and(|sent| now_ms.saturating_sub(sent) >= 1_000)
    }

    /// Calls and voice prompts replace the underlying mux input. Only a
    /// subsequent source report after the return command may re-confirm it.
    fn track_prompt_switch(&mut self, commands: &[HwBusCommand], now_ms: u64) {
        if let Some(input) = self.media_change {
            for command in commands {
                if let HwBusCommand::TauSourceSelect { new_src, .. } = command {
                    self.prev_media_state = None;
                    self.route_confirmed = false;
                    self.next_retry_at_ms = None;
                    self.source_select_sent = *new_src == input.source();
                    self.media_select_ms = self.source_select_sent.then_some(now_ms);
                    self.last_route_tx_ms = Some(now_ms);
                    if self.source_select_sent {
                        self.first_attempt_started_ms = Some(now_ms);
                        self.next_retry_idx = 0;
                        self.next_retry_at_ms =
                            Some(now_ms.saturating_add(TAU_ROUTE_RETRY_OFFSETS_MS[0]));
                    }
                }
            }
        }
    }

    /// Reuse the boot scheduler so a late boot retry cannot steal a live tuner,
    /// and a newer intent can cancel a pending selection without stranding EventMute.
    pub(crate) fn poll_media_route(
        &mut self,
        now_ms: u64,
        audio_allowed: bool,
        can_switch: bool,
        target: MediaInput,
    ) -> Option<TauRouteEmission> {
        if self.media_change.is_some() && (!can_switch || target != self.media_input()) {
            self.next_retry_at_ms = None;
            self.reroute_at_ms = None;
            if self
                .pending_tx
                .front()
                .is_some_and(|item| matches!(item.cmd, HwBusCommand::TauSourceSelect { .. }))
            {
                self.pending_tx.pop_front();
                if !self.source_select_sent {
                    if let Some(prev) = self.prev_media_state.take() {
                        self.media_change = prev.media_change;
                        self.route_confirmed = prev.route_confirmed;
                        self.source_select_sent = prev.source_select_sent;
                        self.media_select_ms = prev.media_select_ms;
                    } else {
                        self.media_change = Some(self.media_input().other());
                    }
                }
            }
            // Keep the closing mute release, even in Reverse or during a prompt.
            let step = self.poll_route_detailed(now_ms, audio_allowed);
            self.next_retry_at_ms = None;
            if self.has_pending_tx() || step.is_some() || !can_switch {
                return step;
            }
        }
        if can_switch
            && audio_allowed
            && self.routed
            && !self.has_pending_tx()
            && target != self.media_input()
        {
            if self
                .last_route_tx_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < TAU_ROUTE_CMD_SPACING_MS)
            {
                return None;
            }
            self.prev_media_state = Some(PrevMediaState {
                media_change: self.media_change,
                route_confirmed: self.route_confirmed,
                source_select_sent: self.source_select_sent,
                media_select_ms: self.media_select_ms,
            });
            self.media_change = Some(target);
            self.reroute_at_ms = None;
            self.late_bose_reroute_used = true;
            self.route_confirmed = false;
            self.source_select_sent = false;
            self.media_select_ms = None;
            self.first_attempt_started_ms = Some(now_ms);
            self.next_retry_idx = 0;
            self.next_retry_at_ms = None;
            return Some(self.start_spaced_sequence(
                now_ms,
                TauRouteReason::MediaChange,
                1,
                false,
                false,
            ));
        }
        self.poll_route_detailed(now_ms, audio_allowed)
    }

    pub fn poll_route(&mut self, now_ms: u64, audio_allowed: bool) -> Vec<HwBusCommand> {
        self.poll_route_detailed(now_ms, audio_allowed)
            .map(|em| em.cmds)
            .unwrap_or_default()
    }

    pub fn poll_route_detailed(
        &mut self,
        now_ms: u64,
        audio_allowed: bool,
    ) -> Option<TauRouteEmission> {
        if !audio_allowed {
            return None;
        }
        // 1. Drain any due step of an already-started spaced TX sequence first (never overlap
        //    two `EventMute ON -> SourceSelect -> EventMute OFF` brackets!).
        if !self.pending_tx.is_empty() {
            return self.drain_due_steps(now_ms, false);
        }
        // 2. Post-initial-route self-healing re-route or bounded closed-loop retries:
        if self.routed {
            if let Some(reroute_at) = self.reroute_at_ms {
                if now_ms >= reroute_at {
                    self.reroute_at_ms = None;
                    self.route_confirmed = false;
                    self.source_select_sent = false;
                    self.first_attempt_started_ms = Some(now_ms);
                    self.next_retry_idx = 0;
                    self.next_retry_at_ms = None;
                    return Some(self.start_spaced_sequence(
                        now_ms,
                        TauRouteReason::LateBoseReroute,
                        1,
                        true,
                        false,
                    ));
                }
            }
            if !self.route_confirmed {
                if let Some(retry_at) = self.next_retry_at_ms {
                    if now_ms >= retry_at {
                        self.next_retry_at_ms = None;
                        self.next_retry_idx += 1;
                        let attempt = (self.next_retry_idx + 1) as u8;
                        return Some(self.start_spaced_sequence(
                            now_ms,
                            TauRouteReason::ClosedLoopRetry { attempt },
                            attempt,
                            false,
                            !self.is_tau_connected(),
                        ));
                    }
                }
            }
            return None;
        }
        // 3. Initial route readiness check (ColdBoot vs PrewakeAccWake):
        let wait_t0 = self.wait_started_ms?;
        let timed_out = now_ms.saturating_sub(wait_t0) >= TAU_LAST_MODE_WAIT_TIMEOUT_MS;
        if self.cached_last_mode.is_none() && !timed_out {
            return None;
        }
        let reason = if let Some(w) = self.acc_wake {
            if now_ms < w.route_ready_at_ms() {
                return None;
            }
            TauRouteReason::PrewakeAccWake {
                bose_confirmed: w.bose_ready_at_ms.is_some(),
            }
        } else {
            if self.last_tau_status.is_some_and(|s| s.is_not_ready()) && !timed_out {
                return None;
            }
            TauRouteReason::ColdBoot
        };
        self.first_attempt_started_ms = Some(now_ms);
        self.next_retry_idx = 0;
        self.next_retry_at_ms = None;
        self.route_confirmed = false;
        self.source_select_sent = false;
        Some(self.start_spaced_sequence(now_ms, reason, 1, true, false))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TauActiveMode {
    #[default]
    Media,
    Nav,
    Voice,
    Call,
}

/// External amp per-stream source & interrupt transition state machine.
#[derive(Debug, Default, Clone)]
pub struct TauAudioStreamRouter {
    current: TauActiveMode,
    media_input: MediaInput,
}

impl TauAudioStreamRouter {
    /// Reset cached TAU stream back to `Media` (used on ACC-ON wake and before a
    /// self-healing `CMUMEDIA` re-route so any active `Nav`/`Voice`/`Call` focus re-syncs cleanly).
    pub fn reset_to_media(&mut self) {
        self.current = TauActiveMode::Media;
    }

    /// Returns `true` if the external amp bus is currently switched to `stream`'s channel.
    pub const fn matches_stream(&self, stream: AudioStream) -> bool {
        matches!(
            (self.current, stream),
            (TauActiveMode::Media, AudioStream::Media)
                | (TauActiveMode::Nav, AudioStream::Nav | AudioStream::Chime)
                | (TauActiveMode::Voice, AudioStream::Voice)
                | (TauActiveMode::Call, AudioStream::Call)
        )
    }

    pub fn sync(
        &mut self,
        cmumedia_routed: bool,
        active_stream: AudioStream,
        hud_hold: bool,
    ) -> Vec<HwBusCommand> {
        if !cmumedia_routed {
            return Vec::new();
        }
        let target = match active_stream {
            AudioStream::Call => TauActiveMode::Call,
            AudioStream::Voice => TauActiveMode::Voice,
            AudioStream::Nav | AudioStream::Chime => TauActiveMode::Nav,
            AudioStream::Media => {
                if hud_hold && self.current != TauActiveMode::Media {
                    self.current
                } else {
                    TauActiveMode::Media
                }
            }
        };
        if target == self.current {
            return Vec::new();
        }
        let from = self.current;
        self.current = target;
        let mut out = Vec::with_capacity(2);
        match (from, target) {
            (TauActiveMode::Media, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Nav, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
            }
            (TauActiveMode::Media, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: self.media_input.source(),
                });
            }
            (TauActiveMode::Voice, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: self.media_input.source(),
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
            }
            (TauActiveMode::Media, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: self.media_input.source(),
                });
            }
            (TauActiveMode::Call, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: self.media_input.source(),
                    old_src: AUDIO_SRC_BTHF,
                });
            }
            (TauActiveMode::Nav, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: self.media_input.source(),
                });
            }
            (TauActiveMode::Nav, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: self.media_input.source(),
                });
            }
            (TauActiveMode::Voice, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: self.media_input.source(),
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Call, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: self.media_input.source(),
                    old_src: AUDIO_SRC_BTHF,
                });
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Voice, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
            }
            (TauActiveMode::Call, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: AUDIO_SRC_BTHF,
                });
            }
            _ => {}
        }
        out
    }
}

/// Hardware audio target update pushed to the coalescing ALSA worker (non-Bose) or bus (Bose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHwTarget {
    pub step: u8,
    pub max_volume: u8,
    pub muted: bool,
    pub duck_db: u8,
    pub bose_amp: bool,
}

/// Normalized result of ingesting a hardware external-amp `0x019b` (`AmpStatus2`) frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmpStatus2Outcome {
    pub resolved_stream: AudioStream,
    pub resolved_volume: u8,
    pub vol_changed: bool,
    pub mute_changed: bool,
    pub stream_switched: bool,
    pub in_boot_burst: bool,
    pub ui_event: VolumeUiEvent,
}

/// Unified Bose + non-Bose audio & EQ controller.
#[derive(Debug, Clone)]
pub struct AudioController {
    bose_amp: bool,
    eq_live_tx_enabled: bool,
    media_vol: u8,
    remembered_media_vol: u8,
    nav_vol: u8,
    ringtone_vol: u8,
    call_vol: u8,
    vol_mgr_hydrated: bool,
    last_synced_vol_mgr: Option<(u8, u8, u8)>,
    music_muted: bool,
    stealth_muted: bool,
    nav_active: bool,
    voice_active: bool,
    call_active: bool,
    chime_active: bool,
    volume_hud_hold: bool,
    sticky_stream: Option<(AudioStream, u64)>,
    mic_enabled: bool,
    eq: BTreeMap<AudioEqParam, i8>,
    pending_eq_tx: BTreeMap<AudioEqParam, (i8, u64)>,
    first_amp_rx_ms: Option<u64>,
    last_external_amp_stream: Option<AudioStream>,
    last_focus_switch_ms: Option<u64>,
    amp_event_mute: bool,
    amp_sys_mute: bool,
    amp_bthf_vol_active: bool,
    amp_ringtone_vol_active: bool,
    amp_navi_vol_active: bool,
    bose_soft_mute_pending: bool,
    pub tau_gate: TauRouteGate,
    pub tau_router: TauAudioStreamRouter,
}

impl AudioController {
    pub fn new(bose_amp: bool, stealth_muted: bool) -> Self {
        let mut eq = BTreeMap::new();
        for p in AudioEqParam::ALL {
            if p.is_supported_on(bose_amp) {
                eq.insert(p, p.default_value());
            }
        }
        Self {
            bose_amp,
            eq_live_tx_enabled: true,
            media_vol: 24,
            remembered_media_vol: 24,
            nav_vol: 28,
            ringtone_vol: 28,
            call_vol: 30,
            vol_mgr_hydrated: false,
            last_synced_vol_mgr: None,
            music_muted: false,
            stealth_muted,
            nav_active: false,
            voice_active: false,
            call_active: false,
            chime_active: false,
            volume_hud_hold: false,
            sticky_stream: None,
            mic_enabled: false,
            eq,
            pending_eq_tx: BTreeMap::new(),
            first_amp_rx_ms: None,
            last_external_amp_stream: None,
            last_focus_switch_ms: None,
            amp_event_mute: false,
            amp_sys_mute: false,
            amp_bthf_vol_active: false,
            amp_ringtone_vol_active: false,
            amp_navi_vol_active: false,
            bose_soft_mute_pending: false,
            tau_gate: TauRouteGate::default(),
            tau_router: TauAudioStreamRouter::default(),
        }
    }

    /// Current sticky external-amp active group flags `(navi, bthf, ringtone)` from `0x019b`.
    pub const fn amp_flags(&self) -> (bool, bool, bool) {
        (
            self.amp_navi_vol_active,
            self.amp_bthf_vol_active,
            self.amp_ringtone_vol_active,
        )
    }

    const fn resolve_amp_stream(&self) -> AudioStream {
        if self.amp_navi_vol_active {
            AudioStream::Nav
        } else if self.amp_bthf_vol_active {
            AudioStream::Call
        } else if self.amp_ringtone_vol_active {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }

    pub fn is_music_muted(&self) -> bool {
        self.music_muted
    }

    pub fn has_seen_amp_status(&self) -> bool {
        self.first_amp_rx_ms.is_some()
    }

    pub fn media_volume(&self) -> u8 {
        self.media_vol
    }

    pub fn nav_volume(&self) -> u8 {
        self.nav_vol
    }

    pub fn ringtone_volume(&self) -> u8 {
        self.ringtone_vol
    }

    pub fn call_volume(&self) -> u8 {
        self.call_vol
    }

    pub const fn is_vol_mgr_hydrated(&self) -> bool {
        self.vol_mgr_hydrated
    }

    pub fn eq_values(&self) -> &BTreeMap<AudioEqParam, i8> {
        &self.eq
    }

    pub fn verified_eq_mask(&self) -> u32 {
        AudioEqParam::verified_mask(self.bose_amp)
    }

    /// Hydrate audio volumes, mute state, and EQ from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        let max = self.max_volume();
        self.media_vol = prefs.media_vol.min(max);
        if self.media_vol > 0 {
            self.remembered_media_vol = self.media_vol;
        }
        self.nav_vol = prefs.nav_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.ringtone_vol = self.nav_vol;
        self.call_vol = prefs.call_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.music_muted = prefs.music_muted;
        for (&param, &val) in &prefs.eq {
            if !param.is_supported_on(self.bose_amp) {
                continue;
            }
            self.eq.insert(param, param.clamp(val));
        }
    }

    /// Build a normalized [`VolumeUiEvent`] (`user_initiated` separates genuine user input from
    /// silent hardware/amp sync echoes).
    pub fn volume_ui_event(
        &self,
        display_stream: AudioStream,
        now_ms: u64,
        user_initiated: bool,
        event_origin: VolumeEventOrigin,
    ) -> VolumeUiEvent {
        VolumeUiEvent {
            display_stream,
            latched_stream: self.latched_stream(now_ms),
            level: self.stream_volume(display_stream),
            max_level: self.max_volume(),
            music_muted: self.music_muted,
            user_initiated,
            event_origin,
        }
    }

    pub fn is_bose(&self) -> bool {
        self.bose_amp
    }

    pub fn max_volume(&self) -> u8 {
        if self.bose_amp {
            AMP_MAX_VOLUME_BOSE
        } else {
            AMP_MAX_VOLUME_STANDARD
        }
    }

    pub fn set_bose_amp(&mut self, bose: bool) {
        if self.bose_amp == bose {
            return;
        }
        self.bose_amp = bose;
        let max = self.max_volume();
        self.media_vol = self.media_vol.min(max);
        self.remembered_media_vol = self.remembered_media_vol.min(max);
        self.nav_vol = self.nav_vol.min(max);
        self.ringtone_vol = self.ringtone_vol.min(max);
        self.call_vol = self.call_vol.min(max);
        if bose {
            self.eq.remove(&AudioEqParam::SpeedVolume);
            self.pending_eq_tx.remove(&AudioEqParam::SpeedVolume);
            self.eq.entry(AudioEqParam::Centerpoint).or_insert(0);
            self.eq.entry(AudioEqParam::Audiopilot).or_insert(0);
        } else {
            self.eq.remove(&AudioEqParam::Centerpoint);
            self.eq.remove(&AudioEqParam::Audiopilot);
            self.pending_eq_tx.remove(&AudioEqParam::Centerpoint);
            self.pending_eq_tx.remove(&AudioEqParam::Audiopilot);
            self.eq.entry(AudioEqParam::SpeedVolume).or_insert(0);
        }
    }

    /// Hydrate trim-applicable EQ fields from a decoded `0x019c` (`AmpStatus1Snapshot`) frame,
    /// suppressing stale in-flight pre-TX echoes for any parameter inside its `EQ_TX_SETTLE_MS`
    /// (`450 ms`) window until TAU either confirms the target value or the window expires.
    /// Returns `true` iff at least one live EQ value in `self.eq` changed.
    pub fn apply_amp_status1_eq(&mut self, snap: &AmpStatus1Snapshot, now_ms: u64) -> bool {
        let mut changed = false;
        let mut apply = |param: AudioEqParam, val: i8| {
            if !param.is_supported_on(self.bose_amp) {
                return;
            }
            let clamped = param.clamp(val);
            if let Some(&(target, deadline_ms)) = self.pending_eq_tx.get(&param) {
                if clamped == target {
                    self.pending_eq_tx.remove(&param);
                } else if now_ms < deadline_ms {
                    return;
                } else {
                    self.pending_eq_tx.remove(&param);
                }
            }
            if self.eq.get(&param).copied() != Some(clamped) {
                self.eq.insert(param, clamped);
                changed = true;
            }
        };
        if let Some(v) = snap.bass {
            apply(AudioEqParam::Bass, v);
        }
        if let Some(v) = snap.treble {
            apply(AudioEqParam::Treble, v);
        }
        if let Some(v) = snap.balance {
            apply(AudioEqParam::Balance, v);
        }
        if let Some(v) = snap.fade {
            apply(AudioEqParam::Fade, v);
        }
        if let Some(v) = snap.speed_volume {
            apply(AudioEqParam::SpeedVolume, v as i8);
        }
        if let Some(v) = snap.centerpoint {
            apply(AudioEqParam::Centerpoint, i8::from(v));
        }
        if let Some(v) = snap.audiopilot {
            apply(AudioEqParam::Audiopilot, i8::from(v));
        }
        changed
    }

    /// Hydrate independent prompt volumes from hardware VIP VolMgr `0x0245`
    /// (`[bthf_vol, ringtone_vol, navi_vol]`). Preserves exact hardware values (`0..=63`) without
    /// clamping up to `PROMPT_MIN_VOLUME` so TAU remains the true source of truth.
    /// Returns `true` iff any prompt volume changed from its previous cached value.
    pub fn on_prompt_volumes(&mut self, bthf_vol: u8, ringtone_vol: u8, navi_vol: u8) -> bool {
        let call = bthf_vol.min(AMP_MAX_VOLUME);
        let ring = ringtone_vol.min(AMP_MAX_VOLUME);
        let nav = navi_vol.min(AMP_MAX_VOLUME);
        let changed = self.call_vol != call || self.ringtone_vol != ring || self.nav_vol != nav;
        self.call_vol = call;
        self.ringtone_vol = ring;
        self.nav_vol = nav;
        self.vol_mgr_hydrated = true;
        self.last_synced_vol_mgr = Some((call, ring, nav));
        changed
    }

    /// Emit `HwBusCommand::TauSetPromptVolumes` (`0x0243`) when VIP VolMgr has been hydrated from
    /// `0x0245`, TAU audio is allowed (`!stealth_dark && acc_on && !quiescing`), and the
    /// `(bthf_vol, ringtone_vol, navi_vol)` 3-tuple changed since the last hardware sync.
    pub fn take_prompt_volumes_persist_cmd(
        &mut self,
        tau_audio_allowed: bool,
    ) -> Option<HwBusCommand> {
        if !tau_audio_allowed || !self.vol_mgr_hydrated {
            return None;
        }
        let cur = (self.call_vol, self.ringtone_vol, self.nav_vol);
        if self.last_synced_vol_mgr == Some(cur) {
            return None;
        }
        self.last_synced_vol_mgr = Some(cur);
        Some(HwBusCommand::TauSetPromptVolumes {
            bthf_vol: cur.0,
            ringtone_vol: cur.1,
            navi_vol: cur.2,
        })
    }

    pub fn set_stealth_muted(&mut self, muted: bool) {
        self.stealth_muted = muted;
    }

    /// Arm the post-PreWake / post-Quiesce ACC-ON TAU wake window and reset cached TAU stream state.
    pub fn on_acc_wake(&mut self, now_ms: u64) {
        self.tau_gate.on_acc_wake(now_ms, self.bose_amp);
        self.tau_router.reset_to_media();
        self.pending_eq_tx.clear();
    }

    /// Re-sync `TauAudioStreamRouter` immediately after `TauRouteGate` emits `CMUMEDIA` routing.
    /// Pass `force_resync = true` on a late-Bose self-healing re-route because re-sending
    /// `0x01b4 CMUMEDIA` returns TAU to `Media` and any active `Nav`/`Voice`/`Call` must re-apply.
    pub fn sync_tau_router_after_route(
        &mut self,
        now_ms: u64,
        force_resync: bool,
    ) -> Vec<HwBusCommand> {
        if force_resync {
            self.tau_router.reset_to_media();
        }
        self.sync_tau_router_and_flush_mute(now_ms)
    }

    /// If media ownership changes during a voice/call interruption, the
    /// existing return command can go directly to CMU instead of flashing FM.
    pub(crate) fn return_prompt_to_cmu(&mut self) {
        if matches!(
            self.tau_router.current,
            TauActiveMode::Call | TauActiveMode::Voice
        ) && self.tau_gate.media_input() == MediaInput::Fm
        {
            self.tau_gate.prev_media_state = None;
            self.tau_gate.media_change = Some(MediaInput::Cmu);
        }
    }

    fn sync_tau_router_and_flush_mute(&mut self, now_ms: u64) -> Vec<HwBusCommand> {
        if self.stealth_muted
            || self.tau_gate.changing_input()
            || (!self.bose_amp
                && self.tau_gate.media_input() != MediaInput::Fm
                && self.tau_router.matches_stream(AudioStream::Media))
        {
            return Vec::new();
        }
        self.tau_router.media_input = self.tau_gate.media_input();
        let mut tx = self.tau_router.sync(
            self.tau_gate.routed,
            self.active_stream(),
            self.volume_hud_hold,
        );
        if !tx.is_empty() {
            self.tau_gate.track_prompt_switch(&tx, now_ms);
            self.last_focus_switch_ms = Some(now_ms);
            if self.bose_soft_mute_pending && self.tau_router.matches_stream(AudioStream::Media) {
                self.bose_soft_mute_pending = false;
                tx.push(HwBusCommand::TauMute {
                    muted: self.music_muted,
                    mute_type: MUTE_TYPE_SOFT,
                });
            }
        }
        tx
    }

    /// Clear any expired `sticky_stream` latch when no prompt is active and no HUD hold
    /// is actively keeping it open. Prevents opening a later Media Volume HUD (e.g. Music
    /// Mute/Unmute seconds after Nav ended) from resurrecting an already-expired Nav/Voice/Call latch.
    fn prune_expired_sticky(&mut self, now_ms: u64) {
        if !self.volume_hud_hold
            && self.active_stream() == AudioStream::Media
            && self.sticky_stream.is_some_and(|(_, until)| now_ms >= until)
        {
            self.sticky_stream = None;
        }
    }

    #[must_use = "forward outbound TAU stream commands to VIP bus"]
    pub fn set_volume_hud_hold(&mut self, active: bool, now_ms: u64) -> Vec<HwBusCommand> {
        self.prune_expired_sticky(now_ms);
        self.volume_hud_hold = active;
        if !active {
            self.prune_expired_sticky(now_ms);
        }
        self.sync_tau_router_and_flush_mute(now_ms)
    }

    /// Extend an already-active sticky prompt latch window (e.g. when `SwcMute` toggles Media mute
    /// while Nav/Voice/Call is latched, keeping the continuous prompt latch alive).
    pub fn touch_sticky_latch(&mut self, now_ms: u64) {
        self.prune_expired_sticky(now_ms);
        if let Some((s, until)) = self.sticky_stream {
            if now_ms < until || self.volume_hud_hold {
                self.sticky_stream = Some((s, now_ms.saturating_add(STICKY_LATCH_MS)));
            }
        }
    }

    pub fn active_stream(&self) -> AudioStream {
        if self.call_active {
            AudioStream::Call
        } else if self.voice_active {
            AudioStream::Voice
        } else if self.nav_active {
            AudioStream::Nav
        } else if self.chime_active {
            AudioStream::Chime
        } else {
            AudioStream::Media
        }
    }

    pub fn latched_stream(&self, now_ms: u64) -> AudioStream {
        let active = self.active_stream();
        if active != AudioStream::Media {
            return active;
        }
        if let Some((s, until)) = self.sticky_stream {
            if now_ms < until || self.volume_hud_hold {
                return s;
            }
        }
        AudioStream::Media
    }

    pub fn stream_volume(&self, stream: AudioStream) -> u8 {
        match stream {
            AudioStream::Media => self.media_vol,
            AudioStream::Nav | AudioStream::Chime => self.nav_vol,
            AudioStream::Voice => self.ringtone_vol,
            AudioStream::Call => self.call_vol,
        }
    }

    fn set_stream_vol_clamped(&mut self, stream: AudioStream, level: u8) -> u8 {
        let max = self.max_volume();
        let min = if stream == AudioStream::Media {
            0
        } else {
            PROMPT_MIN_VOLUME
        };
        let clamped = level.clamp(min, max);
        self.set_stream_vol_raw(stream, clamped)
    }

    fn set_stream_vol_from_hw(&mut self, stream: AudioStream, level: u8) -> u8 {
        let clamped = level.min(self.max_volume());
        self.set_stream_vol_raw(stream, clamped)
    }

    fn set_stream_vol_raw(&mut self, stream: AudioStream, clamped: u8) -> u8 {
        match stream {
            AudioStream::Media => {
                self.media_vol = clamped;
                if clamped > 0 || !self.music_muted {
                    self.remembered_media_vol = clamped;
                }
            }
            AudioStream::Nav | AudioStream::Chime => self.nav_vol = clamped,
            AudioStream::Voice => self.ringtone_vol = clamped,
            AudioStream::Call => self.call_vol = clamped,
        }
        clamped
    }

    #[must_use = "forward outbound volume commands to VIP bus"]
    pub fn set_volume(
        &mut self,
        level: u8,
        stream: Option<AudioStream>,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        self.set_volume_inner(level, stream, level > 0, now_ms)
    }

    fn set_volume_inner(
        &mut self,
        level: u8,
        stream: Option<AudioStream>,
        unmute_media: bool,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        let target = stream.unwrap_or_else(|| self.latched_stream(now_ms));
        if target != AudioStream::Media && self.sticky_stream.is_some() {
            self.sticky_stream = Some((target, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let applied = self.set_stream_vol_clamped(target, level);
        // Stock Mazda invariant: raising Media volume auto-unmutes Media, while adjusting
        // Nav/Voice/Call prompt volume NEVER unmutes muted Media.
        let unmuted_media = if target == AudioStream::Media && self.music_muted && unmute_media {
            self.music_muted = false;
            true
        } else {
            false
        };
        self.last_external_amp_stream = Some(target);
        self.last_focus_switch_ms = None;
        let target_on_bus = if self.tau_gate.routed {
            self.tau_router.matches_stream(target)
        } else {
            target == self.active_stream()
        };
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted {
            if target_on_bus {
                if unmuted_media && target == AudioStream::Media {
                    self.bose_soft_mute_pending = false;
                    tx.push(HwBusCommand::TauMute {
                        muted: false,
                        mute_type: MUTE_TYPE_SOFT,
                    });
                }
                tx.push(HwBusCommand::TauVolume(applied));
            } else if unmuted_media && target == AudioStream::Media {
                self.bose_soft_mute_pending = true;
            }
        }
        tx
    }

    pub fn adjust_volume(&mut self, delta: i32, now_ms: u64) -> Vec<HwBusCommand> {
        let target = self.latched_stream(now_ms);
        let base_vol = if target == AudioStream::Media
            && self.music_muted
            && delta > 0
            && self.media_vol == 0
            && self.remembered_media_vol > 0
        {
            self.remembered_media_vol
        } else {
            self.stream_volume(target)
        };
        let cur = i32::from(base_vol);
        let next = (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
        self.set_volume_inner(next, Some(target), delta > 0 && next > 0, now_ms)
    }

    /// Music-only mute invariant: never mutes active Nav/Voice/Call prompts.
    /// Restores `remembered_media_vol` when unmuting if hardware reported `0` while muted.
    /// If Bose TAU is currently switched to (or HUD-held on) Nav/Voice/Call, defers
    /// `TauMute(SOFT)` via `bose_soft_mute_pending` until `tau_router` returns to `Media`.
    #[must_use = "forward outbound mute commands to VIP bus"]
    pub fn set_mute(&mut self, muted: bool) -> Vec<HwBusCommand> {
        self.music_muted = muted;
        let mut restored_vol = None;
        if !muted && self.media_vol == 0 && self.remembered_media_vol > 0 {
            self.media_vol = self.remembered_media_vol;
            restored_vol = Some(self.media_vol);
        } else if self.media_vol > 0 {
            self.remembered_media_vol = self.media_vol;
        }
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted {
            let on_media_bus = self.active_stream() == AudioStream::Media
                && (!self.tau_gate.routed || self.tau_router.matches_stream(AudioStream::Media));
            if on_media_bus {
                self.bose_soft_mute_pending = false;
                tx.push(HwBusCommand::TauMute {
                    muted,
                    mute_type: MUTE_TYPE_SOFT,
                });
                if let Some(v) = restored_vol {
                    tx.push(HwBusCommand::TauVolume(v));
                }
            } else {
                self.bose_soft_mute_pending = true;
            }
        }
        tx
    }

    /// Arbitrate audio focus (`Call > Voice > Nav|Chime > Media`) and auto-manage mic power bias.
    #[must_use = "forward outbound audio focus commands to VIP bus"]
    pub fn set_focus(
        &mut self,
        stream: AudioStream,
        active: bool,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        let prev = self.active_stream();
        match stream {
            AudioStream::Call => self.call_active = active,
            AudioStream::Voice => self.voice_active = active,
            AudioStream::Nav => self.nav_active = active,
            AudioStream::Chime => self.chime_active = active,
            AudioStream::Media => {}
        }
        let next = self.active_stream();
        if next != prev {
            self.last_focus_switch_ms = Some(now_ms);
        }
        if prev != AudioStream::Media && next == AudioStream::Media {
            self.sticky_stream = Some((prev, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let mut tx = Vec::new();
        let want_mic = self.call_active || self.voice_active;
        if want_mic != self.mic_enabled {
            self.mic_enabled = want_mic;
            tx.push(HwBusCommand::MicPower(want_mic));
        }
        tx.extend(self.sync_tau_router_and_flush_mute(now_ms));
        tx
    }

    /// Ingest a full decoded hardware TAU/Bose `0x019b` (`AmpStatus2`) frame as single source
    /// of truth:
    /// - Updates sticky boolean active-group flags (`navi > bthf > ringtone > media`) across
    ///   full (`0x0FFF`) and partial-mask frames so Nav/Voice/Call volumes NEVER overwrite `Media`.
    /// - Swallows the initial `500 ms` double-`0x019b` boot burst (`user_initiated = false`).
    /// - Silently hydrates post-switch stream echoes (`stream_switched` / `FOCUS_SWITCH_AMP_GRACE_MS`)
    ///   with `user_initiated = false` (`HardwareSync`).
    /// - Handles pure `sw_mute` toggles on ANY active stream as `VolumeEventOrigin::UserMute`
    ///   on `display_stream = Media` while preserving `latched_stream` (matching `0x01aa` order-independently).
    pub fn on_amp_status2(
        &mut self,
        st: AmpStatus2Snapshot,
        now_ms: u64,
    ) -> Option<AmpStatus2Outcome> {
        if let Some(m) = st.event_mute {
            self.amp_event_mute = m;
        }
        if let Some(m) = st.system_mute {
            self.amp_sys_mute = m;
        }
        if let Some(a) = st.bthf_vol_active {
            self.amp_bthf_vol_active = a;
        }
        if let Some(a) = st.ringtone_vol_active {
            self.amp_ringtone_vol_active = a;
        }
        if let Some(a) = st.navi_vol_active {
            self.amp_navi_vol_active = a;
        }
        if !st.has_audio_state() {
            return None;
        }

        let first_rx = *self.first_amp_rx_ms.get_or_insert(now_ms);
        let in_boot_burst = now_ms.saturating_sub(first_rx) < AMP_BOOT_SETTLE_MS
            || self.tau_gate.in_post_acc_settle(now_ms);
        let stream = self.resolve_amp_stream();
        let stream_switched = self.last_external_amp_stream != Some(stream);
        let prev_vol = self.stream_volume(stream);
        let prev_mute = self.music_muted;

        // Apply `sw_mute` BEFORE `volume` so hardware reporting `Media vol=0, sw_mute=true`
        // preserves `remembered_media_vol` for clean unmute restoration!
        if let Some(m) = st.sw_mute {
            self.music_muted = m;
            if stream == AudioStream::Media {
                self.bose_soft_mute_pending = false;
            }
        }
        if let Some(v) = st.volume {
            // Never let a booting placeholder `0x019b` (`vol == 0`) during boot burst / post-ACC
            // settle clobber a prompt volume already hydrated from VIP VolMgr (`0x0245`).
            if !(stream != AudioStream::Media && v == 0 && in_boot_burst && self.vol_mgr_hydrated) {
                self.set_stream_vol_from_hw(stream, v);
            }
        }
        let cur_vol = self.stream_volume(stream);
        let vol_changed = cur_vol != prev_vol;
        let mute_changed = self.music_muted != prev_mute;

        if stream != AudioStream::Media {
            self.sticky_stream = Some((stream, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        self.last_external_amp_stream = Some(stream);

        let in_focus_switch_grace = self
            .last_focus_switch_ms
            .is_some_and(|t0| now_ms.saturating_sub(t0) <= FOCUS_SWITCH_AMP_GRACE_MS);

        let (display_stream, user_initiated, origin) = if mute_changed && !vol_changed {
            // Pure entertainment `sw_mute` flip (on Media OR while Nav/Voice/Call is active):
            // mirrors `on_entertainment_mute` so `0x019b` and `0x01aa` never double-pop and
            // toggling mute while a prompt slider is open preserves `latched_stream`.
            let ui_pop = !in_boot_burst && !stream_switched;
            if ui_pop {
                self.touch_sticky_latch(now_ms);
                (AudioStream::Media, true, VolumeEventOrigin::UserMute)
            } else {
                let latched = self.latched_stream(now_ms);
                let disp = if latched != AudioStream::Media {
                    latched
                } else {
                    AudioStream::Media
                };
                (disp, false, VolumeEventOrigin::HardwareSync)
            }
        } else {
            let changed = vol_changed || mute_changed;
            let ui_pop = !in_boot_burst && !stream_switched && !in_focus_switch_grace && changed;
            if ui_pop && stream == AudioStream::Media && vol_changed {
                // Physical Bose knob turned after Bose already exited a prompt -> drop stale latch.
                self.sticky_stream = None;
            }
            let latched = self.latched_stream(now_ms);
            // Drive #9a deglitching: a silent prompt-end Media frame arriving while Nav/Voice/Call is
            // still latched updates Media state in the background without mutating the still-open
            // Nav/Voice/Call slider (`display_stream` stays pinned to `latched`).
            let disp = if !ui_pop && stream == AudioStream::Media && latched != AudioStream::Media {
                latched
            } else {
                stream
            };
            (disp, ui_pop, VolumeEventOrigin::HardwareSync)
        };

        let ui_event = self.volume_ui_event(display_stream, now_ms, user_initiated, origin);
        Some(AmpStatus2Outcome {
            resolved_stream: stream,
            resolved_volume: cur_vol,
            vol_changed,
            mute_changed,
            stream_switched,
            in_boot_burst,
            ui_event,
        })
    }

    /// Ingest a hardware Bose TAU `0x01aa` (`EntertainmentMuteStatus`) update and return
    /// `(changed, VolumeUiEvent)`:
    /// - When `prev_muted != muted` after boot settle, marks `user_initiated = true` with
    ///   `VolumeEventOrigin::UserMute` so center-console Bose Mute visibly toggles in the Guest HUD.
    /// - During initial boot settle or unchanged status echoes, stays silent (`HardwareSync`).
    pub fn on_entertainment_mute(&mut self, muted: bool, now_ms: u64) -> (bool, VolumeUiEvent) {
        let prev_muted = self.music_muted;
        self.music_muted = muted;
        if !muted && self.media_vol == 0 && self.remembered_media_vol > 0 {
            self.media_vol = self.remembered_media_vol;
        } else if self.media_vol > 0 {
            self.remembered_media_vol = self.media_vol;
        }
        if !self.tau_gate.routed || self.tau_router.matches_stream(AudioStream::Media) {
            self.bose_soft_mute_pending = false;
        }
        let changed = prev_muted != muted;
        let in_boot_settle = self
            .first_amp_rx_ms
            .map_or(now_ms < AMP_BOOT_SETTLE_MS, |t0| {
                now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS
            })
            || self.tau_gate.in_post_acc_settle(now_ms);
        let (user_initiated, origin) = if changed && !in_boot_settle {
            self.touch_sticky_latch(now_ms);
            (true, VolumeEventOrigin::UserMute)
        } else {
            (false, VolumeEventOrigin::HardwareSync)
        };
        (
            changed,
            self.volume_ui_event(AudioStream::Media, now_ms, user_initiated, origin),
        )
    }

    #[must_use = "forward outbound EQ commands to VIP bus"]
    pub fn set_eq(
        &mut self,
        param: AudioEqParam,
        value: i8,
        reverse_active: bool,
        now_ms: u64,
    ) -> Result<Option<HwBusCommand>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if !param.is_supported_on(self.bose_amp) {
            return Err(AckStatus::Unsupported);
        }
        if !param.is_valid(value) {
            return Err(AckStatus::InvalidValue);
        }
        let clamped = param.clamp(value);
        self.eq.insert(param, clamped);
        if self.eq_live_tx_enabled && !self.stealth_muted {
            self.pending_eq_tx
                .insert(param, (clamped, now_ms.saturating_add(EQ_TX_SETTLE_MS)));
            Ok(Some(HwBusCommand::TauEq {
                param,
                value: clamped,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn eq_descriptors(&self) -> Vec<AudioEqDescriptor> {
        AudioEqParam::canonical_descriptors(self.bose_amp, self.eq_live_tx_enabled)
    }

    pub fn is_ducked(&self) -> bool {
        self.active_stream() != AudioStream::Media
    }

    pub fn is_muted_for_state(&self) -> bool {
        self.stealth_muted || (self.music_muted && self.active_stream() == AudioStream::Media)
    }

    pub fn hw_target(&self) -> AudioHwTarget {
        let active = self.active_stream();
        let duck_db = match active {
            AudioStream::Call => 24,
            AudioStream::Voice => 18,
            AudioStream::Nav | AudioStream::Chime => 12,
            AudioStream::Media => 0,
        };
        // On Bose-amplified vehicles, the external Bose TAU owns normal entertainment mute
        // (`0x0187` on Private CAN). Mute TLV320 `Line Playback Switch` ONLY for `stealth_muted`
        // (Door-Open Pre-Wake) so CAN-side hardware mute/unmute transitions (`0x019b` / `0x01aa`)
        // can never leave the analog line-out latch stuck muted. Standard (non-Bose) vehicles
        // directly own both `stealth_muted` and `music_muted` on TLV320.
        let tlv_muted = if self.bose_amp {
            self.stealth_muted
        } else {
            self.is_muted_for_state()
        };
        AudioHwTarget {
            step: self.stream_volume(active),
            max_volume: self.max_volume(),
            muted: tlv_muted,
            duck_db,
            bose_amp: self.bose_amp,
        }
    }

    pub fn to_hal_event(&self, now_ms: u64) -> HalEvent {
        let active = self.active_stream();
        let latched = self.latched_stream(now_ms);
        HalEvent::Audio {
            active_stream: active,
            latched_stream: latched,
            volume: self.stream_volume(latched),
            media_volume: self.media_vol,
            nav_volume: self.nav_vol,
            call_volume: self.call_vol,
            max_volume: self.max_volume(),
            muted: self.music_muted,
            ducked: self.is_ducked(),
            mic_enabled: self.mic_enabled,
            bose_amp: self.bose_amp,
            eq: self.eq.clone(),
        }
    }
}

/// Map hardware volume step (`0..=max`) onto TI TLV320AIC310x ALSA `PCM` range (`0..=127`).
pub const fn volume_to_tlv320_pcm(step: u8, max_vol: u8) -> u8 {
    if max_vol == 0 {
        return 0;
    }
    let clamped = if step > max_vol { max_vol } else { step };
    ((clamped as u32 * 127 + (max_vol as u32 / 2)) / max_vol as u32) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper: drain a full 60 ms-spaced [`TauRouteGate`] sequence starting at `t0`,
    /// returning `(tx_ms, cmd)` pairs in chronological order.
    fn drain_spaced_route(gate: &mut TauRouteGate, t0: u64) -> Vec<(u64, HwBusCommand)> {
        let mut out = Vec::new();
        let mut t = t0;
        for _ in 0..8 {
            let cmds = gate.poll_route(t, true);
            for c in cmds {
                out.push((t, c));
            }
            if !gate.has_pending_tx() {
                break;
            }
            t = gate
                .next_deadline_ms(true)
                .unwrap_or(t + TAU_ROUTE_CMD_SPACING_MS);
        }
        out
    }

    #[test]
    fn tau_route_gate_stays_observe_only_during_stealth_and_routes_on_acc_on() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(1_000);
        gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        });
        assert!(gate.poll_route(1_500, false).is_empty());
        assert!(!gate.routed);
        // Spaced 60 ms apart: EventMute ON @ 1505, SourceSelect @ 1565, EventMute OFF + SetLastMode @ 1625!
        let step0 = gate.poll_route(1_505, true);
        assert_eq!(
            step0,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_EVENT,
            }]
        );
        assert!(!gate.routed);
        assert!(gate.poll_route(1_564, true).is_empty());
        let step1 = gate.poll_route(1_565, true);
        assert_eq!(
            step1,
            vec![HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: 0x03,
            }]
        );
        assert!(gate.poll_route(1_624, true).is_empty());
        let step2 = gate.poll_route(1_625, true);
        assert!(gate.routed);
        assert_eq!(
            step2,
            vec![
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_EVENT,
                },
                HwBusCommand::TauSetLastMode {
                    active: LAST_MODE_SRC_CARPLAY,
                    prev: 0x03,
                    broadcast: 0x03,
                },
            ]
        );
    }

    #[test]
    fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias() {
        let mut std_audio = AudioController::new(false, false);
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 100),
            Err(AckStatus::Unsupported)
        );
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Bass, 2, true, 100),
            Err(AckStatus::InhibitedByReverse)
        );
        assert!(std_audio.set_eq(AudioEqParam::Bass, 2, false, 100).is_ok());

        let _ = std_audio.set_mute(true);
        assert!(std_audio.is_muted_for_state());
        let tx = std_audio.set_focus(AudioStream::Voice, true, 100);
        assert!(!std_audio.is_muted_for_state());
        assert_eq!(tx, vec![HwBusCommand::MicPower(true)]);
        let tx_off = std_audio.set_focus(AudioStream::Voice, false, 500);
        assert_eq!(tx_off, vec![HwBusCommand::MicPower(false)]);

        // Standard (non-Bose) TLV320 tracks `music_muted`; Bose TLV320 mutes ONLY for `stealth_muted`.
        assert!(std_audio.hw_target().muted);
        let mut bose_audio = AudioController::new(true, false);
        let _ = bose_audio.set_mute(true);
        assert!(bose_audio.is_muted_for_state());
        assert!(!bose_audio.hw_target().muted);
        bose_audio.set_stealth_muted(true);
        assert!(bose_audio.hw_target().muted);
        bose_audio.set_stealth_muted(false);
        assert!(!bose_audio.hw_target().muted);
    }

    #[test]
    fn tau_route_gate_soft_unmutes_when_last_mode_ent_muted() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(800);
        gate.on_last_mode(CachedLastMode {
            ent_muted: true,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        });
        let trace = drain_spaced_route(&mut gate, 810);
        assert!(gate.routed);
        assert_eq!(
            trace,
            vec![
                (
                    810,
                    HwBusCommand::TauMute {
                        muted: true,
                        mute_type: MUTE_TYPE_EVENT,
                    },
                ),
                (
                    870,
                    HwBusCommand::TauSourceSelect {
                        new_src: AUDIO_SRC_CMUMEDIA,
                        old_src: 0x03,
                    },
                ),
                (
                    930,
                    HwBusCommand::TauMute {
                        muted: false,
                        mute_type: MUTE_TYPE_EVENT,
                    },
                ),
                (
                    990,
                    HwBusCommand::TauMute {
                        muted: false,
                        mute_type: MUTE_TYPE_SOFT,
                    },
                ),
                (
                    990,
                    HwBusCommand::TauSetLastMode {
                        active: LAST_MODE_SRC_CARPLAY,
                        prev: 0x03,
                        broadcast: 0x03,
                    },
                ),
            ]
        );
    }

    #[test]
    fn siri_focus_switch_amp_status_suppresses_volume_hud_and_ent_mute_emits_user_mute() {
        let mut audio = AudioController::new(true, false);
        let media_snap = |vol, sw_mute| AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(sw_mute),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(vol),
            ..AmpStatus2Snapshot::default()
        };
        let voice_snap = |vol| AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(false),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(true),
            navi_vol_active: Some(false),
            volume: Some(vol),
            ..AmpStatus2Snapshot::default()
        };
        // Settle initial boot burst at t=1_000 ms
        let boot_ui = audio
            .on_amp_status2(media_snap(18, false), 1_000)
            .expect("boot outcome")
            .ui_event;
        assert!(!boot_ui.user_initiated);

        // Start Siri (`Voice` focus) at t=5_000 ms -> TAU responds with 0x019b at t=5_150 & t=5_300:
        // even a 2nd frame on the same `Voice` stream with changed vol within 600 ms MUST stay silent!
        let _ = audio.set_focus(AudioStream::Voice, true, 5_000);
        let ui1 = audio
            .on_amp_status2(voice_snap(15), 5_150)
            .expect("siri sync 1")
            .ui_event;
        assert!(!ui1.user_initiated);
        assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
        assert_eq!(
            audio.media_volume(),
            18,
            "Voice sync must NEVER corrupt Media"
        );
        let ui2 = audio
            .on_amp_status2(voice_snap(16), 5_300)
            .expect("siri sync 2")
            .ui_event;
        assert!(!ui2.user_initiated);
        assert_eq!(ui2.event_origin, VolumeEventOrigin::HardwareSync);

        // After 600 ms grace expires (t=5_700), genuine external volume change emits user_initiated=true!
        let ui3 = audio
            .on_amp_status2(voice_snap(17), 5_700)
            .expect("siri knob")
            .ui_event;
        assert!(ui3.user_initiated);
        assert_eq!(ui3.display_stream, AudioStream::Voice);
        assert_eq!(ui3.level, 17);
        assert_eq!(ui3.event_origin, VolumeEventOrigin::HardwareSync);
        assert_eq!(audio.media_volume(), 18);

        // Ending Siri at t=8_000 ms also suppresses the return-to-Media 0x019b echo within 600 ms.
        let _ = audio.set_focus(AudioStream::Voice, false, 8_000);
        let ui4 = audio
            .on_amp_status2(media_snap(19, false), 8_200)
            .expect("return to media")
            .ui_event;
        assert!(!ui4.user_initiated);
        assert_eq!(audio.media_volume(), 19);

        // Bose center-console Mute (`0x01aa`) after boot settle emits UserMute when flipped,
        // and stays HardwareSync when unchanged!
        let (ch_on, mute_on) = audio.on_entertainment_mute(true, 10_000);
        assert!(ch_on);
        assert!(mute_on.user_initiated);
        assert_eq!(mute_on.event_origin, VolumeEventOrigin::UserMute);
        assert!(mute_on.music_muted);

        // Trailing 0x019b confirming `sw_mute=true` with unchanged volume must NOT double-pop!
        let trailing_mute = audio
            .on_amp_status2(media_snap(19, true), 10_020)
            .expect("trailing 0x019b mute")
            .ui_event;
        assert!(!trailing_mute.user_initiated);

        let (ch_dup, mute_dup) = audio.on_entertainment_mute(true, 10_100);
        assert!(!ch_dup);
        assert!(!mute_dup.user_initiated);
        assert_eq!(mute_dup.event_origin, VolumeEventOrigin::HardwareSync);

        let (ch_off, mute_off) = audio.on_entertainment_mute(false, 10_500);
        assert!(ch_off);
        assert!(mute_off.user_initiated);
        assert_eq!(mute_off.event_origin, VolumeEventOrigin::UserMute);
        assert!(!mute_off.music_muted);
    }

    #[test]
    fn wave18a_boot002_exact_bose_nav_and_siri_sequence_never_corrupts_media() {
        let mut audio = AudioController::new(true, false);
        audio.tau_gate.on_vbs_ready(877);
        audio.tau_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let _ = drain_spaced_route(&mut audio.tau_gate, 879);
        assert!(audio.tau_gate.routed);

        let frame = |nav, bthf, ring, sw_mute, vol| AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(sw_mute),
            system_mute: Some(false),
            bthf_vol_active: Some(bthf),
            ringtone_vol_active: Some(ring),
            navi_vol_active: Some(nav),
            volume: Some(vol),
            ..AmpStatus2Snapshot::default()
        };

        // 1. Boot vol=8 -> silent
        let b0 = audio
            .on_amp_status2(frame(false, false, false, false, 8), 980)
            .unwrap();
        assert!(!b0.ui_event.user_initiated);
        assert_eq!(audio.media_volume(), 8);

        // 2. Media down/up -> 6
        let m1 = audio
            .on_amp_status2(frame(false, false, false, false, 6), 31_073)
            .unwrap();
        assert!(m1.ui_event.user_initiated);
        assert_eq!(m1.resolved_stream, AudioStream::Media);
        assert_eq!(audio.media_volume(), 6);

        // 3. Nav prompt starts (`t=47_546 ms`): Bose sends sync vol=30 (`navi_vol_active=1`) at `47_715 ms`
        let nav_tx = audio.set_focus(AudioStream::Nav, true, 47_546);
        assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
        let n_sync = audio
            .on_amp_status2(frame(true, false, false, false, 30), 47_715)
            .unwrap();
        assert_eq!(n_sync.resolved_stream, AudioStream::Nav);
        assert!(!n_sync.ui_event.user_initiated);
        assert_eq!(audio.nav_volume(), 30);
        assert_eq!(
            audio.media_volume(),
            6,
            "Nav sync echo must NEVER overwrite Media vol"
        );

        // 4. User turns Nav knob 30 -> 27 -> 25 -> ... -> 17 (`t=53_573..55_930 ms`)
        for (ts, vol) in [
            (53_573u64, 27u8),
            (53_709, 25),
            (54_870, 23),
            (55_448, 21),
            (55_613, 19),
            (55_829, 18),
            (55_930, 17),
        ] {
            let out = audio
                .on_amp_status2(frame(true, false, false, false, vol), ts)
                .unwrap();
            assert_eq!(out.resolved_stream, AudioStream::Nav);
            assert!(out.ui_event.user_initiated);
            assert_eq!(out.ui_event.display_stream, AudioStream::Nav);
            assert_eq!(out.ui_event.latched_stream, AudioStream::Nav);
            assert_eq!(out.ui_event.level, vol);
            assert_eq!(audio.media_volume(), 6);
        }
        assert_eq!(audio.nav_volume(), 17);

        // 5. Nav prompt ends (`t=58_400 ms`) -> Bose returns to Media vol=6 at `58_508 ms` (silent!)
        let nav_end = audio.set_focus(AudioStream::Nav, false, 58_400);
        assert_eq!(nav_end, vec![HwBusCommand::TauNaviInterrupt(false)]);
        let m_ret = audio
            .on_amp_status2(frame(false, false, false, false, 6), 58_508)
            .unwrap();
        assert_eq!(m_ret.resolved_stream, AudioStream::Media);
        assert!(!m_ret.ui_event.user_initiated);
        assert_eq!(audio.media_volume(), 6);

        // 6. Media turned to 7 (`t=62_798 ms`), then Siri (`t=63_777 ms`) -> sync vol=16 (`63_889 ms`) -> user turns to 14 (`69_819 ms`)
        let m7 = audio
            .on_amp_status2(frame(false, false, false, false, 7), 62_798)
            .unwrap();
        assert!(m7.ui_event.user_initiated);
        assert_eq!(audio.media_volume(), 7);

        let siri_on = audio.set_focus(AudioStream::Voice, true, 63_777);
        assert!(siri_on.contains(&HwBusCommand::MicPower(true)));
        assert!(siri_on.contains(&HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_RINGTONE_PROMPT,
            old_src: AUDIO_SRC_CMUMEDIA,
        }));
        let s_sync = audio
            .on_amp_status2(frame(false, false, true, false, 16), 63_889)
            .unwrap();
        assert_eq!(s_sync.resolved_stream, AudioStream::Voice);
        assert!(!s_sync.ui_event.user_initiated);
        assert_eq!(audio.ringtone_volume(), 16);
        assert_eq!(audio.call_volume(), 30);
        assert_eq!(
            audio.media_volume(),
            7,
            "Siri sync must NEVER overwrite Media vol"
        );

        let s_turn = audio
            .on_amp_status2(frame(false, false, true, false, 14), 69_819)
            .unwrap();
        assert_eq!(s_turn.resolved_stream, AudioStream::Voice);
        assert!(s_turn.ui_event.user_initiated);
        assert_eq!(s_turn.ui_event.display_stream, AudioStream::Voice);
        assert_eq!(s_turn.ui_event.level, 14);
        assert_eq!(audio.ringtone_volume(), 14);
        assert_eq!(audio.call_volume(), 30);
        assert_eq!(audio.media_volume(), 7);

        // 7. Siri ends (`72_241 ms`) -> Bose returns to Media vol=7 (`72_352 ms`, silent!)
        let _ = audio.set_focus(AudioStream::Voice, false, 72_241);
        let m_ret2 = audio
            .on_amp_status2(frame(false, false, false, false, 7), 72_352)
            .unwrap();
        assert_eq!(m_ret2.resolved_stream, AudioStream::Media);
        assert!(!m_ret2.ui_event.user_initiated);
        assert_eq!(audio.media_volume(), 7);
    }

    #[test]
    fn partial_mask_sticky_flags_and_sw_mute_during_nav_preserve_latch_and_flush_pending_mute() {
        let mut audio = AudioController::new(true, false);
        audio.tau_gate.on_vbs_ready(100);
        audio.tau_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let _ = drain_spaced_route(&mut audio.tau_gate, 110);
        assert!(audio.tau_gate.routed);

        // Boot settle on Media vol=12
        let _ = audio.on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(12),
                ..AmpStatus2Snapshot::default()
            },
            200,
        );

        // 1. Enter Nav + receive full-mask Nav sync (vol=24)
        let _ = audio.set_focus(AudioStream::Nav, true, 2_000);
        let sync_nav = audio
            .on_amp_status2(
                AmpStatus2Snapshot {
                    navi_vol_active: Some(true),
                    bthf_vol_active: Some(false),
                    ringtone_vol_active: Some(false),
                    sw_mute: Some(false),
                    volume: Some(24),
                    ..AmpStatus2Snapshot::default()
                },
                2_150,
            )
            .unwrap();
        assert_eq!(sync_nav.resolved_stream, AudioStream::Nav);
        assert!(!sync_nav.ui_event.user_initiated);

        // 2. Partial-mask delta containing ONLY `bit 11` (`volume=22`, no group bits):
        //    sticky `amp_navi_vol_active` keeps it attributed to `Nav` (Media stays 12!).
        let partial = audio
            .on_amp_status2(
                AmpStatus2Snapshot {
                    volume: Some(22),
                    ..AmpStatus2Snapshot::default()
                },
                3_000,
            )
            .unwrap();
        assert_eq!(partial.resolved_stream, AudioStream::Nav);
        assert!(partial.ui_event.user_initiated);
        assert_eq!(partial.ui_event.display_stream, AudioStream::Nav);
        assert_eq!(audio.nav_volume(), 22);
        assert_eq!(audio.media_volume(), 12);

        // 3. Hardware `sw_mute=true` arrives via `0x019b` while Nav is active (vol unchanged at 22):
        //    emits UserMute on display_stream=Media while preserving latched_stream=Nav!
        let mute_ev = audio
            .on_amp_status2(
                AmpStatus2Snapshot {
                    sw_mute: Some(true),
                    volume: Some(22),
                    ..AmpStatus2Snapshot::default()
                },
                3_200,
            )
            .unwrap();
        assert!(mute_ev.mute_changed);
        assert!(!mute_ev.vol_changed);
        assert!(mute_ev.ui_event.user_initiated);
        assert_eq!(mute_ev.ui_event.event_origin, VolumeEventOrigin::UserMute);
        assert_eq!(mute_ev.ui_event.display_stream, AudioStream::Media);
        assert_eq!(mute_ev.ui_event.latched_stream, AudioStream::Nav);
        assert!(mute_ev.ui_event.music_muted);

        // 4. `set_mute(false)` called while still on Nav (or HUD-held on Nav) defers `TauMute(SOFT)`
        //    until `tau_router` returns to `Media`!
        let hold_tx = audio.set_volume_hud_hold(true, 3_250);
        assert!(hold_tx.is_empty());
        let defer_tx = audio.set_mute(false);
        assert!(
            defer_tx.is_empty(),
            "must not emit TauMute while Nav is active"
        );
        let end_focus_tx = audio.set_focus(AudioStream::Nav, false, 3_300);
        assert!(end_focus_tx.is_empty(), "HUD hold keeps Nav active");
        let release_tx = audio.set_volume_hud_hold(false, 4_000);
        assert_eq!(
            release_tx,
            vec![
                HwBusCommand::TauNaviInterrupt(false),
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
            ],
            "returning to Media must flush pending Bose soft-mute transition"
        );
    }

    #[test]
    fn first_nav_knob_click_after_sync_pops_nav_hud_cleanly_without_touching_media() {
        let mut audio = AudioController::new(true, false);
        audio.tau_gate.on_vbs_ready(100);
        audio.tau_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let _ = drain_spaced_route(&mut audio.tau_gate, 110);
        assert!(audio.tau_gate.routed);

        let full = |nav, sw_mute, vol| AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(sw_mute),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(nav),
            volume: Some(vol),
            ..AmpStatus2Snapshot::default()
        };

        // Boot hydrate Media vol=7
        let _ = audio.on_amp_status2(full(false, false, 7), 200).unwrap();
        assert_eq!(audio.media_volume(), 7);

        // Nav starts (`t=121_655 ms`) -> Bose echoes initial `n1 vol=17` at `+162 ms` (silent!).
        let nav_tx = audio.set_focus(AudioStream::Nav, true, 121_655);
        assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
        let sync = audio
            .on_amp_status2(full(true, false, 17), 121_817)
            .unwrap();
        assert_eq!(sync.resolved_stream, AudioStream::Nav);
        assert!(!sync.ui_event.user_initiated);
        assert_eq!(audio.nav_volume(), 17);
        assert_eq!(audio.media_volume(), 7);

        // Duplicate identical `n1 vol=17` echo stays silent (`ui=0`).
        let dup = audio
            .on_amp_status2(full(true, false, 17), 122_400)
            .unwrap();
        assert!(!dup.ui_event.user_initiated);

        // Very first physical knob click (`17 -> 16`, after 600 ms settle grace)
        // MUST immediately pop up the Nav volume HUD (`display=Nav, latched=Nav, user_initiated=true`)!
        let click1 = audio
            .on_amp_status2(full(true, false, 16), 122_450)
            .unwrap();
        assert_eq!(click1.resolved_stream, AudioStream::Nav);
        assert!(click1.ui_event.user_initiated);
        assert_eq!(click1.ui_event.display_stream, AudioStream::Nav);
        assert_eq!(click1.ui_event.latched_stream, AudioStream::Nav);
        assert_eq!(click1.ui_event.level, 16);
        assert_eq!(audio.nav_volume(), 16);
        assert_eq!(audio.media_volume(), 7);
    }

    #[test]
    fn expired_sticky_nav_latch_never_resurrects_on_later_music_mute_hud_hold() {
        let mut audio = AudioController::new(true, false);
        audio.tau_gate.on_vbs_ready(100);
        audio.tau_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let _ = drain_spaced_route(&mut audio.tau_gate, 110);
        assert!(audio.tau_gate.routed);

        let _ = audio.on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(9),
                ..AmpStatus2Snapshot::default()
            },
            200,
        );

        // 1. Nav prompt starts & ends at `t = 130_000 ms` -> sticky Nav latch expires at `132_500 ms`.
        let _ = audio.set_focus(AudioStream::Nav, true, 121_655);
        let _ = audio.set_focus(AudioStream::Nav, false, 130_000);
        assert_eq!(audio.latched_stream(131_000), AudioStream::Nav);
        assert_eq!(audio.latched_stream(132_500), AudioStream::Media);

        // 2. 9 s later (`t = 139_000 ms`), driver presses Music Mute/Unmute and Guest opens
        //    the Music Volume HUD (`set_volume_hud_hold(true)`): MUST stay `Media` (NEVER Nav!).
        let (changed, mute_ui) = audio.on_entertainment_mute(true, 138_933);
        assert!(changed);
        assert_eq!(mute_ui.display_stream, AudioStream::Media);
        assert_eq!(mute_ui.latched_stream, AudioStream::Media);

        let hold_tx = audio.set_volume_hud_hold(true, 139_000);
        assert!(hold_tx.is_empty());
        assert_eq!(
            audio.latched_stream(139_500),
            AudioStream::Media,
            "expired Nav sticky_stream must NEVER resurrect when Music HUD hold opens"
        );
        audio.touch_sticky_latch(139_500);
        assert_eq!(audio.latched_stream(139_600), AudioStream::Media);

        // 3. Conversely, an UNEXPIRED Nav latch held open past its deadline stays Nav until
        //    the HUD closes, then expires cleanly on HUD release!
        let _ = audio.set_volume_hud_hold(false, 140_000);
        let _ = audio.set_focus(AudioStream::Nav, true, 150_000);
        let _ = audio.set_focus(AudioStream::Nav, false, 155_000);
        let _ = audio.set_volume_hud_hold(true, 156_000); // before 157_500 expiry
        assert_eq!(audio.latched_stream(160_000), AudioStream::Nav);
        let _ = audio.set_volume_hud_hold(false, 160_000);
        assert_eq!(
            audio.latched_stream(160_001),
            AudioStream::Media,
            "held-past-deadline Nav latch must prune immediately when HUD closes"
        );
    }

    #[test]
    fn tau_route_gate_ignores_stale_early_bose_true_and_preserves_monotonic_settle() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(737);
        gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        gate.on_acc_wake(10_000, true);

        // Stale pre-ACC `bose=true` at +50 ms (< 400 ms without prior `bose=false`) is ignored!
        assert_eq!(
            gate.on_amp_trim(true, true, true, 10_050),
            AmpTrimDecision::Apply
        );
        assert_eq!(
            gate.next_deadline_ms(true),
            Some(10_000 + TAU_PREWAKE_BOSE_FALLBACK_MS)
        );
        assert!(gate.poll_route_detailed(10_200, true).is_none());

        // Qualifying `bose=true` at +400 ms arms +100 ms settle at 10_500; a repeat `bose=true`
        // at 10_450 MUST NOT push the settle deadline forward!
        assert_eq!(
            gate.on_amp_trim(true, true, true, 10_400),
            AmpTrimDecision::Apply
        );
        assert_eq!(gate.next_deadline_ms(true), Some(10_500));
        assert_eq!(
            gate.on_amp_trim(true, true, true, 10_450),
            AmpTrimDecision::Apply
        );
        assert_eq!(gate.next_deadline_ms(true), Some(10_500));
        assert!(gate.poll_route_detailed(10_499, true).is_none());
        let em = gate
            .poll_route_detailed(10_500, true)
            .expect("routes at 10_500");
        assert_eq!(
            em.reason,
            TauRouteReason::PrewakeAccWake {
                bose_confirmed: true
            }
        );
        assert!(em.seq_started && !em.seq_completed);
        assert_eq!(gate.next_deadline_ms(true), Some(10_560));
        let _ = gate.poll_route_detailed(10_560, true).unwrap();
        assert_eq!(gate.next_deadline_ms(true), Some(10_620));
        let end = gate.poll_route_detailed(10_620, true).unwrap();
        assert!(end.seq_completed);
        assert!(gate.routed);
        // Confirming via 0x019D CMUMEDIA cancels retries -> idle (`None`).
        assert_eq!(
            gate.on_sound_select_status(SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            }),
            (true, true)
        );
        assert_eq!(gate.next_deadline_ms(true), None);

        // Conversely, after a `bose=false` transient at +225 ms, a fast `bose=true` at +350 ms
        // (< 400 ms!) DOES qualify immediately because the boot transient already occurred.
        gate.on_acc_wake(20_000, true);
        assert_eq!(
            gate.on_amp_trim(false, true, true, 20_225),
            AmpTrimDecision::DeferredPrewakeBoot {
                first_deferred: true
            }
        );
        assert_eq!(
            gate.on_amp_trim(false, true, true, 20_260),
            AmpTrimDecision::DeferredPrewakeBoot {
                first_deferred: false
            }
        );
        assert_eq!(
            gate.on_amp_trim(true, true, true, 20_350),
            AmpTrimDecision::Apply
        );
        assert_eq!(gate.next_deadline_ms(true), Some(20_450));
        assert!(gate.poll_route_detailed(20_449, true).is_none());
        let em2 = gate
            .poll_route_detailed(20_450, true)
            .expect("routes at 20_450");
        assert_eq!(
            em2.reason,
            TauRouteReason::PrewakeAccWake {
                bose_confirmed: true
            }
        );
    }

    #[test]
    fn tau_route_gate_normal_boot_false_to_true_bose_flip_self_heals_once() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(800);
        gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let initial = gate
            .poll_route_detailed(810, true)
            .expect("cold boot routes immediately");
        assert_eq!(initial.reason, TauRouteReason::ColdBoot);
        let _ = gate.poll_route_detailed(870, true).unwrap();
        let _ = gate.poll_route_detailed(930, true).unwrap();
        assert!(gate.routed);
        assert_eq!(
            gate.on_sound_select_status(SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            }),
            (true, true)
        );

        // If `current_bose` was `false` and `bose=true` later arrives, schedule ONE re-route (+100 ms).
        assert_eq!(
            gate.on_amp_trim(true, false, true, 1_500),
            AmpTrimDecision::Apply
        );
        assert_eq!(gate.next_deadline_ms(true), Some(1_600));
        let reroute = gate
            .poll_route_detailed(1_600, true)
            .expect("one-shot self-healing re-route");
        assert_eq!(reroute.reason, TauRouteReason::LateBoseReroute);
        let _ = gate.poll_route_detailed(1_660, true).unwrap();
        let _ = gate.poll_route_detailed(1_720, true).unwrap();
        assert_eq!(
            gate.on_sound_select_status(SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            }),
            (false, true)
        );
        assert_eq!(gate.next_deadline_ms(true), None);

        // Subsequent echoes never re-trigger.
        assert_eq!(
            gate.on_amp_trim(true, false, true, 2_000),
            AmpTrimDecision::Apply
        );
        assert_eq!(gate.next_deadline_ms(true), None);
        assert!(gate.poll_route_detailed(2_500, true).is_none());
    }

    #[test]
    fn wave25b_spaced_60ms_sequence_bounded_retries_and_mid_sequence_019d_confirm() {
        // 1. Mid-sequence 0x019D CMUMEDIA arrival (after SourceSelect @ t+60, before EventMute OFF @ t+120)
        //    confirms routing & cancels future retries while STILL completing EventMute OFF!
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(500);
        gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let s0 = gate.poll_route_detailed(500, true).unwrap();
        assert_eq!(
            s0.cmds,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_EVENT,
            }]
        );
        // Premature 0x019D before SourceSelect is sent must NOT confirm.
        assert_eq!(
            gate.on_sound_select_status(SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            }),
            (true, false)
        );
        assert!(!gate.is_route_confirmed());

        let s1 = gate.poll_route_detailed(560, true).unwrap();
        assert_eq!(
            s1.cmds,
            vec![HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: AUDIO_SRC_NONE,
            }]
        );
        // 0x019D == 0x10 right after SourceSelect confirms cleanly!
        assert_eq!(
            gate.on_sound_select_status(SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            }),
            (false, true)
        );
        assert!(gate.is_route_confirmed());
        // EventMute OFF MUST STILL emit at t+120 (never leave TAU event-muted!).
        assert_eq!(gate.next_deadline_ms(true), Some(620));
        let s2 = gate.poll_route_detailed(620, true).unwrap();
        assert!(s2.seq_completed);
        assert_eq!(
            s2.cmds,
            vec![HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_EVENT,
            }]
        );
        assert_eq!(gate.next_deadline_ms(true), None);

        // 2. When unconfirmed, EXACTLY 4 bounded retries fire at +600, +1400, +2600, +4200 ms
        //    (each spaced 60 ms apart!), then stop permanently.
        let mut retry_gate = TauRouteGate::default();
        retry_gate.on_vbs_ready(1_000);
        retry_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        let a1 = drain_spaced_route(&mut retry_gate, 1_000);
        assert_eq!(a1.len(), 3);
        assert_eq!(a1[1].0 - a1[0].0, TAU_ROUTE_CMD_SPACING_MS);
        assert_eq!(a1[2].0 - a1[1].0, TAU_ROUTE_CMD_SPACING_MS);

        let mut retry_starts = Vec::new();
        for &offset in &TAU_ROUTE_RETRY_OFFSETS_MS {
            let expected_start = 1_000 + offset;
            assert_eq!(retry_gate.next_deadline_ms(true), Some(expected_start));
            assert!(retry_gate
                .poll_route_detailed(expected_start - 1, true)
                .is_none());
            let r_start = retry_gate
                .poll_route_detailed(expected_start, true)
                .expect("retry starts at exact offset");
            assert!(matches!(
                r_start.reason,
                TauRouteReason::ClosedLoopRetry { .. }
            ));
            // Since 0x0195 Connected hasn't been seen, retry refreshes 0x01D5 alongside EventMute ON!
            assert_eq!(
                r_start.cmds,
                vec![
                    HwBusCommand::TauQueryStatus,
                    HwBusCommand::TauMute {
                        muted: true,
                        mute_type: MUTE_TYPE_EVENT,
                    },
                ]
            );
            retry_starts.push(expected_start);
            let r_src = retry_gate
                .poll_route_detailed(expected_start + 60, true)
                .unwrap();
            assert_eq!(
                r_src.cmds,
                vec![HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: AUDIO_SRC_NONE,
                }]
            );
            let r_unm = retry_gate
                .poll_route_detailed(expected_start + 120, true)
                .unwrap();
            assert!(r_unm.seq_completed);
        }
        assert_eq!(retry_starts, vec![1_600, 2_400, 3_600, 5_200]);
        assert_eq!(
            retry_gate.next_deadline_ms(true),
            None,
            "bounded retries must stop after 4 attempts"
        );
        assert!(retry_gate.poll_route_detailed(10_000, true).is_none());

        // 3. on_acc_off() immediately cancels an in-flight spaced sequence so zero stale frames leak.
        let mut abort_gate = TauRouteGate::default();
        abort_gate.on_vbs_ready(2_000);
        abort_gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        });
        assert!(abort_gate.poll_route_detailed(2_000, true).is_some());
        assert!(abort_gate.has_pending_tx());
        abort_gate.on_acc_off();
        assert!(!abort_gate.has_pending_tx());
        assert_eq!(abort_gate.next_deadline_ms(true), None);
    }

    #[test]
    fn wave24a_bose_vs_standard_speed_volume_alc_and_max_volume_63() {
        assert_eq!(AMP_MAX_VOLUME_BOSE, 63);
        assert_eq!(AMP_MAX_VOLUME_STANDARD, 63);

        // Bose trim: max_volume=63, Centerpoint/Audiopilot Verified, SpeedVolume (ALC) Unsupported!
        let mut bose = AudioController::new(true, false);
        assert_eq!(bose.max_volume(), 63);
        assert_eq!(bose.verified_eq_mask(), 0x6F);
        assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
        assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
        assert!(bose.eq_values().contains_key(&AudioEqParam::Audiopilot));
        assert_eq!(
            bose.set_eq(AudioEqParam::SpeedVolume, 3, false, 100),
            Err(AckStatus::Unsupported)
        );
        assert!(bose
            .set_eq(AudioEqParam::Centerpoint, 1, false, 100)
            .is_ok());
        assert!(bose.set_eq(AudioEqParam::Audiopilot, 1, false, 100).is_ok());
        let bose_descs = bose.eq_descriptors();
        assert_eq!(
            bose_descs
                .iter()
                .find(|d| d.param == AudioEqParam::SpeedVolume)
                .unwrap()
                .support,
            mzd_protocol::CapabilitySupport::Unsupported
        );

        // Standard (Non-Bose) trim: max_volume=63, SpeedVolume (ALC) Verified, Bose DSP Unsupported!
        let mut std_audio = AudioController::new(false, false);
        assert_eq!(std_audio.max_volume(), 63);
        assert_eq!(std_audio.verified_eq_mask(), 0x1F);
        assert!(std_audio
            .eq_values()
            .contains_key(&AudioEqParam::SpeedVolume));
        assert!(!std_audio
            .eq_values()
            .contains_key(&AudioEqParam::Centerpoint));
        assert!(!std_audio
            .eq_values()
            .contains_key(&AudioEqParam::Audiopilot));
        assert_eq!(
            std_audio.set_eq(AudioEqParam::SpeedVolume, 5, false, 100),
            Ok(Some(HwBusCommand::TauEq {
                param: AudioEqParam::SpeedVolume,
                value: 5,
            }))
        );
        assert_eq!(
            std_audio.eq_values().get(&AudioEqParam::SpeedVolume),
            Some(&5)
        );
        // Stealth-muted pre-wake suppresses live 0x0189 TX on Standard trim too.
        std_audio.set_stealth_muted(true);
        assert_eq!(
            std_audio.set_eq(AudioEqParam::SpeedVolume, 4, false, 200),
            Ok(None)
        );
        std_audio.set_stealth_muted(false);
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 200),
            Err(AckStatus::Unsupported)
        );
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Audiopilot, 1, false, 200),
            Err(AckStatus::Unsupported)
        );

        // Switching Bose -> Standard -> Bose cleanly swaps SpeedVolume vs Centerpoint/Audiopilot.
        bose.set_bose_amp(false);
        assert!(bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
        assert!(!bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
        assert!(!bose.eq_values().contains_key(&AudioEqParam::Audiopilot));
        bose.set_bose_amp(true);
        assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
        assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
        assert!(bose.eq_values().contains_key(&AudioEqParam::Audiopilot));
    }

    #[test]
    fn eq_pending_tx_settle_guard_ignores_stale_echo_and_accepts_confirm_or_expiry() {
        let mut audio = AudioController::new(true, false);
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&0));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Treble), Some(&0));

        // 1. User sets Bass -> +3 at t=1_000 ms (settle deadline = 1_450 ms).
        assert_eq!(
            audio.set_eq(AudioEqParam::Bass, 3, false, 1_000),
            Ok(Some(HwBusCommand::TauEq {
                param: AudioEqParam::Bass,
                value: 3,
            }))
        );

        // 2. Stale pre-TX 0x019c echo arrives at t=1_100 ms with Bass=0 AND unrelated Treble=-2:
        //    Bass=0 MUST be ignored (no snap-back!), while unrelated Treble=-2 applies immediately!
        let stale = AmpStatus1Snapshot {
            bass: Some(0),
            treble: Some(-2),
            ..AmpStatus1Snapshot::default()
        };
        assert!(audio.apply_amp_status1_eq(&stale, 1_100));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Treble), Some(&-2));

        // Pure stale Bass=0 echo alone returns changed=false!
        let stale_bass_only = AmpStatus1Snapshot {
            bass: Some(0),
            ..AmpStatus1Snapshot::default()
        };
        assert!(!audio.apply_amp_status1_eq(&stale_bass_only, 1_449));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));

        // 3. Matching confirmation Bass=3 clears pending entry early (no spurious change), so a
        //    subsequent genuine hardware change Bass=2 even 10 ms later is accepted immediately!
        let confirm = AmpStatus1Snapshot {
            bass: Some(3),
            ..AmpStatus1Snapshot::default()
        };
        assert!(!audio.apply_amp_status1_eq(&confirm, 1_200));
        let hw_override = AmpStatus1Snapshot {
            bass: Some(2),
            ..AmpStatus1Snapshot::default()
        };
        assert!(audio.apply_amp_status1_eq(&hw_override, 1_210));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&2));

        // 4. Rapid slider drag: Bass -> +4 at t=2_000, Bass -> +5 at t=2_050; delayed echo +4 at
        //    t=2_080 MUST be ignored because target moved to +5!
        assert!(audio.set_eq(AudioEqParam::Bass, 4, false, 2_000).is_ok());
        assert!(audio.set_eq(AudioEqParam::Bass, 5, false, 2_050).is_ok());
        let delayed_prev = AmpStatus1Snapshot {
            bass: Some(4),
            ..AmpStatus1Snapshot::default()
        };
        assert!(!audio.apply_amp_status1_eq(&delayed_prev, 2_080));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&5));

        // 5. After deadline expires (t = 2_050 + 450 = 2_500), TAU's authoritative value wins!
        let authoritative = AmpStatus1Snapshot {
            bass: Some(1),
            ..AmpStatus1Snapshot::default()
        };
        assert!(audio.apply_amp_status1_eq(&authoritative, 2_500));
        assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&1));
    }
}
