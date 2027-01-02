// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-destructure exhaustive hardware bus event dispatcher (zero wildcards, zero double-match).

use super::hud::HudEquipmentUpdate;
use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use crate::audio::CachedLastMode;
use crate::bus::{
    AmpStatus1Snapshot, EcoBusDelta, HwBusCommand, HwBusEvent, MaintBusDelta,
    VehicleSettingsBusDelta, VipPowerDiagEvent,
};
use crate::eco::EcoStepOutput;
use mzd_protocol::{
    GnssFixObservation, HalEvent, TimeObservation, TimeSource, VehicleCapabilitiesEvent,
    VehicleGear,
};

impl MzdCoreEngine {
    /// Record a live VIP link heartbeat/ACK frame so `StaleVip` clears immediately even when VIP
    /// only replies with `ACK` frames between data bursts.
    pub fn on_bus_alive(&mut self, now_ms: u64) -> EngineStepOutput {
        let was_alive = self.telem.record_bus_rx(now_ms);
        let mut out = EngineStepOutput::default();
        if !was_alive {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    pub(super) fn apply_eco_step(
        &mut self,
        eco_step: EcoStepOutput,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if let Some(eq) = eco_step.persist_ieloop_equipped {
            self.warnings.on_ieloop_equipped(eq);
            self.telem
                .set_ieloop_equipped(eq, now_ms, &mut self.flight, out);
        }
        if let Some(ev) = eco_step.emit_eco {
            out.hal_events.push(HalEvent::EnergyEconomy(ev));
        }
        if let Some(ev) = eco_step.emit_maint {
            out.hal_events.push(HalEvent::Maintenance(ev));
        }
        if let Some(line) = eco_step.eco_flight_log {
            self.flight.record(now_ms, "eco", &line);
        }
        if let Some(line) = eco_step.maint_flight_log {
            self.flight.record(now_ms, "maint", &line);
        }
        for kind in eco_step.maint_releases {
            let cmd = HwBusCommand::MaintenanceRelease(kind);
            let tx_suffix = self.format_bus_tx_suffix(cmd);
            self.flight.record(
                now_ms,
                "maint",
                &format!("maint_release kind={kind:?}{tx_suffix}"),
            );
            out.bus_tx.push(cmd);
        }
    }

    fn finish_vehicle_settings_step(
        &mut self,
        policy_changed: bool,
        vs_step: crate::settings::VehicleSettingsStep,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if policy_changed || vs_step.hello_changed {
            out.broadcast_hello = true;
        }
        if !vs_step.newly_discovered.is_empty() {
            let names: Vec<&str> = vs_step
                .newly_discovered
                .iter()
                .map(|k| k.as_str())
                .collect();
            self.flight.record(
                now_ms,
                "veh_setting",
                &format!(
                    "veh_settings_discovered count={} mask=0x{:08x} door_lock={:?} keys={}",
                    names.len(),
                    self.oem.verified_bcm_mask(),
                    self.oem.settings.door_lock_variant(),
                    names.join(","),
                ),
            );
        }
        out.hal_events.extend(vs_step.events);
    }

    fn handle_bus_vehicle_settings_rx(
        &mut self,
        delta: &VehicleSettingsBusDelta,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let policy_changed = self
            .oem
            .settings
            .sync_policy(self.oem.policy.bcm_live_tx, self.oem.policy.hud_live_tx);
        let vs_step = self.oem.settings.on_rx(delta, now_ms);
        self.finish_vehicle_settings_step(policy_changed, vs_step, now_ms, out);
    }

    fn handle_bus_ica_type(&mut self, ica: u8, now_ms: u64, out: &mut EngineStepOutput) {
        self.warnings
            .on_bus_ica_type(ica, now_ms, &mut self.flight, out);
        let policy_changed = self
            .oem
            .settings
            .sync_policy(self.oem.policy.bcm_live_tx, self.oem.policy.hud_live_tx);
        let vs_step = self.oem.settings.on_ica_type(ica, now_ms);
        self.finish_vehicle_settings_step(policy_changed, vs_step, now_ms, out);
    }

    fn handle_bus_illumination(
        &mut self,
        night_mode: bool,
        dimmer_level: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self
            .backlight
            .on_can_illumination(night_mode, dimmer_level, now_ms)
        {
            let eff_night = self.backlight.effective_night_mode();
            self.flight.record(
                now_ms,
                "display",
                &format!(
                    "illumination night={eff_night} can_night={night_mode} dimmer={dimmer_level}"
                ),
            );
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            out.hal_events.push(self.vehicle_event());
        }
    }

    fn handle_bus_wheel_speed(
        &mut self,
        speed_kph_x10: u16,
        gear: VehicleGear,
        now_ms: u64,
        out: &mut EngineStepOutput,
        need_lifecycle: &mut bool,
    ) {
        if self.telem.on_wheel_speed(speed_kph_x10, gear, now_ms) {
            *need_lifecycle = true;
            self.evaluate_drm_failover(now_ms, out);
        }
        out.hal_events.push(self.vehicle_event());
    }

    fn handle_bus_capabilities(
        &mut self,
        delta: &VehicleCapabilitiesEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if delta.is_empty() {
            return;
        }
        self.telem
            .on_vehicle_capabilities(delta, now_ms, &mut self.flight, out);
        self.warnings.apply_capabilities_trim(
            delta,
            self.telem.ieloop_equipped(),
            now_ms,
            &mut self.flight,
            out,
        );
        let policy_changed = self
            .oem
            .settings
            .sync_policy(self.oem.policy.bcm_live_tx, self.oem.policy.hud_live_tx);
        let vs_step = self.oem.settings.on_capabilities(delta, now_ms);
        self.finish_vehicle_settings_step(policy_changed, vs_step, now_ms, out);
    }

    fn handle_bus_eco_update(
        &mut self,
        delta: &EcoBusDelta,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.warnings
            .apply_eco_trim(delta, self.telem.ieloop_equipped());
        let eco_step = self.eco.on_eco_delta(delta, now_ms);
        self.apply_eco_step(eco_step, now_ms, out);
        self.warnings
            .recompute_all_gates(now_ms, &mut self.flight, out);
    }

    fn handle_bus_maint_update(
        &mut self,
        delta: &MaintBusDelta,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.warnings.apply_maint_trim(delta);
        let eco_step = self.eco.on_maint_delta(delta);
        self.apply_eco_step(eco_step, now_ms, out);
        self.warnings
            .recompute_all_gates(now_ms, &mut self.flight, out);
    }

    fn handle_bus_door_unlock_wake(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let acts = self.power.on_door_unlock(now_ms);
        if !acts.is_empty() {
            self.flight
                .record(now_ms, "power", "prewake source=vip_unlock");
        }
        self.apply_power_actions(acts, now_ms, out);
        out.hal_events.push(HalEvent::DoorUnlockWake);
        out.hal_events.push(self.power.to_hal_event(now_ms));
    }

    fn handle_bus_reverse_raw(&mut self, raw: bool, now_ms: u64, out: &mut EngineStepOutput) {
        if let Some(latched) = self.vip_debouncer.update(raw, now_ms) {
            self.dual_rev.set_vip(latched);
            self.sync_reverse_change(now_ms, out);
        }
    }

    fn handle_bus_time_obs(
        &mut self,
        mut obs: TimeObservation,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if obs.observed_mono_ms == 0 {
            obs.observed_mono_ms = now_ms;
        }
        out.hal_events.push(self.time_sources.record(obs));
    }

    fn handle_bus_hello(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.set_hal_ready(true);
        self.flight.record(
            now_ms,
            "vip",
            "MSG_SYS_HELLO vbs_tau_probe_tx 0x0144+0x01d5+0x0241+0x0244",
        );
        self.try_sync_persisted_hud_settings(now_ms, out);
    }

    fn handle_bus_vbs_ready(&mut self, now_ms: u64) {
        self.audio.tau_gate.on_vbs_ready(now_ms);
        self.flight.record(now_ms, "vip", "MSG_VBS_READY");
    }

    fn handle_bus_acc(&mut self, on: bool, now_ms: u64, out: &mut EngineStepOutput, nl: &mut bool) {
        self.apply_acc_changed(on, "vip", false, now_ms, out);
        *nl = true;
    }

    fn handle_bus_safe_sd(&mut self, now_ms: u64, out: &mut EngineStepOutput, nl: &mut bool) {
        self.handle_bus_safe_shutdown(now_ms, out);
        *nl = true;
    }

    fn handle_bus_amp_trim(&mut self, bose_amp: bool, now_ms: u64, out: &mut EngineStepOutput) {
        let snap = AmpStatus1Snapshot {
            bose_amp: Some(bose_amp),
            ..AmpStatus1Snapshot::default()
        };
        self.handle_amp_status1(snap, now_ms, out);
    }

    fn handle_bus_eco_pulses(
        &mut self,
        odo_roll_count: u8,
        fuel_pulse: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let step = self.eco.on_pulses(odo_roll_count, fuel_pulse, now_ms);
        self.apply_eco_step(step, now_ms, out);
    }

    fn handle_bus_gear(&mut self, gear: VehicleGear, out: &mut EngineStepOutput) {
        if self.telem.on_gear(gear) {
            out.hal_events.push(self.vehicle_event());
        }
    }

    fn handle_bus_parking_brake(&mut self, engaged: bool, out: &mut EngineStepOutput) {
        if self.telem.on_parking_brake(engaged) {
            out.hal_events.push(self.vehicle_event());
        }
    }

    fn handle_bus_dimmer(&mut self, level: u8, out: &mut EngineStepOutput) {
        if self.backlight.on_can_dimmer_level(level) {
            out.hal_events.push(self.vehicle_event());
        }
    }

    fn handle_bus_steering(&mut self, deg_x10: i16, out: &mut EngineStepOutput) {
        if self.telem.on_steering_angle(deg_x10) {
            out.hal_events.push(self.vehicle_event());
        }
    }

    fn handle_bus_vip_switch(
        &mut self,
        msg_id: u16,
        key: Option<mzd_protocol::CarKey>,
        pressed: bool,
        now_ms: u64,
    ) {
        self.flight.record(
            now_ms,
            "input",
            &format!("vip_sw 0x{msg_id:04x} key={key:?} pressed={pressed}"),
        );
    }

    fn handle_bus_hud_equip(
        &mut self,
        upd: HudEquipmentUpdate,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.hud.on_bus_equipment(
            upd,
            &mut self.oem,
            &mut self.hud_tx,
            now_ms,
            &mut self.flight,
            out,
        );
        self.try_sync_persisted_hud_settings(now_ms, out);
    }

    fn handle_bus_vip_power_diag(
        &mut self,
        diag: VipPowerDiagEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.vip_diag.observe(diag, now_ms, &mut self.flight, out);
        if let VipPowerDiagEvent::PublicCanStatus { state, .. } = diag {
            self.handle_bus_public_can_status(state, now_ms, out);
        }
    }

    fn dispatch_bus_event(
        &mut self,
        ev: &HwBusEvent,
        t: u64,
        o: &mut EngineStepOutput,
        nl: &mut bool,
    ) {
        use HwBusEvent as E;
        // Single-destructure exhaustive match over all `HwBusEvent` variants (zero wildcards).
        let f = &mut self.flight;
        match ev {
            E::BusHello => self.handle_bus_hello(t, o),
            E::VbsReady => self.handle_bus_vbs_ready(t),
            E::HeartbeatRequest => {}
            E::Input(inp) => self.process_input(*inp, t, o),
            E::VipSwitchRaw {
                msg_id: m,
                key: k,
                pressed: p,
            } => {
                self.handle_bus_vip_switch(*m, *k, *p, t);
            }
            E::ReverseRaw(raw) => self.handle_bus_reverse_raw(*raw, t, o),
            E::VipPowerDiag(d) => self.handle_bus_vip_power_diag(*d, t, o),
            E::AccChanged(on) => self.handle_bus_acc(*on, t, o, nl),
            E::IgnitionChanged(ign) => self.handle_bus_ignition_changed(*ign, t, o, nl),
            E::IgnitionCtrlRaw(raw) => self.warnings.on_ignition_ctrl_raw(*raw, t, f, o),
            E::IgnitionTimer5SecRaw(r) => self.warnings.on_ignition_timer_5sec(*r, t, f, o),
            E::WasherLevelEquipped(e) => self.warnings.on_washer_lvl_equipped(*e, t, f, o),
            E::SafeShutdown => self.handle_bus_safe_sd(t, o, nl),
            E::BatteryMv(mv) => self.handle_bus_battery_mv(*mv, t, o, nl),
            E::DoorUnlockWake => self.handle_bus_door_unlock_wake(t, o),
            E::HudEquipment {
                equipped,
                active,
                hud_type,
                version_status,
                dist_unit_cfg,
            } => self.handle_bus_hud_equip(
                HudEquipmentUpdate::new(
                    *equipped,
                    *active,
                    *hud_type,
                    *version_status,
                    *dist_unit_cfg,
                ),
                t,
                o,
            ),
            E::AmpStatus2(st) => self.handle_bus_amp_status2(*st, t, o),
            E::AmpStatus1(snap) => self.handle_amp_status1(*snap, t, o),
            E::TauStatus(snap) => self.handle_bus_tau_status(*snap, t, o),
            E::FmChannel(report) => self.on_fm_channel(*report, t, o),
            E::RadioStereo(stereo) => self.on_radio_stereo(*stereo, o),
            E::SoundSelectStatus(snap) => self.handle_bus_sound_select(*snap, t, o),
            E::AmpTrim { bose_amp } => self.handle_bus_amp_trim(*bose_amp, t, o),
            E::EntertainmentMute(m) => self.handle_bus_entertainment_mute(*m, t, o),
            E::LastMode {
                ent_muted: e,
                active_src: a,
                prev_src: p,
                broadcast_src: b,
                current_src: c,
            } => {
                self.handle_bus_last_mode(
                    CachedLastMode {
                        ent_muted: *e,
                        active_src: *a,
                        prev_src: *p,
                        broadcast_src: *b,
                        current_src: *c,
                    },
                    t,
                    o,
                );
            }
            E::PromptVolumes {
                bthf_vol: b,
                ringtone_vol: r,
                navi_vol: n,
            } => self.handle_bus_prompt_volumes(*b, *r, *n, t, o),
            E::KeylessDriverUpdate(d) => self.telem.on_keyless_driver(d, o),
            E::BodyLightingWipersUpdate(d) => self.warnings.on_bus_body_lighting(d, t, f, o),
            E::SafetyAdasUpdate(d) => self.warnings.on_bus_safety_adas(d, t, f, o),
            E::ScbsControlUpdate {
                safety: s,
                cam_overtemp_raw: c,
            } => self.warnings.on_bus_scbs_control(s, *c, t, f, o),
            E::ScbsOnOff(on) => self.warnings.on_bus_scbs_on_off(*on, t, f, o),
            E::IcaType(ica) => self.handle_bus_ica_type(*ica, t, o),
            E::VehicleClockUpdate(d) => self.telem.on_vehicle_clock(d, t, f, o),
            E::VehicleCapabilitiesUpdate(d) => self.handle_bus_capabilities(d, t, o),
            E::ParkingSensorsUpdate(d) => self.telem.on_parking_sensors(d, o),
            E::VehicleDynamicsUpdate {
                delta: d,
                source_mask: m,
            } => self.telem.on_vehicle_dynamics(d, *m, t, o),
            E::TsrStatus {
                tsr_mode: m,
                tsr_status: s,
            } => self.hud.on_bus_tsr(*m, *s, &self.oem, o),
            E::VehicleWarningsUpdate(d) => self.warnings.on_bus_vehicle_warnings(d, t, f, o),
            E::VehicleSettingsRx(d) => self.handle_bus_vehicle_settings_rx(d, t, o),
            E::Illumination {
                night_mode: n,
                dimmer_level: d,
            } => self.handle_bus_illumination(*n, *d, t, o),
            E::WheelSpeed {
                speed_kph_x10: s,
                gear: g,
            } => self.handle_bus_wheel_speed(*s, *g, t, o, nl),
            E::GearChanged(g) => self.handle_bus_gear(*g, o),
            E::ParkingBrake(e) => self.handle_bus_parking_brake(*e, o),
            E::DimmerLevel(l) => self.handle_bus_dimmer(*l, o),
            E::SteeringAngle(a) => self.handle_bus_steering(*a, o),
            E::Powertrain(d) => self.telem.on_powertrain(d, o),
            E::GlobalRealTimeDs(ds) => self.telem.on_global_real_time_ds(*ds, t, f),
            E::TimeObservation(obs) => self.handle_bus_time_obs(*obs, t, o),
            E::EcoPulses {
                odo_roll_count: odo,
                fuel_pulse: fp,
            } => self.handle_bus_eco_pulses(*odo, *fp, t, o),
            E::EcoUpdate(d) => self.handle_bus_eco_update(d, t, o),
            E::MaintUpdate(d) => self.handle_bus_maint_update(d, t, o),
        }
    }

    /// Process normalized hardware bus events emitted by a board HAL adapter.
    pub fn on_bus_events(&mut self, events: &[HwBusEvent], now_ms: u64) -> EngineStepOutput {
        let was_alive = self.telem.record_bus_rx(now_ms);
        let mut out = EngineStepOutput::default();
        let mut need_lifecycle = !was_alive;
        let batch_has_ign_change = events.iter().any(|e| {
            matches!(
                e,
                HwBusEvent::IgnitionChanged(_)
                    | HwBusEvent::IgnitionCtrlRaw(_)
                    | HwBusEvent::IgnitionTimer5SecRaw(_)
                    | HwBusEvent::AccChanged(_)
            )
        });
        if !batch_has_ign_change {
            self.warnings
                .poll_allowable_pre_batch(now_ms, &mut self.flight, &mut out);
        }
        for ev in events {
            self.dispatch_bus_event(ev, now_ms, &mut out, &mut need_lifecycle);
        }
        self.warnings
            .poll_debounce_post_batch(now_ms, &mut self.flight, &mut out);
        if need_lifecycle {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    /// Record a completed onboard GNSS epoch (`EvtGnssFix` `0x0017` + optional `EvtTimeObservation`
    /// `0x0014` for `TimeSource::Gnss`) while keeping Layer 1 completely CarPlay- and OS-agnostic.
    ///
    /// Valid time observations are always emitted; repeated consecutive invalid time observations
    /// are suppressed once `TimeSource::Gnss` is already marked invalid so indoor void epochs do
    /// not spam redundant invalidations while still publishing 1 Hz `EvtGnssFix` diagnostics.
    pub fn on_gnss_epoch(
        &mut self,
        fix: GnssFixObservation,
        time_obs: Option<TimeObservation>,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.telem.on_gnss_fix(fix, &mut self.flight, &mut out);
        if let Some(obs) = time_obs {
            let prev_valid = self
                .time_sources
                .get(TimeSource::Gnss)
                .map(|prev| prev.valid);
            if obs.valid || prev_valid != Some(false) {
                out.hal_events.push(self.time_sources.record(obs));
            }
        }
        out
    }

    pub fn on_rds_groups(&mut self, groups: &[crate::rds::RdsRawGroup]) -> Option<HalEvent> {
        if self.tuner.bus_tx_enabled && !self.fm_station_active() {
            return None;
        }
        let mut changed = false;
        for &group in groups {
            if self.tuner.push_rds_group(group) {
                changed = true;
            }
        }
        changed.then(|| self.tuner.to_hal_event())
    }

    pub fn on_rds_update(&mut self, update: &crate::rds::RdsMetadataUpdate) -> Option<HalEvent> {
        if self.tuner.bus_tx_enabled && !self.fm_station_active() {
            return None;
        }
        self.tuner
            .apply_rds_update(update)
            .then(|| self.tuner.to_hal_event())
    }
}
