// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional Guest-side time-selection & Linux `CLOCK_REALTIME` convenience helpers (`mzd-kit#22`).
//!
//! **Lives strictly outside Layer 1:** `mzdd` never runs this policy and never picks a winning
//! time source. Layer 1 only reports independent [`TimeObservation`] facts (`EvtTimeObservation`,
//! `0x0014`); Guests run with full Linux root freedom (no sandbox or capability stripping) and
//! may set the system clock directly via standard Linux `clock_settime(2)` / `/dev/rtc0`.
//! Guests may use, customize, copy, or completely ignore this module.

use crate::hal::{TimeObservation, TimeSource, VehicleClockEvent, VEHICLE_CLOCK_GRT_SNA};
use std::collections::BTreeMap;
use std::io;

/// Source identifier for the optional Guest-side [`TimePolicyTracker`].
///
/// Combines Layer-1 `/run/mzd/hal.sock` sources ([`TimeSource`]) with external Guest-side
/// sources such as `cprxd`'s `/run/cprxd/control.sock` `time_observation` (`Phone`) or user
/// display/clock settings (`Manual`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClockSourceId {
    Gnss,
    Phone,
    Rtc,
    VehicleBus,
    Manual,
    Sim,
    Unknown,
    Custom(u8),
}

impl From<TimeSource> for ClockSourceId {
    fn from(src: TimeSource) -> Self {
        match src {
            TimeSource::Unknown => Self::Unknown,
            TimeSource::Gnss => Self::Gnss,
            TimeSource::Rtc => Self::Rtc,
            TimeSource::VehicleBus => Self::VehicleBus,
            TimeSource::Sim => Self::Sim,
        }
    }
}

/// Normalized time observation from any source (Layer-1 `EvtTimeObservation`, `cprxd`, or manual).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSample {
    pub source: ClockSourceId,
    pub valid: bool,
    pub observed_mono_ms: u64,
    pub utc_ms: Option<i64>,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
}

impl From<TimeObservation> for ClockSample {
    fn from(obs: TimeObservation) -> Self {
        Self {
            source: obs.source.into(),
            valid: obs.valid,
            observed_mono_ms: obs.observed_mono_ms,
            utc_ms: obs.utc_ms,
            utc_offset_min: obs.utc_offset_min,
            dst_offset_min: obs.dst_offset_min,
            uncertainty_ms: obs.uncertainty_ms,
        }
    }
}

impl ClockSample {
    /// Age of this observation in monotonic milliseconds.
    #[inline]
    pub const fn age_ms(&self, now_mono_ms: u64) -> u64 {
        now_mono_ms.saturating_sub(self.observed_mono_ms)
    }

    /// Project this sample's UTC timestamp forward to `now_mono_ms` using monotonic elapsed time.
    #[inline]
    pub fn projected_utc_ms(&self, now_mono_ms: u64) -> Option<i64> {
        if !self.valid {
            return None;
        }
        let base = self.utc_ms?;
        let elapsed = i64::try_from(self.age_ms(now_mono_ms)).ok()?;
        base.checked_add(elapsed)
    }
}

/// Selected best time produced by [`TimePolicyTracker::select_best`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BestTimeSelection {
    pub source: ClockSourceId,
    pub projected_utc_ms: i64,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
    pub age_ms: u64,
}

/// Default optional source priority for [`TimePolicyTracker`]:
/// GNSS -> Phone (`cprxd`) -> Hardware RTC -> Vehicle Bus -> Manual -> Simulator.
pub const DEFAULT_TIME_PRIORITY: &[ClockSourceId] = &[
    ClockSourceId::Gnss,
    ClockSourceId::Phone,
    ClockSourceId::Rtc,
    ClockSourceId::VehicleBus,
    ClockSourceId::Manual,
    ClockSourceId::Sim,
];

/// Optional Guest-side convenience tracker implementing a customizable priority + freshness policy.
///
/// Layer 1 (`mzdd`) never runs this policy; Guests choose whether to use it, customize
/// `priority` / `max_age_ms`, or implement their own strategy.
#[derive(Debug, Clone)]
pub struct TimePolicyTracker {
    samples: BTreeMap<ClockSourceId, ClockSample>,
    priority: Vec<ClockSourceId>,
    /// Maximum observation age in monotonic ms (`0` = never expire by age).
    max_age_ms: u64,
}

