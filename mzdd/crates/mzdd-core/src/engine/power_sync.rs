// SPDX-License-Identifier: GPL-3.0-or-later
//! Power actions, ACC/GPIO106 transitions, GPIO43 Reverse coordination, camera power, and power tick.

use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use crate::bus::HwBusCommand;
use crate::power::{
    DisplayPowerMode, PowerAction, PowerPhase, ACC_OFF_DEBOUNCE_MS, SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS,
};
use mzd_protocol::{HalEvent, IgnitionState, ShutdownReason};

impl MzdCoreEngine {
    pub(super) fn record_power_diag(
        &mut self,
        now_ms: u64,
        msg: String,
        out: &mut EngineStepOutput,
    ) {
        self.flight.record(now_ms, "power", &msg);
        out.power_logs.push(msg);
    }

    pub(super) fn on_display_power_sleep(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if self.power.power_phase() == PowerPhase::PowerHold {
            if self.is_display_modeset_ready() && !self.dual_rev.is_effective_reverse() {
                let _ = self.backlight.begin_power_sleep_fade(now_ms);
            } else {
                self.backlight.snap_power_sleep_dark();
            }
        }
        out.desired_pwm = Some(self.effective_lvds_pwm());
        self.clear_hud_for_safety("power_sleep", now_ms, out);
        self.hud_tx.on_power_sleep();
        self.sync_camera_power(now_ms, out);
        self.sync_audio_output_ready(now_ms, out);
    }

