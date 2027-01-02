// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-destructure exhaustive `HalCommand` dispatcher (zero wildcards, zero double-match).

use super::oem_lifecycle::HudNavUpdate;
use super::state::MzdCoreEngine;
use super::types::{err_ack, ok_ack, DrmFailoverMode, EngineStepOutput};
use crate::bus::HwBusCommand;
use crate::flight::FLIGHT_RECORDER_CHUNK_BYTES;
use mzd_protocol::{
    AckStatus, AudioEqParam, AudioStream, HalAck, HalCommand, HalEvent, NightModePolicy,
    VolumeEventOrigin, BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN, GUEST_CAP_EXTENDED_TELEMETRY,
};

impl MzdCoreEngine {
    pub fn handle_command(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        self.handle_command_from_peer(cmd, None, 0, now_ms)
    }

    fn replay_extended_telemetry(&self, out: &mut EngineStepOutput) {
        if let Some(eem) = self.eco.eco_snapshot() {
            out.unicast_events.push(HalEvent::EnergyEconomy(eem));
        }
        if let Some(maint) = self.eco.maint_snapshot() {
            out.unicast_events.push(HalEvent::Maintenance(maint));
        }
        self.telem
            .push_extended_telemetry_replay(&mut out.unicast_events);
        self.warnings
            .push_extended_telemetry_replay(&mut out.unicast_events);
        if !self.hud.status().is_empty() {
            out.unicast_events
                .push(HalEvent::HudStatus(self.hud.status()));
        }
    }

