// SPDX-License-Identifier: GPL-3.0-or-later
//! Shutdown, post-drive `PowerHold`, Reverse-inhibit, and `tick()` lifecycle transitions
//! for [`PowerSupervisor`].

use super::supervisor::PowerSupervisor;
use super::{
    PowerAction, PowerLifecycle, SafeShutdownLatch, ACC_OFF_DEBOUNCE_MS, BATTERY_MAX_AGE_MS,
    PUBLIC_CAN_STATE_SLEEP, SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, UNCALIBRATED_POWER_HOLD_MS,
};
use mzd_protocol::{
    AckStatus, ShutdownReason, GUEST_QUIESCE_BUDGET_MS, MAX_POWER_HOLD_MS, VIP_POWER_CUT_CEILING_MS,
};

impl PowerSupervisor {
    pub fn on_safe_shutdown(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.on_safe_shutdown_with_reverse(now_ms, false)
    }

    /// Handle VIP `MSG_SAFE_SHUTDOWN` (`0x00e1`) using [`SafeShutdownLatch`] and [`PowerLifecycle`].
    pub fn on_safe_shutdown_with_reverse(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Vec<PowerAction> {
        if self.lifecycle.is_powering_down() {
            return Vec::new();
        }
        let immediate_phase = self.deferred_shutdown_reason.is_some()
            || match self.lifecycle {
                PowerLifecycle::PreWake { .. }
                | PowerLifecycle::PowerHold { .. }
                | PowerLifecycle::Quiescing { .. }
                | PowerLifecycle::AwaitingCanSleep { .. }
                | PowerLifecycle::PoweringDown { .. } => true,
                PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                    now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS
                }
                PowerLifecycle::Running => false,
            };
        if !immediate_phase {
            if matches!(self.safe_shutdown, SafeShutdownLatch::None) {
                self.safe_shutdown = SafeShutdownLatch::PendingCrankDebounce {
                    armed_at_ms: now_ms,
                };
            }
            return self.ensure_hw_power_hold_if(reverse_active);
        }
        self.safe_shutdown = SafeShutdownLatch::Confirmed;
        if reverse_active {
            self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            return self.ensure_hw_power_hold_if(true);
        }
        self.release_client_hold_state();
        if let PowerLifecycle::AwaitingCanSleep { ref mut reason, .. } = self.lifecycle {
            // Emergency LowVoltage preempts any pending CAN-sleep wait.
            *reason = ShutdownReason::LowVoltage;
            return self.finish_powerdown();
        }
        if let PowerLifecycle::Quiescing {
            ref mut reason,
            guest_acked,
            ref mut flush_pending,
            ref mut fade_pending,
            ..
        } = self.lifecycle
        {
            // Emergency LowVoltage preempts any in-flight AccOff fade or diag flush immediately.
            *reason = ShutdownReason::LowVoltage;
            *flush_pending = false;
            *fade_pending = false;
            if guest_acked {
                return self.finish_powerdown();
            }
            return Vec::new();
        }
        self.begin_quiesce(ShutdownReason::LowVoltage, now_ms)
    }

    /// Observe VIP `0x0041` (`PublicCanStatus`) state (`0=Idle, 1=Active, 2=Sleep, 3=Error`).
    ///
    /// Strictly updates CAN bus sleep state without ever dropping `acc_on` or initiating
    /// shutdown. When already waiting in `AwaitingCanSleep` (guest flush & fade done, outside
    /// Reverse), `state == 2` (`PUBLIC_CAN_STATE_SLEEP`) immediately finishes powerdown.
    pub fn on_public_can_status(&mut self, state: u8, reverse_active: bool) -> Vec<PowerAction> {
        self.can_sleep.public_can_state = Some(state);
        if state == PUBLIC_CAN_STATE_SLEEP
            && !reverse_active
            && self.lifecycle.is_awaiting_can_sleep()
        {
            return self.finish_powerdown();
        }
        Vec::new()
    }

    pub fn set_client_power_hold(&mut self, hold: bool, now_ms: u64) -> Vec<PowerAction> {
        self.set_client_power_hold_checked(hold, now_ms, false)
            .unwrap_or_default()
    }