impl Default for TimePolicyTracker {
    fn default() -> Self {
        Self::new(DEFAULT_TIME_PRIORITY.to_vec(), 300_000)
    }
}

impl TimePolicyTracker {
    pub fn new(priority: Vec<ClockSourceId>, max_age_ms: u64) -> Self {
        Self {
            samples: BTreeMap::new(),
            priority,
            max_age_ms,
        }
    }

    /// Record or invalidate an observation from any source.
    pub fn update(&mut self, sample: impl Into<ClockSample>) {
        let s = sample.into();
        if s.valid && s.utc_ms.is_some() {
            self.samples.insert(s.source, s);
        } else {
            self.samples.remove(&s.source);
        }
    }

    /// Inspect the latest raw sample stored for `source`, if valid.
    pub fn get(&self, source: ClockSourceId) -> Option<&ClockSample> {
        self.samples.get(&source)
    }

    /// Select the highest-priority valid fresh time source at `now_mono_ms`, projecting its
    /// `utc_ms` forward via `CLOCK_MONOTONIC` elapsed time.
    ///
    /// Note: If the highest-priority UTC source (e.g. `Gnss`) omits timezone offsets, this helper
    /// optionally borrows `utc_offset_min` / `dst_offset_min` from the highest-priority fresh
    /// source that provides timezone metadata (e.g. `Phone`), while keeping `source` honest.
    pub fn select_best(&self, now_mono_ms: u64) -> Option<BestTimeSelection> {
        let is_fresh = |s: &ClockSample| -> bool {
            s.valid
                && s.utc_ms.is_some()
                && (self.max_age_ms == 0 || s.age_ms(now_mono_ms) <= self.max_age_ms)
        };

        let chosen = self
            .priority
            .iter()
            .filter_map(|src| self.samples.get(src))
            .find(|s| is_fresh(s))
            .or_else(|| self.samples.values().find(|s| is_fresh(s)))?;

        let projected_utc_ms = chosen.projected_utc_ms(now_mono_ms)?;
        let (utc_offset_min, dst_offset_min) = if chosen.utc_offset_min.is_some() {
            (chosen.utc_offset_min, chosen.dst_offset_min)
        } else {
            self.priority
                .iter()
                .filter_map(|src| self.samples.get(src))
                .find(|s| is_fresh(s) && s.utc_offset_min.is_some())
                .map_or((None, None), |tz_src| {
                    (tz_src.utc_offset_min, tz_src.dst_offset_min)
                })
        };

        Some(BestTimeSelection {
            source: chosen.source,
            projected_utc_ms,
            utc_offset_min,
            dst_offset_min,
            uncertainty_ms: chosen.uncertainty_ms,
            age_ms: chosen.age_ms(now_mono_ms),
        })
    }
}

/// Maximum forward Mazda BCM `GlobalRealTime` delta accepted by [`GlobalRealTimeAnchor`]
/// (`i32::MAX as u32` = `2,147,483,647` deciseconds ≈ `6.809` years).
///
/// `0x0123 0xC000` `GlobalRealTime` is an unsigned 32-bit counter in `0.1 s` deciseconds
/// (`0xFFFF_FFFF` = SNA), giving a full wrap-around period of `2^32` deciseconds ≈ `13.619` years.
/// Splitting the modular circle at half-range handles a single 32-bit counter wrap transparently
/// while rejecting backward/stale counter readings or corrupted jumps fail-closed.
pub const GRT_MAX_FORWARD_DELTA_DS: u32 = i32::MAX as u32;

