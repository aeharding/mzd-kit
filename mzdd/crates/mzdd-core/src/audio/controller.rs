// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified Bose + non-Bose audio, focus, mute, and EQ controller.

use super::state::{AmpBusState, AudioFocusState, VolumeBank};
use super::{
    TauAudioStreamRouter, TauRouteGate, EQ_TX_SETTLE_MS, MUTE_TYPE_SOFT, PROMPT_MIN_VOLUME,
    STICKY_LATCH_MS,
};
use crate::bus::HwBusCommand;
use crate::prefs::HwPrefs;
use mzd_protocol::{
    AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, HalEvent, VolumeEventOrigin,
    VolumeUiEvent, AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
};
use std::collections::BTreeMap;

/// Hardware audio target update pushed to the coalescing TLV320 ALSA worker (Line switch + unity PCM).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHwTarget {
    pub step: u8,
    pub max_volume: u8,
    pub muted: bool,
    pub bose_amp: bool,
}

/// Normalized result of ingesting a hardware external-amp `0x019b` (`AmpStatus2`) frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmpStatus2Outcome {
    pub resolved_stream: AudioStream,
    pub resolved_volume: u8,
    pub vol_changed: bool,
    pub stream_switched: bool,
    pub in_boot_burst: bool,
    pub ui_event: VolumeUiEvent,
}

/// Unified Bose + non-Bose audio & EQ controller.
#[derive(Debug, Clone)]
pub struct AudioController {
    pub(super) bose_amp: bool,
    pub(super) eq_live_tx_enabled: bool,
    pub(super) mic_enabled: bool,
    pub(super) volumes: VolumeBank,
    pub(super) focus: AudioFocusState,
    pub(super) amp: AmpBusState,
    pub(super) eq: BTreeMap<AudioEqParam, i8>,
    pub(super) pending_eq_tx: BTreeMap<AudioEqParam, (i8, u64)>,
    pub tau_gate: TauRouteGate,
    pub tau_router: TauAudioStreamRouter,
}

impl AudioController {
    pub fn new(bose_amp: bool, stealth_muted: bool) -> Self {
        let mut eq = BTreeMap::new();
        for p in AudioEqParam::ALL {
            if p.is_supported_on(bose_amp) {
                eq.insert(p, p.default_value());
            }
        }
        Self {
            bose_amp,
            eq_live_tx_enabled: true,
            mic_enabled: false,
            volumes: VolumeBank::new(stealth_muted),
            focus: AudioFocusState::default(),
            amp: AmpBusState::default(),
            eq,
            pending_eq_tx: BTreeMap::new(),
            tau_gate: TauRouteGate::default(),
            tau_router: TauAudioStreamRouter::default(),
        }
    }

    /// Current sticky external-amp active group flags `(navi, bthf, ringtone)` from `0x019b`.
    pub const fn amp_flags(&self) -> (bool, bool, bool) {
        (
            self.amp.groups.navi,
            self.amp.groups.bthf,
            self.amp.groups.ringtone,
        )
    }

    pub fn is_music_muted(&self) -> bool {
        self.volumes.music_muted
    }

    pub fn has_seen_amp_status(&self) -> bool {
        self.amp.first_amp_rx_ms.is_some()
    }

    pub fn media_volume(&self) -> u8 {
        self.volumes.media
    }

    pub fn nav_volume(&self) -> u8 {
        self.volumes.nav
    }

    pub fn ringtone_volume(&self) -> u8 {
        self.volumes.ringtone
    }

    pub fn call_volume(&self) -> u8 {
        self.volumes.call
    }

    pub const fn is_vol_mgr_hydrated(&self) -> bool {
        self.volumes.vol_mgr_hydrated
    }

    pub fn eq_values(&self) -> &BTreeMap<AudioEqParam, i8> {
        &self.eq
    }

    pub fn verified_eq_mask(&self) -> u32 {
        AudioEqParam::verified_mask(self.bose_amp)
    }

    pub fn is_bose(&self) -> bool {
        self.bose_amp
    }

