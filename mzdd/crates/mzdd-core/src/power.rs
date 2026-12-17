// SPDX-License-Identifier: GPL-3.0-or-later
//! ACC / Door-Open Stealth Pre-Wake (`0.002 A` Battery Safety), Bounded `PowerHold` (`<= 50 s`),
//! `<= 250 ms` ACC-OFF Quiesce, Smart Camera Power Policy, Early-Boot `Hold Back` Trigger,
//! and Double-Checked Fail-Closed Lifecycle Safety Interlocks.

use mzd_protocol::{
    CarKey, HalEvent, IgnitionState, InterlockBlock, ShutdownReason, BATTERY_FRESH_TTL_MS,
    GUEST_QUIESCE_BUDGET_MS, MAX_PLAUSIBLE_BATTERY_MV, MAX_POWER_HOLD_MS,
    UNCALIBRATED_POWER_HOLD_MS as PROTO_UNCALIBRATED_POWER_HOLD_MS, VIP_POWER_CUT_CEILING_MS,
};
pub use mzd_protocol::{
    PowerPhase, CRITICAL_BATTERY_MV, LOW_BATTERY_CUTOFF_MV, LOW_BATTERY_HYSTERESIS_MV,
    MIN_PLAUSIBLE_BATTERY_MV, MIN_SAFE_BATTERY_MV,
};
use std::fs;
use std::path::Path;

pub const ACC_OFF_DEBOUNCE_MS: u64 = 500;
/// Default Door-Open Stealth Pre-Wake hold (`45 s`): comfortably covers slow entry/loading while
/// staying strictly inside `MAX_POWER_HOLD_MS` (`50 s`) and Mazda Gen-1's `53 s` VIP hardware
/// power-cut ceiling so the `<= 250 ms` clean RO `p4` quiesce + `PowerdownReady` always completes.
pub const PREWAKE_DEFAULT_HOLD_MS: u64 = 45_000;
/// Consecutive identical `5 ms` `GPIO106` (`DI_ACC_SENSE`) samples (`15 ms`) required before
/// emitting an ACC edge to the core engine (rejects contact bounce / EMI glitches).
pub const GPIO106_DEBOUNCE_SAMPLES: u8 = 3;
/// Consecutive samples `< LOW_BATTERY_CUTOFF_MV` required before ending ACC-OFF power hold.
pub const LOW_BATTERY_DEBOUNCE_SAMPLES: u8 = 2;
/// Conservative ACC-OFF power-hold ceiling (`45 s`) when calibrated ATOD telemetry has not been
/// observed (strictly inside Mazda Gen-1's `53 s` VIP hardware power-cut ceiling).
pub const UNCALIBRATED_POWER_HOLD_MS: u64 = PROTO_UNCALIBRATED_POWER_HOLD_MS as u64;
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

/// Portable edge-triggered `GPIO106` (`DI_ACC_SENSE`, `GPIO4_IO10`, active-low) glitch debouncer.
///
/// Mazda Connect Gen-1 hardware polarity:
/// - Raw sysfs `0` (`lo`) -> `ACC ON` (`true`)
/// - Raw sysfs `1` (`hi`) -> `ACC OFF` (`false`)
///
/// Requires [`GPIO106_DEBOUNCE_SAMPLES`] (`3` consecutive `5 ms` samples = `15 ms`) of a changed
/// state before emitting `Some(acc_on)`. Emits strictly on confirmed edges so steady bench CMUs
/// (`raw == 0` continuously) emit zero spurious edges.
/// Transient sysfs read errors (`Err(())`) hold the last confirmed state and reset any pending
/// transition streak (fail-safe: never triggers a false ACC-OFF shutdown on a sysfs glitch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccGpioDebouncer {
    confirmed_acc_on: bool,
    pending_streak: u8,
}

impl AccGpioDebouncer {
    pub const fn new(init_acc_on: bool) -> Self {
        Self {
            confirmed_acc_on: init_acc_on,
            pending_streak: 0,
        }
    }

    #[inline]
    pub const fn confirmed_acc_on(&self) -> bool {
        self.confirmed_acc_on
    }

