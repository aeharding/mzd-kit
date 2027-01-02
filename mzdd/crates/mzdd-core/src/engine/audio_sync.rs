// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning TAU/Amp audio synchronization state and bus/tick audio routing coordination.

use super::state::MzdCoreEngine;
use super::types::EngineStepOutput;
use crate::audio::{AmpTrimDecision, CachedLastMode, TauRouteReason};
use crate::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, HwBusCommand, SoundSelectStatusSnapshot,
    TauStatusSnapshot,
};
use crate::power::PowerPhase;
use mzd_protocol::{AudioStream, HalEvent, VolumeEventOrigin};

/// Owns TAU/Amp pre-wake defer state, one-shot trim logging latch, simulated TAU presence,
/// and edge-tracked `audio_output_ready` event publication.
#[derive(Default)]
pub(super) struct AudioSyncState {
    amp_trim_logged: bool,
    deferred_amp_status1: Option<AmpStatus1Snapshot>,
    sim_tau_present: Option<bool>,
    last_emitted_output_ready: bool,
}

impl AudioSyncState {
    pub(super) fn reset_on_acc_wake(&mut self) {
        self.amp_trim_logged = false;
        self.deferred_amp_status1 = None;
    }

    #[inline]
    pub(super) const fn sim_tau_present(&self) -> Option<bool> {
        self.sim_tau_present
    }

    #[inline]
    pub(super) fn set_sim_tau_present(&mut self, present: bool) {
        self.sim_tau_present = Some(present);
    }

    #[inline]
    pub(super) const fn last_emitted_output_ready(&self) -> bool {
        self.last_emitted_output_ready
    }

    #[inline]
    pub(super) fn set_last_emitted_output_ready(&mut self, ready: bool) {
        self.last_emitted_output_ready = ready;
    }

    pub(super) fn clear_deferred(&mut self) {
        self.deferred_amp_status1 = None;
    }

    pub(super) fn set_deferred(&mut self, snap: AmpStatus1Snapshot) {
        self.deferred_amp_status1 = Some(snap);
    }

    pub(super) fn take_deferred(&mut self) -> Option<AmpStatus1Snapshot> {
        self.deferred_amp_status1.take()
    }

    pub(super) fn merge_deferred(&mut self, snap: &AmpStatus1Snapshot) {
        let Some(deferred) = self.deferred_amp_status1.as_mut() else {
            return;
        };
        if snap.audiopilot.is_some() {
            deferred.audiopilot = snap.audiopilot;
        }
        if snap.centerpoint.is_some() {
            deferred.centerpoint = snap.centerpoint;
        }
        if snap.bass.is_some() {
            deferred.bass = snap.bass;
        }
        if snap.treble.is_some() {
            deferred.treble = snap.treble;
        }
        if snap.balance.is_some() {
            deferred.balance = snap.balance;
        }
        if snap.fade.is_some() {
            deferred.fade = snap.fade;
        }
        if snap.speed_volume.is_some() {
            deferred.speed_volume = snap.speed_volume;
        }
    }

    #[inline]
    pub(super) const fn amp_trim_logged(&self) -> bool {
        self.amp_trim_logged
    }

    #[inline]
    pub(super) fn mark_trim_logged(&mut self) {
        self.amp_trim_logged = true;
    }
}

impl MzdCoreEngine {
    pub(super) fn format_bus_tx_suffix(&self, cmd: HwBusCommand) -> String {
        match self.cfg.bus_tx_wire_fmt {
            Some(fmt_fn) => format!(" tx={}", fmt_fn(cmd)),
            None => String::new(),
        }
    }

