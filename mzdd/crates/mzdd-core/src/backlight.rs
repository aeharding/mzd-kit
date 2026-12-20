// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Day/Night & Smooth LVDS Backlight Controller.
//!
//! Normalizes Stock Mazda Connect `74.00.324A` 11-step (`-5..=+5`) Day (`100..=9800`, DP0=5000),
//! Night (`10..=1500`, NP0=150), and Reverse Camera (`>= 233` Night / `>= 1500` Day / `>= 2500`
//! stealth pre-wake) LVDS UART1 PWM tables (`0..=10000`) behind a clean `0..=100` percentage API!
//!
//! - 2-stage smooth 800 ms fade (`backlight_pct` + `scrim_alpha 0..=255`) to true LED-off (`0`).
//! - 25 ms smooth wake on Commander/Touch/Nav/Call/Daylight with first-blip wake consumption.
//! - Unconditional `0 ms` FMVSS 111 Reverse override (never consumed, never dark).

use crate::prefs::HwPrefs;
use mzd_protocol::{HalEvent, NightModePolicy};

/// Maximum Mazda Gen-1 LVDS UART1 backlight PWM value (`0..=10000`, `0.01%` duty units).
pub const LVDS_BRIGHTNESS_MAX: u16 = 10_000;
/// Verbatim Stock Mazda `74.00.324A` Day default (`DP0`, step `0` = `5000`).
pub const DEFAULT_DAY_BRIGHTNESS: u16 = 5_000;
/// Verbatim Stock Mazda `74.00.324A` Night default (`NP0`, step `0` = `150`).
pub const DEFAULT_NIGHT_BRIGHTNESS: u16 = 150;
/// FMVSS 111 minimum visible Night Reverse camera backlight (Stock `NP0` floor `233`).
pub const REVERSE_MIN_NIGHT_PWM: u16 = 233;
/// FMVSS 111 minimum visible Day Reverse camera backlight (Stock `DM5` floor `1500`).
pub const REVERSE_MIN_DAY_PWM: u16 = 1_500;
/// FMVSS 111 minimum visible Reverse backlight when waking from stealth dark pre-wake.
pub const PREWAKE_REVERSE_MIN_PWM: u16 = 2_500;
/// Lowest flicker-free Mazda 7" LVDS LED duty cycle before software scrim takes over.
pub const MIN_HW_DUTY: u16 = 10;
/// Fixed-point unit (`100.000%`) for transient hardware backlight scale (`scale_pct * 1000`).
pub const BACKLIGHT_SCALE_UNIT: u32 = 100_000;
/// Maximum transient backlight PWM ramp duration (`3000 ms`, matching `MZD_BACKLIGHT_SCALE_MAX_RAMP_MS`).
pub const BACKLIGHT_SCALE_MAX_RAMP_MS: u16 = mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS;

/// Stock Mazda 11-step (`-5..=+5`) Day brightness PWM table.
pub const STOCK_DAY_CURVE: [u16; 11] = [
    100, 230, 500, 1140, 2430, 5000, 5890, 6670, 7440, 8450, 9800,
];
/// Stock Mazda 11-step (`-5..=+5`) Night brightness PWM table.
pub const STOCK_NIGHT_CURVE: [u16; 11] = [10, 20, 30, 50, 90, 150, 250, 390, 620, 940, 1500];
/// Stock Mazda 11-step (`-5..=+5`) Day Reverse camera PWM table.
pub const STOCK_DAY_CAMERA_CURVE: [u16; 11] = [
    1500, 2200, 2900, 3600, 4300, 5000, 5890, 6670, 7440, 8450, 9800,
];
/// Stock Mazda 11-step (`-5..=+5`) Night Reverse camera PWM table.
pub const STOCK_NIGHT_CAMERA_CURVE: [u16; 11] =
    [150, 167, 183, 200, 217, 233, 250, 390, 620, 940, 1500];

/// Smooth fade-to-off duration (`800 ms`: `550 ms` HW ramp + `250 ms` scrim taper).
pub const DIM_FADE_MS: u64 = 800;
/// Fast wake-from-off ramp duration (`25 ms`).
pub const WAKE_RAMP_MS: u64 = 25;
/// Smooth PWM ramp duration (`250 ms`) when Day/Night illumination flips while a transient
/// BootVeil scale (`< 100%`) is active (outside Reverse), eliminating Night->Day PWM spikes.
pub const ILLUMINATION_VEIL_RAMP_MS: u64 = 250;

/// Map normalized `0..=100` brightness onto a Stock `74.00.324A` 11-step curve with smooth
/// piecewise-linear interpolation (`0` -> `0` LED off, `50` -> Stock `DP0`/`NP0`, `100` -> `DP5`/`NP5`).
pub fn percent_to_stock_pwm(percent: u8, night_mode: bool, reverse: bool) -> u16 {
    let pct = percent.min(100);
    if pct == 0 && !reverse {
        return 0;
    }
    let curve = match (night_mode, reverse) {
        (false, false) => &STOCK_DAY_CURVE,
        (true, false) => &STOCK_NIGHT_CURVE,
        (false, true) => &STOCK_DAY_CAMERA_CURVE,
        (true, true) => &STOCK_NIGHT_CAMERA_CURVE,
    };
    let scaled = u32::from(pct) * 10; // 0..=1000 across 10 intervals
    let idx = (scaled / 100).min(9) as usize;
    let frac = scaled - (idx as u32 * 100);
    let lo = u32::from(curve[idx]);
    let hi = u32::from(curve[idx + 1]);
    let raw = if hi >= lo {
        lo + ((hi - lo) * frac + 50) / 100
    } else {
        lo - ((lo - hi) * frac + 50) / 100
    } as u16;
    if reverse {
        let floor = if night_mode {
            REVERSE_MIN_NIGHT_PWM
        } else {
            REVERSE_MIN_DAY_PWM
        };
        raw.max(floor).min(LVDS_BRIGHTNESS_MAX)
    } else {
        raw.min(LVDS_BRIGHTNESS_MAX)
    }
}