    fn handle_set_volume(
        &mut self,
        level: u8,
        stream: Option<AudioStream>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let target = stream.unwrap_or_else(|| self.audio.latched_stream(now_ms));
        out.bus_tx
            .extend(self.audio.set_volume(level, stream, now_ms));
        self.sync_prompt_volumes_to_bus(now_ms, out);
        out.audio_hw = Some(self.audio.hw_target());
        out.persistence.hw_prefs = true;
        out.hal_events.push(self.audio_event(now_ms));
        out.hal_events
            .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                target,
                now_ms,
                true,
                VolumeEventOrigin::UserKnob,
            )));
        ok_ack("volume updated", true)
    }

    fn handle_adjust_volume(
        &mut self,
        delta: i32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let target = self.audio.latched_stream(now_ms);
        out.bus_tx.extend(self.audio.adjust_volume(delta, now_ms));
        self.sync_prompt_volumes_to_bus(now_ms, out);
        out.audio_hw = Some(self.audio.hw_target());
        out.persistence.hw_prefs = true;
        out.hal_events.push(self.audio_event(now_ms));
        out.hal_events
            .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                target,
                now_ms,
                true,
                VolumeEventOrigin::UserKnob,
            )));
        ok_ack("volume adjusted", true)
    }

    fn handle_set_mute(&mut self, muted: bool, now_ms: u64, out: &mut EngineStepOutput) -> HalAck {
        self.audio.touch_sticky_latch(now_ms);
        out.bus_tx.extend(self.audio.set_mute(muted));
        out.audio_hw = Some(self.audio.hw_target());
        out.persistence.hw_prefs = true;
        out.hal_events.push(self.audio_event(now_ms));
        out.hal_events
            .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                AudioStream::Media,
                now_ms,
                true,
                VolumeEventOrigin::UserMute,
            )));
        ok_ack("mute updated", true)
    }

    fn handle_set_audio_focus(
        &mut self,
        stream: AudioStream,
        active: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let focus_tx = self.audio.set_focus(stream, active, now_ms);
        self.record_tau_stream_tx(now_ms, &focus_tx);
        out.bus_tx.extend(focus_tx);
        out.audio_hw = Some(self.audio.hw_target());
        out.hal_events.push(self.audio_event(now_ms));
        ok_ack("focus updated", false)
    }

    fn handle_set_volume_hud_hold(
        &mut self,
        active: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let hold_tx = self.audio.set_volume_hud_hold(active, now_ms);
        self.record_tau_stream_tx(now_ms, &hold_tx);
        out.bus_tx.extend(hold_tx);
        ok_ack("volume hud hold updated", false)
    }

    fn handle_set_eq(
        &mut self,
        param: AudioEqParam,
        value: i8,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        match self.audio.set_eq(param, value, rev, now_ms) {
            Ok(cmd_tx) => {
                if let Some(m) = cmd_tx {
                    let tx_suffix = self.format_bus_tx_suffix(m);
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("amp_eq_tx param={param:?} val={value}{tx_suffix}"),
                    );
                    out.bus_tx.push(m);
                }
                out.persistence.hw_prefs = true;
                out.hal_events.push(self.audio_event(now_ms));
                ok_ack("eq updated", true)
            }
            Err(status) => err_ack(status, "eq rejected"),
        }
    }

    fn handle_set_brightness(
        &mut self,
        percent: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if percent > 100 {
            return err_ack(AckStatus::InvalidValue, "percent must be 0..=100");
        }
        self.backlight.set_percent(percent, now_ms);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.persistence.hw_prefs = true;
        out.hal_events
            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        ok_ack("brightness updated", true)
    }

    fn handle_set_brightness_step(
        &mut self,
        step: i8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
            return err_ack(AckStatus::InvalidValue, "step must be -5..=5");
        }
        self.backlight.set_stock_step(step, now_ms);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.persistence.hw_prefs = true;
        out.hal_events
            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        ok_ack("brightness step updated", true)
    }

    fn handle_set_night_trim_step(
        &mut self,
        step: i8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
            return err_ack(AckStatus::InvalidValue, "night trim step must be -5..=5");
        }
        self.backlight.set_night_trim_step(step, now_ms);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.persistence.hw_prefs = true;
        out.hal_events
            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        self.flight.record(
            now_ms,
            "display",
            &format!("night_trim_step={step} pwm={}", self.effective_lvds_pwm()),
        );
        ok_ack("night trim step updated", true)
    }

    fn handle_set_backlight_scale(
        &mut self,
        scale_pct: u8,
        ramp_ms: u16,
        client_id: u64,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let clamped_pct = scale_pct.min(100);
        let clamped_ramp = ramp_ms.min(mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS);
        let modeset_ready = self.is_display_modeset_ready();
        self.guest
            .track_backlight_scale_owner(client_id, clamped_pct, clamped_ramp);
        self.backlight
            .set_transient_scale(clamped_pct, clamped_ramp, now_ms, modeset_ready);
        let eff_pwm = self.effective_lvds_pwm();
        out.desired_pwm = Some(eff_pwm);
        self.flight.record(
            now_ms,
            "display",
            &format!("scale={clamped_pct}% ramp={clamped_ramp}ms pwm={eff_pwm}"),
        );
        ok_ack("backlight scale updated", false)
    }

    fn handle_set_night_mode(
        &mut self,
        mode: NightModePolicy,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        self.backlight.set_night_policy(mode, now_ms);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.persistence.hw_prefs = true;
        out.hal_events
            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        ok_ack("night mode updated", true)
    }

    fn handle_set_screen_off(
        &mut self,
        off: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        self.backlight.set_screen_off(off, now_ms);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events
            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        ok_ack("screen_off updated", false)
    }

    fn handle_guest_ready(
        &mut self,
        caps: u32,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        self.guest.on_guest_ready(caps, peer_pid, client_id, now_ms);
        self.drm.on_guest_ready();
        out.healthy_file_state = Some(true);
        out.bus_tx.push(HwBusCommand::NormalMode);
        if matches!(self.drm.mode(), DrmFailoverMode::CrashLoopBanner { .. }) {
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        self.backlight.on_display_modeset_ready(now_ms);
        out.lvds_wake_requested = true;
        out.desired_pwm = Some(self.effective_lvds_pwm());
        self.flight.record(
            now_ms,
            "guest",
            &format!(
                "CmdGuestReady caps=0x{caps:08X} pid={:?}",
                self.guest.primary_guest_pid()
            ),
        );
        if (caps & mzd_protocol::GUEST_CAP_TUNER_STATE) != 0 {
            out.unicast_events.push(self.tuner_state_event());
        }
        if (caps & GUEST_CAP_EXTENDED_TELEMETRY) != 0 {
            self.replay_extended_telemetry(out);
        }
        self.evaluate_drm_failover(now_ms, out);
        ok_ack("normal mode signaled", false)
    }

    fn handle_claim_drm_master(
        &mut self,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        self.guest.on_claim_drm_master(peer_pid, client_id, now_ms);
        self.drm.on_claim_drm_master();
        if self.drm.mode() == DrmFailoverMode::BootPrompt {
            self.guest.dismiss_current_bundle();
        }
        if self.is_drm_failover_active() {
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        self.flight
            .record(now_ms, "drm", "guest claimed DRM master");
        ok_ack("drm master yielded to guest", false)
    }

    fn handle_drm_yielded(
        &mut self,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !self.guest.is_authorized_primary(client_id, peer_pid) {
            return err_ack(AckStatus::BadRequest, "drm yield requires primary guest");
        }
        self.guest.bind_primary_if_missing(client_id, peer_pid);
        let had_boot_menu_yield = self.drm.on_guest_yielded();
        self.flight
            .record(now_ms, "drm", "guest confirmed CmdDrmYielded");
        if had_boot_menu_yield && !rev {
            self.activate_boot_menu_handover(now_ms, out);
        } else {
            self.evaluate_drm_failover(now_ms, out);
        }
        ok_ack("drm yield acknowledged", false)
    }

    fn handle_powerdown_ready(
        &mut self,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let was_awaiting_can = self.power.is_awaiting_can_sleep();
        match self.power.on_guest_powerdown_ready_checked(now_ms, rev) {
            Ok(acts) => {
                self.record_awaiting_can_sleep_if_entered(was_awaiting_can, now_ms, out);
                self.apply_power_actions(acts, now_ms, out);
                out.hal_events.push(self.power.to_hal_event(now_ms));
                self.flight.record(now_ms, "power", "guest PowerdownReady");
                ok_ack("powerdown ready recorded", false)
            }
            Err(status) => err_ack(status, "powerdown inhibited in reverse"),
        }
    }

    fn handle_power_hold(
        &mut self,
        hold: bool,
        rev: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        let prev_display_mode = self.power.display_power_mode();
        match self.power.set_client_power_hold_checked(hold, now_ms, rev) {
            Ok(acts) => {
                self.apply_power_actions(acts, now_ms, out);
                if prev_display_mode.is_awake() && !self.power.display_power_mode().is_awake() {
                    self.on_display_power_sleep(now_ms, out);
                }
                out.hal_events.push(self.power.to_hal_event(now_ms));
                ok_ack("power hold updated", false)
            }
            Err(status) => err_ack(status, "power hold release inhibited in reverse"),
        }
    }

    fn handle_sync_guest_storage(&self, out: &mut EngineStepOutput) -> HalAck {
        let durable = self.is_guest_storage_persistent();
        out.persistence.guest_storage_sync = durable;
        if durable {
            ok_ack("guest storage synced", true)
        } else {
            ok_ack("guest storage is volatile memory (not persisted)", false)
        }
    }

    fn handle_dump_flight_recorder(&self, out: &mut EngineStepOutput) -> HalAck {
        let chunks = self.flight.dump_chunks(FLIGHT_RECORDER_CHUNK_BYTES);
        let total_chunks = chunks.len().min(u16::MAX as usize) as u16;
        let total_entries = self.flight.total_entries();
        let dropped_entries = self.flight.dropped_entries();
        for (idx, text) in chunks.into_iter().take(u16::MAX as usize).enumerate() {
            out.unicast_events.push(HalEvent::FlightRecorder {
                chunk_index: idx as u16,
                total_chunks,
                total_entries,
                dropped_entries,
                text,
            });
        }
        ok_ack("flight recorder dumped", false)
    }

    fn handle_camera_test_pattern(&self, rev: bool) -> HalAck {
        if rev {
            err_ack(AckStatus::InhibitedByReverse, "blocked in reverse")
        } else if self.telem.speed_kph_x10() > 0 {
            err_ack(AckStatus::BlockedByInterlock, "blocked while moving")
        } else if !self.cfg.allow_sim_inject {
            err_ack(AckStatus::DisabledByPolicy, "bench diagnostic only")
        } else {
            ok_ack("test pattern toggled", false)
        }
    }

    fn handle_set_screen_off_timeout(
        &mut self,
        seconds: u16,
        wake_for_nav: Option<bool>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        self.backlight
            .set_auto_screen_off(seconds, wake_for_nav, now_ms);
        out.persistence.hw_prefs = true;
        ok_ack("auto screen-off updated", true)
    }

    fn handle_guest_heartbeat(
        &mut self,
        client_id: u64,
        peer_pid: Option<libc::pid_t>,
        now_ms: u64,
    ) -> HalAck {
        if self.guest.record_heartbeat(client_id, peer_pid, now_ms) {
            ok_ack("heartbeat ok", false)
        } else {
            err_ack(
                AckStatus::BadRequest,
                "guest heartbeat requires primary guest",
            )
        }
    }

    fn handle_sim_inject_cmd(
        &mut self,
        inj: mzd_protocol::SimInject,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) -> HalAck {
        if !self.cfg.allow_sim_inject {
            err_ack(AckStatus::Unsupported, "sim_inject disabled on hardware")
        } else {
            match self.apply_sim_inject(inj, now_ms, out) {
                Ok(()) => ok_ack("sim injected", false),
                Err(ack) => ack,
            }
        }
    }

    pub fn handle_command_from_peer(
        &mut self,
        cmd: HalCommand,
        pid: Option<libc::pid_t>,
        cid: u64,
        t: u64,
    ) -> (HalAck, EngineStepOutput) {
        use HalCommand as C;
        let mut out = EngineStepOutput::default();
        let o = &mut out;
        let rev = self.dual_rev.is_effective_reverse();
        let f = &mut self.flight;

        // Single-destructure exhaustive match over all `HalCommand` variants (zero wildcards).
        let ack = match cmd {
            C::SetVolume { level, stream } => self.handle_set_volume(level, stream, t, o),
            C::AdjustVolume { delta } => self.handle_adjust_volume(delta, t, o),
            C::SetMute { muted } => self.handle_set_mute(muted, t, o),
            C::SetAudioFocus { stream, active } => {
                self.handle_set_audio_focus(stream, active, t, o)
            }
            C::SetVolumeHudHold { active } => self.handle_set_volume_hud_hold(active, t, o),
            C::SetEq { param, value } => self.handle_set_eq(param, value, rev, t, o),
            C::SetBrightness { percent } => self.handle_set_brightness(percent, t, o),
            C::SetBrightnessStep { step } => self.handle_set_brightness_step(step, t, o),
            C::SetNightTrimStep { step } => self.handle_set_night_trim_step(step, t, o),
            C::SetBacklightScale {
                scale_pct: s,
                ramp_ms: r,
            } => self.handle_set_backlight_scale(s, r, cid, t, o),
            C::SetNightMode { mode } => self.handle_set_night_mode(mode, t, o),
            C::SetScreenOff { off } => self.handle_set_screen_off(off, t, o),
            C::SetScreenOffTimeout {
                seconds: s,
                wake_for_nav: w,
            } => self.handle_set_screen_off_timeout(s, w, t, o),
            C::TuneRadio { band, freq_khz } => {
                self.radio_command(super::radio::Request::Tune { band, freq_khz }, t, o)
            }
            C::ReleaseTuner => self.release_tuner(t, o),
            C::SeekRadio { up } => self.radio_command(super::radio::Request::Seek { up }, t, o),
            C::SetHudNav {
                source: s,
                maneuver: m,
                distance_m: d,
                road: r,
                speed_limit_kph: l,
            } => {
                let nav = HudNavUpdate {
                    source: s,
                    maneuver: &m,
                    distance_m: d,
                    road: r.as_deref(),
                    speed_limit_kph: l,
                };
                self.handle_set_hud_nav(nav, cid, rev, t, o)
            }
            C::SetHudBrightness { percent } => self.handle_set_hud_brightness(percent, rev, t, o),
            C::ClearHud { source } => self.handle_clear_hud(source, t, o),
            C::SetVehicleSetting { key_id, key, value } => {
                self.handle_set_vehicle_setting(key_id, &key, value, rev, t, o)
            }
            C::MaintenanceAction(act) => self.handle_maintenance_action(act, rev, t, o),
            C::BtStartPairing => self.bt.cmd_start_pairing(t, &mut self.coex, f, o),
            C::BtCancelPairing => self.bt.cmd_cancel_pairing(t, &mut self.coex, f, o),
            C::BtRespondSsp { address, accepted } => {
                self.bt.cmd_respond_ssp(address, accepted, t, f, o)
            }
            C::BtConnect { address } => self.bt.cmd_connect(address, t, f, o),
            C::BtDisconnect { address } => self.bt.cmd_disconnect(address, t, f, o),
            C::BtForget { address } => self.bt.cmd_forget(address, t, f, o),
            C::BtClearAll => self.bt.cmd_clear_all(t, &mut self.coex, f, o),
            C::SetRadioCoex { wifi_priority } => {
                let p = self.bt.is_pairing_active_or_pending();
                self.coex
                    .set_requested_wifi_priority(wifi_priority, p, t, f, o)
            }
            C::EvictWifiSta { ipv4 } => {
                super::bluetooth::RadioCoexController::queue_wifi_sta_evict(ipv4, t, f, o)
            }
            C::ClaimDrmMaster => self.handle_claim_drm_master(pid, cid, t, o),
            C::DrmYielded => self.handle_drm_yielded(pid, cid, rev, t, o),
            C::GuestReady { caps } => self.handle_guest_ready(caps, pid, cid, t, o),
            C::PowerdownReady => self.handle_powerdown_ready(rev, t, o),
            C::GuestHeartbeat { .. } => self.handle_guest_heartbeat(cid, pid, t),
            C::PowerHold { hold } => self.handle_power_hold(hold, rev, t, o),
            C::SyncGuestStorage => self.handle_sync_guest_storage(o),
            C::RebootStock => self.handle_reboot_stock(t, o),
            C::EnterBootMenu => self.handle_enter_boot_menu(t, o),
            C::Uninstall => self.handle_uninstall(t, o),
            C::UsbUpdate { mode } => self.handle_usb_update(mode, t, o),
            C::DumpFlightRecorder => self.handle_dump_flight_recorder(o),
            C::Ping => ok_ack("pong", false),
            C::CameraTestPattern { .. } => self.handle_camera_test_pattern(rev),
            C::SimInject(inj) => self.handle_sim_inject_cmd(inj, t, o),
        };

        (ack, out)
    }
}