    /// Assert or release Guest `CmdPowerHold` (fail-closed `InhibitedByReverse` on release in Reverse).
    pub fn set_client_power_hold_checked(
        &mut self,
        hold: bool,
        now_ms: u64,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, AckStatus> {
        if !hold && reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        let mut actions = Vec::new();
        if hold {
            self.client_hold_requested = true;
            if !self.acc_on && !reverse_active && !self.lifecycle.is_quiescing() {
                if let PowerLifecycle::AccOffDebounce { started_ms, .. } = self.lifecycle {
                    if now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS {
                        actions.extend(self.enter_power_hold_or_quiesce(now_ms, started_ms));
                        return Ok(actions);
                    }
                } else if self.safe_shutdown.confirm_if_pending()
                    || self.battery.is_fresh_critical(now_ms)
                {
                    self.release_client_hold_state();
                    actions.extend(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms));
                    return Ok(actions);
                }
            }
            actions.extend(self.ensure_hw_power_hold_if(true));
        } else {
            let was_holding_post_drive = self.is_post_drive_hold_active();
            let debounce_elapsed = match self.lifecycle {
                PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                    now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS
                }
                _ => false,
            };
            self.release_client_hold_state();
            if !self.acc_on
                && !self.lifecycle.is_prewake()
                && !self.lifecycle.is_quiescing()
                && (was_holding_post_drive || debounce_elapsed)
            {
                actions.extend(self.begin_quiesce(ShutdownReason::AccOff, now_ms));
            }
        }
        Ok(actions)
    }

    /// Arm non-blocking board-side diagnostic flush polling inside the existing
    /// `GUEST_QUIESCE_BUDGET_MS` window. Strictly armed for `ShutdownReason::AccOff` so
    /// `LowVoltage` shutdowns proceed immediately on `CmdPowerdownReady` without firing a
    /// redundant second diagnostic flush.
    pub fn begin_quiesce_flush(&mut self) {
        if let PowerLifecycle::Quiescing {
            reason: ShutdownReason::AccOff,
            ref mut flush_pending,
            ..
        } = self.lifecycle
        {
            *flush_pending = true;
        }
    }

    /// Update board-side diagnostic flush completion inside the existing guest quiesce budget.
    pub fn poll_quiesce_flush(&mut self, done: bool) {
        if let PowerLifecycle::Quiescing {
            reason,
            ref mut flush_pending,
            ..
        } = self.lifecycle
        {
            if done || reason != ShutdownReason::AccOff {
                *flush_pending = false;
            }
        }
    }

    /// Arm or clear graceful LVDS power-sleep fade gating inside the existing `250 ms` quiesce
    /// budget. Strictly permitted for normal `AccOff` / `User` shutdowns; emergency `LowVoltage`
    /// and `Thermal` shutdowns unconditionally force `fade_pending = false` (`0 ms` delay).
    pub fn set_quiesce_fade_pending(&mut self, pending: bool) {
        if let PowerLifecycle::Quiescing {
            reason,
            ref mut fade_pending,
            ..
        } = self.lifecycle
        {
            *fade_pending =
                pending && matches!(reason, ShutdownReason::AccOff | ShutdownReason::User);
        }
    }

    /// Clear `fade_pending` once the LVDS fade-out and `SleepMode(6)` settle complete (or
    /// immediately on non-graceful shutdown reasons).
    pub fn poll_quiesce_fade(&mut self, done: bool) {
        if let PowerLifecycle::Quiescing {
            reason,
            ref mut fade_pending,
            ..
        } = self.lifecycle
        {
            if done || !matches!(reason, ShutdownReason::AccOff | ShutdownReason::User) {
                *fade_pending = false;
            }
        }
    }

    /// Retract a `PowerdownReady` / `PowerHold(false)` transition that never entered the VIP TX
    /// FIFO because a GPIO ACC-ON or Reverse edge intervened during the synchronous storage
    /// barrier, preserving the original quiesce reason and deadline for the next hardware drain.
    pub fn retract_unqueued_powerdown(&mut self, held: bool) {
        if let PowerLifecycle::PoweringDown {
            reason,
            started_ms,
            guest_acked,
            stealth_dark,
        } = self.lifecycle
        {
            self.lifecycle = PowerLifecycle::Quiescing {
                reason,
                started_ms,
                guest_acked,
                flush_pending: false,
                fade_pending: false,
                stealth_dark,
            };
            self.hw_power_hold = held;
        }
    }

    pub fn on_guest_powerdown_ready(&mut self, now_ms: u64) -> Vec<PowerAction> {
        self.on_guest_powerdown_ready_checked(now_ms, false)
            .unwrap_or_default()
    }

    /// Guest confirmed `$MZD_GUEST_DIR` flush complete (`CmdPowerdownReady`) at monotonic `now_ms`.
    pub fn on_guest_powerdown_ready_checked(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Result<Vec<PowerAction>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if let PowerLifecycle::Quiescing {
            ref mut guest_acked,
            flush_pending,
            fade_pending,
            ..
        } = self.lifecycle
        {
            *guest_acked = true;
            if !flush_pending && !fade_pending {
                return Ok(self.complete_quiesce(now_ms));
            }
        }
        Ok(Vec::new())
    }

    /// Synchronize power safety state on hardware Reverse engage / release transitions.
    pub fn on_reverse_changed(&mut self, engaged: bool, now_ms: u64) -> Vec<PowerAction> {
        if engaged {
            let mut actions = self.pause_quiescing_for_reverse(now_ms);
            actions.extend(self.ensure_hw_power_hold_if(true));
            return actions;
        }
        if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.safe_shutdown.confirm_if_pending();
            self.release_client_hold_state();
            return self.begin_quiesce(reason, now_ms);
        }
        if let Some(ss_actions) = self.resolve_pending_safe_shutdown(now_ms, false) {
            return ss_actions;
        }
        if !self.acc_on && self.client_hold_requested {
            if let PowerLifecycle::AccOffDebounce { started_ms, .. } = self.lifecycle {
                if now_ms.saturating_sub(started_ms) >= ACC_OFF_DEBOUNCE_MS {
                    return self.enter_power_hold_or_quiesce(now_ms, started_ms);
                }
            }
        }
        Vec::new()
    }

    pub fn tick(&mut self, now_ms: u64, reverse_active: bool) -> Vec<PowerAction> {
        if reverse_active {
            return self.tick_reverse(now_ms);
        }

        let mut actions = Vec::new();
        if let Some(reason) = self.deferred_shutdown_reason.take() {
            self.safe_shutdown.confirm_if_pending();
            self.release_client_hold_state();
            actions.extend(self.begin_quiesce(reason, now_ms));
        }

        if let Some(ss_actions) = self.resolve_pending_safe_shutdown(now_ms, false) {
            actions.extend(ss_actions);
        }

        match self.lifecycle {
            PowerLifecycle::PowerHold {
                started_ms,
                battery_anchor_ms,
            } => actions.extend(self.tick_power_hold(now_ms, started_ms, battery_anchor_ms)),
            PowerLifecycle::PreWake { started_ms } => {
                actions.extend(self.tick_prewake(now_ms, started_ms));
            }
            PowerLifecycle::AccOffDebounce { started_ms, .. } => {
                actions.extend(self.tick_acc_off_debounce(now_ms, started_ms));
            }
            PowerLifecycle::Running
            | PowerLifecycle::Quiescing { .. }
            | PowerLifecycle::AwaitingCanSleep { .. }
            | PowerLifecycle::PoweringDown { .. } => {}
        }

        if let PowerLifecycle::Quiescing {
            started_ms,
            guest_acked,
            flush_pending,
            fade_pending,
            ..
        } = self.lifecycle
        {
            let timed_out = now_ms.saturating_sub(started_ms) >= u64::from(GUEST_QUIESCE_BUDGET_MS);
            if (guest_acked && !flush_pending && !fade_pending) || timed_out {
                actions.extend(self.complete_quiesce(now_ms));
            }
        } else if let PowerLifecycle::AwaitingCanSleep { entered_ms, .. } = self.lifecycle {
            if self.can_sleep.public_can_state == Some(PUBLIC_CAN_STATE_SLEEP)
                || now_ms >= self.can_sleep_deadline_ms(entered_ms)
            {
                actions.extend(self.finish_powerdown());
            }
        }

        actions
    }

    fn tick_reverse(&mut self, now_ms: u64) -> Vec<PowerAction> {
        let mut actions = self.pause_quiescing_for_reverse(now_ms);
        let _ = self.resolve_pending_safe_shutdown(now_ms, true);
        actions.extend(self.ensure_hw_power_hold_if(true));
        actions
    }

    fn tick_power_hold(
        &mut self,
        now_ms: u64,
        started_ms: u64,
        battery_anchor_ms: u64,
    ) -> Vec<PowerAction> {
        if self.acc_on || !self.client_hold_requested {
            return Vec::new();
        }
        let cap = if self.battery.is_calibrated() {
            u64::from(MAX_POWER_HOLD_MS)
        } else {
            UNCALIBRATED_POWER_HOLD_MS
        }
        .min(u64::from(VIP_POWER_CUT_CEILING_MS));
        if now_ms.saturating_sub(started_ms) >= cap {
            self.release_client_hold_state();
            return self.begin_quiesce(ShutdownReason::AccOff, now_ms);
        }
        if self.battery.is_calibrated() {
            let last_atod = self.battery.ts_ms().unwrap_or(0).max(battery_anchor_ms);
            if now_ms.saturating_sub(last_atod) >= BATTERY_MAX_AGE_MS {
                self.release_client_hold_state();
                return self.begin_quiesce(ShutdownReason::LowVoltage, now_ms);
            }
        }
        Vec::new()
    }

    fn tick_prewake(&mut self, now_ms: u64, started_ms: u64) -> Vec<PowerAction> {
        if self.acc_on {
            return Vec::new();
        }
        let cap = self
            .cfg
            .prewake_timeout_ms
            .min(u64::from(MAX_POWER_HOLD_MS))
            .min(u64::from(VIP_POWER_CUT_CEILING_MS));
        let low_batt = self.battery.is_below_low_cutoff();
        let expired = now_ms.saturating_sub(started_ms) >= cap;
        if low_batt || expired {
            let reason = if low_batt {
                ShutdownReason::LowVoltage
            } else {
                ShutdownReason::AccOff
            };
            return self.begin_quiesce(reason, now_ms);
        }
        Vec::new()
    }

    fn tick_acc_off_debounce(&mut self, now_ms: u64, started_ms: u64) -> Vec<PowerAction> {
        if self.acc_on || now_ms.saturating_sub(started_ms) < ACC_OFF_DEBOUNCE_MS {
            return Vec::new();
        }
        if self.client_hold_requested {
            return self.enter_power_hold_or_quiesce(now_ms, started_ms);
        }
        let reason =
            if self.safe_shutdown.confirm_if_pending() || self.battery.is_fresh_critical(now_ms) {
                ShutdownReason::LowVoltage
            } else {
                ShutdownReason::AccOff
            };
        self.begin_quiesce(reason, now_ms)
    }

    /// Enter post-drive `PowerHold` strictly anchored to `acc_off_started_ms` (so total ACC-OFF
    /// elapsed time never exceeds `MAX_POWER_HOLD_MS` / `UNCALIBRATED_POWER_HOLD_MS` inside
    /// Renesas VIP's `53 s` power-cut ceiling), or fail closed directly into `Quiescing` if
    /// `0x00E1` / critical battery / elapsed hold cap has already tripped.
    pub(super) fn enter_power_hold_or_quiesce(
        &mut self,
        now_ms: u64,
        acc_off_started_ms: u64,
    ) -> Vec<PowerAction> {
        self.acc_off_anchor_ms = acc_off_started_ms;
        if self.safe_shutdown.confirm_if_pending() || self.battery.is_fresh_critical(now_ms) {
            self.release_client_hold_state();
            return self.begin_quiesce(ShutdownReason::LowVoltage, now_ms);
        }
        self.lifecycle = PowerLifecycle::PowerHold {
            started_ms: acc_off_started_ms,
            battery_anchor_ms: acc_off_started_ms,
        };
        let mut actions = self.ensure_hw_power_hold_if(true);
        actions.extend(self.tick_power_hold(now_ms, acc_off_started_ms, acc_off_started_ms));
        actions
    }

    /// Single SSOT expiry resolver for crank-debounced VIP `0x00E1` across `on_reverse_changed`,
    /// reverse-active `tick`, and normal `tick`.
    ///
    /// Cancels `SafeShutdownLatch` strictly when `self.acc_on && self.battery.is_proven_healthy(now_ms)`;
    /// otherwise fails closed to `Confirmed` (deferring under Reverse or beginning `LowVoltage` quiesce).
    fn resolve_pending_safe_shutdown(
        &mut self,
        now_ms: u64,
        reverse_active: bool,
    ) -> Option<Vec<PowerAction>> {
        let SafeShutdownLatch::PendingCrankDebounce { armed_at_ms } = self.safe_shutdown else {
            return None;
        };
        if self.lifecycle.is_quiescing()
            || now_ms.saturating_sub(armed_at_ms) < SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS
        {
            return None;
        }
        if self.acc_on && self.battery.is_proven_healthy(now_ms) {
            self.safe_shutdown = SafeShutdownLatch::None;
            return Some(Vec::new());
        }
        self.safe_shutdown = SafeShutdownLatch::Confirmed;
        if reverse_active {
            self.deferred_shutdown_reason = Some(ShutdownReason::LowVoltage);
            Some(Vec::new())
        } else {
            self.release_client_hold_state();
            Some(self.begin_quiesce(ShutdownReason::LowVoltage, now_ms))
        }
    }

    fn pause_quiescing_for_reverse(&mut self, now_ms: u64) -> Vec<PowerAction> {
        let (reason, stealth_dark, clear_pd) = match self.lifecycle {
            PowerLifecycle::Quiescing {
                reason,
                stealth_dark,
                ..
            }
            | PowerLifecycle::AwaitingCanSleep {
                reason,
                stealth_dark,
                ..
            } => (reason, stealth_dark, false),
            PowerLifecycle::PoweringDown {
                reason,
                stealth_dark,
                ..
            } => (reason, stealth_dark, true),
            _ => return Vec::new(),
        };
        self.deferred_shutdown_reason.get_or_insert(reason);
        self.lifecycle = if self.acc_on {
            PowerLifecycle::Running
        } else {
            PowerLifecycle::AccOffDebounce {
                started_ms: now_ms,
                stealth_dark,
            }
        };
        if clear_pd {
            vec![PowerAction::ClearPowerdownReady]
        } else {
            Vec::new()
        }
    }

    fn ensure_hw_power_hold_if(&mut self, needed: bool) -> Vec<PowerAction> {
        if needed && !self.hw_power_hold {
            self.hw_power_hold = true;
            vec![PowerAction::SetPowerHold(true)]
        } else {
            Vec::new()
        }
    }

    pub(super) fn release_client_hold_state(&mut self) {
        self.client_hold_requested = false;
        self.battery.reset_low_voltage_streak();
    }

    pub(super) fn begin_quiesce(
        &mut self,
        reason: ShutdownReason,
        now_ms: u64,
    ) -> Vec<PowerAction> {
        if self.lifecycle.is_quiescing() {
            return Vec::new();
        }
        if matches!(self.lifecycle, PowerLifecycle::Running) {
            self.acc_off_anchor_ms = now_ms;
        }
        let stealth_dark = self.lifecycle.is_stealth_dark();
        self.lifecycle = PowerLifecycle::Quiescing {
            reason,
            started_ms: now_ms,
            guest_acked: false,
            flush_pending: false,
            fade_pending: false,
            stealth_dark,
        };
        vec![PowerAction::EmitShutdown {
            reason,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    }

    fn complete_quiesce(&mut self, now_ms: u64) -> Vec<PowerAction> {
        let PowerLifecycle::Quiescing {
            reason,
            started_ms,
            guest_acked,
            stealth_dark,
            ..
        } = self.lifecycle
        else {
            return self.finish_powerdown();
        };
        let graceful = matches!(reason, ShutdownReason::AccOff | ShutdownReason::User);
        if !graceful
            || !self.can_sleep.enabled
            || self.can_sleep.public_can_state == Some(PUBLIC_CAN_STATE_SLEEP)
            || now_ms >= self.can_sleep_deadline_ms(now_ms)
        {
            return self.finish_powerdown();
        }
        self.release_client_hold_state();
        self.lifecycle = PowerLifecycle::AwaitingCanSleep {
            reason,
            started_ms,
            entered_ms: now_ms,
            guest_acked,
            stealth_dark,
        };
        Vec::new()
    }

    pub(super) fn finish_powerdown(&mut self) -> Vec<PowerAction> {
        if self.lifecycle.is_powering_down() {
            return Vec::new();
        }
        let (reason, started_ms, guest_acked, stealth_dark) = match self.lifecycle {
            PowerLifecycle::Quiescing {
                reason,
                started_ms,
                guest_acked,
                stealth_dark,
                ..
            }
            | PowerLifecycle::AwaitingCanSleep {
                reason,
                started_ms,
                guest_acked,
                stealth_dark,
                ..
            } => (reason, started_ms, guest_acked, stealth_dark),
            other => (ShutdownReason::AccOff, 0, false, other.is_stealth_dark()),
        };
        self.lifecycle = PowerLifecycle::PoweringDown {
            reason,
            started_ms,
            guest_acked,
            stealth_dark,
        };
        self.release_client_hold_state();
        self.hw_power_hold = false;
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    }
}