/// Convert a Stock `-5..=+5` brightness step onto normalized `0..=100` (`-5 -> 0`, `0 -> 50`, `+5 -> 100`).
pub const fn stock_step_to_percent(step: i8) -> u8 {
    mzd_protocol::brightness_step_to_percent(step)
}

/// Apply fixed-point transient scale (`0..=BACKLIGHT_SCALE_UNIT`, thousandths of a percent)
/// to a base Stock PWM value, honoring true LED-off (`0`) and the flicker-free `MIN_HW_DUTY` floor.
pub fn apply_transient_scale_to_pwm(base_pwm: u16, scale_x1000: u32) -> u16 {
    let clamped_scale = scale_x1000.min(BACKLIGHT_SCALE_UNIT);
    if base_pwm == 0 || clamped_scale == 0 {
        return 0;
    }
    let num = u64::from(base_pwm) * u64::from(clamped_scale) + u64::from(BACKLIGHT_SCALE_UNIT / 2);
    let scaled = (num / u64::from(BACKLIGHT_SCALE_UNIT)) as u16;
    scaled.clamp(MIN_HW_DUTY, LVDS_BRIGHTNESS_MAX)
}

/// Pure-integer `easeOutCubic` (`1 - (1 - t)^3`) interpolation between fixed-point scales.
fn ease_out_cubic_scale(start: u32, target: u32, elapsed_ms: u64, duration_ms: u64) -> u32 {
    if duration_ms == 0 || elapsed_ms >= duration_ms {
        return target;
    }
    if elapsed_ms == 0 || start == target {
        return start;
    }
    let rem = u128::from(duration_ms - elapsed_ms);
    let d = u128::from(duration_ms);
    let d3 = d * d * d;
    let r3 = rem * rem * rem;
    let eased_num = d3 - r3;
    if target >= start {
        let delta = u128::from(target - start);
        start + ((delta * eased_num + d3 / 2) / d3) as u32
    } else {
        let delta = u128::from(start - target);
        start - ((delta * eased_num + d3 / 2) / d3) as u32
    }
}

/// Outcome of a single [`BacklightController::tick_detailed`] step, distinguishing silent 100 Hz
/// hardware PWM updates from observable `HalEvent::Display` state changes (zero Guest IPC chatter!).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BacklightTickOutcome {
    pub pwm_changed: bool,
    pub display_event_changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScaleRamp {
    start_ms: u64,
    duration_ms: u64,
    start_scale_x1000: u32,
    target_scale_x1000: u32,
}

/// Deferred pre-`CmdGuestReady` cold-boot zero-flash scale ramp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredColdScale {
    target_scale_x1000: u32,
    ramp_ms: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RampKind {
    None,
    DimmingToOff {
        start_ms: u64,
        start_pwm: u16,
        start_pct: u8,
    },
    Waking {
        start_ms: u64,
        start_pwm: u16,
        start_pct: u8,
        start_scrim: u8,
    },
}

/// Normalized Day/Night & smooth screen-off backlight controller.
#[derive(Debug, Clone)]
pub struct BacklightController {
    day_percent: u8,
    night_percent: u8,
    night_trim_step: Option<i8>,
    policy: NightModePolicy,
    can_night_mode: bool,
    dimmer_level: u8,
    screen_off: bool,
    stealth_dark: bool,
    reverse_active: bool,
    auto_off_timeout_s: u16,
    wake_for_nav: bool,
    last_activity_ms: u64,
    last_wake: Option<&'static str>,
    ramp: RampKind,
    scale_cur_x1000: u32,
    scale_target_x1000: u32,
    scale_ramp: Option<ScaleRamp>,
    deferred_cold_scale: Option<DeferredColdScale>,
    current_pwm: u16,
    current_pct: u8,
    scrim_alpha: u8,
}

impl Default for BacklightController {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BacklightController {
    pub fn new(stealth_dark: bool) -> Self {
        let mut s = Self {
            day_percent: 50,   // Stock DP0 = 5000 PWM
            night_percent: 50, // Stock NP0 = 150 PWM
            night_trim_step: Some(0),
            policy: NightModePolicy::Auto,
            can_night_mode: false,
            dimmer_level: 0,
            screen_off: false,
            stealth_dark,
            reverse_active: false,
            auto_off_timeout_s: 0,
            wake_for_nav: true,
            last_activity_ms: 0,
            last_wake: None,
            ramp: RampKind::None,
            scale_cur_x1000: BACKLIGHT_SCALE_UNIT,
            scale_target_x1000: BACKLIGHT_SCALE_UNIT,
            scale_ramp: None,
            deferred_cold_scale: None,
            current_pwm: 0,
            current_pct: 0,
            scrim_alpha: if stealth_dark { 255 } else { 0 },
        };
        if !stealth_dark {
            s.snap_awake();
        }
        s
    }

    pub fn effective_night_mode(&self) -> bool {
        match self.policy {
            NightModePolicy::Auto => self.can_night_mode,
            NightModePolicy::Day => false,
            NightModePolicy::Night => true,
        }
    }

    pub fn active_percent_setting(&self) -> u8 {
        if self.effective_night_mode() {
            self.night_percent
        } else {
            self.day_percent
        }
    }

    pub fn night_policy(&self) -> NightModePolicy {
        self.policy
    }

    pub fn day_percent(&self) -> u8 {
        self.day_percent
    }

    pub fn night_percent(&self) -> u8 {
        self.night_percent
    }