/// Optional Guest-side offline clock anchor pairing a trusted UTC timestamp (`anchor_utc_ms`,
/// e.g. from GNSS or phone time) with the contemporaneous Mazda BCM `GlobalRealTime` counter
/// (`anchor_grt_ds`, `0.1 s/LSB` from `EvtVehicleClock` `0x0025`).
///
/// Persisting this pair in Guest storage lets any Guest OS reconstruct `~0.1 s` UTC instantaneously
/// on cold boot (for example underground before GNSS lock or CarPlay connects), because the BCM
/// keeps `GlobalRealTime` ticking while the CMU is powered off.
///
/// Strictly optional and lives outside Layer 1: `mzdd` never runs anchor policy or touches
/// `CLOCK_REALTIME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalRealTimeAnchor {
    pub anchor_utc_ms: i64,
    pub anchor_grt_ds: u32,
}

impl GlobalRealTimeAnchor {
    /// Construct a new anchor, returning `None` if `anchor_grt_ds` is the `0xFFFF_FFFF` SNA sentinel.
    #[inline]
    pub const fn new(anchor_utc_ms: i64, anchor_grt_ds: u32) -> Option<Self> {
        if anchor_grt_ds == VEHICLE_CLOCK_GRT_SNA {
            None
        } else {
            Some(Self {
                anchor_utc_ms,
                anchor_grt_ds,
            })
        }
    }

    /// Construct an anchor directly from an [`VehicleClockEvent`] and the UTC timestamp
    /// corresponding to `clock.observed_mono_ms`.
    #[inline]
    pub const fn from_clock_event(anchor_utc_ms: i64, clock: &VehicleClockEvent) -> Option<Self> {
        let Some(grt_ds) = clock.global_real_time_ds() else {
            return None;
        };
        Self::new(anchor_utc_ms, grt_ds)
    }

    /// Reconstruct UTC epoch milliseconds from a live `GlobalRealTime` reading (`0.1 s/LSB`).
    ///
    /// Rejects `0xFFFF_FFFF` SNA in either anchor or current reading, handles a single 32-bit
    /// unsigned wrap-around (13.619-year full period) for forward deltas up to
    /// [`GRT_MAX_FORWARD_DELTA_DS`] (~6.809 years), rejects backward/implausible deltas, and guards
    /// against `i64` arithmetic overflow.
    #[inline]
    pub const fn reconstruct_utc_ms(&self, current_grt_ds: u32) -> Option<i64> {
        if self.anchor_grt_ds == VEHICLE_CLOCK_GRT_SNA || current_grt_ds == VEHICLE_CLOCK_GRT_SNA {
            return None;
        }
        let delta_ds = current_grt_ds.wrapping_sub(self.anchor_grt_ds);
        if delta_ds > GRT_MAX_FORWARD_DELTA_DS {
            return None;
        }
        let Some(delta_ms) = (delta_ds as i64).checked_mul(100) else {
            return None;
        };
        self.anchor_utc_ms.checked_add(delta_ms)
    }

    /// Reconstruct a [`TimeObservation`] (`TimeSource::VehicleBus`) from a live
    /// [`VehicleClockEvent`], preserving `clock.observed_mono_ms` so [`TimePolicyTracker`]
    /// projects UTC smoothly forward with zero skew.
    #[inline]
    pub const fn reconstruct_time_observation(
        &self,
        clock: &VehicleClockEvent,
        uncertainty_ms: u32,
    ) -> Option<TimeObservation> {
        let Some(grt_ds) = clock.global_real_time_ds() else {
            return None;
        };
        let Some(utc_ms) = self.reconstruct_utc_ms(grt_ds) else {
            return None;
        };
        Some(TimeObservation {
            source: TimeSource::VehicleBus,
            valid: true,
            observed_mono_ms: clock.observed_mono_ms,
            utc_ms: Some(utc_ms),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(uncertainty_ms),
        })
    }
}

/// Convert signed Unix epoch milliseconds to POSIX `(tv_sec, tv_nsec)` with `0 <= tv_nsec < 1e9`,
/// handling pre-1970 negative timestamps cleanly without `EINVAL`.
pub fn utc_ms_to_timespec_parts(utc_ms: i64) -> Result<(i64, i64), io::Error> {
    let sec = utc_ms.div_euclid(1_000);
    let rem_ms = utc_ms.rem_euclid(1_000);
    let nsec = rem_ms * 1_000_000;
    Ok((sec, nsec))
}

