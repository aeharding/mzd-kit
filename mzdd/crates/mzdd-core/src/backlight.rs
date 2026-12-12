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

    fn target_awake_pwm(&self) -> u16 {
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

    pub fn set_night_policy(&mut self, policy: NightModePolicy, now_ms: u64) {
        let was_night = self.effective_night_mode();
        self.policy = policy;
        let is_night = self.effective_night_mode();
        if was_night && !is_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
        } else if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
            self.snap_awake();
        }
    }

    pub fn on_can_illumination(&mut self, night_mode: bool, dimmer_level: u8, now_ms: u64) -> bool {
        let old_night = self.effective_night_mode();
        let old_dimmer = self.dimmer_level;
        self.can_night_mode = night_mode;
        self.dimmer_level = dimmer_level;
        let new_night = self.effective_night_mode();
        if old_night && !new_night && self.screen_off && !self.stealth_dark {
            self.wake("daylight", now_ms);
            return true;
        }
        if old_night != new_night || old_dimmer != dimmer_level {
            if !self.screen_off && (!self.stealth_dark || self.reverse_active) {
                self.snap_awake();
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

    /// Returns `true` while an active smooth ramp requires a ~16 ms reactor tick.
    pub fn is_ramping(&self) -> bool {
        !matches!(self.ramp, RampKind::None)
    }

    /// Advance auto-screen-off timer and smooth 800 ms / 25 ms ramps. Returns `true` if outputs changed.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        let prev = (self.current_pwm, self.current_pct, self.scrim_alpha);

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

        prev != (self.current_pwm, self.current_pct, self.scrim_alpha)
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
}