    /// Feed one raw active-low `GPIO106` reading (`Ok(true)` = raw high = ACC OFF;
    /// `Ok(false)` = raw low = ACC ON; `Err(())` = sysfs fault).
    /// Returns `Some(new_acc_on)` strictly on a confirmed edge.
    #[inline]
    pub fn sample_raw_high(&mut self, reading: Result<bool, ()>) -> Option<bool> {
        let Ok(raw_high) = reading else {
            self.pending_streak = 0;
            return None;
        };
        let acc_on = !raw_high;
        if acc_on == self.confirmed_acc_on {
            self.pending_streak = 0;
            return None;
        }
        self.pending_streak = self.pending_streak.saturating_add(1);
        if self.pending_streak >= GPIO106_DEBOUNCE_SAMPLES {
            self.confirmed_acc_on = acc_on;
            self.pending_streak = 0;
            return Some(acc_on);
        }
        None
    }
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
    /// Authoritative hardware `GPIO106` (`DI_ACC_SENSE`) state once observed (`Some(false)` when
    /// booted with `init_acc_on == false` such as Door-Open Stealth Pre-Wake, or updated by
    /// `on_gpio106_acc`). When `Some(false)`, lagging 1 Hz CAN ignition telemetry (`0x0118[9]` /
    /// `0x00E2`) MUST NEVER re-assert `acc_on = true`, clear `stealth_dark`, or cancel `AccOff`.
    gpio106_acc: Option<bool>,
    pub ignition: IgnitionState,
    pub battery_mv: Option<u16>,
    pub battery_ts_ms: Option<u64>,
    battery_seen_calibrated: bool,
    low_voltage_streak: u8,
    pub prewake_active: bool,
    pub stealth_dark: bool,
    pub quiescing: bool,
    quiesce_reason: Option<ShutdownReason>,
    pub safe_shutdown_seen: bool,
    deferred_shutdown_reason: Option<ShutdownReason>,
    prewake_since_ms: Option<u64>,
    acc_off_since_ms: Option<u64>,
    client_hold_requested: bool,
    post_drive_hold_since_ms: Option<u64>,
    post_drive_hold_battery_anchor_ms: Option<u64>,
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
            gpio106_acc: (!cfg.init_acc_on).then_some(false),
            ignition: if cfg.init_acc_on {
                IgnitionState::Acc
            } else {
                IgnitionState::Off
            },
            battery_mv: None,
            battery_ts_ms: None,
            battery_seen_calibrated: false,
            low_voltage_streak: 0,
            prewake_active: prewake_boot,
            stealth_dark: prewake_boot,
            quiescing: false,
            quiesce_reason: None,
            safe_shutdown_seen: false,
            deferred_shutdown_reason: None,
            prewake_since_ms: prewake_boot.then_some(0),
            acc_off_since_ms: (!cfg.init_acc_on && !prewake_boot).then_some(0),
            client_hold_requested: false,
            post_drive_hold_since_ms: None,
            post_drive_hold_battery_anchor_ms: None,
            quiesce_started_ms: None,
            guest_powerdown_acked: false,
            powerdown_sent: false,
            hw_power_hold: prewake_boot || cfg.init_acc_on,
        }
    }

    pub fn power_phase(&self) -> PowerPhase {
        if self.powerdown_sent {
            PowerPhase::PoweringDown
        } else if self.quiescing {
            PowerPhase::Quiescing
        } else if self.acc_on {
            PowerPhase::Running
        } else if self.prewake_active {
            PowerPhase::PreWake
        } else if self.client_hold_requested && self.post_drive_hold_since_ms.is_some() {
            PowerPhase::PowerHold
        } else {
            PowerPhase::AccOffDebounce
        }
    }

    pub fn is_power_hold_active(&self) -> bool {
        self.hw_power_hold
    }

    pub fn is_post_drive_hold_active(&self) -> bool {
        self.client_hold_requested && !self.acc_on && self.post_drive_hold_since_ms.is_some()
    }

    pub fn is_battery_fresh(&self, now_ms: u64) -> bool {
        match (self.battery_mv, self.battery_ts_ms) {
            (Some(_), Some(ts)) => now_ms.saturating_sub(ts) <= BATTERY_MAX_AGE_MS,
            _ => false,
        }
    }

    pub fn is_battery_calibrated(&self) -> bool {
        self.battery_seen_calibrated
    }

    pub fn low_voltage_streak(&self) -> u8 {
        self.low_voltage_streak
    }

    pub fn has_deferred_shutdown(&self) -> bool {
        self.deferred_shutdown_reason.is_some()
    }

    pub fn hw_power_hold(&self) -> bool {
        self.hw_power_hold
    }

    pub fn on_battery_mv(&mut self, mv: u16, now_ms: u64) -> Option<u16> {
        let (accepted, _) = self.on_battery_sample(mv, now_ms, false);
        accepted
    }

    /// Ingest a calibrated 12 V rail sample (`mV`), enforcing fail-closed plausibility bounds
    /// (`5_000..=20_000 mV`) and ACC-OFF battery protection:
    /// - Implausible samples (`< 5 V` or `> 20 V`, e.g. CAN SNA `0xFFFF`) are rejected fail-closed
    ///   and NEVER refresh `battery_ts_ms` or reset `low_voltage_streak`.
    /// - Single-sample critical cutoff (`<= 11_500 mV`) immediately ends ACC-OFF hold/quiesce
    ///   (deferred if hardware Reverse is active).
    /// - Sustained low-voltage cutoff (`< 11_900 mV` across 2 consecutive samples with `+150 mV`
    ///   recovery hysteresis `>= 12_050 mV`) cleanly ends ACC-OFF `CmdPowerHold`.
    pub fn on_battery_sample(
        &mut self,
        mv: u16,
        now_ms: u64,
        reverse_active: bool,
    ) -> (Option<u16>, Vec<PowerAction>) {
        if !(MIN_PLAUSIBLE_BATTERY_MV..=MAX_PLAUSIBLE_BATTERY_MV).contains(&mv) {
            return (None, Vec::new());
        }
        self.battery_mv = Some(mv);
        self.battery_ts_ms = Some(now_ms);
        self.battery_seen_calibrated = true;

        if self.acc_on {
            self.low_voltage_streak = 0;
            return (Some(mv), Vec::new());
        }

        let mut actions = Vec::new();
        if mv <= CRITICAL_BATTERY_MV {
            if reverse_active {
                self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            } else if self.quiescing && !self.powerdown_sent {
                // Already quiescing when rail hits critical <= 11.5 V: yield power hold immediately.
                actions.extend(self.finish_powerdown());
            } else if !self.powerdown_sent {
                self.release_client_hold_state();
                actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
            }
            return (Some(mv), actions);
        }

        if self.is_post_drive_hold_active()
            && !reverse_active
            && !self.quiescing
            && !self.powerdown_sent
        {
            if mv < LOW_BATTERY_CUTOFF_MV {
                self.low_voltage_streak = self.low_voltage_streak.saturating_add(1);
                if self.low_voltage_streak >= LOW_BATTERY_DEBOUNCE_SAMPLES {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                }
            } else if mv >= LOW_BATTERY_CUTOFF_MV.saturating_add(LOW_BATTERY_HYSTERESIS_MV) {
                self.low_voltage_streak = 0;
            }
        }

        (Some(mv), actions)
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
        // Hardware `GPIO106` (`DI_ACC_SENSE`) and VIP `0x00E1` (`MSG_SAFE_SHUTDOWN`) are
        // authoritative over periodic 1 Hz CAN ignition frames (`0x0118[9]` / `0x00E2`):
        // - Whenever `GPIO106` is known OFF (after a debounced `on_gpio106_acc(false)` edge or
        //   during Door-Open Stealth Pre-Wake with `init_acc_on == false`), lagging 1 Hz CAN
        //   ignition frames (`0x0118[9] = 2|4|5|6` or `0x00E2 = 1`) MUST NEVER cancel
        //   `AccOffDebounce`, clear `stealth_dark`, or re-assert `acc_on = true`!
        // - Once VIP `0x00E1` `SafeShutdown` (`safe_shutdown_seen`) or final `powerdown_sent`
        //   has triggered, lagging periodic CAN ignition frames MUST NEVER cancel shutdown!
        if self.gpio106_acc == Some(false) || self.safe_shutdown_seen || self.powerdown_sent {
            return Vec::new();
        }
        self.ignition = ign;
        // Never synthesize AccOff from IgnitionState::Off: in Mazda3 ACC-only mode (push-button
        // once: ACC ON, IGN OFF) and bench CMUs without CAN (VIP 0x00e2 = [0x00]), ACC stays ON.
        // Only hardware `GPIO106` (`DI_ACC_SENSE`) or VIP `0x00E1` (`SafeShutdown`) transitions ACC OFF.
        if ign != IgnitionState::Off {
            self.on_acc_changed(true, now_ms)
        } else {
            Vec::new()
        }
    }

    /// Apply an authoritative debounced edge from hardware `GPIO106` (`DI_ACC_SENSE`).
    pub fn on_gpio106_acc(
        &mut self,
        on: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        self.gpio106_acc = Some(on);
        self.on_acc_changed_with_reverse(on, now_ms, reverse_active)
    }

    pub fn on_acc_changed(&mut self, on: bool, now_ms: u64) -> Vec<PowerAction> {
        self.on_acc_changed_with_reverse(on, now_ms, false)
    }

    pub fn on_acc_changed_with_reverse(
        &mut self,
        on: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        if self.acc_on == on
            && !(on && (self.prewake_active || self.stealth_dark || self.quiescing))
        {
            return Vec::new();
        }
        let was_acc_on = self.acc_on;
        let was_quiescing = self.quiescing;
        self.acc_on = on;
        let mut actions = Vec::new();
        if on {
            self.acc_off_since_ms = None;
            self.post_drive_hold_since_ms = None;
            self.post_drive_hold_battery_anchor_ms = None;
            self.low_voltage_streak = 0;
            self.deferred_shutdown_reason = None;
            self.safe_shutdown_seen = false;
            self.quiescing = false;
            self.quiesce_reason = None;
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
            if !self.hw_power_hold || !was_acc_on || was_quiescing {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
        } else {
            self.ignition = IgnitionState::Off;
            self.acc_off_since_ms.get_or_insert(now_ms);
            self.low_voltage_streak = 0;
            if self.is_battery_fresh(now_ms)
                && self.battery_mv.is_some_and(|mv| mv <= CRITICAL_BATTERY_MV)
            {
                if reverse_active {
                    self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                } else {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                }
            } else if self.client_hold_requested && !reverse_active {
                self.post_drive_hold_since_ms.get_or_insert(now_ms);
                self.post_drive_hold_battery_anchor_ms.get_or_insert(now_ms);
                if !self.hw_power_hold {
                    self.hw_power_hold = true;
                    actions.push(PowerAction::SetPowerHold(true));
                }
            }
        }
        actions
    }

    pub fn on_door_unlock(&mut self, now_ms: u64) -> Vec<PowerAction> {
        if self.acc_on || !self.cfg.prewake_enabled {
            return Vec::new();
        }
        if let Some(mv) = self.battery_mv {
            if mv < LOW_BATTERY_CUTOFF_MV {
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
        self.on_safe_shutdown_with_reverse(now_ms, false)
    }

    /// Handle VIP `MSG_SAFE_SHUTDOWN` (`0x00e1`). Inhibited while Reverse is engaged (deferred
    /// until Reverse exits, and cancelled if ACC returns ON before Reverse disengages).
    pub fn on_safe_shutdown_with_reverse(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        self.safe_shutdown_seen = true;
        if reverse_active {
            self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                return vec![PowerAction::SetPowerHold(true)];
            }
            return Vec::new();
        }
        self.release_client_hold_state();
        self.begin_quiesce(ShutdownReason::LowVoltage, now_ms)
    }

    pub fn set_client_power_hold(&mut self, hold: bool, now_ms: u64) -> Vec<PowerAction> {
        self.set_client_power_hold_checked(hold, now_ms, false)
            .unwrap_or_default()
    }

    /// Assert or release Guest `CmdPowerHold`.
    /// - Releasing power hold while Reverse is engaged fails closed with `InhibitedByReverse`.
    /// - Asserting `hold = true` while `acc_on == true` arms post-drive hold without starting
    ///   the ACC-OFF timer until ACC actually transitions OFF.
    /// - Releasing `hold = false` while `!acc_on` initiates clean quiesce (`EmitShutdown` ->
    ///   `PowerdownReady`) instead of dropping `hw_power_hold` before storage flush.
    pub fn set_client_power_hold_checked(
        &mut self,
        hold: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, mzd_protocol::AckStatus> {
        if !hold && reverse_active {
            return Err(mzd_protocol::AckStatus::InhibitedByReverse);
        }
        let mut actions = Vec::new();
        if hold {
            self.client_hold_requested = true;
            if !self.acc_on && !reverse_active && !self.quiescing && !self.powerdown_sent {
                if self.is_battery_fresh(now_ms)
                    && self.battery_mv.is_some_and(|mv| mv <= CRITICAL_BATTERY_MV)
                {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                    return Ok(actions);
                }
                self.post_drive_hold_since_ms.get_or_insert(now_ms);
                self.post_drive_hold_battery_anchor_ms.get_or_insert(now_ms);
            }
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
        } else {
            let was_holding_post_drive = self.is_post_drive_hold_active();
            self.release_client_hold_state();
            if !self.acc_on && !self.prewake_active && !self.quiescing && !self.powerdown_sent {
                let debounce_elapsed = self
                    .acc_off_since_ms
                    .is_some_and(|t0| now_ms.saturating_sub(t0) >= ACC_OFF_DEBOUNCE_MS);
                if was_holding_post_drive || debounce_elapsed {
                    actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
                }
            }
        }
        Ok(actions)
    }

    pub fn on_guest_powerdown_ready(&mut self) -> Vec<PowerAction> {
        self.on_guest_powerdown_ready_checked(false)
            .unwrap_or_default()
    }

    /// Guest confirmed `$MZD_GUEST_DIR` flush complete (`CmdPowerdownReady`).
    /// Fails closed with `InhibitedByReverse` if Reverse is active.
    pub fn on_guest_powerdown_ready_checked(
        &mut self,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, mzd_protocol::AckStatus> {
        if reverse_active {
            return Err(mzd_protocol::AckStatus::InhibitedByReverse);
        }
        self.guest_powerdown_acked = true;
        if self.quiescing && !self.powerdown_sent {
            Ok(self.finish_powerdown())
        } else {
            Ok(Vec::new())
        }
    }

    /// Synchronize power safety state on hardware Reverse engage / release transitions.
    pub fn on_reverse_changed(&mut self, engaged: bool, now_ms: u64) -> Vec<PowerAction> {
        let mut actions = Vec::new();
        if engaged {
            if self.quiescing && !self.powerdown_sent {
                let reason = self.quiesce_reason.unwrap_or(if self.safe_shutdown_seen {
                    ShutdownReason::LowVoltage
                } else {
                    ShutdownReason::AccOff
                });
                self.deferred_shutdown_reason.get_or_insert(reason);
                self.quiescing = false;
                self.quiesce_reason = None;
                self.quiesce_started_ms = None;
                self.guest_powerdown_acked = false;
            }
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
        } else if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(reason, now_ms));
        } else if self.acc_on {
            // Normal driving resumes cleanly after Reverse exit.
        } else if self.client_hold_requested && !self.quiescing && !self.powerdown_sent {
            self.post_drive_hold_since_ms.get_or_insert(now_ms);
            self.post_drive_hold_battery_anchor_ms.get_or_insert(now_ms);
        } else if !self.prewake_active && !self.quiescing && !self.powerdown_sent {
            self.acc_off_since_ms.get_or_insert(now_ms);
        }
        actions
    }

    fn release_client_hold_state(&mut self) {
        self.client_hold_requested = false;
        self.post_drive_hold_since_ms = None;
        self.post_drive_hold_battery_anchor_ms = None;
        self.low_voltage_streak = 0;
    }

    fn begin_quiesce(&mut self, reason: ShutdownReason, now_ms: u64) -> Vec<PowerAction> {
        if self.quiescing || self.powerdown_sent {
            return Vec::new();
        }
        self.quiescing = true;
        self.quiesce_reason = Some(reason);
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
        self.quiesce_reason = None;
        self.release_client_hold_state();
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
            if self.quiescing && !self.powerdown_sent {
                let reason = self.quiesce_reason.unwrap_or(if self.safe_shutdown_seen {
                    ShutdownReason::LowVoltage
                } else {
                    ShutdownReason::AccOff
                });
                self.deferred_shutdown_reason.get_or_insert(reason);
                self.quiescing = false;
                self.quiesce_reason = None;
                self.quiesce_started_ms = None;
                self.guest_powerdown_acked = false;
            }
            if !self.hw_power_hold {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
            return actions;
        }

        if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(reason, now_ms));
        }

        // Bounded ACC-OFF post-drive power hold (ONLY while !acc_on — never fires while driving!)
        if !self.acc_on && self.client_hold_requested && !self.quiescing && !self.powerdown_sent {
            let hold_t0 = *self.post_drive_hold_since_ms.get_or_insert(now_ms);
            let anchor_ms = *self
                .post_drive_hold_battery_anchor_ms
                .get_or_insert(hold_t0);
            let cap = if self.battery_seen_calibrated {
                u64::from(MAX_POWER_HOLD_MS)
            } else {
                UNCALIBRATED_POWER_HOLD_MS
            }
            .min(u64::from(VIP_POWER_CUT_CEILING_MS));
            if now_ms.saturating_sub(hold_t0) >= cap {
                self.release_client_hold_state();
                actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            } else if self.battery_seen_calibrated {
                let last_atod = self.battery_ts_ms.unwrap_or(0).max(anchor_ms);
                if now_ms.saturating_sub(last_atod) >= BATTERY_MAX_AGE_MS {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                }
            }
        }

        if self.prewake_active && !self.acc_on {
            let cap = self
                .cfg
                .prewake_timeout_ms
                .min(u64::from(MAX_POWER_HOLD_MS))
                .min(u64::from(VIP_POWER_CUT_CEILING_MS));
            let low_batt = self.battery_mv.is_some_and(|mv| mv < LOW_BATTERY_CUTOFF_MV);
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
            && !self.client_hold_requested
            && !self.quiescing
            && !self.powerdown_sent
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

/// Early-boot window (`4.0 s`) during which a fresh `Back` (`0x00b3`/`0x009b`) press can start a
/// hold to enter `/bin/mzd-boot menu` (`0 ms` idle overhead when `Back` is not pressed).
///
/// Renesas VIP SPI switch frames are strictly RX edge-only (VIP does not replay buttons held across
/// reset after `0x0002`/`0x0160`), so the window stays open long enough for a driver to press and
/// hold `Back` as the screen wakes, then permanently disarms.
pub const EARLY_BOOT_BACK_WINDOW_MS: u64 = 4_000;

/// Continuous `Back` hold duration (`1.2 s`) required during the early-boot window so brief
/// accidental taps never jump out of the Guest OS while a deliberate press-and-hold always enters
/// `mzd-boot menu` reliably (even when Fast-Boot reaches `CmdGuestReady` in `< 2 s`).
pub const EARLY_BOOT_BACK_HOLD_MS: u64 = 1_200;

/// Zero-overhead early-boot `Hold Back while booting` handoff detector.
///
/// Replaces the retired runtime `Back + Nav` 5 s hold escape hatch with the single universal
/// `Hold Back while booting` shortcut:
/// - When `/init` already ran `mzd-boot menu` (`/run/mzd-boot/menu-ran`), construct with
///   `already_ran = true` so `mzdd` never double-invokes the boot menu.
/// - On normal Fast-Boot (`Back` not held), adds `0 ms` overhead and permanently disarms once
///   `EARLY_BOOT_BACK_WINDOW_MS` (`4.0 s`) elapses with no active hold.
/// - A deliberate `Back` (`0x00b3`/`0x009b`) press started within `4.0 s` and held continuously
///   for `EARLY_BOOT_BACK_HOLD_MS` (`1.2 s`) fires once (`request_boot_menu = true`) and disarms.
/// - Fail-closed in Reverse or while moving (`speed_kph_x10 > 0`).
#[derive(Debug, Clone)]
pub struct EarlyBootBackTrigger {
    armed: bool,
    back_pressed_since_ms: Option<u64>,
}

impl Default for EarlyBootBackTrigger {
    fn default() -> Self {
        Self::new(false)
    }
}

impl EarlyBootBackTrigger {
    pub const fn new(already_ran: bool) -> Self {
        Self {
            armed: !already_ran,
            back_pressed_since_ms: None,
        }
    }

    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Monotonic deadline (`ms`) of an active early-boot `Back` hold, if any.
    pub fn hold_deadline_ms(&self) -> Option<u64> {
        if self.armed {
            self.back_pressed_since_ms
                .map(|t0| t0.saturating_add(EARLY_BOOT_BACK_HOLD_MS))
        } else {
            None
        }
    }

    pub fn disarm(&mut self) {
        self.armed = false;
        self.back_pressed_since_ms = None;
    }

    fn check_hold_elapsed(&mut self, now_ms: u64) -> bool {
        if let Some(t0) = self.back_pressed_since_ms {
            if now_ms.saturating_sub(t0) >= EARLY_BOOT_BACK_HOLD_MS {
                self.armed = false;
                self.back_pressed_since_ms = None;
                return true;
            }
        }
        false
    }

    pub fn tick(&mut self, now_ms: u64, reverse_active: bool, speed_kph_x10: u16) -> bool {
        if !self.armed {
            return false;
        }
        if reverse_active || speed_kph_x10 > 0 {
            self.back_pressed_since_ms = None;
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
            }
            return false;
        }
        if self.back_pressed_since_ms.is_some() {
            return self.check_hold_elapsed(now_ms);
        }
        if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
            self.armed = false;
        }
        false
    }

    pub fn on_key(
        &mut self,
        key: CarKey,
        pressed: bool,
        now_ms: u64,
        reverse_active: bool,
        speed_kph_x10: u16,
    ) -> bool {
        if key != CarKey::Back {
            return false;
        }
        if !pressed {
            self.back_pressed_since_ms = None;
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
            }
            return false;
        }
        if !self.armed {
            return false;
        }
        if reverse_active || speed_kph_x10 > 0 {
            self.back_pressed_since_ms = None;
            return false;
        }
        if self.back_pressed_since_ms.is_none() {
            if now_ms > EARLY_BOOT_BACK_WINDOW_MS {
                self.armed = false;
                return false;
            }
            self.back_pressed_since_ms = Some(now_ms);
        }
        self.check_hold_elapsed(now_ms)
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

/// Fail-closed interlock for non-flash-writing Live-USB kexec (`CmdUsbUpdate { mode: Try }`).
///
/// Requires stationary (`0 km/h`), `ACC ON`, live VIP link, and non-Reverse, without requiring
/// `>= 11.0 V` flash voltage or an internal `/lib/stock/ffx00-stock.bin` backup.
pub const fn evaluate_usb_try_interlock(inp: InterlockInputs) -> InterlockBlock {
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
    InterlockBlock::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stealth_prewake_honors_45s_ceiling_and_quiesce_deadline() {
        assert_eq!(PREWAKE_DEFAULT_HOLD_MS, 45_000);
        assert!(
            PREWAKE_DEFAULT_HOLD_MS + u64::from(GUEST_QUIESCE_BUDGET_MS)
                <= u64::from(MAX_POWER_HOLD_MS)
        );
        let mut p = PowerSupervisor::new(PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        });
        assert!(p.prewake_active);
        assert!(p.stealth_dark);
        assert!(p.tick(44_900, false).is_empty());
        assert_eq!(
            p.tick(45_000, false),
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        assert_eq!(
            p.tick(45_250, false),
            vec![
                PowerAction::SignalPowerdownReady,
                PowerAction::SetPowerHold(false),
            ]
        );
    }

    #[test]
    fn gpio106_debouncer_active_low_polarity_glitch_filter_and_edge_only() {
        // Boot in Door-Open Pre-Wake: raw GPIO106 = 1 (hi) => ACC OFF (false).
        let mut deb = AccGpioDebouncer::new(false);
        assert!(!deb.confirmed_acc_on());

        // Steady raw=1 (ACC OFF) emits zero edges.
        for _ in 0..10 {
            assert_eq!(deb.sample_raw_high(Ok(true)), None);
        }

        // 1-sample and 2-sample active-low glitches (raw=0) must NOT flip ACC ON.
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Ok(true)), None); // glitch ended -> streak reset
        assert!(!deb.confirmed_acc_on());

        // Sysfs read error resets pending streak and holds confirmed state.
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Err(())), None);
        assert!(!deb.confirmed_acc_on());

        // 3 consecutive raw=0 (lo) samples = 15 ms -> emits single edge Some(true).
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
        assert_eq!(deb.sample_raw_high(Ok(false)), Some(true));
        assert!(deb.confirmed_acc_on());

        // Steady raw=0 (bench CMU / driving) emits zero subsequent edges.
        for _ in 0..20 {
            assert_eq!(deb.sample_raw_high(Ok(false)), None);
        }

        // Sysfs faults while ACC ON never trigger false ACC OFF.
        for _ in 0..10 {
            assert_eq!(deb.sample_raw_high(Err(())), None);
        }
        assert!(deb.confirmed_acc_on());

        // 3 consecutive raw=1 (hi) samples -> emits single edge Some(false).
        assert_eq!(deb.sample_raw_high(Ok(true)), None);
        assert_eq!(deb.sample_raw_high(Ok(true)), None);
        assert_eq!(deb.sample_raw_high(Ok(true)), Some(false));
        assert!(!deb.confirmed_acc_on());
        assert_eq!(deb.sample_raw_high(Ok(true)), None);
    }

    #[test]
    fn interlocks_and_early_boot_back_and_camera_power_policy() {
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
        let no_backup = InterlockInputs {
            stock_backup_ok: false,
            ..inp
        };
        assert_eq!(
            evaluate_lifecycle_interlock(no_backup, false),
            InterlockBlock::UnverifiedBackup
        );
        assert_eq!(
            evaluate_usb_try_interlock(no_backup),
            InterlockBlock::None,
            "Try Live must not require internal stock backup or 11.0V flash gate"
        );

        // Early-boot Back hold trigger: fail-closed in Reverse/motion, ignores brief taps,
        // fires once after 1.2 s continuous hold started within 4.0 s window, disarms after window.
        let mut trig = EarlyBootBackTrigger::new(false);
        assert!(!trig.on_key(CarKey::Nav, true, 100, false, 0));
        assert!(!trig.on_key(CarKey::Back, true, 100, true, 0)); // Reverse blocks
        assert!(!trig.on_key(CarKey::Back, true, 100, false, 10)); // Moving blocks
                                                                   // Brief 400 ms tap MUST NOT trigger:
        assert!(!trig.on_key(CarKey::Back, true, 200, false, 0));
        assert!(!trig.tick(600, false, 0));
        assert!(!trig.on_key(CarKey::Back, false, 600, false, 0));
        // Deliberate 1.2 s hold started within 4.0 s triggers once and disarms:
        assert!(!trig.on_key(CarKey::Back, true, 2_000, false, 0));
        assert_eq!(
            trig.hold_deadline_ms(),
            Some(2_000 + EARLY_BOOT_BACK_HOLD_MS)
        );
        assert!(!trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS - 1, false, 0));
        assert!(trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS, false, 0));
        assert!(!trig.is_armed());
        assert!(!trig.tick(4_000, false, 0));

        // Reverse engaging mid-hold cancels hold fail-closed:
        let mut mid_rev = EarlyBootBackTrigger::new(false);
        assert!(!mid_rev.on_key(CarKey::Back, true, 500, false, 0));
        assert!(!mid_rev.tick(1_000, true, 0));
        assert_eq!(mid_rev.hold_deadline_ms(), None);

        let mut already = EarlyBootBackTrigger::new(true);
        assert!(!already.on_key(CarKey::Back, true, 100, false, 0));
        assert!(!already.tick(1_500, false, 0));

        let mut late = EarlyBootBackTrigger::new(false);
        assert!(!late.on_key(CarKey::Back, true, EARLY_BOOT_BACK_WINDOW_MS + 1, false, 0));
        assert!(!late.is_armed());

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

        // Genuine ACC-OFF MUST still trigger AccOff after 500 ms debounce.
        assert!(p.on_acc_changed(false, 20_000).is_empty());
        assert!(!p.acc_on);
        assert!(p.tick(20_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
        assert_eq!(
            p.tick(20_000 + ACC_OFF_DEBOUNCE_MS, false),
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        assert!(p.quiescing);

        // Non-Off ignition cancels AccOff and wakes ACC back ON.
        let wake = p.on_ignition(IgnitionState::Run, 20_000 + ACC_OFF_DEBOUNCE_MS + 100);
        assert!(p.acc_on);
        assert_eq!(p.ignition, IgnitionState::Run);
        assert!(!p.quiescing);
        assert!(wake.contains(&PowerAction::SetPowerHold(true)));
    }

    #[test]
    fn flash_battery_guard_is_11v_while_acc_off_cutoffs_stay_unchanged() {
        assert_eq!(MIN_SAFE_BATTERY_MV, 11_000);
        assert_eq!(LOW_BATTERY_CUTOFF_MV, 11_900);
        assert_eq!(CRITICAL_BATTERY_MV, 11_500);

        let mut p = PowerSupervisor::new(PowerConfig::default());
        assert!(!p.is_battery_fresh_and_safe(1_000));

        assert_eq!(p.on_battery_mv(10_999, 1_000), Some(10_999));
        assert!(
            !p.is_battery_fresh_and_safe(1_000),
            "10.999 V must stay fail-closed below 11.0 V flash guard"
        );

        assert_eq!(p.on_battery_mv(11_000, 2_000), Some(11_000));
        assert!(
            p.is_battery_fresh_and_safe(2_000),
            "11.0 V must satisfy flash-writing lifecycle interlock"
        );
        assert!(
            !p.is_battery_fresh_and_safe(2_000 + BATTERY_MAX_AGE_MS + 1),
            "stale 11.0 V reading must fail closed"
        );
    }

    #[test]
    fn gpio106_acc_off_and_stealth_prewake_ignore_lagging_can_ignition_frames() {
        // 1. Active drive -> hardware GPIO106 ACC OFF -> lagging 1 Hz CAN 0x0118[9] (5->4->2)
        //    and 0x00E2 (Run) MUST NEVER cancel 6 s AccOffDebounce or re-assert acc_on!
        let mut p = PowerSupervisor::new(PowerConfig {
            prewake_enabled: false,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        });
        let _ = p.on_ignition(IgnitionState::Run, 1_000);
        assert!(p.acc_on);
        assert_eq!(p.ignition, IgnitionState::Run);

        assert!(p.on_gpio106_acc(false, 10_000, false).is_empty());
        assert!(!p.acc_on);
        assert_eq!(p.ignition, IgnitionState::Off);
        assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);

        for (ts, ign) in [
            (10_100u64, IgnitionState::Run),
            (10_200, IgnitionState::Acc),
            (10_350, IgnitionState::Start),
            (10_450, IgnitionState::Run),
        ] {
            let acts = p.on_ignition(ign, ts);
            assert!(
                acts.is_empty(),
                "lagging CAN ignition {ign:?} @ {ts}ms must produce 0 actions under GPIO106 ACC OFF"
            );
            assert!(!p.acc_on);
            assert_eq!(p.ignition, IgnitionState::Off);
            assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
        }

        // 500 ms AccOffDebounce still completes cleanly on schedule!
        assert!(p.tick(10_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
        assert_eq!(
            p.tick(10_000 + ACC_OFF_DEBOUNCE_MS, false),
            vec![PowerAction::EmitShutdown {
                reason: ShutdownReason::AccOff,
                deadline_ms: GUEST_QUIESCE_BUDGET_MS,
            }]
        );
        assert!(p.quiescing);

        // Even while quiescing, lagging CAN ignition MUST NOT cancel shutdown!
        assert!(p
            .on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 50)
            .is_empty());
        assert!(!p.acc_on);
        assert!(p.quiescing);

        // Only a genuine hardware GPIO106 ACC-ON rising edge may wake back up.
        let wake = p.on_gpio106_acc(true, 10_000 + ACC_OFF_DEBOUNCE_MS + 100, false);
        assert!(p.acc_on);
        assert!(!p.quiescing);
        assert!(wake.contains(&PowerAction::SetPowerHold(true)));
        let _ = p.on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 200);
        assert_eq!(p.ignition, IgnitionState::Run);

        // 2. Door-Open Stealth Pre-Wake (`init_acc_on == false`): lagging/stale CAN ignition
        //    MUST NEVER clear `stealth_dark` or false-wake the screen/amp!
        let mut pw = PowerSupervisor::new(PowerConfig {
            prewake_enabled: true,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: false,
        });
        assert!(pw.prewake_active);
        assert!(pw.stealth_dark);
        assert!(!pw.acc_on);
        for ign in [IgnitionState::Acc, IgnitionState::Run, IgnitionState::Start] {
            assert!(pw.on_ignition(ign, 500).is_empty());
            assert!(pw.prewake_active);
            assert!(pw.stealth_dark);
            assert!(!pw.acc_on);
            assert_eq!(pw.ignition, IgnitionState::Off);
        }
        // Genuine GPIO106 ACC-ON wakes stealth pre-wake cleanly.
        let pw_wake = pw.on_gpio106_acc(true, 2_000, false);
        assert!(!pw.prewake_active);
        assert!(!pw.stealth_dark);
        assert!(pw.acc_on);
        assert!(pw_wake.contains(&PowerAction::SyncStealth {
            stealth_dark: false,
            stealth_muted: false,
        }));

        // 3. VIP `0x00E1` `SafeShutdown` even while `GPIO106` is still ON: lagging 1 Hz CAN
        //    ignition frames (`0x0118[9] = 4|5`) MUST NEVER cancel `safe_shutdown_seen`/`quiescing`!
        let mut ss = PowerSupervisor::new(PowerConfig {
            prewake_enabled: false,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        });
        let _ = ss.on_gpio106_acc(true, 100, false);
        let ss_acts = ss.on_safe_shutdown(1_000);
        assert!(ss.safe_shutdown_seen);
        assert!(ss.quiescing);
        assert!(ss_acts.contains(&PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }));
        assert!(ss.on_ignition(IgnitionState::Run, 1_100).is_empty());
        assert!(ss.safe_shutdown_seen);
        assert!(ss.quiescing);
    }
}
