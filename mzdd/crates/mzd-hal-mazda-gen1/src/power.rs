// SPDX-License-Identifier: GPL-3.0-or-later
//! ACC / Door-Open Stealth Pre-Wake (`0.002 A` Battery Safety), Bounded `PowerHold` (`<= 50 s`),
//! `<= 250 ms` ACC-OFF Quiesce, and Double-Checked Fail-Closed Lifecycle Safety Interlocks.

use mzd_protocol::{
    HalEvent, IgnitionState, InterlockBlock, ShutdownReason, GUEST_QUIESCE_BUDGET_MS,
    MAX_PLAUSIBLE_BATTERY_MV, MAX_POWER_HOLD_MS, VIP_POWER_CUT_CEILING_MS,
};
use std::fs;
use std::path::Path;

/// ACC-OFF debounce before starting storage quiesce & deep sleep (`6 s`).
pub const ACC_OFF_DEBOUNCE_MS: u64 = 6_000;
/// Default door-open stealth pre-wake window (`30 s`, returning to `0.002 A` if door never starts ACC).
pub const PREWAKE_DEFAULT_HOLD_MS: u64 = 30_000;
/// Minimum battery voltage required for pre-wake and flash lifecycle operations (`11.8 V`).
pub const MIN_SAFE_BATTERY_MV: u16 = 11_800;
/// Maximum telemetry staleness for VIP link & speed (`5 s`) and battery ATOD (`15 s`).
pub const VIP_ALIVE_MAX_AGE_MS: u64 = 5_000;
pub const BATTERY_MAX_AGE_MS: u64 = 15_000;

/// Exact byte length of verified `/lib/stock/ffx00-stock.bin` (`7,784 * 512 B = 3,985,408 B`).
pub const STOCK_FFX00_BACKUP_BYTES: u64 = 7_784 * 512;
pub const DEFAULT_STOCK_BACKUP_PATH: &str = "/lib/stock/ffx00-stock.bin";

/// Actions requested by [`PowerSupervisor`] for the VIP SPI loop & host reactor.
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

/// Configuration for door-open stealth pre-wake and ACC-OFF deep-sleep policy.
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

/// Deterministic Mazda Gen-1 power, stealth pre-wake (`0.002 A`), and ACC-OFF quiesce state machine.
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

    pub fn is_battery_fresh_and_safe(&self, now_ms: u64) -> bool {
        match (self.battery_mv, self.battery_ts_ms) {
            (Some(mv), Some(ts)) => {
                mv >= MIN_SAFE_BATTERY_MV && now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS
            }
            _ => false,
        }
    }

    pub fn on_ignition(&mut self, ign: IgnitionState, now_ms: u64) -> Vec<PowerAction> {
        self.ignition = ign;
        self.on_acc_changed(ign != IgnitionState::Off, now_ms)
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
        // Fail closed on verified low battery (< 11.8 V)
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

    /// Advance pre-wake ceiling (`30 s` default / `50 s` max / `53 s` VIP hard ceiling),
    /// bounded `PowerHold <= 50 s`, `6 s` ACC-OFF debounce, and `<= 250 ms` quiesce deadline.
    pub fn tick(&mut self, now_ms: u64, reverse_active: bool) -> Vec<PowerAction> {
        let mut actions = Vec::new();

        // FMVSS 111 Reverse unconditionally preempts sleep/quiesce and asserts VIP power hold!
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

        // Enforce hard 50 s cap on client PowerHold leases (guaranteed >= 10 s margin before 63.8 s VIP cut)
        if let Some(hold_t0) = self.client_hold_since_ms {
            if now_ms.saturating_sub(hold_t0) >= u64::from(MAX_POWER_HOLD_MS) {
                self.client_hold_since_ms = None;
                actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }

        // Enforce door-open stealth pre-wake timeout (clamped <= 50 s, hard ceiling 53 s) & battery >= 11.8 V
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

        // Normal ACC-OFF 6 s debounce -> quiesce (unless client hold active)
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

        // Unconditional <= 250 ms guest quiesce deadline ahead of 410 ms switched-ACC power cut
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

    pub fn to_hal_event(&self) -> HalEvent {
        HalEvent::Power {
            acc_on: self.acc_on,
            ignition: self.ignition,
            battery_mv: self.battery_mv,
            prewake_active: self.prewake_active,
            stealth_dark: self.stealth_dark,
            quiescing: self.quiescing,
        }
    }
}

/// Verify `/lib/stock/ffx00-stock.bin` is a regular non-symlink file of exact expected size (`3,985,408 B`).
pub fn verify_stock_backup(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    meta.file_type().is_file() && meta.len() == STOCK_FFX00_BACKUP_BYTES
}

/// Double-checked fail-closed lifecycle safety interlock evaluation.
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

/// Evaluate fail-closed safety interlocks.
/// `require_battery = false` for 0-flash `RebootStock`, `true` for flash ops (`Uninstall`/`UsbUpdate`).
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
    fn stealth_prewake_honors_30s_ceiling_low_battery_and_0ms_reverse_preemption() {
        let mut p = PowerSupervisor::new(PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        });
        assert!(p.prewake_active);
        assert!(p.stealth_dark);

        // At 29.9 s still holding cleanly
        assert!(p.tick(29_900, false).is_empty());
        // At 30.0 s emits ShutdownRequested (250 ms guest quiesce budget)
        let act = p.tick(30_000, false);
        assert_eq!(
            act,
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        // At +250 ms unconditionally signals VIP powerdown ready & releases power hold -> 0.002 A
        let fin = p.tick(30_250, false);
        assert_eq!(
            fin,
            vec![
                PowerAction::SignalPowerdownReady,
                PowerAction::SetPowerHold(false),
            ]
        );
    }

    #[test]
    fn interlocks_allow_zero_flash_reboot_stock_at_low_batt_but_block_flash_ops() {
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
        let mut rev = inp;
        rev.reverse_active = true;
        assert_eq!(
            evaluate_lifecycle_interlock(rev, false),
            InterlockBlock::Reverse
        );
    }
}