    pub fn max_volume(&self) -> u8 {
        if self.bose_amp {
            AMP_MAX_VOLUME_BOSE
        } else {
            AMP_MAX_VOLUME_STANDARD
        }
    }

    pub fn set_stealth_muted(&mut self, muted: bool) {
        self.volumes.stealth_muted = muted;
    }

    /// Hydrate audio volumes, mute state, and EQ from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        let max = self.max_volume();
        self.volumes.media = prefs.media_vol.min(max);
        if self.volumes.media > 0 {
            self.volumes.remembered_media = self.volumes.media;
        }
        self.volumes.nav = prefs.nav_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.volumes.ringtone = self.volumes.nav;
        self.volumes.call = prefs.call_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.volumes.music_muted = prefs.music_muted;
        for (&param, &val) in &prefs.eq {
            if !param.is_supported_on(self.bose_amp) {
                continue;
            }
            self.eq.insert(param, param.clamp(val));
        }
    }

    /// Build a normalized [`VolumeUiEvent`] (`user_initiated` separates genuine user input from
    /// silent hardware/amp sync echoes).
    pub fn volume_ui_event(
        &self,
        display_stream: AudioStream,
        now_ms: u64,
        user_initiated: bool,
        event_origin: VolumeEventOrigin,
    ) -> VolumeUiEvent {
        VolumeUiEvent {
            display_stream,
            latched_stream: self.latched_stream(now_ms),
            level: self.stream_volume(display_stream),
            max_level: self.max_volume(),
            music_muted: self.volumes.music_muted,
            user_initiated,
            event_origin,
        }
    }

    pub(super) fn prune_expired_sticky(&mut self, now_ms: u64) {
        if !self.focus.volume_hud_hold
            && self.active_stream() == AudioStream::Media
            && self
                .focus
                .sticky_stream
                .is_some_and(|(_, until)| now_ms >= until)
        {
            self.focus.sticky_stream = None;
        }
    }

    #[must_use = "forward outbound TAU stream commands to VIP bus"]
    pub fn set_volume_hud_hold(&mut self, active: bool, now_ms: u64) -> Vec<HwBusCommand> {
        self.prune_expired_sticky(now_ms);
        self.focus.volume_hud_hold = active;
        if !active {
            self.prune_expired_sticky(now_ms);
        }
        self.sync_tau_router_and_flush_mute(now_ms)
    }

    /// Extend an already-active sticky prompt latch window.
    pub fn touch_sticky_latch(&mut self, now_ms: u64) {
        self.prune_expired_sticky(now_ms);
        if let Some((s, until)) = self.focus.sticky_stream {
            if now_ms < until || self.focus.volume_hud_hold {
                self.focus.sticky_stream = Some((s, now_ms.saturating_add(STICKY_LATCH_MS)));
            }
        }
    }

    pub fn active_stream(&self) -> AudioStream {
        self.focus.active_stream()
    }

    pub fn latched_stream(&self, now_ms: u64) -> AudioStream {
        let active = self.active_stream();
        if active != AudioStream::Media {
            return active;
        }
        if let Some((s, until)) = self.focus.sticky_stream {
            if now_ms < until || self.focus.volume_hud_hold {
                return s;
            }
        }
        AudioStream::Media
    }

    pub fn stream_volume(&self, stream: AudioStream) -> u8 {
        match stream {
            AudioStream::Media => self.volumes.media,
            AudioStream::Nav | AudioStream::Chime => self.volumes.nav,
            AudioStream::Voice => self.volumes.ringtone,
            AudioStream::Call => self.volumes.call,
        }
    }

    pub(super) fn set_stream_vol_clamped(&mut self, stream: AudioStream, level: u8) -> u8 {
        let max = self.max_volume();
        let min = if stream == AudioStream::Media {
            0
        } else {
            PROMPT_MIN_VOLUME
        };
        let clamped = level.clamp(min, max);
        self.set_stream_vol_raw(stream, clamped)
    }

    pub(super) fn set_stream_vol_from_hw(&mut self, stream: AudioStream, level: u8) -> u8 {
        let clamped = level.min(self.max_volume());
        self.set_stream_vol_raw(stream, clamped)
    }

    fn set_stream_vol_raw(&mut self, stream: AudioStream, clamped: u8) -> u8 {
        match stream {
            AudioStream::Media => {
                self.volumes.media = clamped;
                if clamped > 0 || !self.volumes.music_muted {
                    self.volumes.remembered_media = clamped;
                }
            }
            AudioStream::Nav | AudioStream::Chime => self.volumes.nav = clamped,
            AudioStream::Voice => self.volumes.ringtone = clamped,
            AudioStream::Call => self.volumes.call = clamped,
        }
        clamped
    }

    #[must_use = "forward outbound volume commands to VIP bus"]
    pub fn set_volume(
        &mut self,
        level: u8,
        stream: Option<AudioStream>,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        self.set_volume_inner(level, stream, level > 0, now_ms)
    }

    fn set_volume_inner(
        &mut self,
        level: u8,
        stream: Option<AudioStream>,
        unmute_media: bool,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        let target = stream.unwrap_or_else(|| self.latched_stream(now_ms));
        if target != AudioStream::Media && self.focus.sticky_stream.is_some() {
            self.focus.sticky_stream = Some((target, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let applied = self.set_stream_vol_clamped(target, level);
        let unmuted_media =
            if target == AudioStream::Media && self.volumes.music_muted && unmute_media {
                self.volumes.music_muted = false;
                self.tau_gate.clear_cached_ent_muted();
                true
            } else {
                false
            };
        let target_on_bus = if self.tau_gate.is_routed() {
            self.tau_router.matches_stream(target)
        } else {
            target == self.active_stream()
        };
        if target_on_bus {
            self.amp.last_external_amp_stream = Some(target);
            self.focus.last_focus_switch_ms = None;
        }
        let mut tx = Vec::new();
        if !self.volumes.stealth_muted {
            if target_on_bus {
                if unmuted_media && target == AudioStream::Media {
                    self.amp.bose_soft_mute_pending = false;
                    tx.push(HwBusCommand::TauMute {
                        muted: false,
                        mute_type: MUTE_TYPE_SOFT,
                    });
                }
                tx.push(HwBusCommand::TauVolume(applied));
            } else if unmuted_media && target == AudioStream::Media {
                self.amp.bose_soft_mute_pending = true;
            }
        }
        tx
    }

    pub fn adjust_volume(&mut self, delta: i32, now_ms: u64) -> Vec<HwBusCommand> {
        let target = self.latched_stream(now_ms);
        let base_vol = if target == AudioStream::Media
            && self.volumes.music_muted
            && delta > 0
            && self.volumes.media == 0
            && self.volumes.remembered_media > 0
        {
            self.volumes.remembered_media
        } else {
            self.stream_volume(target)
        };
        let cur = i32::from(base_vol);
        let next = (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
        self.set_volume_inner(next, Some(target), delta > 0 && next > 0, now_ms)
    }

    /// Music-only mute invariant: never mutes active Nav/Voice/Call prompts.
    #[must_use = "forward outbound mute commands to VIP bus"]
    pub fn set_mute(&mut self, muted: bool) -> Vec<HwBusCommand> {
        self.volumes.music_muted = muted;
        self.tau_gate.clear_cached_ent_muted();
        let mut restored_vol = None;
        if !muted && self.volumes.media == 0 && self.volumes.remembered_media > 0 {
            self.volumes.media = self.volumes.remembered_media;
            restored_vol = Some(self.volumes.media);
        } else if self.volumes.media > 0 {
            self.volumes.remembered_media = self.volumes.media;
        }
        let mut tx = Vec::new();
        if !self.volumes.stealth_muted {
            let on_media_bus = self.active_stream() == AudioStream::Media
                && (!self.tau_gate.is_routed()
                    || self.tau_router.matches_stream(AudioStream::Media));
            if on_media_bus {
                self.amp.bose_soft_mute_pending = false;
                tx.push(HwBusCommand::TauMute {
                    muted,
                    mute_type: MUTE_TYPE_SOFT,
                });
                if let Some(v) = restored_vol {
                    tx.push(HwBusCommand::TauVolume(v));
                }
            } else {
                self.amp.bose_soft_mute_pending = true;
            }
        }
        tx
    }

    /// Arbitrate audio focus (`Call > Voice > Nav|Chime > Media`) and auto-manage mic power bias.
    #[must_use = "forward outbound audio focus commands to VIP bus"]
    pub fn set_focus(
        &mut self,
        stream: AudioStream,
        active: bool,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        let prev = self.active_stream();
        self.focus.set_active(stream, active);
        let next = self.active_stream();
        // On routed TAU hardware, `sync_tau_router_and_flush_mute` stamps `last_focus_switch_ms`
        // only when `tau_router` actually emits a bus switch (avoiding a false 600 ms grace window
        // when `volume_hud_hold` keeps TAU pinned on Voice/Nav after focus ends).
        if next != prev && !self.tau_gate.is_routed() {
            self.focus.last_focus_switch_ms = Some(now_ms);
        }
        if prev != AudioStream::Media && next == AudioStream::Media {
            self.focus.sticky_stream = Some((prev, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let mut tx = Vec::new();
        let want_mic = self.focus.needs_mic();
        if want_mic != self.mic_enabled {
            self.mic_enabled = want_mic;
            tx.push(HwBusCommand::MicPower(want_mic));
        }
        tx.extend(self.sync_tau_router_and_flush_mute(now_ms));
        tx
    }

    #[must_use = "forward outbound EQ commands to VIP bus"]
    pub fn set_eq(
        &mut self,
        param: AudioEqParam,
        value: i8,
        reverse_active: bool,
        now_ms: u64,
    ) -> Result<Option<HwBusCommand>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if !param.is_supported_on(self.bose_amp) {
            return Err(AckStatus::Unsupported);
        }
        if !param.is_valid(value) {
            return Err(AckStatus::InvalidValue);
        }
        let clamped = param.clamp(value);
        self.eq.insert(param, clamped);
        if self.eq_live_tx_enabled && !self.volumes.stealth_muted {
            self.pending_eq_tx
                .insert(param, (clamped, now_ms.saturating_add(EQ_TX_SETTLE_MS)));
            Ok(Some(HwBusCommand::TauEq {
                param,
                value: clamped,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn eq_descriptors(&self) -> Vec<AudioEqDescriptor> {
        AudioEqParam::canonical_descriptors(self.bose_amp, self.eq_live_tx_enabled)
    }

    pub fn is_ducked(&self) -> bool {
        self.active_stream() != AudioStream::Media
    }

    pub fn is_muted_for_state(&self) -> bool {
        self.volumes.stealth_muted
            || (self.volumes.music_muted && self.active_stream() == AudioStream::Media)
    }

    pub fn hw_target(&self) -> AudioHwTarget {
        let active = self.active_stream();
        AudioHwTarget {
            step: self.stream_volume(active),
            max_volume: self.max_volume(),
            muted: self.volumes.stealth_muted,
            bose_amp: self.bose_amp,
        }
    }

    pub fn to_hal_event(&self, now_ms: u64, audio_output_ready: bool) -> HalEvent {
        let active = self.active_stream();
        let latched = self.latched_stream(now_ms);
        HalEvent::Audio {
            active_stream: active,
            latched_stream: latched,
            volume: self.stream_volume(latched),
            media_volume: self.volumes.media,
            nav_volume: self.volumes.nav,
            call_volume: self.volumes.call,
            max_volume: self.max_volume(),
            muted: self.volumes.music_muted,
            ducked: self.is_ducked(),
            mic_enabled: self.mic_enabled,
            bose_amp: self.bose_amp,
            audio_output_ready,
            eq: self.eq.clone(),
        }
    }
}
