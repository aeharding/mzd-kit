// SPDX-License-Identifier: GPL-3.0-or-later
//! ACC / Door-Open Stealth Pre-Wake (`0.002 A` Battery Safety), Bounded `PowerHold` (`<= 50 s`),
//! `<= 250 ms` ACC-OFF Quiesce, Smart Camera Power Policy, `Back + Nav` `5.0 s` Escape Hatch,
//! and Double-Checked Fail-Closed Lifecycle Safety Interlocks.

use mzd_protocol::{
    CarKey, HalEvent, IgnitionState, InterlockBlock, PowerPhase, ShutdownReason,
    BATTERY_FRESH_TTL_MS, ESCAPE_HATCH_HOLD_MS, GUEST_QUIESCE_BUDGET_MS, MAX_PLAUSIBLE_BATTERY_MV,
    MAX_POWER_HOLD_MS, VIP_POWER_CUT_CEILING_MS,
};
use std::fs;
use std::path::Path;

pub const ACC_OFF_DEBOUNCE_MS: u64 = 6_000;
pub const PREWAKE_DEFAULT_HOLD_MS: u64 = 30_000;
pub const MIN_SAFE_BATTERY_MV: u16 = 11_800;
pub const VIP_ALIVE_MAX_AGE_MS: u64 = 5_000;
pub const BATTERY_MAX_AGE_MS: u64 = BATTERY_FRESH_TTL_MS as u64;