    fn handle_emit_shutdown_action(
        &mut self,
        reason: ShutdownReason,
        deadline_ms: u32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        out.persistence.guest_storage_sync = true;
        let rev = self.dual_rev.is_effective_reverse();
        let graceful = matches!(reason, ShutdownReason::AccOff | ShutdownReason::User);
        if graceful && !rev && self.is_display_modeset_ready() {
            let fade_armed = self.backlight.begin_power_sleep_fade(now_ms);
            self.power.set_quiesce_fade_pending(fade_armed);
        } else {
            self.backlight.snap_power_sleep_dark();
            self.power.set_quiesce_fade_pending(false);
        }
        out.desired_pwm = Some(self.effective_lvds_pwm());
        self.on_audio_acc_off();
        self.clear_hud_for_safety("shutdown", now_ms, out);
        self.hud_tx.on_power_sleep();
        for kind in self.eco.flush_pending_releases() {
            let cmd = HwBusCommand::MaintenanceRelease(kind);
            let tx_suffix = self.format_bus_tx_suffix(cmd);
            self.flight.record(
                now_ms,
                "maint",
                &format!("maint_release reason=shutdown kind={kind:?}{tx_suffix}"),
            );
            out.bus_tx.push(cmd);
        }
        if !rev {
            self.audio.set_stealth_muted(true);
            out.audio_hw = Some(self.audio.hw_target());
            out.bus_tx.push(HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            });
        }
        out.hal_events.push(HalEvent::ShutdownRequested {
            reason,
            deadline_ms,
        });
        self.record_power_diag(
            now_ms,
            format!(
                "shutdown_requested reason={reason:?} deadline_ms={deadline_ms} acc={} safe_shutdown={} batt_mv={:?} batt_fresh={}",
                self.power.acc_on(),
                self.power.is_safe_shutdown_seen(),
                self.power.battery_mv(),
                self.power.is_battery_fresh(now_ms),
            ),
            out,
        );
        self.warnings
            .on_shutdown_requested(now_ms, &mut self.flight, out);
    }

    pub(super) fn apply_power_actions(
        &mut self,
        actions: Vec<PowerAction>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        for a in actions {
            match a {
                PowerAction::SetPowerHold(h) => out.bus_tx.push(HwBusCommand::PowerHold(h)),
                PowerAction::EmitShutdown {
                    reason,
                    deadline_ms,
                } => self.handle_emit_shutdown_action(reason, deadline_ms, now_ms, out),
                PowerAction::SignalPowerdownReady => {
                    self.backlight.snap_power_sleep_dark();
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persistence.guest_storage_sync = true;
                    out.bus_tx.push(HwBusCommand::PowerdownReady);
                    self.record_power_diag(
                        now_ms,
                        format!(
                            "powerdown_ready vip_tx=0x0051:1,0x0043:0 stop_hb=true public_can={:?} guest_ack={} batt_mv={:?}",
                            self.power.public_can_state(),
                            self.power.guest_powerdown_acked(),
                            self.power.battery_mv()
                        ),
                        out,
                    );
                }
                PowerAction::ClearPowerdownReady => {
                    out.bus_tx.push(HwBusCommand::ClearPowerdownReady);
                    self.record_power_diag(
                        now_ms,
                        format!(
                            "powerdown_ready_cleared vip_tx=0x0051:0 batt_mv={:?}",
                            self.power.battery_mv()
                        ),
                        out,
                    );
                }
                PowerAction::SyncStealth {
                    stealth_dark,
                    stealth_muted,
                } => {
                    if stealth_dark {
                        self.backlight.set_stealth_dark(true);
                    } else {
                        self.backlight.wake_from_stealth_dark(now_ms);
                    }
                    self.audio.set_stealth_muted(stealth_muted);
                    if stealth_dark {
                        self.clear_hud_for_safety("stealth", now_ms, out);
                        self.hud_tx.on_power_sleep();
                    }
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    if !stealth_dark && self.is_display_modeset_ready() {
                        out.lvds_wake_requested = true;
                    }
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
            }
        }
        self.sync_audio_output_ready(now_ms, out);
    }

    pub(super) fn sync_reverse_change(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev_now = self.dual_rev.is_effective_reverse();
        if self.guest.take_reverse_change(rev_now) {
            self.flight.record(
                now_ms,
                "reverse",
                &format!(
                    "engaged={rev_now} source={:?}",
                    self.dual_rev.primary_source()
                ),
            );
            let prev_phase = self.power.power_phase();
            let prev_display_mode = self.power.display_power_mode();
            let was_display_asleep = !prev_display_mode.is_awake();
            let was_fading_lit =
                self.backlight.is_power_sleep_fading_out() && self.backlight.hardware_pwm() > 0;
            let need_rev_wake =
                rev_now && was_display_asleep && !was_fading_lit && self.is_display_modeset_ready();
            let was_quiescing = self.power.is_quiescing();
            if self.backlight.set_reverse(rev_now, now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if need_rev_wake {
                    out.lvds_wake_requested = true;
                }
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
            let p_acts = self.power.on_reverse_changed(rev_now, now_ms);
            if rev_now && self.power.display_power_mode().is_awake() {
                // Reverse paused a non-stealth Quiescing back to AccOffDebounce (Awake):
                // clear power_sleep underneath Reverse so Reverse exit into deferred AccOff
                // glides smoothly through fade-out instead of hard-cutting 5000 -> 0.
                let _ = self.backlight.wake_from_power_sleep(now_ms);
            }
            let now_display_asleep = !self.power.display_power_mode().is_awake();
            if (rev_now && was_display_asleep) || now_display_asleep != was_display_asleep {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if need_rev_wake {
                    out.lvds_wake_requested = true;
                }
            }
            let power_changed = !p_acts.is_empty()
                || self.power.power_phase() != prev_phase
                || self.power.display_power_mode() != prev_display_mode
                || self.power.is_quiescing() != was_quiescing;
            if !p_acts.is_empty() {
                self.apply_power_actions(p_acts, now_ms, out);
            }
            if !rev_now
                && prev_display_mode.is_awake()
                && self.power.power_phase() == PowerPhase::PowerHold
            {
                self.on_display_power_sleep(now_ms, out);
            }
            if power_changed {
                out.hal_events.push(self.power.to_hal_event(now_ms));
            }
            if rev_now {
                self.clear_hud_for_safety("reverse", now_ms, out);
            }
            out.hal_events.push(HalEvent::Reverse {
                engaged: rev_now,
                source: self.dual_rev.primary_source(),
            });
            out.hal_events.push(self.lifecycle_event(now_ms));
            if !rev_now {
                self.drm.clear_guest_yielded();
            }
            self.sync_camera_power(now_ms, out);
            self.evaluate_drm_failover(now_ms, out);
            if !rev_now {
                self.try_sync_persisted_hud_settings(now_ms, out);
            }
        }
    }

    pub(super) fn sync_audio_and_display_on_acc_transition(
        &mut self,
        was_acc: bool,
        prev_display_mode: DisplayPowerMode,
        was_quiescing: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let was_display_asleep = !prev_display_mode.is_awake();
        if self.is_tau_audio_allowed() && (!was_acc || was_display_asleep) {
            // Reverse can pause Quiescing back to AccOffDebounce before the rising ACC edge.
            // Clear shutdown stealth-mute on a genuine wake even when `was_quiescing` is
            // already false; the driver's own entertainment mute remains independent.
            let prev_hw = self.audio.hw_target();
            self.audio.set_stealth_muted(false);
            if was_quiescing || self.audio.hw_target() != prev_hw {
                out.audio_hw = Some(self.audio.hw_target());
            }
            if was_quiescing {
                self.flight
                    .record(now_ms, "power", "acc_on cancelled_shutdown rearm_tau=true");
            }
            // TAU & Bose external amp power down during Door-Open Stealth Pre-Wake,
            // ACC-OFF PowerHold, and Quiescing. Arm the post-ACC wake window instead of
            // firing CMUMEDIA at `T_acc + 0 ms` while the amp is still powered off.
            self.on_audio_acc_wake(now_ms);
            self.hud_tx.on_power_sleep();
            self.oem.settings.clear_pending_tx();
            if was_display_asleep {
                self.oem.settings.rearm_hud_boot_sync_after_sleep();
            }
            self.audio_sync.reset_on_acc_wake();
            if let Some(sim_ready) = self.audio_sync.sim_tau_present() {
                self.audio.tau_gate.set_session_ready_for_sim(sim_ready);
            }
            out.bus_tx.push(HwBusCommand::TauQueryStatus);
            out.bus_tx.push(HwBusCommand::TauGetPromptVolumes);
        } else if was_acc && !self.power.acc_on() {
            self.on_audio_acc_off();
            self.audio_sync.clear_deferred();
            self.oem.settings.clear_pending_tx();
            self.clear_hud_for_safety("acc_off", now_ms, out);
            self.hud_tx.on_power_sleep();
            if prev_display_mode.is_awake() && self.power.power_phase() == PowerPhase::PowerHold {
                self.on_display_power_sleep(now_ms, out);
            } else if !self.power.display_power_mode().is_awake() {
                out.desired_pwm = Some(self.effective_lvds_pwm());
            }
        }
        // Keep backlight wake tied strictly to physical ACC-ON / Awake display recovery.
        if self.power.display_power_mode().is_awake()
            && ((!was_acc && self.power.acc_on()) || was_display_asleep)
        {
            let was_fading_lit =
                self.backlight.is_power_sleep_fading_out() && self.backlight.hardware_pwm() > 0;
            if self.backlight.wake_from_power_sleep(now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
            }
            if !was_acc && self.power.acc_on() && self.backlight.on_acc_on(now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
            if was_display_asleep {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if self.is_display_modeset_ready() && !was_fading_lit {
                    out.lvds_wake_requested = true;
                }
            }
        }
        self.sync_audio_output_ready(now_ms, out);
    }

    fn record_acc_off_debounce_cancel(
        &mut self,
        source: &str,
        prev_acc_off_since: Option<u64>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let elapsed = prev_acc_off_since
            .map(|t0| now_ms.saturating_sub(t0))
            .unwrap_or(0);
        self.record_power_diag(
            now_ms,
            format!(
                "acc_off_debounce_cancel src={source} elapsed_ms={elapsed} batt_mv={:?}",
                self.power.battery_mv()
            ),
            out,
        );
    }

    pub(super) fn apply_acc_changed(
        &mut self,
        on: bool,
        source: &str,
        from_gpio106: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let was_acc = self.power.acc_on();
        let prev_phase = self.power.power_phase();
        let prev_display_mode = self.power.display_power_mode();
        let prev_acc_off_since = self.power.acc_off_since_ms();
        let was_ss_pending = self.power.is_safe_shutdown_pending();
        let was_quiescing = self.power.is_quiescing();
        let rev = self.dual_rev.is_effective_reverse();
        let acts = if from_gpio106 {
            self.power.on_gpio106_acc(on, now_ms, rev)
        } else {
            self.power.on_acc_changed_with_reverse(on, now_ms, rev)
        };
        let new_phase = self.power.power_phase();
        self.record_power_diag(
            now_ms,
            format!(
                "acc_changed={on} src={source} phase={new_phase:?} batt_mv={:?}",
                self.power.battery_mv()
            ),
            out,
        );
        if prev_phase != PowerPhase::AccOffDebounce && new_phase == PowerPhase::AccOffDebounce {
            self.record_power_diag(
                now_ms,
                format!(
                    "acc_off_debounce_start debounce_ms={ACC_OFF_DEBOUNCE_MS} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        } else if prev_phase == PowerPhase::AccOffDebounce && new_phase == PowerPhase::Running {
            self.record_acc_off_debounce_cancel(source, prev_acc_off_since, now_ms, out);
        }
        if was_ss_pending
            && !self.power.is_safe_shutdown_pending()
            && !self.power.is_quiescing()
            && !self.power.has_deferred_shutdown()
        {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_cancelled reason=acc_recovery src={source} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            was_acc,
            prev_display_mode,
            was_quiescing,
            now_ms,
            out,
        );
        self.sync_camera_power(now_ms, out);
        out.hal_events.push(self.power.to_hal_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
        self.warnings
            .on_acc_changed(self.power.acc_on(), now_ms, &mut self.flight, out);
        self.try_sync_persisted_hud_settings(now_ms, out);
    }

    pub(super) fn handle_bus_ignition_changed(
        &mut self,
        ign: IgnitionState,
        now_ms: u64,
        out: &mut EngineStepOutput,
        need_lifecycle: &mut bool,
    ) {
        let prev_acc = self.power.acc_on();
        let prev_ign = self.power.ignition;
        let prev_phase = self.power.power_phase();
        let prev_display_mode = self.power.display_power_mode();
        let prev_acc_off_since = self.power.acc_off_since_ms();
        let was_quiescing = self.power.is_quiescing();
        let acts = self.power.on_ignition(ign, now_ms);
        let had_actions = !acts.is_empty();
        let new_phase = self.power.power_phase();
        if prev_phase == PowerPhase::AccOffDebounce && new_phase == PowerPhase::Running {
            self.record_acc_off_debounce_cancel("ign", prev_acc_off_since, now_ms, out);
        }
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            prev_acc,
            prev_display_mode,
            was_quiescing,
            now_ms,
            out,
        );
        if self.power.ignition != prev_ign
            || self.power.acc_on() != prev_acc
            || self.power.power_phase() != prev_phase
            || self.power.display_power_mode() != prev_display_mode
            || had_actions
        {
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }
        if self.power.acc_on() != prev_acc {
            self.sync_camera_power(now_ms, out);
            *need_lifecycle = true;
            self.evaluate_drm_failover(now_ms, out);
        }
        self.warnings
            .on_ignition_and_acc(self.power.acc_on(), ign, now_ms, &mut self.flight, out);
        self.try_sync_persisted_hud_settings(now_ms, out);
    }

    pub(super) fn handle_bus_public_can_status(
        &mut self,
        state: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let rev = self.dual_rev.is_effective_reverse();
        let acts = self.power.on_public_can_status(state, rev);
        if !acts.is_empty() {
            self.apply_power_actions(acts, now_ms, out);
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }
    }

    pub(super) fn handle_bus_safe_shutdown(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let prev_phase = self.power.power_phase();
        let was_pending = self.power.is_safe_shutdown_pending();
        let was_deferred = self.power.has_deferred_shutdown();
        let acts = self.power.on_safe_shutdown_with_reverse(now_ms, rev);
        let fired = acts.iter().any(|a| {
            matches!(
                a,
                PowerAction::EmitShutdown { .. }
                    | PowerAction::SignalPowerdownReady
                    | PowerAction::SetPowerHold(false)
            )
        }) || (!was_deferred && self.power.has_deferred_shutdown());
        if self.power.is_safe_shutdown_pending() && !was_pending {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_armed debounce_ms={SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS} phase={:?} acc={} batt_mv={:?}",
                    self.power.power_phase(),
                    self.power.acc_on(),
                    self.power.battery_mv()
                ),
                out,
            );
        } else if fired {
            self.record_power_diag(
                now_ms,
                format!(
                    "safe_shutdown_fired immediate=true phase={prev_phase:?} rev={rev} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        self.apply_power_actions(acts, now_ms, out);
        if !rev && self.power.quiesce_reason() == Some(ShutdownReason::LowVoltage) {
            self.backlight.snap_power_sleep_dark();
            out.desired_pwm = Some(self.effective_lvds_pwm());
        }
        out.hal_events.push(self.power.to_hal_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
    }

    pub(super) fn handle_bus_battery_mv(
        &mut self,
        mv: u16,
        now_ms: u64,
        out: &mut EngineStepOutput,
        need_lifecycle: &mut bool,
    ) {
        let rev = self.dual_rev.is_effective_reverse();
        let prev_phase = self.power.power_phase();
        let was_deferred = self.power.has_deferred_shutdown();
        let (accepted, acts) = self.power.on_battery_sample(mv, now_ms, rev);
        if accepted.is_some() {
            let tripped = acts.iter().any(|a| {
                matches!(
                    a,
                    PowerAction::EmitShutdown {
                        reason: ShutdownReason::LowVoltage,
                        ..
                    } | PowerAction::SignalPowerdownReady
                        | PowerAction::SetPowerHold(false)
                )
            }) || (!was_deferred && self.power.has_deferred_shutdown());
            if tripped {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "low_voltage_trip mv={mv} phase={prev_phase:?}->{:?} rev={rev}",
                        self.power.power_phase()
                    ),
                    out,
                );
            }
            self.apply_power_actions(acts, now_ms, out);
            out.hal_events.push(self.power.to_hal_event(now_ms));
            *need_lifecycle = true;
        }
    }

    pub(super) fn record_awaiting_can_sleep_if_entered(
        &mut self,
        was_awaiting_can: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if !was_awaiting_can && self.power.is_awaiting_can_sleep() {
            self.record_power_diag(
                now_ms,
                format!(
                    "awaiting_can_sleep public_can={:?} deadline_ms={:?} batt_mv={:?}",
                    self.power.public_can_state(),
                    self.power.quiesce_deadline_ms(),
                    self.power.battery_mv(),
                ),
                out,
            );
        }
    }

    pub(super) fn tick_power(&mut self, now_ms: u64, rev: bool, out: &mut EngineStepOutput) {
        let prev_phase = self.power.power_phase();
        let prev_display_mode = self.power.display_power_mode();
        let was_quiescing = self.power.is_quiescing();
        let was_awaiting_can = self.power.is_awaiting_can_sleep();
        let was_ss_pending = self.power.is_safe_shutdown_pending();
        let was_ss_seen = self.power.is_safe_shutdown_seen();
        let was_deferred = self.power.has_deferred_shutdown();
        let p_acts = self.power.tick(now_ms, rev);
        let new_phase = self.power.power_phase();
        self.record_awaiting_can_sleep_if_entered(was_awaiting_can, now_ms, out);
        let emit_shutdown_reason = p_acts.iter().find_map(|a| match a {
            PowerAction::EmitShutdown { reason, .. } => Some(*reason),
            _ => None,
        });
        if was_ss_pending && !self.power.is_safe_shutdown_pending() {
            if emit_shutdown_reason.is_some()
                || (!was_deferred && self.power.has_deferred_shutdown())
            {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "safe_shutdown_fired immediate=false acc={} rev={rev} batt_mv={:?}",
                        self.power.acc_on(),
                        self.power.battery_mv()
                    ),
                    out,
                );
            } else {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "safe_shutdown_cancelled reason=debounce_cleared acc={} batt_mv={:?}",
                        self.power.acc_on(),
                        self.power.battery_mv()
                    ),
                    out,
                );
            }
        }
        if prev_phase == PowerPhase::AccOffDebounce {
            if let Some(reason) = emit_shutdown_reason {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "acc_off_debounce_expire reason={reason:?} batt_mv={:?}",
                        self.power.battery_mv()
                    ),
                    out,
                );
            } else if new_phase == PowerPhase::PowerHold {
                self.record_power_diag(
                    now_ms,
                    format!(
                        "acc_off_debounce_enter_power_hold batt_mv={:?}",
                        self.power.battery_mv()
                    ),
                    out,
                );
            }
        } else if !was_ss_pending && emit_shutdown_reason == Some(ShutdownReason::LowVoltage) {
            self.record_power_diag(
                now_ms,
                format!(
                    "low_voltage_trip phase={prev_phase:?}->{new_phase:?} batt_mv={:?}",
                    self.power.battery_mv()
                ),
                out,
            );
        }
        let new_display_mode = self.power.display_power_mode();
        let power_changed = !p_acts.is_empty()
            || new_phase != prev_phase
            || new_display_mode != prev_display_mode
            || self.power.is_quiescing() != was_quiescing;
        if !p_acts.is_empty() {
            self.apply_power_actions(p_acts, now_ms, out);
        }
        if prev_display_mode.is_awake() && !new_display_mode.is_awake() {
            self.on_display_power_sleep(now_ms, out);
        }
        if power_changed {
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }
        if self.power.is_safe_shutdown_seen() != was_ss_seen {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
    }

    /// Apply a debounced edge from Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`, active-low).
    pub fn on_gpio106_acc(&mut self, acc_on: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.apply_acc_changed(acc_on, "gpio106", true, now_ms, &mut out);
        out.hal_events.push(self.lifecycle_event(now_ms));
        out
    }

    pub fn on_gpio43_edge(&mut self, engaged: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.dual_rev.set_gpio(engaged);
        self.sync_reverse_change(now_ms, &mut out);
        out
    }
}
