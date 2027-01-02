// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed [`PowerSupervisor`] core state, queries, battery intake, ignition/ACC, and pre-wake.

use super::battery::BatteryMonitor;
use super::{
    DisplayPowerMode, PowerAction, PowerConfig, PowerLifecycle, PowerPhase, SafeShutdownLatch,
    CAN_SLEEP_UNKNOWN_TIMEOUT_MS, CAN_SLEEP_WAIT_TIMEOUT_MS, CRITICAL_BATTERY_MV,
    PUBLIC_CAN_STATE_ACTIVE,
};
use mzd_protocol::{
    HalEvent, IgnitionState, ShutdownReason, GUEST_QUIESCE_BUDGET_MS, VIP_POWER_CUT_CEILING_MS,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct CanSleepGate {
    /// When `true` (default for real hardware), graceful `AccOff`/`User` shutdowns wait for
    /// VIP `0x0041 == 2` (`PublicCanStatus == Sleep`, bounded by a `CLOCK_MONOTONIC` safety
    /// timeout) before transitioning to `PoweringDown`. Disabled strictly for virtual-CMU
    /// (`mzd-vm`) simulation where no physical CAN bus exists.
    pub(super) enabled: bool,
    /// Last observed VIP `0x0041` (`PublicCanStatus`) state byte (`0=Idle, 1=Active, 2=Sleep, 3=Error`).
    /// Cleared on rising `ACC OFF -> ON` edges so stale Sleep from a prior park never leaks forward.
    pub(super) public_can_state: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct PowerSupervisor {
    pub(super) cfg: PowerConfig,
    pub(super) acc_on: bool,
    /// Latched `true` once ACC has been observed ON during this boot (either `init_acc_on` or
    /// a subsequent genuine ACC-ON edge). Stays `false` throughout an idle Door-Open Stealth
    /// Pre-Wake so shutdown can preserve a prior real drive's `p3-persist/diag-tail/last-shutdown`.
    acc_ever_on: bool,
    /// Authoritative hardware `GPIO106` (`DI_ACC_SENSE`) state once observed (`Some(false)` when
    /// booted with `init_acc_on == false` such as Door-Open Stealth Pre-Wake, or updated by
    /// `on_gpio106_acc`). When `Some(false)`, lagging 1 Hz CAN ignition telemetry (`0x0118[9]` /
    /// `0x00E2`) MUST NEVER re-assert `acc_on = true`, clear `stealth_dark`, or cancel `AccOff`.
    gpio106_acc: Option<bool>,
    pub ignition: IgnitionState,
    pub(super) battery: BatteryMonitor,
    pub(super) lifecycle: PowerLifecycle,
    pub(super) safe_shutdown: SafeShutdownLatch,
    pub(super) deferred_shutdown_reason: Option<ShutdownReason>,
    pub(super) client_hold_requested: bool,
    pub(super) hw_power_hold: bool,
    pub(super) can_sleep: CanSleepGate,
    /// Monotonic timestamp (ms) when the current ACC-OFF cycle began (`PreWake`, `AccOffDebounce`,
    /// or `PowerHold`), anchoring unknown-CAN safety timeouts strictly inside VIP's `53 s` ceiling.
    pub(super) acc_off_anchor_ms: u64,
}

impl PowerSupervisor {
    pub fn new(cfg: PowerConfig) -> Self {
        let prewake_boot = cfg.prewake_enabled && !cfg.init_acc_on;
        let lifecycle = if cfg.init_acc_on {
            PowerLifecycle::Running
        } else if prewake_boot {
            PowerLifecycle::PreWake { started_ms: 0 }
        } else {
            PowerLifecycle::AccOffDebounce {
                started_ms: 0,
                stealth_dark: false,
            }
        };
        Self {
            cfg,
            acc_on: cfg.init_acc_on,
            acc_ever_on: cfg.init_acc_on,
            gpio106_acc: (!cfg.init_acc_on).then_some(false),
            ignition: if cfg.init_acc_on {
                IgnitionState::Acc
            } else {
                IgnitionState::Off
            },
            battery: BatteryMonitor::default(),
            lifecycle,
            safe_shutdown: SafeShutdownLatch::None,
            deferred_shutdown_reason: None,
            client_hold_requested: false,
            hw_power_hold: prewake_boot || cfg.init_acc_on,
            can_sleep: CanSleepGate {
                enabled: true,
                public_can_state: None,
            },
            acc_off_anchor_ms: 0,
        }
    }

    /// Enable or disable the real-hardware Public HS-CAN Sleep (`0x0041 == 2`) shutdown gate.
    /// Defaults to `true`; disabled strictly by `mzd-vm`'s virtual-CMU profile.
    pub fn set_can_sleep_gate(&mut self, enabled: bool) {
        self.can_sleep.enabled = enabled;
    }

    #[inline]
    pub const fn public_can_state(&self) -> Option<u8> {
        self.can_sleep.public_can_state
    }

    #[inline]
    pub const fn is_awaiting_can_sleep(&self) -> bool {
        self.lifecycle.is_awaiting_can_sleep()
    }

    /// Compute the bounded `CLOCK_MONOTONIC` deadline (ms) for `AwaitingCanSleep` before
    /// releasing `0x0051 = '1'` without `0x0041 == 2`.
    pub fn can_sleep_deadline_ms(&self, entered_ms: u64) -> u64 {
        if self.can_sleep.public_can_state == Some(PUBLIC_CAN_STATE_ACTIVE) {
            entered_ms.saturating_add(CAN_SLEEP_WAIT_TIMEOUT_MS)
        } else {
            let hard_cap = self
                .acc_off_anchor_ms
                .saturating_add(u64::from(VIP_POWER_CUT_CEILING_MS).saturating_sub(1_000));
            entered_ms
                .saturating_add(CAN_SLEEP_UNKNOWN_TIMEOUT_MS)
                .min(hard_cap)
                .max(entered_ms)
        }
    }

    #[inline]
    pub const fn lifecycle(&self) -> PowerLifecycle {
        self.lifecycle
    }

    #[inline]
    pub const fn safe_shutdown(&self) -> SafeShutdownLatch {
        self.safe_shutdown
    }

    #[inline]
    pub const fn power_phase(&self) -> PowerPhase {
        self.lifecycle.to_power_phase()
    }

    #[inline]
    pub const fn display_power_mode(&self) -> DisplayPowerMode {
        self.lifecycle.display_power_mode()
    }

    #[inline]
    pub const fn acc_on(&self) -> bool {
        self.acc_on
    }

    #[inline]
    pub const fn acc_ever_on(&self) -> bool {
        self.acc_ever_on
    }

    #[inline]
    pub const fn is_prewake_active(&self) -> bool {
        self.lifecycle.is_prewake()
    }

    #[inline]
    pub const fn is_stealth_dark(&self) -> bool {
        self.lifecycle.is_stealth_dark()
    }

    #[inline]
    pub const fn is_quiescing(&self) -> bool {
        self.lifecycle.is_quiescing()
    }

    #[inline]
    pub const fn is_safe_shutdown_seen(&self) -> bool {
        self.safe_shutdown.is_seen()
    }

    #[inline]
    pub const fn is_safe_shutdown_pending(&self) -> bool {
        self.safe_shutdown.is_pending()
    }

    #[inline]
    pub const fn is_power_hold_active(&self) -> bool {
        self.hw_power_hold
    }

    #[inline]
    pub const fn is_post_drive_hold_active(&self) -> bool {
        self.client_hold_requested && !self.acc_on && self.lifecycle.is_post_drive_hold()
    }

    #[inline]
    pub const fn battery_mv(&self) -> Option<u16> {
        self.battery.mv()
    }

    #[inline]
    pub const fn battery_ts_ms(&self) -> Option<u64> {
        self.battery.ts_ms()
    }

    #[inline]
    pub fn is_battery_fresh(&self, now_ms: u64) -> bool {
        self.battery.is_fresh(now_ms)
    }

    #[inline]
    pub fn is_battery_fresh_and_safe(&self, now_ms: u64) -> bool {
        self.battery.is_fresh_and_safe(now_ms)
    }

    #[inline]
    pub const fn is_battery_calibrated(&self) -> bool {
        self.battery.is_calibrated()
    }

    #[inline]
    pub const fn low_voltage_streak(&self) -> u8 {
        self.battery.low_voltage_streak()
    }

    #[inline]
    pub const fn has_deferred_shutdown(&self) -> bool {
        self.deferred_shutdown_reason.is_some()
    }

    #[inline]
    pub const fn quiesce_reason(&self) -> Option<ShutdownReason> {
        match self.lifecycle {
            PowerLifecycle::Quiescing { reason, .. }
            | PowerLifecycle::AwaitingCanSleep { reason, .. }
            | PowerLifecycle::PoweringDown { reason, .. } => Some(reason),
            PowerLifecycle::PreWake { .. }
            | PowerLifecycle::Running
            | PowerLifecycle::AccOffDebounce { .. }
            | PowerLifecycle::PowerHold { .. } => None,
        }
    }

    #[inline]
    pub const fn guest_powerdown_acked(&self) -> bool {
        match self.lifecycle {
            PowerLifecycle::Quiescing { guest_acked, .. }
            | PowerLifecycle::AwaitingCanSleep { guest_acked, .. }
            | PowerLifecycle::PoweringDown { guest_acked, .. } => guest_acked,
            PowerLifecycle::PreWake { .. }
            | PowerLifecycle::Running
            | PowerLifecycle::AccOffDebounce { .. }
            | PowerLifecycle::PowerHold { .. } => false,
        }
    }

    #[inline]
    pub const fn awaiting_quiesce_flush(&self) -> bool {
        matches!(
            self.lifecycle,
            PowerLifecycle::Quiescing {
                guest_acked: true,
                flush_pending: true,
                ..
            }
        )
    }

    #[inline]
    pub const fn awaiting_quiesce_fade(&self) -> bool {
        matches!(
            self.lifecycle,
            PowerLifecycle::Quiescing {
                fade_pending: true,
                ..
            }
        )
    }

    #[inline]
    pub fn quiesce_deadline_ms(&self) -> Option<u64> {
        match self.lifecycle {
            PowerLifecycle::Quiescing { started_ms, .. } => {
                Some(started_ms.saturating_add(GUEST_QUIESCE_BUDGET_MS as u64))
            }
            PowerLifecycle::AwaitingCanSleep { entered_ms, .. } => {
                Some(self.can_sleep_deadline_ms(entered_ms))
            }
            PowerLifecycle::PreWake { .. }
            | PowerLifecycle::Running
            | PowerLifecycle::AccOffDebounce { .. }
            | PowerLifecycle::PowerHold { .. }
            | PowerLifecycle::PoweringDown { .. } => None,
        }
    }

    #[inline]
    pub const fn prewake_elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        match self.lifecycle {
            PowerLifecycle::PreWake { started_ms } => Some(now_ms.saturating_sub(started_ms)),
            PowerLifecycle::Running
            | PowerLifecycle::AccOffDebounce { .. }
            | PowerLifecycle::PowerHold { .. }
            | PowerLifecycle::Quiescing { .. }
            | PowerLifecycle::AwaitingCanSleep { .. }
            | PowerLifecycle::PoweringDown { .. } => None,
        }
    }

    #[inline]
    pub const fn acc_off_since_ms(&self) -> Option<u64> {
        match self.lifecycle {
            PowerLifecycle::AccOffDebounce { started_ms, .. }
            | PowerLifecycle::PowerHold { started_ms, .. } => Some(started_ms),
            PowerLifecycle::PreWake { .. }
            | PowerLifecycle::Running
            | PowerLifecycle::Quiescing { .. }
            | PowerLifecycle::AwaitingCanSleep { .. }
            | PowerLifecycle::PoweringDown { .. } => None,
        }
    }

    pub fn on_battery_mv(&mut self, mv: u16, now_ms: u64) -> Option<u16> {
        let (accepted, _) = self.on_battery_sample(mv, now_ms, false);
        accepted
    }

    /// Clear cached battery sample in simulator mode (`SimInject::BatteryMv { mv: 0 }`).
    pub fn clear_battery_for_sim(&mut self) {
        self.battery.clear_for_sim();
    }

    /// Apply simulator-injected ACC and ignition transitions.
    ///
    /// When `instant_acc_off` is `true` (virtual CMU profile), falling ACC outside Reverse and
    /// `PowerHold` enters `Quiescing(AccOff)` immediately without the `3 s` physical starter-crank
    /// ride-through delay, while preserving FMVSS 111 Reverse power hold and `PowerHold` semantics.
    pub fn on_sim_acc_changed(
        &mut self,
        on: bool,
        ignition: IgnitionState,
        now_ms: u64,
        reverse_active: bool,
        instant_acc_off: bool,
    ) -> Vec<PowerAction> {
        if on {
            let acts = self.on_acc_changed_with_reverse(true, now_ms, reverse_active);
            self.ignition = ignition;
            return acts;
        }
        let mut acts = self.on_acc_changed_with_reverse(false, now_ms, reverse_active);
        self.ignition = ignition;
        if instant_acc_off && !self.lifecycle.is_quiescing() {
            if self.client_hold_requested {
                if reverse_active {
                    if self.safe_shutdown.confirm_if_pending()
                        || self.battery.is_fresh_critical(now_ms)
                    {
                        self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                    }
                    if !self.hw_power_hold {
                        self.hw_power_hold = true;
                        acts.push(PowerAction::SetPowerHold(true));
                    }
                } else {
                    acts.extend(self.enter_power_hold_or_quiesce(now_ms, now_ms));
                }
            } else if reverse_active {
                self.deferred_shutdown_reason = Some(ShutdownReason::AccOff);
                if !self.hw_power_hold {
                    self.hw_power_hold = true;
                    acts.push(PowerAction::SetPowerHold(true));
                }
            } else {
                acts.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }
        acts
    }

    /// Ingest a calibrated 12 V rail sample (`mV`), enforcing fail-closed plausibility bounds
    /// (`5_000..=20_000 mV`) and ACC-OFF battery protection without short-circuiting the
    /// `3_000 ms` `AccOffDebounce` starter-crank ride-through window.
    pub fn on_battery_sample(
        &mut self,
        mv: u16,
        now_ms: u64,
        reverse_active: bool,
    ) -> (Option<u16>, Vec<PowerAction>) {
        let Some(mv) = self.battery.record_sample(mv, now_ms) else {
            return (None, Vec::new());
        };
        if self.acc_on {
            self.battery.reset_low_voltage_streak();
            return (Some(mv), Vec::new());
        }

        let mut actions = Vec::new();
        if mv <= CRITICAL_BATTERY_MV {
            match self.lifecycle {
                PowerLifecycle::PreWake { .. } | PowerLifecycle::PowerHold { .. } => {
                    if reverse_active {
                        self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                    } else {
                        self.safe_shutdown.confirm_if_pending();
                        self.release_client_hold_state();
                        actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                    }
                }
                PowerLifecycle::Quiescing { .. } | PowerLifecycle::AwaitingCanSleep { .. } => {
                    if reverse_active {
                        self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
                    } else {
                        if let PowerLifecycle::AwaitingCanSleep { ref mut reason, .. } =
                            self.lifecycle
                        {
                            *reason = ShutdownReason::LowVoltage;
                        }
                        actions.extend(self.finish_powerdown());
                    }
                }
                PowerLifecycle::Running
                | PowerLifecycle::AccOffDebounce { .. }
                | PowerLifecycle::PoweringDown { .. } => {}
            }
            return (Some(mv), actions);
        }

        if self.is_post_drive_hold_active()
            && !reverse_active
            && self.battery.advance_hold_low_voltage(mv)
        {
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
        }

        (Some(mv), actions)
    }

    pub fn on_ignition(&mut self, ign: IgnitionState, now_ms: u64) -> Vec<PowerAction> {
        if self.gpio106_acc == Some(false)
            || self.safe_shutdown.is_seen()
            || self.lifecycle.is_powering_down()
        {
            // While a crank-debounced `0x00E1` is pending under `acc_on == true`, track
            // change-driven CAN ignition updates (`Start -> Run`) while returning 0 actions
            // so CAN ignition can never cancel `SafeShutdownLatch`.
            if self.safe_shutdown.is_pending()
                && self.acc_on
                && !self.lifecycle.is_quiescing()
                && self.gpio106_acc != Some(false)
            {
                self.ignition = ign;
            }
            return Vec::new();
        }
        self.ignition = ign;
        // Never synthesize AccOff from IgnitionState::Off (ACC-only mode and bench CMUs stay ON).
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
        let was_stealth = self.lifecycle.is_stealth_dark();
        let was_quiescing = self.lifecycle.is_quiescing();
        if self.acc_on == on && !(on && (was_stealth || was_quiescing)) {
            return Vec::new();
        }
        let was_acc_on = self.acc_on;
        self.acc_on = on;
        let mut actions = Vec::new();
        if on {
            let was_powering_down = self.lifecycle.is_powering_down();
            if !was_acc_on {
                // Rising ACC-ON edge wakes Public HS-CAN; clear any prior Sleep(2) latch so
                // the next park must observe a fresh Public CAN Sleep edge.
                self.can_sleep.public_can_state = None;
            }
            self.acc_ever_on = true;
            self.battery.reset_low_voltage_streak();
            self.deferred_shutdown_reason = None;
            self.safe_shutdown = SafeShutdownLatch::None;
            self.lifecycle = PowerLifecycle::Running;
            if was_stealth {
                actions.push(PowerAction::SyncStealth {
                    stealth_dark: false,
                    stealth_muted: false,
                });
            }
            if was_powering_down {
                actions.push(PowerAction::ClearPowerdownReady);
            }
            if !self.hw_power_hold || !was_acc_on || was_quiescing {
                self.hw_power_hold = true;
                actions.push(PowerAction::SetPowerHold(true));
            }
            return actions;
        }

        self.ignition = IgnitionState::Off;
        self.battery.reset_low_voltage_streak();
        if self.lifecycle.is_quiescing() {
            return actions;
        }
        let started_ms = self.acc_off_since_ms().unwrap_or(now_ms);
        self.acc_off_anchor_ms = started_ms;
        self.lifecycle = PowerLifecycle::AccOffDebounce {
            started_ms,
            stealth_dark: was_stealth,
        };
        let _ = reverse_active;
        // Preserve the full `ACC_OFF_DEBOUNCE_MS` (3 s) starter-crank ride-through even when
        // `CmdPowerHold(true)` is pre-armed, keeping hardware power hold asserted so VIP does
        // not drop power while waiting to enter `PowerHold` (anchored to `started_ms`).
        if self.client_hold_requested && !self.hw_power_hold {
            self.hw_power_hold = true;
            actions.push(PowerAction::SetPowerHold(true));
        }
        actions
    }

    fn enter_prewake(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.acc_off_anchor_ms = now_ms;
        self.lifecycle = PowerLifecycle::PreWake { started_ms: now_ms };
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

    fn door_unlock_preconditions_met(&self) -> bool {
        !self.acc_on
            && self.cfg.prewake_enabled
            && !self.client_hold_requested
            && !self.safe_shutdown.is_seen()
            && !self.has_deferred_shutdown()
            && !self.battery.is_below_low_cutoff()
    }

    pub fn on_door_unlock(&mut self, now_ms: u64) -> Vec<PowerAction> {
        // A repeated unlock report must not extend an active PreWake hold, supersede post-drive
        // PowerHold, restart PreWake after timeout/shutdown, or cancel a VIP/battery shutdown.
        // Only a genuine ACC edge can resume an interrupted powerdown.
        if !self.door_unlock_preconditions_met()
            || !matches!(self.lifecycle, PowerLifecycle::AccOffDebounce { .. })
        {
            return Vec::new();
        }
        self.enter_prewake(now_ms)
    }

    /// Virtual-CMU (`mzd-vm`) simulator variant of [`Self::on_door_unlock`].
    ///
    /// When `virtual_cmu_profile == true`, `SimInject::Acc { on: false }` uses
    /// `instant_acc_off = true` and enters `Quiescing(AccOff)` directly (skipping the `3 s`
    /// real-hardware `AccOffDebounce` window). Allow a subsequent `SimInject::DoorUnlockWake`
    /// to transition to `PreWake` strictly from `AccOffDebounce`, `Quiescing(AccOff)`, or
    /// `PoweringDown(AccOff)` while preserving duplicate-`PreWake`, `PowerHold`, `LowVoltage`,
    /// `SafeShutdown`, deferred-shutdown, and low-battery rejections. Real hardware
    /// (`virtual_cmu_profile == false`) never invokes this path.
    pub(crate) fn on_sim_door_unlock(&mut self, now_ms: u64) -> Vec<PowerAction> {
        let sim_eligible = matches!(
            self.lifecycle,
            PowerLifecycle::AccOffDebounce { .. }
                | PowerLifecycle::Quiescing {
                    reason: ShutdownReason::AccOff,
                    ..
                }
                | PowerLifecycle::AwaitingCanSleep {
                    reason: ShutdownReason::AccOff,
                    ..
                }
                | PowerLifecycle::PoweringDown {
                    reason: ShutdownReason::AccOff,
                    ..
                }
        );
        if !self.door_unlock_preconditions_met() || !sim_eligible {
            return Vec::new();
        }
        self.enter_prewake(now_ms)
    }

    pub fn to_hal_event(&self, now_ms: u64) -> HalEvent {
        HalEvent::Power {
            acc_on: self.acc_on,
            ignition: self.ignition,
            battery_mv: self.battery.mv(),
            prewake_active: self.lifecycle.is_prewake(),
            stealth_dark: self.lifecycle.is_stealth_dark(),
            quiescing: self.lifecycle.is_quiescing(),
            power_hold_active: self.hw_power_hold,
            battery_fresh: self.battery.is_fresh(now_ms),
            power_phase: self.lifecycle.to_power_phase(),
            display_power_mode: self.lifecycle.display_power_mode(),
        }
    }
}