/// Exact byte length of verified `/lib/stock/ffx00-stock.bin` (`7,784 * 512 B = 3,985,408 B`).
pub const STOCK_FFX00_BACKUP_BYTES: u64 = 7_784 * 512;
pub const DEFAULT_STOCK_BACKUP_PATH: &str = "/lib/stock/ffx00-stock.bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerAction {
    SetPowerHold(bool),
    EmitShutdown {
        reason: ShutdownReason,
        deadline_ms: u32,
    },
    SignalPowerdownReady,
    SyncStealth {
        stealth_dark: bool,
        stealth_muted: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerConfig {
    pub prewake_enabled: bool,
    pub prewake_timeout_ms: u64,
    pub init_acc_on: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            prewake_enabled: false,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PowerSupervisor {
    cfg: PowerConfig,
    pub acc_on: bool,
    pub ignition: IgnitionState,
    pub battery_mv: Option<u16>,
    pub battery_ts_ms: Option<u64>,
    pub prewake_active: bool,
    pub stealth_dark: bool,
    pub quiescing: bool,
    pub safe_shutdown_seen: bool,
    prewake_since_ms: Option<u64>,
    acc_off_since_ms: Option<u64>,
    client_hold_since_ms: Option<u64>,
    quiesce_started_ms: Option<u64>,
    guest_powerdown_acked: bool,
    powerdown_sent: bool,
    hw_power_hold: bool,
}

impl PowerSupervisor {
    pub fn new(cfg: PowerConfig) -> Self {
        let prewake_boot = cfg.prewake_enabled && !cfg.init_acc_on;
        Self {
            cfg,
            acc_on: cfg.init_acc_on,
            ignition: if cfg.init_acc_on {
                IgnitionState::Acc
            } else {
                IgnitionState::Off
            },
            battery_mv: None,
            battery_ts_ms: None,
            prewake_active: prewake_boot,
            stealth_dark: prewake_boot,
            quiescing: false,
            safe_shutdown_seen: false,
            prewake_since_ms: prewake_boot.then_some(0),
            acc_off_since_ms: (!cfg.init_acc_on && !prewake_boot).then_some(0),
            client_hold_since_ms: None,
            quiesce_started_ms: None,
            guest_powerdown_acked: false,
            powerdown_sent: false,
            hw_power_hold: prewake_boot,
        }
    }

    pub fn on_battery_mv(&mut self, mv: u16, now_ms: u64) -> Option<u16> {
        if mv == 0 || mv > MAX_PLAUSIBLE_BATTERY_MV {
            return None;
        }
        self.battery_mv = Some(mv);
        self.battery_ts_ms = Some(now_ms);
        Some(mv)
    }

    pub fn is_battery_fresh(&self, now_ms: u64) -> bool {
        match (self.battery_mv, self.battery_ts_ms) {
            (Some(_), Some(ts)) => now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS,
            _ => false,
        }
    }

    pub fn is_battery_fresh_and_safe(&self, now_ms: u64) -> bool {
        match (self.battery_mv, self.battery_ts_ms) {
            (Some(mv), Some(ts)) => {
                mv >= MIN_SAFE_BATTERY_MV && now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS
            }
            _ => false,
        }
    }

    pub fn is_power_hold_active(&self) -> bool {
        self.hw_power_hold
    }

    pub fn power_phase(&self) -> PowerPhase {
        if self.powerdown_sent {
            PowerPhase::PoweringDown
        } else if self.quiescing {
            PowerPhase::Quiescing
        } else if self.prewake_active {
            PowerPhase::PreWake
        } else if self.acc_on {
            PowerPhase::Running
        } else if self.client_hold_since_ms.is_some() {
            PowerPhase::PowerHold
        } else if self.acc_off_since_ms.is_some() {
            PowerPhase::AccOffDebounce
        } else {
            PowerPhase::Running
        }
    }

    pub fn on_ignition(&mut self, ign: IgnitionState, now_ms: u64) -> Vec<PowerAction> {
        self.ignition = ign;
        // Never synthesize AccOff from IgnitionState::Off: in Mazda3 ACC-only mode (push-button
        // once: ACC ON, IGN OFF) and bench CMUs without CAN (VIP 0x00e2 = [0x00]), ACC stays ON.
        // Only genuine VIP 0x0041/0x0044 [0x02] or GPIO106 may transition ACC OFF.
        if ign != IgnitionState::Off {
            self.on_acc_changed(true, now_ms)
        } else {
            Vec::new()
        }
    }

    pub fn on_acc_changed(&mut self, on: bool, now_ms: u64) -> Vec<PowerAction> {
        if self.acc_on == on && !(on && self.prewake_active) {
            return Vec::new();
        }
        self.acc_on = on;
        let mut actions = Vec::new();
        if on {
            self.acc_off_since_ms = None;
            self.quiescing = false;
            self.quiesce_started_ms = None;
            self.guest_powerdown_acked = false;
            self.powerdown_sent = false;
            if self.prewake_active || self.stealth_dark {
                self.prewake_active = false;
                self.prewake_since_ms = None;
                self.stealth_dark = false;
                actions.push(PowerAction::SyncStealth {
                    stealth_dark: false,
                    stealth_muted: false,
                });
            }
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
        } else {
            self.ignition = IgnitionState::Off;
            self.acc_off_since_ms.get_or_insert(now_ms);
        }
        actions
    }

    pub fn on_door_unlock(&mut self, now_ms: u64) -> Vec<PowerAction> {
        if self.acc_on || !self.cfg.prewake_enabled {
            return Vec::new();
        }
        if let Some(mv) = self.battery_mv {
            if mv < MIN_SAFE_BATTERY_MV {
                return Vec::new();
            }
        }
        self.prewake_active = true;
        self.stealth_dark = true;
        self.prewake_since_ms = Some(now_ms);
        self.quiescing = false;
        self.quiesce_started_ms = None;
        self.powerdown_sent = false;
        let mut actions = vec![PowerAction::SyncStealth {
            stealth_dark: true,
            stealth_muted: true,
        }];
        if !self.hw_power_hold {
            self.hw_power_hold = true;
            actions.push(PowerAction::SetPowerHold(true));
        }
        actions
    }

    pub fn on_safe_shutdown(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.safe_shutdown_seen = true;
        self.begin_quiesce(ShutdownReason::LowVoltage, now_ms)
    }

    pub fn set_client_power_hold(&mut self, hold: bool, now_ms: u64) -> Vec<PowerAction> {
        let mut actions = Vec::new();
        if hold {
            self.client_hold_since_ms.get_or_insert(now_ms);
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
        } else {
            self.client_hold_since_ms = None;
            if !self.acc_on && !self.prewake_active && self.hw_power_hold {
                self.hw_power_hold = false;
                actions.push(PowerAction::SetPowerHold(false));
            }
        }
        actions
    }

    pub fn on_guest_powerdown_ready(&mut self) -> Vec<PowerAction> {
        self.guest_powerdown_acked = true;
        if self.quiescing && !self.powerdown_sent {
            self.finish_powerdown()
        } else {
            Vec::new()
        }
    }

    fn begin_quiesce(&mut self, reason: ShutdownReason, now_ms: u64) -> Vec<PowerAction> {
        if self.quiescing {
            return Vec::new();
        }
        self.quiescing = true;
        self.prewake_active = false;
        self.quiesce_started_ms = Some(now_ms);
        self.guest_powerdown_acked = false;
        vec![PowerAction::EmitShutdown {
            reason,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    }

    fn finish_powerdown(&mut self) -> Vec<PowerAction> {
        self.powerdown_sent = true;
        self.client_hold_since_ms = None;
        let mut actions = vec![PowerAction::SignalPowerdownReady];
        if self.hw_power_hold {
            self.hw_power_hold = false;
            actions.push(PowerAction::SetPowerHold(false));
        }
        actions
    }

    pub fn tick(&mut self, now_ms: u64, reverse_active: bool) -> Vec<PowerAction> {
        let mut actions = Vec::new();

        if reverse_active {
            self.acc_off_since_ms = None;
            self.quiescing = false;
            self.quiesce_started_ms = None;
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
            return actions;
        }

        if let Some(hold_t0) = self.client_hold_since_ms {
            if now_ms.saturating_sub(hold_t0) >= u64::from(MAX_POWER_HOLD_MS) {
                self.client_hold_since_ms = None;
                actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }

        if self.prewake_active && !self.acc_on {
            let cap = self
                .cfg
                .prewake_timeout_ms
                .min(u64::from(MAX_POWER_HOLD_MS))
                .min(u64::from(VIP_POWER_CUT_CEILING_MS));
            let low_batt = self.battery_mv.is_some_and(|mv| mv < MIN_SAFE_BATTERY_MV);
            let expired = self
                .prewake_since_ms
                .is_some_and(|t0| now_ms.saturating_sub(t0) >= cap);
            if low_batt || expired {
                let reason = if low_batt {
                    ShutdownReason::LowVoltage
                } else {
                    ShutdownReason::AccOff
                };
                actions.extend(self.begin_quiesce(reason, now_ms));
            }
        }

        if !self.acc_on
            && !self.prewake_active
            && self.client_hold_since_ms.is_none()
            && !self.quiescing
        {
            if let Some(off_t0) = self.acc_off_since_ms {
                if now_ms.saturating_sub(off_t0) >= ACC_OFF_DEBOUNCE_MS {
                    actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
                }
            }
        }

        if self.quiescing && !self.powerdown_sent {
            let timed_out = self
                .quiesce_started_ms
                .is_some_and(|t0| now_ms.saturating_sub(t0) >= u64::from(GUEST_QUIESCE_BUDGET_MS));
            if self.guest_powerdown_acked || timed_out {
                actions.extend(self.finish_powerdown());
            }
        }

        actions
    }

    pub fn to_hal_event(&self, now_ms: u64) -> HalEvent {
        HalEvent::Power {
            acc_on: self.acc_on,
            ignition: self.ignition,
            battery_mv: self.battery_mv,
            prewake_active: self.prewake_active,
            stealth_dark: self.stealth_dark,
            quiescing: self.quiescing,
            power_hold_active: self.is_power_hold_active(),
            battery_fresh: self.is_battery_fresh(now_ms),
            power_phase: self.power_phase(),
        }
    }
}

/// Smart camera power keep-warm policy (auto-managed in Layer 1).
#[derive(Debug, Default, Clone)]
pub struct CameraPowerPolicy {
    last_enabled: Option<bool>,
    high_speed_since_ms: Option<u64>,
    last_reverse_exit_ms: Option<u64>,
    was_reverse: bool,
}

impl CameraPowerPolicy {
    pub const COOLDOWN_MS: u64 = 30_000;
    pub const HIGH_SPEED_OFF_HOLD_MS: u64 = 10_000;
    pub const SPEED_OFF_THRESHOLD_X10: u16 = 200; // 20.0 km/h
    pub const SPEED_ON_THRESHOLD_X10: u16 = 150; // 15.0 km/h

    pub fn evaluate(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
        powerdown_or_sleep: bool,
        camera_detected: bool,
        speed_kph_x10: u16,
    ) -> Option<bool> {
        if self.was_reverse && !reverse_active {
            self.last_reverse_exit_ms = Some(now_ms);
        }
        self.was_reverse = reverse_active;

        let desired = if reverse_active {
            self.high_speed_since_ms = None;
            true
        } else if powerdown_or_sleep {
            self.high_speed_since_ms = None;
            false
        } else {
            let in_boot_window = now_ms < Self::COOLDOWN_MS;
            let in_post_rev = self
                .last_reverse_exit_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < Self::COOLDOWN_MS);
            if in_boot_window || in_post_rev {
                self.high_speed_since_ms = None;
                true
            } else if !camera_detected {
                false
            } else if speed_kph_x10 >= Self::SPEED_OFF_THRESHOLD_X10 {
                let start = *self.high_speed_since_ms.get_or_insert(now_ms);
                now_ms.saturating_sub(start) < Self::HIGH_SPEED_OFF_HOLD_MS
            } else if speed_kph_x10 <= Self::SPEED_ON_THRESHOLD_X10 {
                self.high_speed_since_ms = None;
                true
            } else {
                self.last_enabled.unwrap_or(true)
            }
        };

        if self.last_enabled != Some(desired) {
            self.last_enabled = Some(desired);
            Some(desired)
        } else {
            None
        }
    }
}

/// Always-resident hardware escape hatch (`Back + Nav` held `5.0 s`), fail-closed in Reverse/motion.
#[derive(Debug, Default, Clone)]
pub struct EscapeHatchDetector {
    back_held: bool,
    nav_held: bool,
    combo_since_ms: Option<u64>,
    triggered: bool,
}

impl EscapeHatchDetector {
    pub fn on_key(&mut self, key: CarKey, pressed: bool, now_ms: u64) {
        match key {
            CarKey::Back => self.back_held = pressed,
            CarKey::Nav => self.nav_held = pressed,
            _ => return,
        }
        if self.back_held && self.nav_held {
            self.combo_since_ms.get_or_insert(now_ms);
        } else {
            self.combo_since_ms = None;
            self.triggered = false;
        }
    }

    pub fn check_trigger(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
        acc_on: bool,
        speed_kph_x10: u16,
    ) -> bool {
        if self.triggered || reverse_active || !acc_on || speed_kph_x10 > 0 {
            return false;
        }
        if let Some(start) = self.combo_since_ms {
            if now_ms.saturating_sub(start) >= u64::from(ESCAPE_HATCH_HOLD_MS) {
                self.triggered = true;
                return true;
            }
        }
        false
    }
}

/// Verify `/lib/stock/ffx00-stock.bin` is a regular non-symlink file of exact size (`3,985,408 B`).
pub fn verify_stock_backup(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_file() && meta.len() == STOCK_FFX00_BACKUP_BYTES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterlockInputs {
    pub reverse_active: bool,
    pub acc_on: bool,
    pub safe_shutdown_seen: bool,
    pub vip_alive: bool,
    pub speed_kph_x10: u16,
    pub battery_safe: bool,
    pub stock_backup_ok: bool,
}

pub const fn evaluate_lifecycle_interlock(
    inp: InterlockInputs,
    require_battery: bool,
) -> InterlockBlock {
    if inp.reverse_active {
        return InterlockBlock::Reverse;
    }
    if !inp.acc_on || inp.safe_shutdown_seen {
        return InterlockBlock::AccOff;
    }
    if !inp.vip_alive {
        return InterlockBlock::StaleVip;
    }
    if inp.speed_kph_x10 > 0 {
        return InterlockBlock::NotParked;
    }
    if require_battery && !inp.battery_safe {
        return InterlockBlock::LowBattery;
    }
    if !inp.stock_backup_ok {
        return InterlockBlock::UnverifiedBackup;
    }
    InterlockBlock::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stealth_prewake_honors_30s_ceiling_and_quiesce_deadline() {
        let mut p = PowerSupervisor::new(PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        });
        assert!(p.prewake_active);
        assert!(p.stealth_dark);
        assert!(p.tick(29_900, false).is_empty());
        assert_eq!(
            p.tick(30_000, false),
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        assert_eq!(
            p.tick(30_250, false),
            vec![
                PowerAction::SignalPowerdownReady,
                PowerAction::SetPowerHold(false),
            ]
        );
    }

    #[test]
    fn interlocks_and_escape_hatch_and_camera_power_policy() {
        let inp = InterlockInputs {
            reverse_active: false,
            acc_on: true,
            safe_shutdown_seen: false,
            vip_alive: true,
            speed_kph_x10: 0,
            battery_safe: false,
            stock_backup_ok: true,
        };
        assert_eq!(
            evaluate_lifecycle_interlock(inp, false),
            InterlockBlock::None
        );
        assert_eq!(
            evaluate_lifecycle_interlock(inp, true),
            InterlockBlock::LowBattery
        );

        let mut esc = EscapeHatchDetector::default();
        esc.on_key(CarKey::Back, true, 1_000);
        esc.on_key(CarKey::Nav, true, 1_050);
        assert!(!esc.check_trigger(6_049, false, true, 0));
        assert!(!esc.check_trigger(6_500, true, true, 0));
        assert!(!esc.check_trigger(6_500, false, true, 10));
        assert!(esc.check_trigger(6_500, false, true, 0));

        let mut cam = CameraPowerPolicy::default();
        assert_eq!(cam.evaluate(0, false, false, true, 0), Some(true));
        assert_eq!(cam.evaluate(35_000, false, false, true, 250), None);
        assert_eq!(cam.evaluate(45_000, false, false, true, 250), Some(false));
        assert_eq!(cam.evaluate(46_000, false, false, true, 100), Some(true));
        assert_eq!(cam.evaluate(47_000, false, true, true, 0), Some(false));
        assert_eq!(cam.evaluate(47_100, true, true, false, 0), Some(true));
    }

    #[test]
    fn acc_only_mode_stays_awake_on_ignition_off_and_genuine_acc_off_still_shuts_down() {
        let mut p = PowerSupervisor::new(PowerConfig {
            prewake_enabled: false,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        });
        assert!(p.acc_on);

        // ACC-only mode / bench CMU (VIP 0x00e2 = [0x00]): IgnitionState::Off MUST NOT start AccOff!
        assert!(p.on_ignition(IgnitionState::Off, 1_000).is_empty());
        assert!(p.acc_on);
        assert_eq!(p.ignition, IgnitionState::Off);
        assert!(!p.quiescing);
        assert!(p.tick(15_000, false).is_empty());

        // Genuine VIP 0x0041/0x0044 [0x02] AccChanged(false) MUST still trigger AccOff after 6 s debounce.
        assert!(p.on_acc_changed(false, 20_000).is_empty());
        assert!(!p.acc_on);
        assert!(p.tick(25_999, false).is_empty());
        assert_eq!(
            p.tick(26_000, false),
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        assert!(p.quiescing);

        // Non-Off ignition cancels AccOff and wakes ACC back ON.
        let wake = p.on_ignition(IgnitionState::Run, 26_100);
        assert!(p.acc_on);
        assert_eq!(p.ignition, IgnitionState::Run);
        assert!(!p.quiescing);
        assert!(wake.contains(&PowerAction::SetPowerHold(true)));
    }
}