/// Set the Linux system wall clock (`CLOCK_REALTIME`) directly via standard `clock_settime(2)`.
///
/// Uses plain Linux root privileges (no `[permissions]` wall or capability stripping; returns
/// `EPERM` only if invoked by an unprivileged user without `CAP_SYS_TIME`).
/// Accepts any kernel-representable date (no opinionated year bounds — e.g. 1975 is allowed;
/// note that setting clocks outside certificate validity windows breaks TLS).
#[cfg(target_os = "linux")]
pub fn set_system_clock_utc_ms(utc_ms: i64) -> io::Result<()> {
    let (sec, nsec) = utc_ms_to_timespec_parts(utc_ms)?;
    let tv_sec = libc::time_t::try_from(sec).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "utc_ms out of target time_t range",
        )
    })?;
    let ts = libc::timespec {
        tv_sec,
        tv_nsec: nsec as libc::c_long,
    };
    let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Non-Linux host stub (returns `Unsupported`; real `clock_settime` runs on Linux targets).
#[cfg(not(target_os = "linux"))]
pub fn set_system_clock_utc_ms(_utc_ms: i64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "set_system_clock_utc_ms requires Linux CLOCK_REALTIME + CAP_SYS_TIME",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_projects_forward_borrows_tz_respects_expiry_and_allows_1975() {
        let mut tracker = TimePolicyTracker::default();

        // 1975-06-15T12:00:00Z via RTC (proves zero opinionated year bounds!)
        let utc_1975: i64 = 172_065_600_000;
        tracker.update(TimeObservation {
            source: TimeSource::Rtc,
            valid: true,
            observed_mono_ms: 1_000,
            utc_ms: Some(utc_1975),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(1_000),
        });
        let sel_rtc = tracker.select_best(2_500).expect("rtc selected");
        assert_eq!(sel_rtc.source, ClockSourceId::Rtc);
        assert_eq!(sel_rtc.projected_utc_ms, utc_1975 + 1_500);
        assert_eq!(sel_rtc.age_ms, 1_500);

        // Phone (from cprxd) provides UTC + TZ/DST; GNSS provides higher-priority UTC only.
        tracker.update(ClockSample {
            source: ClockSourceId::Phone,
            valid: true,
            observed_mono_ms: 3_000,
            utc_ms: Some(1_765_315_200_000),
            utc_offset_min: Some(-300),
            dst_offset_min: Some(60),
            uncertainty_ms: Some(500),
        });
        tracker.update(TimeObservation {
            source: TimeSource::Gnss,
            valid: true,
            observed_mono_ms: 3_100,
            utc_ms: Some(1_765_315_200_120),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(50),
        });

        let sel_gnss = tracker.select_best(4_100).expect("gnss wins by priority");
        assert_eq!(sel_gnss.source, ClockSourceId::Gnss);
        assert_eq!(sel_gnss.projected_utc_ms, 1_765_315_201_120);
        assert_eq!(sel_gnss.utc_offset_min, Some(-300));
        assert_eq!(sel_gnss.dst_offset_min, Some(60));

        // Invalidating GNSS falls back cleanly to Phone.
        tracker.update(TimeObservation::invalid(TimeSource::Gnss, 4_200));
        let sel_phone = tracker.select_best(4_500).expect("phone fallback");
        assert_eq!(sel_phone.source, ClockSourceId::Phone);
        assert_eq!(sel_phone.projected_utc_ms, 1_765_315_201_500);

        // Past max_age_ms (300_000 ms) -> None.
        assert_eq!(tracker.select_best(400_000), None);
    }

    #[test]
    fn negative_pre_1970_utc_ms_converts_to_valid_posix_timespec() {
        assert_eq!(utc_ms_to_timespec_parts(0).unwrap(), (0, 0));
        assert_eq!(utc_ms_to_timespec_parts(1_250).unwrap(), (1, 250_000_000));
        assert_eq!(utc_ms_to_timespec_parts(-500).unwrap(), (-1, 500_000_000));
        assert_eq!(utc_ms_to_timespec_parts(-1_000).unwrap(), (-1, 0));
        assert_eq!(utc_ms_to_timespec_parts(-1_001).unwrap(), (-2, 999_000_000));
    }

    #[test]
    fn global_real_time_anchor_reconstructs_wraps_rejects_sna_backward_and_feeds_tracker() {
        use crate::hal::{VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE};

        assert!(GlobalRealTimeAnchor::new(1_775_835_045_000, VEHICLE_CLOCK_GRT_SNA).is_none());

        // Real-car observed GlobalRealTime sample (`0xC060BC3B` = 3,227,565,115 ds).
        let base_utc: i64 = 1_775_835_045_000;
        let anchor_grt: u32 = 0xc060_bc3b;
        let anchor = GlobalRealTimeAnchor::new(base_utc, anchor_grt).unwrap();

        // Zero delta & forward 24h delta (+864,000 ds = +86,400,000 ms).
        assert_eq!(anchor.reconstruct_utc_ms(anchor_grt), Some(base_utc));
        assert_eq!(
            anchor.reconstruct_utc_ms(anchor_grt + 864_000),
            Some(base_utc + 86_400_000)
        );

        // SNA rejected in both anchor & current reading.
        assert_eq!(anchor.reconstruct_utc_ms(VEHICLE_CLOCK_GRT_SNA), None);
        let bad_anchor = GlobalRealTimeAnchor {
            anchor_utc_ms: base_utc,
            anchor_grt_ds: VEHICLE_CLOCK_GRT_SNA,
        };
        assert_eq!(bad_anchor.reconstruct_utc_ms(100), None);

        // Backward delta rejected fail-closed.
        assert_eq!(anchor.reconstruct_utc_ms(anchor_grt - 1), None);
        assert_eq!(
            anchor.reconstruct_utc_ms(anchor_grt.wrapping_add(GRT_MAX_FORWARD_DELTA_DS + 1)),
            None
        );

        // Single 32-bit wraparound across 0xFFFF_FFFF -> 0x0000_0000 handled cleanly.
        let wrap_anchor = GlobalRealTimeAnchor::new(base_utc, 0xffff_fff0).unwrap();
        assert_eq!(
            wrap_anchor.reconstruct_utc_ms(0x0000_0010),
            Some(base_utc + 3_200)
        );
        // Just past half-range across wrap is rejected.
        assert_eq!(
            wrap_anchor.reconstruct_utc_ms(0xffff_fff0u32.wrapping_sub(1)),
            None
        );

        // Overflow on i64::MAX rejected cleanly.
        let max_anchor = GlobalRealTimeAnchor::new(i64::MAX, 100).unwrap();
        assert_eq!(max_anchor.reconstruct_utc_ms(100), Some(i64::MAX));
        assert_eq!(max_anchor.reconstruct_utc_ms(101), None);

        // End-to-end VehicleClockEvent -> TimeObservation -> TimePolicyTracker projection.
        let clk_no_grt = VehicleClockEvent {
            observed_mono_ms: 400,
            global_real_time_ds: anchor_grt + 10,
            ig_on_timer_s: 20,
            flags: VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: 6,
        };
        assert!(GlobalRealTimeAnchor::from_clock_event(base_utc, &clk_no_grt).is_none());
        assert!(anchor
            .reconstruct_time_observation(&clk_no_grt, 500)
            .is_none());

        let clk = VehicleClockEvent {
            observed_mono_ms: 1_200,
            global_real_time_ds: anchor_grt + 50,
            ig_on_timer_s: 25,
            flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: 7,
        };
        let obs = anchor
            .reconstruct_time_observation(&clk, 250)
            .expect("reconstructed VehicleBus observation");
        assert_eq!(obs.source, TimeSource::VehicleBus);
        assert!(obs.valid);
        assert_eq!(obs.observed_mono_ms, 1_200);
        assert_eq!(obs.utc_ms, Some(base_utc + 5_000));
        assert_eq!(obs.uncertainty_ms, Some(250));

        let mut tracker = TimePolicyTracker::default();
        tracker.update(obs);
        let best = tracker.select_best(2_700).expect("vehicle bus selected");
        assert_eq!(best.source, ClockSourceId::VehicleBus);
        assert_eq!(best.projected_utc_ms, base_utc + 6_500);
        assert_eq!(best.age_ms, 1_500);
    }
}