    pub fn night_trim_step(&self) -> Option<i8> {
        self.night_trim_step
    }

    pub fn auto_off_timeout_s(&self) -> u16 {
        self.auto_off_timeout_s
    }

    pub fn wake_for_nav(&self) -> bool {
        self.wake_for_nav
    }

    /// Hydrate display preferences from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        self.policy = prefs.night_mode;
        self.day_percent = prefs.day_pct.min(100);
        self.night_percent = prefs.night_pct.min(100);
        self.night_trim_step = prefs.night_trim_step.map(|s| s.clamp(-5, 5));
        self.auto_off_timeout_s = prefs.screen_off_timeout_s;
        self.wake_for_nav = prefs.wake_for_nav;
        if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            self.snap_awake();
        }
    }

    fn base_awake_pwm(&self) -> u16 {
        let is_night = self.effective_night_mode();
        let pwm = if is_night {
            if let Some(step) = self.night_trim_step {
                let idx = (step.clamp(-5, 5) + 5) as usize;
                if self.reverse_active {
                    STOCK_NIGHT_CAMERA_CURVE[idx].max(REVERSE_MIN_NIGHT_PWM)
                } else {
                    STOCK_NIGHT_CURVE[idx]
                }
            } else {
                percent_to_stock_pwm(self.night_percent, true, self.reverse_active)
            }
        } else {
            percent_to_stock_pwm(self.day_percent, false, self.reverse_active)
        };
        if self.reverse_active && self.stealth_dark {
            pwm.max(PREWAKE_REVERSE_MIN_PWM)
        } else {
            pwm
        }
    }

    fn target_awake_pwm(&self) -> u16 {
        let base = self.base_awake_pwm();
        if self.reverse_active {
            // FMVSS 111: Reverse unconditionally bypasses transient scale (100% + Reverse floor).
            base
        } else {
            apply_transient_scale_to_pwm(base, self.scale_cur_x1000)
        }
    }

    fn refresh_awake_pwm_if_idle(&mut self) {
        if !self.screen_off
            && (!self.stealth_dark || self.reverse_active)
            && matches!(self.ramp, RampKind::None)
        {
            self.current_pwm = self.target_awake_pwm();
        }
    }

    fn advance_scale_ramp(&mut self, now_ms: u64) {
        if let Some(sr) = self.scale_ramp {
            let elapsed = now_ms.saturating_sub(sr.start_ms);
            if elapsed >= sr.duration_ms {
                self.scale_cur_x1000 = sr.target_scale_x1000;
                self.scale_ramp = None;
            } else {
                self.scale_cur_x1000 = ease_out_cubic_scale(
                    sr.start_scale_x1000,
                    sr.target_scale_x1000,
                    elapsed,
                    sr.duration_ms,
                );
            }
        }
    }

    fn target_awake_pct(&self) -> u8 {
        let pct = self.active_percent_setting();
        if self.reverse_active {
            pct.max(25)
        } else {
            pct
        }
    }

    fn snap_awake(&mut self) {
        self.ramp = RampKind::None;
        self.current_pwm = self.target_awake_pwm();
        self.current_pct = self.target_awake_pct();
        self.scrim_alpha = 0;
    }

    pub fn hardware_pwm(&self) -> u16 {
        self.current_pwm
    }

    pub fn backlight_pct(&self) -> u8 {
        self.current_pct
    }

    pub fn scrim_alpha(&self) -> u8 {
        self.scrim_alpha
    }

    pub fn is_screen_off(&self) -> bool {
        self.screen_off || (self.stealth_dark && !self.reverse_active)
    }

    pub fn is_reverse_override(&self) -> bool {
        self.reverse_active
    }

    pub fn dimmer_level(&self) -> u8 {
        self.dimmer_level
    }

    /// Instantaneous transient backlight scale in thousandths of a percent (`0..=100_000`).
    pub fn transient_scale_x1000(&self) -> u32 {
        self.scale_cur_x1000
    }

    /// Target transient backlight scale percentage (`0..=100`).
    pub fn transient_scale_target_pct(&self) -> u8 {
        (self.scale_target_x1000 / 1_000) as u8
    }

    /// Apply a strictly transient hardware backlight PWM multiplier (`0..=100%`) with optional
    /// `easeOutCubic` ramp (`0..=3000 ms`). Never mutates user Day/Night settings or `HwPrefs`.
    ///
    /// When invoked BEFORE `CmdGuestReady` (`modeset_ready == false`), holds `scale_cur = 0`
    /// (true LED off) and defers the ramp until [`Self::on_display_modeset_ready`] so cold-boot
    /// reveal ramps smoothly `0 -> target` without ever flashing full Day PWM!
    pub fn set_transient_scale(
        &mut self,
        scale_pct: u8,
        ramp_ms: u16,
        now_ms: u64,
        modeset_ready: bool,
    ) {
        let target_x1000 = u32::from(scale_pct.min(100)) * 1_000;
        let ramp_ms = ramp_ms.min(BACKLIGHT_SCALE_MAX_RAMP_MS);

        if !modeset_ready {
            self.scale_cur_x1000 = 0;
            self.scale_target_x1000 = target_x1000;
            self.scale_ramp = None;
            self.deferred_cold_scale = Some(DeferredColdScale {
                target_scale_x1000: target_x1000,
                ramp_ms,
            });
            self.refresh_awake_pwm_if_idle();
            return;
        }

        self.deferred_cold_scale = None;
        self.advance_scale_ramp(now_ms);
        self.scale_target_x1000 = target_x1000;
        if ramp_ms == 0 || target_x1000 == self.scale_cur_x1000 {
            self.scale_cur_x1000 = target_x1000;
            self.scale_ramp = None;
        } else {
            self.scale_ramp = Some(ScaleRamp {
                start_ms: now_ms,
                duration_ms: u64::from(ramp_ms),
                start_scale_x1000: self.scale_cur_x1000,
                target_scale_x1000: target_x1000,
            });
        }
        self.refresh_awake_pwm_if_idle();
    }

    /// Called strictly when `CmdGuestReady` unlocks DRM/LVDS modeset so any pre-ready
    /// `CmdSetBacklightScale` starts its smooth `0 -> target` ramp right at Frame 0 reveal.
    pub fn on_display_modeset_ready(&mut self, now_ms: u64) {
        let Some(deferred) = self.deferred_cold_scale.take() else {
            return;
        };
        if self.reverse_active || deferred.ramp_ms == 0 || deferred.target_scale_x1000 == 0 {
            self.scale_cur_x1000 = deferred.target_scale_x1000;
            self.scale_target_x1000 = deferred.target_scale_x1000;
            self.scale_ramp = None;
        } else {
            self.scale_cur_x1000 = 0;
            self.scale_target_x1000 = deferred.target_scale_x1000;
            self.scale_ramp = Some(ScaleRamp {
                start_ms: now_ms,
                duration_ms: u64::from(deferred.ramp_ms),
                start_scale_x1000: 0,
                target_scale_x1000: deferred.target_scale_x1000,
            });
        }
        self.refresh_awake_pwm_if_idle();
    }

    /// Unconditionally reset transient scale back to `100%` (`ramp_ms = 0`, immediate) so Guest
    /// crash/disconnect or DRM failover can NEVER strand the LCD dim or dark.
    /// Returns `true` if scale/ramp/deferred state or `current_pwm` changed.
    pub fn reset_transient_scale(&mut self) -> bool {
        let prev_pwm = self.current_pwm;
        let had_non_default = self.scale_cur_x1000 != BACKLIGHT_SCALE_UNIT
            || self.scale_target_x1000 != BACKLIGHT_SCALE_UNIT
            || self.scale_ramp.is_some()
            || self.deferred_cold_scale.is_some();
        self.scale_cur_x1000 = BACKLIGHT_SCALE_UNIT;
        self.scale_target_x1000 = BACKLIGHT_SCALE_UNIT;
        self.scale_ramp = None;
        self.deferred_cold_scale = None;
        self.refresh_awake_pwm_if_idle();
        had_non_default || prev_pwm != self.current_pwm
    }

    pub fn set_stealth_dark(&mut self, dark: bool) {
        self.stealth_dark = dark;
        if self.reverse_active {
            self.snap_awake();
        } else if dark {
            self.ramp = RampKind::None;
            self.current_pwm = 0;
            self.current_pct = 0;
            self.scrim_alpha = 255;
        } else if !self.screen_off {
            self.snap_awake();
        }
    }

    /// FMVSS 111 unconditional `0 ms` Reverse override.
    pub fn set_reverse(&mut self, engaged: bool, now_ms: u64) -> bool {
        if self.reverse_active == engaged {
            return false;
        }
        self.reverse_active = engaged;
        if engaged {
            self.last_wake = Some("reverse");
            self.snap_awake();
        } else if self.stealth_dark || self.screen_off {
            self.ramp = RampKind::None;
            self.current_pwm = 0;
            self.current_pct = 0;
            self.scrim_alpha = 255;
        } else {
            self.last_activity_ms = now_ms;
            self.snap_awake();
        }
        true
    }

    /// Set normalized brightness `0..=100` for the current Day/Night regime.
    pub fn set_percent(&mut self, percent: u8, now_ms: u64) {
        let clamped = percent.min(100);
        if self.effective_night_mode() {
            self.night_percent = clamped;
            self.night_trim_step = None;
        } else {
            self.day_percent = clamped;
        }
        self.last_activity_ms = now_ms;
        if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            self.snap_awake();
        }
    }

    /// Set brightness using Stock Mazda `-5..=+5` step index for the active Day/Night regime.
    pub fn set_stock_step(&mut self, step: i8, now_ms: u64) {
        let clamped = step.clamp(-5, 5);
        if self.effective_night_mode() {
            self.set_night_trim_step(clamped, now_ms);
        } else {
            self.set_percent(stock_step_to_percent(clamped), now_ms);
        }
    }

    /// Set dedicated Stock `74.00.324A` Night brightness trim step (`-5..=+5`, `STOCK_NIGHT_CURVE`)
    /// without altering the Day brightness setting.
    pub fn set_night_trim_step(&mut self, step: i8, now_ms: u64) {
        let clamped = step.clamp(-5, 5);
        self.night_trim_step = Some(clamped);
        self.night_percent = stock_step_to_percent(clamped);
        self.last_activity_ms = now_ms;
        if self.effective_night_mode()
            && !self.screen_off
            && (!self.stealth_dark || self.reverse_active)
        {
            self.snap_awake();
        }
    }

    fn apply_effective_night_transition(&mut self, prev_pwm: u16, now_ms: u64) {
        if !self.reverse_active
            && !self.stealth_dark
            && !self.screen_off
            && self.deferred_cold_scale.is_none()
            && (self.scale_cur_x1000 < BACKLIGHT_SCALE_UNIT
                || self.scale_target_x1000 < BACKLIGHT_SCALE_UNIT)
        {
            let new_base = self.base_awake_pwm();
            if new_base > 0 {
                // Re-anchor transient scale onto the new Day/Night base PWM so physical brightness
                // stays continuous at t=0 (zero instant Night->Day spike!), then ramp smoothly
                // over ILLUMINATION_VEIL_RAMP_MS toward the active scale target.
                let mut equiv_scale = ((u64::from(prev_pwm) * u64::from(BACKLIGHT_SCALE_UNIT)
                    + u64::from(new_base) / 2)
                    / u64::from(new_base))
                .min(u64::from(BACKLIGHT_SCALE_UNIT)) as u32;
                if prev_pwm > 0 && equiv_scale == 0 {
                    equiv_scale = 1;
                }
                self.scale_cur_x1000 = equiv_scale;
                if equiv_scale != self.scale_target_x1000 {
                    self.scale_ramp = Some(ScaleRamp {
                        start_ms: now_ms,
                        duration_ms: ILLUMINATION_VEIL_RAMP_MS,
                        start_scale_x1000: equiv_scale,
                        target_scale_x1000: self.scale_target_x1000,
                    });
                } else {
                    self.scale_ramp = None;
                }
            }
        }
        self.snap_awake();
    }

    pub fn set_night_policy(&mut self, policy: NightModePolicy, now_ms: u64) {
        self.advance_scale_ramp(now_ms);
        self.refresh_awake_pwm_if_idle();
        let was_night = self.effective_night_mode();
        let prev_pwm = self.current_pwm;
        self.policy = policy;
        let is_night = self.effective_night_mode();
        if was_night && !is_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
        } else if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            if was_night != is_night {
                self.apply_effective_night_transition(prev_pwm, now_ms);
            } else {
                self.snap_awake();
            }
        }
    }

    pub fn on_can_illumination(&mut self, night_mode: bool, dimmer_level: u8, now_ms: u64) -> bool {
        self.advance_scale_ramp(now_ms);
        self.refresh_awake_pwm_if_idle();
        let old_night = self.effective_night_mode();
        let old_dimmer = self.dimmer_level;
        let prev_pwm = self.current_pwm;
        self.can_night_mode = night_mode;
        self.dimmer_level = dimmer_level;
        let new_night = self.effective_night_mode();
        if old_night && !new_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
            return true;
        }
        if old_night != new_night || old_dimmer != dimmer_level {
            if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
                if old_night != new_night {
                    self.apply_effective_night_transition(prev_pwm, now_ms);
                } else {
                    self.refresh_awake_pwm_if_idle();
                }
            }
            return true;
        }
        false
    }

    /// Update the reported instrument-cluster dimmer level (`0..=100` from HEC `0x0118`)
    /// without altering the authoritative CAN day/night state (`0x00E0`).
    pub fn on_can_dimmer_level(&mut self, dimmer_level: u8) -> bool {
        if self.dimmer_level == dimmer_level {
            return false;
        }
        self.dimmer_level = dimmer_level;
        true
    }

    pub fn set_screen_off(&mut self, off: bool, now_ms: u64) {
        if self.reverse_active {
            // FMVSS 111: screen-off is recorded for post-Reverse, never darkens Reverse.
            self.screen_off = off;
            return;
        }
        if off {
            if !self.screen_off {
                self.screen_off = true;
                self.ramp = RampKind::DimmingToOff {
                    start_ms: now_ms,
                    start_pwm: self.current_pwm,
                    start_pct: self.current_pct,
                };
            }
        } else {
            self.wake("manual", now_ms);
        }
    }

    pub fn set_auto_screen_off(&mut self, timeout_s: u16, wake_for_nav: Option<bool>, now_ms: u64) {
        self.auto_off_timeout_s = timeout_s;
        if let Some(w) = wake_for_nav {
            self.wake_for_nav = w;
        }
        self.last_activity_ms = now_ms;
    }

    /// Notify of user physical input (Commander/Touch). Returns `true` if the event was
    /// consumed solely to wake a sleeping/fading screen (never consumed during Reverse).
    pub fn on_user_input(&mut self, reason: &'static str, now_ms: u64) -> bool {
        self.last_activity_ms = now_ms;
        if self.reverse_active {
            return false;
        }
        if self.stealth_dark {
            return true;
        }
        if self.screen_off || matches!(self.ramp, RampKind::DimmingToOff { .. }) {
            self.wake(reason, now_ms);
            return true;
        }
        false
    }

    /// Wake screen cleanly when ACC transitions OFF -> ON if dimmed/blanked during ACC-OFF hold.
    pub fn on_acc_on(&mut self, now_ms: u64) -> bool {
        if self.screen_off && !self.stealth_dark && !self.reverse_active {
            self.wake("acc_on", now_ms);
            return true;
        }
        false
    }

    /// Wake screen for upcoming navigation maneuver if `wake_for_nav` is enabled.
    pub fn on_nav_maneuver(&mut self, now_ms: u64) -> bool {
        if self.wake_for_nav && self.screen_off && !self.stealth_dark && !self.reverse_active {
            self.wake("nav", now_ms);
            return true;
        }
        false
    }

    fn wake(&mut self, reason: &'static str, now_ms: u64) {
        self.screen_off = false;
        self.last_activity_ms = now_ms;
        self.last_wake = Some(reason);
        if self.stealth_dark && !self.reverse_active {
            return;
        }
        self.ramp = RampKind::Waking {
            start_ms: now_ms,
            start_pwm: self.current_pwm,
            start_pct: self.current_pct,
            start_scrim: self.scrim_alpha,
        };
    }

    /// Returns `true` while an active smooth ramp (screen-off dim, wake, or transient scale)
    /// requires a 100 Hz (`10 ms`) reactor tick.
    pub fn has_active_ramp(&self) -> bool {
        !matches!(self.ramp, RampKind::None) || self.scale_ramp.is_some()
    }

    /// Backwards-compatible alias for [`Self::has_active_ramp`].
    pub fn is_ramping(&self) -> bool {
        self.has_active_ramp()
    }

    /// Advance auto-screen-off timer, 100 Hz transient scale ramp, and smooth 800 ms / 25 ms ramps.
    /// Returns `true` if hardware PWM or `HalEvent::Display` outputs changed.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let o = self.tick_detailed(now_ms);
        o.pwm_changed || o.display_event_changed
    }

    /// Detailed tick separating silent 100 Hz hardware PWM updates from `HalEvent::Display` changes.
    pub fn tick_detailed(&mut self, now_ms: u64) -> BacklightTickOutcome {
        let prev_pwm = self.current_pwm;
        let prev_display = (self.current_pct, self.scrim_alpha, self.screen_off);

        self.advance_scale_ramp(now_ms);
        self.refresh_awake_pwm_if_idle();

        if !self.reverse_active
            && !self.stealth_dark
            && !self.screen_off
            && self.effective_night_mode()
            && self.auto_off_timeout_s > 0
            && now_ms.saturating_sub(self.last_activity_ms)
                >= u64::from(self.auto_off_timeout_s) * 1_000
        {
            self.screen_off = true;
            self.ramp = RampKind::DimmingToOff {
                start_ms: now_ms,
                start_pwm: self.current_pwm,
                start_pct: self.current_pct,
            };
        }

        match self.ramp {
            RampKind::None => {}
            RampKind::DimmingToOff {
                start_ms,
                start_pwm,
                start_pct,
            } => {
                let elapsed = now_ms.saturating_sub(start_ms);
                if elapsed >= DIM_FADE_MS {
                    self.current_pwm = 0;
                    self.current_pct = 0;
                    self.scrim_alpha = 255;
                    self.ramp = RampKind::None;
                } else if elapsed < 550 {
                    // Stage 1 (0..550 ms): smooth hardware PWM down to MIN_HW_DUTY.
                    let remain = 550 - elapsed;
                    let floor = u64::from(MIN_HW_DUTY.min(start_pwm));
                    let span = u64::from(start_pwm).saturating_sub(floor);
                    self.current_pwm = (floor + (span * remain) / 550) as u16;
                    self.current_pct = ((u64::from(start_pct) * remain) / 550).max(1) as u8;
                    self.scrim_alpha = ((elapsed * 128) / 550) as u8;
                } else {
                    // Stage 2 (550..800 ms): hold flicker-free floor, ramp scrim to 255, then LED off.
                    let s2 = elapsed - 550;
                    self.current_pwm = MIN_HW_DUTY.min(start_pwm);
                    self.current_pct = 1;
                    self.scrim_alpha = (128 + (s2 * 127) / 250).min(255) as u8;
                }
            }
            RampKind::Waking {
                start_ms,
                start_pwm,
                start_pct,
                start_scrim,
            } => {
                let elapsed = now_ms.saturating_sub(start_ms);
                let tgt_pwm = self.target_awake_pwm();
                let tgt_pct = self.target_awake_pct();
                if elapsed >= WAKE_RAMP_MS {
                    self.current_pwm = tgt_pwm;
                    self.current_pct = tgt_pct;
                    self.scrim_alpha = 0;
                    self.ramp = RampKind::None;
                } else {
                    let frac = elapsed;
                    let dp = i32::from(tgt_pwm) - i32::from(start_pwm);
                    self.current_pwm = (i32::from(start_pwm)
                        + (dp * frac as i32) / WAKE_RAMP_MS as i32)
                        .clamp(0, i32::from(LVDS_BRIGHTNESS_MAX))
                        as u16;
                    let dpct = i32::from(tgt_pct) - i32::from(start_pct);
                    self.current_pct = (i32::from(start_pct)
                        + (dpct * frac as i32) / WAKE_RAMP_MS as i32)
                        .clamp(0, 100) as u8;
                    self.scrim_alpha =
                        (u64::from(start_scrim) * (WAKE_RAMP_MS - elapsed) / WAKE_RAMP_MS) as u8;
                }
            }
        }

        BacklightTickOutcome {
            pwm_changed: prev_pwm != self.current_pwm,
            display_event_changed: prev_display
                != (self.current_pct, self.scrim_alpha, self.screen_off),
        }
    }

    pub fn to_hal_event(&self, drm_failover: bool) -> HalEvent {
        HalEvent::Display {
            backlight_pct: self.current_pct,
            scrim_alpha: self.scrim_alpha,
            night_mode: self.effective_night_mode(),
            screen_off: self.is_screen_off(),
            drm_failover,
            reverse_override: self.reverse_active,
            last_wake: self.last_wake.map(String::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_74_00_324a_curves_map_normalized_percent_verbatim() {
        assert_eq!(percent_to_stock_pwm(0, false, false), 0);
        assert_eq!(percent_to_stock_pwm(50, false, false), 5_000); // Stock DP0
        assert_eq!(percent_to_stock_pwm(100, false, false), 9_800); // Stock DP5
        assert_eq!(percent_to_stock_pwm(50, true, false), 150); // Stock NP0
        assert_eq!(percent_to_stock_pwm(100, true, false), 1_500); // Stock NP5
                                                                   // Reverse camera minimum floors strictly enforced even at 0%
        assert!(percent_to_stock_pwm(0, true, true) >= REVERSE_MIN_NIGHT_PWM);
        assert!(percent_to_stock_pwm(0, false, true) >= REVERSE_MIN_DAY_PWM);
    }

    #[test]
    fn smooth_800ms_dim_25ms_wake_and_0ms_reverse_override() {
        let mut bl = BacklightController::new(false);
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert_eq!(bl.scrim_alpha(), 0);

        // Start 800 ms dim-to-black
        bl.set_screen_off(true, 1_000);
        assert!(bl.is_ramping());
        assert!(bl.tick(1_400));
        assert!(bl.hardware_pwm() > 0 && bl.hardware_pwm() < 5_000);
        assert!(bl.tick(1_800));
        assert_eq!(bl.hardware_pwm(), 0);
        assert_eq!(bl.scrim_alpha(), 255);
        assert!(!bl.is_ramping());

        // First touch consumes wake and completes 25 ms ramp
        assert!(bl.on_user_input("touch", 2_000));
        assert!(bl.tick(2_025));
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert_eq!(bl.scrim_alpha(), 0);

        // Stealth pre-wake dark -> 0 ms FMVSS 111 Reverse snaps >= 2500 PWM immediately!
        bl.set_stealth_dark(true);
        assert_eq!(bl.hardware_pwm(), 0);
        assert!(bl.set_reverse(true, 3_000));
        assert!(bl.hardware_pwm() >= PREWAKE_REVERSE_MIN_PWM);
        assert_eq!(bl.scrim_alpha(), 0);
        assert!(!bl.on_user_input("touch", 3_010));
    }

    #[test]
    fn transient_scale_day_night_zero_floor_ease_out_cubic_and_safety_invariants() {
        // 1. Day 28% @ 380 ms (`5000 -> 1400`) with exact easeOutCubic midpoint (`t=0.5 -> 0.875`).
        let mut bl = BacklightController::new(false);
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert!(!bl.has_active_ramp());
        bl.set_transient_scale(28, 380, 1_000, true);
        assert!(bl.has_active_ramp());
        assert_eq!(bl.hardware_pwm(), 5_000); // starts from current 100% at t=0
        let mid = bl.tick_detailed(1_190); // elapsed=190ms (t=0.5): 100% - (72% * 0.875) = 37.0% -> 1850
        assert!(mid.pwm_changed);
        assert!(
            !mid.display_event_changed,
            "100 Hz scale ramp must emit zero HalEvent::Display IPC chatter"
        );
        assert_eq!(bl.hardware_pwm(), 1_850);
        assert!(bl.has_active_ramp());

        // Ramp completes cleanly at 1380 ms -> exact 1400 PWM, user day_percent stays 50%.
        let done = bl.tick_detailed(1_380);
        assert!(done.pwm_changed);
        assert!(!done.display_event_changed);
        assert_eq!(bl.hardware_pwm(), 1_400);
        assert_eq!(bl.day_percent(), 50);
        assert!(!bl.has_active_ramp());

        // 2. Ramp back up 28% -> 100% over 320 ms (monotonically non-decreasing easeOutCubic).
        bl.set_transient_scale(100, 320, 2_000, true);
        assert!(bl.has_active_ramp());
        let mut prev_pwm = bl.hardware_pwm();
        for step_ms in (10..=320).step_by(10) {
            let _ = bl.tick_detailed(2_000 + step_ms);
            let cur = bl.hardware_pwm();
            assert!(cur >= prev_pwm, "ramp-up must be monotonic at +{step_ms}ms");
            prev_pwm = cur;
        }
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert!(!bl.has_active_ramp());

        // 3. Night 65% @ 380 ms (`150 -> 98`) and dimmest Night step -5 (`10`) floored at MIN_HW_DUTY.
        bl.set_night_policy(NightModePolicy::Night, 3_000);
        assert_eq!(bl.hardware_pwm(), 150);
        bl.set_transient_scale(65, 380, 3_000, true);
        let _ = bl.tick_detailed(3_380);
        assert_eq!(bl.hardware_pwm(), 98);
        assert_eq!(bl.night_percent(), 50);
        assert_eq!(bl.night_trim_step(), Some(0));

        bl.set_night_trim_step(-5, 3_400); // base=10, scaled 65% -> 7 -> clamped to MIN_HW_DUTY=10
        assert_eq!(bl.hardware_pwm(), MIN_HW_DUTY);

        // 4. scale=0 -> true LED-off 0 (even when base_pwm > 0!).
        bl.set_night_policy(NightModePolicy::Day, 3_500);
        bl.set_transient_scale(0, 0, 3_500, true);
        assert_eq!(bl.hardware_pwm(), 0);
        assert!(!bl.has_active_ramp());

        // 5. FMVSS 111 Reverse 0 ms unconditional bypass while scaled to 0%!
        assert!(bl.set_reverse(true, 3_600));
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert!(bl.set_reverse(false, 3_700));
        assert_eq!(bl.hardware_pwm(), 0);

        // 6. Screen-off and stealth-dark always win (scale=100% NEVER lights a blanked screen).
        bl.set_screen_off(true, 3_800);
        let _ = bl.tick_detailed(4_600);
        assert_eq!(bl.hardware_pwm(), 0);
        bl.set_transient_scale(100, 0, 4_700, true);
        assert_eq!(bl.hardware_pwm(), 0);
        assert!(bl.is_screen_off());
    }

    #[test]
    fn pre_guest_ready_zero_flash_ramp_and_mid_ramp_interruption() {
        let mut bl = BacklightController::new(false);
        // Pre-CmdGuestReady: CmdSetBacklightScale(28%, 380ms) holds PWM=0 without flashing 5000!
        bl.set_transient_scale(28, 380, 500, false);
        assert_eq!(bl.hardware_pwm(), 0);
        assert_eq!(bl.transient_scale_x1000(), 0);
        assert!(!bl.has_active_ramp());

        // CmdGuestReady unlocks modeset at t=1000ms: starts strictly at PWM=0, arms 0->28% ramp.
        bl.on_display_modeset_ready(1_000);
        assert_eq!(bl.hardware_pwm(), 0);
        assert!(bl.has_active_ramp());

        // First 10 ms tick climbs gently off 0 (never flashing full 5000 PWM!).
        let t1 = bl.tick_detailed(1_010);
        assert!(t1.pwm_changed);
        assert!(!t1.display_event_changed);
        let pwm_10ms = bl.hardware_pwm();
        assert!((MIN_HW_DUTY..200).contains(&pwm_10ms));

        // Mid-ramp interruption at t=1150ms -> ramp up to 100% over 320ms with zero backward snap!
        let _ = bl.tick_detailed(1_150);
        let pwm_before_interrupt = bl.hardware_pwm();
        bl.set_transient_scale(100, 320, 1_150, true);
        assert_eq!(bl.hardware_pwm(), pwm_before_interrupt);
        let _ = bl.tick_detailed(1_160);
        assert!(bl.hardware_pwm() >= pwm_before_interrupt);
        let _ = bl.tick_detailed(1_470);
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert!(!bl.has_active_ramp());

        // reset_transient_scale immediately recovers 100% from 0%.
        bl.set_transient_scale(0, 0, 2_000, true);
        assert_eq!(bl.hardware_pwm(), 0);
        assert!(bl.reset_transient_scale());
        assert_eq!(bl.hardware_pwm(), 5_000);
        assert!(!bl.has_active_ramp());
    }

    #[test]
    fn boot_veil_night_to_day_illumination_flip_ramps_smoothly_without_pwm_spike() {
        // Exact Wave 24B boot-002 reproduction:
        // Boot in Night (trim -2 => base=50), BootVeil at scale=65% => 33 PWM.
        // At t=2128ms CAN flips night=true -> false (Day base=5000):
        //   - MUST NOT snap instantaneously to 3250 PWM!
        //   - Stays at 33 PWM at t=2128ms and ramps smoothly over 250ms.
        // At t=2145ms (+17ms) Guest sends scale=28% ramp=250ms (target 1400 PWM):
        //   - Continues smoothly from mid-ramp (~646 PWM) to 1400 PWM with ZERO overshoot!
        let mut bl = BacklightController::new(false);
        assert!(bl.on_can_illumination(true, 0, 814));
        bl.set_night_trim_step(-2, 1_368);
        bl.set_transient_scale(65, 250, 1_374, true);
        let _ = bl.tick_detailed(1_641);
        assert_eq!(bl.hardware_pwm(), 33);
        assert!(!bl.has_active_ramp());

        // CAN flips Night -> Day at 2128 ms while BootVeil scale=65% is active.
        assert!(bl.on_can_illumination(false, 100, 2_128));
        assert!(!bl.effective_night_mode());
        assert_eq!(
            bl.hardware_pwm(),
            33,
            "Night->Day flip during BootVeil must keep 33 PWM at t=0 (no 3250 PWM flash!)"
        );
        assert!(bl.has_active_ramp());

        // +10 ms tick rises gently without ever approaching 3250 PWM.
        let t10 = bl.tick_detailed(2_138);
        assert!(t10.pwm_changed);
        assert!(!t10.display_event_changed);
        let pwm_2138 = bl.hardware_pwm();
        assert!(
            pwm_2138 > 33 && pwm_2138 < 1_000,
            "expected gentle rise at +10ms, got {pwm_2138}"
        );

        // +17 ms (2145 ms): Guest reacts to Day mode and requests scale=28% @ 250ms (target=1400).
        bl.set_transient_scale(28, 250, 2_145, true);
        let pwm_2145 = bl.hardware_pwm();
        assert!(
            pwm_2145 >= pwm_2138 && pwm_2145 < 1_400,
            "re-targeting to Day 28% must not spike to 3250 (got {pwm_2145})"
        );
        let mut prev = pwm_2145;
        for dt in (10..=250).step_by(10) {
            let _ = bl.tick_detailed(2_145 + dt);
            let cur = bl.hardware_pwm();
            assert!(
                cur >= prev && cur <= 1_400,
                "Day 28% veil transition must climb monotonically without overshoot at +{dt}ms (prev={prev}, cur={cur})"
            );
            prev = cur;
        }
        assert_eq!(bl.hardware_pwm(), 1_400);
        assert!(!bl.has_active_ramp());

        // If Guest never updates scale after Night->Day, ramp still finishes cleanly at 65% (3250) in 250ms.
        let mut bl2 = BacklightController::new(false);
        assert!(bl2.on_can_illumination(true, 0, 100));
        bl2.set_night_trim_step(-2, 100);
        bl2.set_transient_scale(65, 0, 200, true);
        assert_eq!(bl2.hardware_pwm(), 33);
        assert!(bl2.on_can_illumination(false, 100, 1_000));
        assert_eq!(bl2.hardware_pwm(), 33);
        assert!(bl2.has_active_ramp());
        let _ = bl2.tick_detailed(1_000 + ILLUMINATION_VEIL_RAMP_MS);
        assert_eq!(bl2.hardware_pwm(), 3_250);
        assert!(!bl2.has_active_ramp());

        // FMVSS 111: Reverse ALWAYS snaps instantaneously (0 ms) even during active BootVeil scale!
        let mut bl_rev = BacklightController::new(false);
        assert!(bl_rev.on_can_illumination(true, 0, 100));
        bl_rev.set_transient_scale(65, 0, 200, true);
        assert!(bl_rev.set_reverse(true, 300));
        assert!(bl_rev.on_can_illumination(false, 100, 400));
        assert_eq!(bl_rev.hardware_pwm(), 5_000);
        assert!(!bl_rev.has_active_ramp());

        // Normal driving (scale == 100%): Night->Day snaps immediately with zero extra ramp.
        let mut bl_full = BacklightController::new(false);
        assert!(bl_full.on_can_illumination(true, 0, 100));
        assert_eq!(bl_full.hardware_pwm(), 150);
        assert!(bl_full.on_can_illumination(false, 100, 200));
        assert_eq!(bl_full.hardware_pwm(), 5_000);
        assert!(!bl_full.has_active_ramp());
    }
}