    pub(super) fn record_tau_stream_tx(&mut self, now_ms: u64, cmds: &[HwBusCommand]) {
        for &cmd in cmds {
            let tx_suffix = self.format_bus_tx_suffix(cmd);
            match cmd {
                HwBusCommand::TauNaviInterrupt(active) => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream nav_int={active}{tx_suffix}"),
                    );
                }
                HwBusCommand::TauSourceSelect { new_src, old_src } => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream src=0x{new_src:02x}<-0x{old_src:02x}{tx_suffix}"),
                    );
                }
                HwBusCommand::TauMute { muted, mute_type } => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream mute={muted} type=0x{mute_type:02x}{tx_suffix}"),
                    );
                }
                _ => {}
            }
        }
    }

    /// Returns `true` when external TAU/Bose audio routing and post-ACC profile expiry timers are
    /// permitted (ACC is ON, display/audio are not in stealth pre-wake, and shutdown quiesce /
    /// powerdown has not started).
    #[inline]
    pub(super) fn is_tau_audio_allowed(&self) -> bool {
        !self.power.is_stealth_dark()
            && self.power.acc_on()
            && !self.power.is_quiescing()
            && self.power.power_phase() != PowerPhase::PoweringDown
    }

    pub(super) fn sync_prompt_volumes_to_bus(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let allowed =
            self.is_tau_audio_allowed() && !self.audio.tau_gate.has_pending_bose_transient();
        if let Some(cmd) = self.audio.take_prompt_volumes_persist_cmd(allowed) {
            if let HwBusCommand::TauSetPromptVolumes {
                bthf_vol,
                ringtone_vol,
                navi_vol,
            } = cmd
            {
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!("vol_mgr_tx bthf={bthf_vol} ring={ringtone_vol} nav={navi_vol}"),
                );
            }
            out.bus_tx.push(cmd);
        }
    }

    pub(super) fn record_amp_eq_rx_log(
        &mut self,
        now_ms: u64,
        bose: bool,
        snap: &AmpStatus1Snapshot,
    ) {
        self.flight.record(
            now_ms,
            "audio",
            &format!(
                "amp_eq_rx bose={bose} bass={:?} treble={:?} bal={:?} fade={:?} alc={:?} cp={:?} ap={:?}",
                snap.bass,
                snap.treble,
                snap.balance,
                snap.fade,
                snap.speed_volume,
                snap.centerpoint,
                snap.audiopilot,
            ),
        );
    }

    pub(super) fn handle_amp_status1(
        &mut self,
        snap: AmpStatus1Snapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let audio_allowed = self.is_tau_audio_allowed();
        let prev_bose = self.audio.is_bose();
        if let Some(bose_amp) = snap.bose_amp {
            match self
                .audio
                .tau_gate
                .on_amp_trim(bose_amp, prev_bose, audio_allowed, now_ms)
            {
                AmpTrimDecision::DeferredPrewakeBoot { first_deferred } => {
                    self.audio_sync.set_deferred(snap);
                    if first_deferred {
                        self.flight.record(
                            now_ms,
                            "audio",
                            "amp_trim bose=false deferred_prewake_boot",
                        );
                    }
                }
                AmpTrimDecision::Apply => {
                    self.audio_sync.clear_deferred();
                    let prev_prefs = self.export_hw_prefs();
                    let prev_hw = self.audio.hw_target();
                    self.audio.set_bose_amp(bose_amp);
                    self.on_amp_trim_changed(prev_bose, out);
                    let eq_changed = self.audio.apply_amp_status1_eq(&snap, now_ms);
                    let new_hw = self.audio.hw_target();
                    if new_hw != prev_hw || prev_bose != bose_amp {
                        out.audio_hw = Some(new_hw);
                    }
                    if eq_changed && audio_allowed && self.export_hw_prefs() != prev_prefs {
                        out.persistence.hw_prefs = true;
                    }
                    if !self.audio_sync.amp_trim_logged() || prev_bose != bose_amp {
                        self.audio_sync.mark_trim_logged();
                        self.flight
                            .record(now_ms, "audio", &format!("amp_trim bose={bose_amp}"));
                    }
                    if eq_changed {
                        self.record_amp_eq_rx_log(now_ms, bose_amp, &snap);
                    }
                    out.hal_events.push(self.audio_event(now_ms));
                }
            }
            return;
        }

        if self.audio.tau_gate.has_pending_bose_transient() {
            self.audio_sync.merge_deferred(&snap);
            return;
        }
        let prev_prefs = self.export_hw_prefs();
        let eq_changed = self.audio.apply_amp_status1_eq(&snap, now_ms);
        if eq_changed {
            if audio_allowed && self.export_hw_prefs() != prev_prefs {
                out.persistence.hw_prefs = true;
            }
            let bose = self.audio.is_bose();
            self.record_amp_eq_rx_log(now_ms, bose, &snap);
            out.hal_events.push(self.audio_event(now_ms));
        }
    }

    pub(super) fn handle_bus_amp_status2(
        &mut self,
        st: AmpStatus2Snapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let first_amp = !self.audio.has_seen_amp_status();
        let prev_hw = self.audio.hw_target();
        let audio_allowed = self.is_tau_audio_allowed();
        if let Some(outcome) = self.audio.on_amp_status2(st, now_ms) {
            let new_hw = self.audio.hw_target();
            if new_hw != prev_hw {
                out.audio_hw = Some(new_hw);
            }
            if !outcome.in_boot_burst && !self.audio.tau_gate.in_post_acc_settle(now_ms) {
                self.sync_prompt_volumes_to_bus(now_ms, out);
            }
            if self.audio.tau_gate.on_amp_status2_ack(st, audio_allowed) {
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "tau_route_confirmed via=amp_vol stream={:?} vol={}",
                        outcome.resolved_stream, outcome.resolved_volume
                    ),
                );
            }
            if first_amp || outcome.vol_changed || outcome.stream_switched {
                let (nav_f, bthf_f, ring_f) = self.audio.amp_flags();
                let raw_suffix = if st.raw_len > 0 {
                    format!(" raw={}", crate::bus::format_hex_bytes(st.raw_slice()))
                } else {
                    String::new()
                };
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "amp_vol stream={:?} vol={} sw_mute={:?} flags=n{}/b{}/r{} ui={}{raw_suffix}",
                        outcome.resolved_stream,
                        outcome.resolved_volume,
                        st.sw_mute,
                        u8::from(nav_f),
                        u8::from(bthf_f),
                        u8::from(ring_f),
                        u8::from(outcome.ui_event.user_initiated),
                    ),
                );
            }
            let _ = self.note_audio_output_ready_edge(now_ms);
            out.hal_events.push(self.audio_event(now_ms));
            out.hal_events.push(HalEvent::VolumeUi(outcome.ui_event));
        }
    }

    pub(super) fn handle_bus_tau_status(
        &mut self,
        snap: TauStatusSnapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let audio_allowed = self.is_tau_audio_allowed();
        if self
            .audio
            .tau_gate
            .on_tau_status(snap, now_ms, audio_allowed)
        {
            let raw_suffix = if snap.raw_len > 0 {
                format!(" raw={}", crate::bus::format_hex_bytes(snap.raw_slice()))
            } else {
                String::new()
            };
            let state_name = match snap.connect_standby {
                Some(crate::bus::TAU_CONNECT_STANDBY) => "Standby",
                Some(crate::bus::TAU_CONNECT_CONNECTED) => "Connected",
                Some(crate::bus::TAU_CONNECT_DISCONNECTED) => "Disconnected",
                Some(_) => "Unknown",
                None => "None",
            };
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "tau_status connect={:?}({state_name}) type={:?} dest={:?} xm={:?} rses={:?} aux={:?} dab={:?}{raw_suffix}",
                    snap.connect_standby,
                    snap.tau_type,
                    snap.dest_code,
                    snap.xm_config,
                    snap.rses_connect,
                    snap.aux_connect,
                    snap.dab_config,
                ),
            );
        }
        self.sync_audio_output_ready(now_ms, out);
    }

    pub(super) fn handle_bus_sound_select(
        &mut self,
        snap: SoundSelectStatusSnapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let audio_allowed = self.is_tau_audio_allowed();
        let (changed, confirmed) =
            self.audio
                .tau_gate
                .on_sound_select_status_at(snap, now_ms, audio_allowed);
        if changed || confirmed {
            let raw_suffix = if snap.raw_len > 0 {
                format!(" raw={}", crate::bus::format_hex_bytes(snap.raw_slice()))
            } else {
                String::new()
            };
            let duck_str = match snap.ducking_state {
                Some(d) => d.to_string(),
                None => "none".to_owned(),
            };
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "sound_select active_src=0x{:02x} int={} duck={duck_str} confirmed={confirmed}{raw_suffix}",
                    snap.active_src, snap.interrupt_idx,
                ),
            );
        }
        self.sync_audio_output_ready(now_ms, out);
        if snap.active_src != crate::audio::AUDIO_SRC_FM
            && self.audio.tau_gate.media_input() != crate::audio::MediaInput::Fm
        {
            self.fm_observed = None;
        } else if self.fm_confirmed() {
            let _ = self.try_confirm_observed_fm(now_ms, out);
        }
    }

    pub(super) fn handle_bus_entertainment_mute(
        &mut self,
        muted: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let prev_hw = self.audio.hw_target();
        let (changed, ui) = self.audio.on_entertainment_mute(muted, now_ms);
        let new_hw = self.audio.hw_target();
        if new_hw != prev_hw || changed {
            out.audio_hw = Some(new_hw);
        }
        if changed {
            self.flight
                .record(now_ms, "audio", &format!("ent_mute muted={muted}"));
        }
        out.hal_events.push(self.audio_event(now_ms));
        out.hal_events.push(HalEvent::VolumeUi(ui));
    }

    fn sync_silent_media_mute(&mut self, muted: bool, now_ms: u64, out: &mut EngineStepOutput) {
        let prev_hw = self.audio.hw_target();
        if self.audio.on_last_mode_mute(muted) {
            let new_hw = self.audio.hw_target();
            if new_hw != prev_hw {
                out.audio_hw = Some(new_hw);
            }
            out.hal_events.push(self.audio_event(now_ms));
            out.hal_events
                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                    AudioStream::Media,
                    now_ms,
                    false,
                    VolumeEventOrigin::HardwareSync,
                )));
        }
    }

    pub(super) fn handle_bus_last_mode(
        &mut self,
        lm: CachedLastMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.audio.tau_gate.cached_last_mode() != Some(lm) {
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "last_mode ent_muted={} active=0x{:02x} prev=0x{:02x} current=0x{:02x}",
                    lm.ent_muted, lm.active_src, lm.prev_src, lm.current_src
                ),
            );
        }
        self.audio.tau_gate.on_last_mode(lm);
        self.sync_silent_media_mute(lm.ent_muted, now_ms, out);
    }

    pub(super) fn handle_bus_prompt_volumes(
        &mut self,
        bthf_vol: u8,
        ringtone_vol: u8,
        navi_vol: u8,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let was_hydrated = self.audio.is_vol_mgr_hydrated();
        let prev_prefs = self.export_hw_prefs();
        let prev_hw = self.audio.hw_target();
        let changed = self
            .audio
            .on_prompt_volumes(bthf_vol, ringtone_vol, navi_vol);
        let new_hw = self.audio.hw_target();
        if new_hw != prev_hw {
            out.audio_hw = Some(new_hw);
        }
        if changed && self.is_tau_audio_allowed() && self.export_hw_prefs() != prev_prefs {
            out.persistence.hw_prefs = true;
        }
        if !was_hydrated || changed {
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "vol_mgr_rx bthf={} ring={} nav={}",
                    self.audio.call_volume(),
                    self.audio.ringtone_volume(),
                    self.audio.nav_volume(),
                ),
            );
        }
        out.hal_events.push(self.audio_event(now_ms));
        let disp = self.audio.latched_stream(now_ms);
        out.hal_events
            .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                disp,
                now_ms,
                false,
                VolumeEventOrigin::HardwareSync,
            )));
    }

    fn record_tau_route_emission(
        &mut self,
        now_ms: u64,
        had_last_mode: bool,
        em: &crate::audio::TauRouteEmission,
    ) {
        let tx_suffix = match self.cfg.bus_tx_wire_fmt {
            Some(fmt_fn) if !em.cmds.is_empty() => {
                let joined = em
                    .cmds
                    .iter()
                    .map(|&c| fmt_fn(c))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(" tx={joined}")
            }
            _ => String::new(),
        };
        if em.seq_started {
            let reason_suffix = match em.reason {
                TauRouteReason::ColdBoot => String::new(),
                TauRouteReason::MediaChange => " media_change=true".to_string(),
                TauRouteReason::PrewakeAccWake { bose_confirmed } => {
                    format!(" prewake_acc_wake=true bose_confirmed={bose_confirmed}")
                }
                TauRouteReason::LateBoseReroute => " reroute_on_bose_wake=true".to_string(),
                TauRouteReason::ClosedLoopRetry { attempt } => {
                    format!(" retry=true attempt={attempt}")
                }
            };
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "tau_routed {} off_src=0x{:02x} timeout={} soft_unmute={}{reason_suffix}{tx_suffix}",
                    if self.audio.tau_gate.media_input() == crate::audio::MediaInput::Fm {
                        "fm"
                    } else {
                        "cmumedia"
                    },
                    em.off_src,
                    !had_last_mode,
                    em.soft_unmute
                ),
            );
        } else {
            self.flight.record(
                now_ms,
                "audio",
                &format!(
                    "tau_route_step attempt={} done={}{tx_suffix}",
                    em.attempt, em.seq_completed
                ),
            );
        }
    }

    pub(super) fn tick_tau_audio(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let audio_allowed = self.is_tau_audio_allowed();
        if audio_allowed {
            if let Some(probe) = self.audio.tau_gate.wake_status_probe(now_ms) {
                out.bus_tx.push(probe);
                self.flight.record(
                    now_ms,
                    "audio",
                    "tau_wake waiting_for_connected status_probe=true",
                );
            }
        }
        if self
            .audio
            .tau_gate
            .poll_bose_transient_expiry(now_ms, audio_allowed)
        {
            let prev_prefs = self.export_hw_prefs();
            let prev_bose = self.audio.is_bose();
            let prev_hw = self.audio.hw_target();
            self.audio.set_bose_amp(false);
            self.on_amp_trim_changed(prev_bose, out);
            let deferred_snap = self.audio_sync.take_deferred();
            let eq_changed =
                deferred_snap.is_some_and(|snap| self.audio.apply_amp_status1_eq(&snap, now_ms));
            let new_hw = self.audio.hw_target();
            if new_hw != prev_hw || prev_bose {
                out.audio_hw = Some(new_hw);
            }
            if eq_changed && self.export_hw_prefs() != prev_prefs {
                out.persistence.hw_prefs = true;
            }
            if let Some(snap) = deferred_snap.filter(|_| eq_changed) {
                self.record_amp_eq_rx_log(now_ms, false, &snap);
            }
            self.audio_sync.mark_trim_logged();
            self.flight.record(
                now_ms,
                "audio",
                "amp_trim bose=false prewake_boot_window_expired",
            );
            out.hal_events.push(self.audio_event(now_ms));
        }

        let had_last_mode = self.audio.tau_gate.has_last_mode();
        if let Some(em) = self.poll_audio_route(now_ms, out) {
            self.record_tau_route_emission(now_ms, had_last_mode, &em);
            let sent_boot_soft_unmute = em.cmds.iter().any(|c| {
                matches!(
                    c,
                    HwBusCommand::TauMute {
                        muted: false,
                        mute_type: crate::audio::MUTE_TYPE_SOFT,
                    }
                )
            });
            out.bus_tx.extend(em.cmds);
            if sent_boot_soft_unmute {
                self.sync_silent_media_mute(false, now_ms, out);
            }
            if em.seq_completed {
                if matches!(em.reason, TauRouteReason::ClosedLoopRetry { .. })
                    && usize::from(em.attempt) == 1 + crate::audio::TAU_ROUTE_RETRY_OFFSETS_MS.len()
                    && !self.audio.tau_gate.is_route_confirmed()
                {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!(
                            "tau_final_tx confirmed=false connected={} last_source={:?}",
                            self.audio.tau_gate.is_tau_connected(),
                            self.audio
                                .tau_gate
                                .last_sound_select()
                                .map(|s| s.active_src),
                        ),
                    );
                }
                let force_resync = matches!(
                    em.reason,
                    TauRouteReason::LateBoseReroute | TauRouteReason::ClosedLoopRetry { .. }
                );
                let stream_tx = self.audio.sync_tau_router_after_route(now_ms, force_resync);
                if !stream_tx.is_empty() {
                    self.record_tau_stream_tx(now_ms, &stream_tx);
                    out.bus_tx.extend(stream_tx);
                }
            }
        }
    }
}
