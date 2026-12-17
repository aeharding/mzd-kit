// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic Audio Normalizer (Bose/External TAU + Standard Line DSP, EQ, & Auto Mic Bias).

use crate::bus::HwBusCommand;
use crate::prefs::HwPrefs;
use mzd_protocol::{
    AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, HalEvent, VolumeEventOrigin,
    VolumeUiEvent, AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
    PROMPT_MIN_VOLUME as PROTO_PROMPT_MIN_VOL, STICKY_LATCH_MS as PROTO_STICKY_LATCH_MS,
};
use std::collections::BTreeMap;

pub const AMP_MAX_VOLUME: u8 = AMP_MAX_VOLUME_BOSE;
pub const MUTE_TYPE_SOFT: u8 = 0x01;
pub const MUTE_TYPE_EVENT: u8 = 0x02;

pub const AUDIO_SRC_NONE: u8 = 0x00;
pub const AUDIO_SRC_CMUMEDIA: u8 = 0x10;
pub const AUDIO_SRC_BTHF: u8 = 0x13;
pub const AUDIO_SRC_RINGTONE_PROMPT: u8 = 0x18;
pub const LAST_MODE_SRC_CARPLAY: u8 = 0x23;

/// Wait timeout for `0x0242` (`LastModeStatus`) after VBS Ready before falling back to `off_src = 0x00`.
pub const TAU_LAST_MODE_WAIT_TIMEOUT_MS: u64 = 600;
/// Sticky volume-knob latch window (`2500 ms`) after a prompt/call ends.
pub const STICKY_LATCH_MS: u64 = PROTO_STICKY_LATCH_MS as u64;
/// Minimum audible step for Nav/Voice/Call prompts (`4`).
pub const PROMPT_MIN_VOLUME: u8 = PROTO_PROMPT_MIN_VOL;
/// Initial TAU `0x019b` boot-burst deglitching window (`500 ms`): swallows double-`0x019b`
/// boot reports so the volume overlay NEVER pops up unsolicited at boot.
pub const AMP_BOOT_SETTLE_MS: u64 = 500;
/// Post-focus-switch grace window (`600 ms`) during which Bose TAU `0x019b` stream-sync frames
/// triggered by `set_focus(Voice/Nav/Call)` stay `user_initiated = false` (`HardwareSync`) so
/// tapping Siri or starting a Nav prompt never pops up the Volume HUD.
pub const FOCUS_SWITCH_AMP_GRACE_MS: u64 = 600;

/// Single-source-of-truth wrapper around [`AudioEqParam::bounds`] & [`AudioEqParam::is_bose_only`].
pub const fn eq_param_bounds(param: AudioEqParam) -> (i8, i8, bool) {
    let (min, max) = param.bounds();
    (min, max, param.is_bose_only())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedLastMode {
    pub ent_muted: bool,
    pub active_src: u8,
    pub prev_src: u8,
    pub broadcast_src: u8,
    pub current_src: u8,
}

/// Observe-only boot gate for external amp `CMUMEDIA` routing (`0x0242` or `600 ms` fallback).
/// Never emits bus commands while `audio_allowed == false` (stealth pre-wake).
#[derive(Debug, Default, Clone)]
pub struct TauRouteGate {
    pub routed: bool,
    wait_started_ms: Option<u64>,
    routed_at_ms: Option<u64>,
    cached_last_mode: Option<CachedLastMode>,
}

impl TauRouteGate {
    pub fn on_vbs_ready(&mut self, now_ms: u64) {
        self.wait_started_ms.get_or_insert(now_ms);
    }

    pub fn on_last_mode(&mut self, lm: CachedLastMode) {
        self.cached_last_mode = Some(lm);
    }

    pub fn cached_last_mode(&self) -> Option<CachedLastMode> {
        self.cached_last_mode
    }

    pub fn has_last_mode(&self) -> bool {
        self.cached_last_mode.is_some()
    }

    pub fn routed_at_ms(&self) -> Option<u64> {
        self.routed_at_ms
    }

    pub fn poll_route(&mut self, now_ms: u64, audio_allowed: bool) -> Vec<HwBusCommand> {
        if self.routed || !audio_allowed {
            return Vec::new();
        }
        let Some(wait_t0) = self.wait_started_ms else {
            return Vec::new();
        };
        let timed_out = now_ms.saturating_sub(wait_t0) >= TAU_LAST_MODE_WAIT_TIMEOUT_MS;
        if self.cached_last_mode.is_none() && !timed_out {
            return Vec::new();
        }
        self.routed = true;
        self.routed_at_ms = Some(now_ms);
        let mut cmds = Vec::with_capacity(5);
        let (off_src, ent_muted, set_last_mode) = match self.cached_last_mode {
            Some(lm) => {
                let off = if lm.current_src == AUDIO_SRC_CMUMEDIA {
                    AUDIO_SRC_NONE
                } else {
                    lm.current_src
                };
                let set_lm = if lm.active_src == LAST_MODE_SRC_CARPLAY {
                    None
                } else {
                    Some((LAST_MODE_SRC_CARPLAY, lm.active_src, lm.broadcast_src))
                };
                (off, lm.ent_muted, set_lm)
            }
            None => (AUDIO_SRC_NONE, false, None),
        };
        cmds.push(HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        });
        cmds.push(HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: off_src,
        });
        cmds.push(HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        });
        // If Stock `0x0242` (`LastModeStatus`) reported `ent_muted == true` (e.g. muted prior to
        // shutdown), explicitly release Bose TAU soft mute (`0x0187 [0xA0, 0x24, 0x01, 0x01]`)
        // right after event-unmute so CarPlay/CMUMEDIA never boots silently soft-muted.
        if ent_muted {
            cmds.push(HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_SOFT,
            });
        }
        if let Some((active, prev, broadcast)) = set_last_mode {
            cmds.push(HwBusCommand::TauSetLastMode {
                active,
                prev,
                broadcast,
            });
        }
        cmds
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum TauActiveMode {
    #[default]
    Media,
    Nav,
    Voice,
    Call,
}

/// External amp per-stream source & interrupt transition state machine.
#[derive(Debug, Default, Clone)]
pub struct TauAudioStreamRouter {
    current: TauActiveMode,
}

impl TauAudioStreamRouter {
    /// Returns `true` if the external amp bus is currently switched to `stream`'s channel.
    pub const fn matches_stream(&self, stream: AudioStream) -> bool {
        matches!(
            (self.current, stream),
            (TauActiveMode::Media, AudioStream::Media)
                | (TauActiveMode::Nav, AudioStream::Nav | AudioStream::Chime)
                | (TauActiveMode::Voice, AudioStream::Voice)
                | (TauActiveMode::Call, AudioStream::Call)
        )
    }

    pub fn sync(
        &mut self,
        cmumedia_routed: bool,
        active_stream: AudioStream,
        hud_hold: bool,
    ) -> Vec<HwBusCommand> {
        if !cmumedia_routed {
            return Vec::new();
        }
        let target = match active_stream {
            AudioStream::Call => TauActiveMode::Call,
            AudioStream::Voice => TauActiveMode::Voice,
            AudioStream::Nav | AudioStream::Chime => TauActiveMode::Nav,
            AudioStream::Media => {
                if hud_hold && self.current != TauActiveMode::Media {
                    self.current
                } else {
                    TauActiveMode::Media
                }
            }
        };
        if target == self.current {
            return Vec::new();
        }
        let from = self.current;
        self.current = target;
        let mut out = Vec::with_capacity(2);
        match (from, target) {
            (TauActiveMode::Media, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Nav, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
            }
            (TauActiveMode::Media, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: AUDIO_SRC_CMUMEDIA,
                });
            }
            (TauActiveMode::Voice, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
            }
            (TauActiveMode::Media, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: AUDIO_SRC_CMUMEDIA,
                });
            }
            (TauActiveMode::Call, TauActiveMode::Media) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: AUDIO_SRC_BTHF,
                });
            }
            (TauActiveMode::Nav, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: AUDIO_SRC_CMUMEDIA,
                });
            }
            (TauActiveMode::Nav, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauNaviInterrupt(false));
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: AUDIO_SRC_CMUMEDIA,
                });
            }
            (TauActiveMode::Voice, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Call, TauActiveMode::Nav) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: AUDIO_SRC_BTHF,
                });
                out.push(HwBusCommand::TauNaviInterrupt(true));
            }
            (TauActiveMode::Voice, TauActiveMode::Call) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_BTHF,
                    old_src: AUDIO_SRC_RINGTONE_PROMPT,
                });
            }
            (TauActiveMode::Call, TauActiveMode::Voice) => {
                out.push(HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_RINGTONE_PROMPT,
                    old_src: AUDIO_SRC_BTHF,
                });
            }
            _ => {}
        }
        out
    }
}

/// Hardware audio target update pushed to the coalescing ALSA worker (non-Bose) or bus (Bose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHwTarget {
    pub step: u8,
    pub max_volume: u8,
    pub muted: bool,
    pub duck_db: u8,
    pub bose_amp: bool,
}

/// Unified Bose + non-Bose audio & EQ controller.
#[derive(Debug, Clone)]
pub struct AudioController {
    bose_amp: bool,
    eq_live_tx_enabled: bool,
    media_vol: u8,
    remembered_media_vol: u8,
    nav_vol: u8,
    call_vol: u8,
    music_muted: bool,
    stealth_muted: bool,
    nav_active: bool,
    voice_active: bool,
    call_active: bool,
    chime_active: bool,
    volume_hud_hold: bool,
    sticky_stream: Option<(AudioStream, u64)>,
    mic_enabled: bool,
    eq: BTreeMap<AudioEqParam, i8>,
    first_amp_rx_ms: Option<u64>,
    last_external_amp_stream: Option<AudioStream>,
    last_focus_switch_ms: Option<u64>,
    pub tau_gate: TauRouteGate,
    pub tau_router: TauAudioStreamRouter,
}

impl AudioController {
    pub fn new(bose_amp: bool, stealth_muted: bool) -> Self {
        let mut eq = BTreeMap::new();
        for p in [
            AudioEqParam::Bass,
            AudioEqParam::Treble,
            AudioEqParam::Fade,
            AudioEqParam::Balance,
            AudioEqParam::SpeedVolume,
        ] {
            eq.insert(p, 0);
        }
        if bose_amp {
            eq.insert(AudioEqParam::Centerpoint, 0);
            eq.insert(AudioEqParam::Audiopilot, 0);
        }
        Self {
            bose_amp,
            eq_live_tx_enabled: true,
            media_vol: 24,
            remembered_media_vol: 24,
            nav_vol: 28,
            call_vol: 30,
            music_muted: false,
            stealth_muted,
            nav_active: false,
            voice_active: false,
            call_active: false,
            chime_active: false,
            volume_hud_hold: false,
            sticky_stream: None,
            mic_enabled: false,
            eq,
            first_amp_rx_ms: None,
            last_external_amp_stream: None,
            last_focus_switch_ms: None,
            tau_gate: TauRouteGate::default(),
            tau_router: TauAudioStreamRouter::default(),
        }
    }

    pub fn is_music_muted(&self) -> bool {
        self.music_muted
    }

    pub fn has_seen_amp_status(&self) -> bool {
        self.first_amp_rx_ms.is_some()
    }

    pub fn media_volume(&self) -> u8 {
        self.media_vol
    }

    pub fn nav_volume(&self) -> u8 {
        self.nav_vol
    }

    pub fn call_volume(&self) -> u8 {
        self.call_vol
    }

    pub fn eq_values(&self) -> &BTreeMap<AudioEqParam, i8> {
        &self.eq
    }

    pub fn verified_eq_mask(&self) -> u32 {
        AudioEqParam::verified_mask(self.bose_amp)
    }

    /// Hydrate audio volumes, mute state, and EQ from persisted [`HwPrefs`].
    pub fn apply_prefs(&mut self, prefs: &HwPrefs) {
        let max = self.max_volume();
        self.media_vol = prefs.media_vol.min(max);
        if self.media_vol > 0 {
            self.remembered_media_vol = self.media_vol;
        }
        self.nav_vol = prefs.nav_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.call_vol = prefs.call_vol.clamp(PROMPT_MIN_VOLUME, max);
        self.music_muted = prefs.music_muted;
        for (&param, &val) in &prefs.eq {
            if param.is_bose_only() && !self.bose_amp {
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
            music_muted: self.music_muted,
            user_initiated,
            event_origin,
        }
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

    pub fn set_bose_amp(&mut self, bose: bool) {
        if self.bose_amp == bose {
            return;
        }
        self.bose_amp = bose;
        let max = self.max_volume();
        self.media_vol = self.media_vol.min(max);
        self.remembered_media_vol = self.remembered_media_vol.min(max);
        self.nav_vol = self.nav_vol.min(max);
        self.call_vol = self.call_vol.min(max);
        if bose {
            self.eq.entry(AudioEqParam::Centerpoint).or_insert(0);
            self.eq.entry(AudioEqParam::Audiopilot).or_insert(0);
        } else {
            self.eq.remove(&AudioEqParam::Centerpoint);
            self.eq.remove(&AudioEqParam::Audiopilot);
        }
    }

    pub fn set_stealth_muted(&mut self, muted: bool) {
        self.stealth_muted = muted;
    }

    pub fn set_volume_hud_hold(&mut self, active: bool) -> Vec<HwBusCommand> {
        self.volume_hud_hold = active;
        if self.bose_amp && !self.stealth_muted {
            self.tau_router
                .sync(self.tau_gate.routed, self.active_stream(), active)
        } else {
            Vec::new()
        }
    }

    /// Extend an already-active sticky prompt latch window (e.g. when `SwcMute` toggles Media mute
    /// while Nav/Voice/Call is latched, keeping the continuous prompt latch alive).
    pub fn touch_sticky_latch(&mut self, now_ms: u64) {
        if let Some((s, until)) = self.sticky_stream {
            if now_ms < until || self.volume_hud_hold {
                self.sticky_stream = Some((s, now_ms.saturating_add(STICKY_LATCH_MS)));
            }
        }
    }

    pub fn active_stream(&self) -> AudioStream {
        if self.call_active {
            AudioStream::Call
        } else if self.voice_active {
            AudioStream::Voice
        } else if self.nav_active {
            AudioStream::Nav
        } else if self.chime_active {
            AudioStream::Chime
        } else {
            AudioStream::Media
        }
    }

    pub fn latched_stream(&self, now_ms: u64) -> AudioStream {
        let active = self.active_stream();
        if active != AudioStream::Media {
            return active;
        }
        if let Some((s, until)) = self.sticky_stream {
            if now_ms < until || self.volume_hud_hold {
                return s;
            }
        }
        AudioStream::Media
    }

    pub fn stream_volume(&self, stream: AudioStream) -> u8 {
        match stream {
            AudioStream::Media => self.media_vol,
            AudioStream::Nav | AudioStream::Chime => self.nav_vol,
            AudioStream::Voice | AudioStream::Call => self.call_vol,
        }
    }

    fn set_stream_vol_clamped(&mut self, stream: AudioStream, level: u8) -> u8 {
        let max = self.max_volume();
        let min = if stream == AudioStream::Media {
            0
        } else {
            PROMPT_MIN_VOLUME
        };
        let clamped = level.clamp(min, max);
        match stream {
            AudioStream::Media => {
                self.media_vol = clamped;
                if clamped > 0 || !self.music_muted {
                    self.remembered_media_vol = clamped;
                }
            }
            AudioStream::Nav | AudioStream::Chime => self.nav_vol = clamped,
            AudioStream::Voice | AudioStream::Call => self.call_vol = clamped,
        }
        clamped
    }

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
        if target != AudioStream::Media && self.sticky_stream.is_some() {
            self.sticky_stream = Some((target, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let applied = self.set_stream_vol_clamped(target, level);
        // Stock Mazda invariant: raising Media volume auto-unmutes Media, while adjusting
        // Nav/Voice/Call prompt volume NEVER unmutes muted Media.
        let unmuted_media = if target == AudioStream::Media && self.music_muted && unmute_media {
            self.music_muted = false;
            true
        } else {
            false
        };
        self.last_external_amp_stream = Some(target);
        self.last_focus_switch_ms = None;
        let target_on_bus = if self.volume_hud_hold && self.tau_gate.routed {
            self.tau_router.matches_stream(target)
        } else {
            target == self.active_stream()
        };
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted && target_on_bus {
            if unmuted_media && self.active_stream() == AudioStream::Media {
                tx.push(HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                });
            }
            tx.push(HwBusCommand::TauVolume(applied));
        }
        tx
    }

    pub fn adjust_volume(&mut self, delta: i32, now_ms: u64) -> Vec<HwBusCommand> {
        let target = self.latched_stream(now_ms);
        let base_vol = if target == AudioStream::Media
            && self.music_muted
            && delta > 0
            && self.media_vol == 0
            && self.remembered_media_vol > 0
        {
            self.remembered_media_vol
        } else {
            self.stream_volume(target)
        };
        let cur = i32::from(base_vol);
        let next = (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
        self.set_volume_inner(next, Some(target), delta > 0 && next > 0, now_ms)
    }

    /// Music-only mute invariant: never mutes active Nav/Voice/Call prompts.
    /// Restores `remembered_media_vol` when unmuting if hardware reported `0` while muted.
    pub fn set_mute(&mut self, muted: bool) -> Vec<HwBusCommand> {
        self.music_muted = muted;
        let mut restored_vol = None;
        if !muted && self.media_vol == 0 && self.remembered_media_vol > 0 {
            self.media_vol = self.remembered_media_vol;
            restored_vol = Some(self.media_vol);
        } else if self.media_vol > 0 {
            self.remembered_media_vol = self.media_vol;
        }
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted && self.active_stream() == AudioStream::Media {
            tx.push(HwBusCommand::TauMute {
                muted,
                mute_type: MUTE_TYPE_SOFT,
            });
            if let Some(v) = restored_vol {
                tx.push(HwBusCommand::TauVolume(v));
            }
        }
        tx
    }

    /// Arbitrate audio focus (`Call > Voice > Nav|Chime > Media`) and auto-manage mic power bias.
    pub fn set_focus(
        &mut self,
        stream: AudioStream,
        active: bool,
        now_ms: u64,
    ) -> Vec<HwBusCommand> {
        let prev = self.active_stream();
        match stream {
            AudioStream::Call => self.call_active = active,
            AudioStream::Voice => self.voice_active = active,
            AudioStream::Nav => self.nav_active = active,
            AudioStream::Chime => self.chime_active = active,
            AudioStream::Media => {}
        }
        let next = self.active_stream();
        if next != prev {
            self.last_focus_switch_ms = Some(now_ms);
        }
        if prev != AudioStream::Media && next == AudioStream::Media {
            self.sticky_stream = Some((prev, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let mut tx = Vec::new();
        let want_mic = self.call_active || self.voice_active;
        if want_mic != self.mic_enabled {
            self.mic_enabled = want_mic;
            tx.push(HwBusCommand::MicPower(want_mic));
        }
        if self.bose_amp && !self.stealth_muted {
            tx.extend(
                self.tau_router
                    .sync(self.tau_gate.routed, next, self.volume_hud_hold),
            );
        }
        tx
    }

    /// Ingest a hardware TAU/Bose `0x019b` (`AmpStatus2`) status frame and return a normalized
    /// [`VolumeUiEvent`]:
    /// - Swallows the initial `500 ms` double-`0x019b` boot burst (`user_initiated = false`).
    /// - Silently syncs stream-switch echoes (`last_external_amp_stream != Some(stream)`) and
    ///   unchanged echo frames (`user_initiated = false`) with zero timer blind spot!
    pub fn on_amp_volume_status(
        &mut self,
        stream: AudioStream,
        volume: Option<u8>,
        sw_mute: Option<bool>,
        now_ms: u64,
    ) -> VolumeUiEvent {
        let first_rx = *self.first_amp_rx_ms.get_or_insert(now_ms);
        let in_boot_burst = now_ms.saturating_sub(first_rx) < AMP_BOOT_SETTLE_MS;
        let stream_switched = self.last_external_amp_stream != Some(stream);
        let prev_vol = self.stream_volume(stream);
        let prev_mute = self.music_muted;

        if let Some(m) = sw_mute {
            if stream == AudioStream::Media {
                self.music_muted = m;
            }
        }
        if let Some(v) = volume {
            self.set_stream_vol_clamped(stream, v);
        }
        if stream != AudioStream::Media {
            self.sticky_stream = Some((stream, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        self.last_external_amp_stream = Some(stream);

        let changed = self.stream_volume(stream) != prev_vol
            || (stream == AudioStream::Media && self.music_muted != prev_mute);
        let in_focus_switch_grace = self
            .last_focus_switch_ms
            .is_some_and(|t0| now_ms.saturating_sub(t0) <= FOCUS_SWITCH_AMP_GRACE_MS);
        let user_initiated =
            !in_boot_burst && !stream_switched && !in_focus_switch_grace && changed;
        // Drive #9a deglitching: a silent prompt-end Media frame arriving while Nav/Voice/Call is
        // still latched updates Media state in the background without mutating the still-open
        // Nav/Voice/Call slider (`display_stream` stays pinned to `latched`).
        let latched = self.latched_stream(now_ms);
        let display_stream =
            if !user_initiated && stream == AudioStream::Media && latched != AudioStream::Media {
                latched
            } else {
                stream
            };
        self.volume_ui_event(
            display_stream,
            now_ms,
            user_initiated,
            VolumeEventOrigin::HardwareSync,
        )
    }

    /// Ingest a hardware Bose TAU `0x01aa` (`EntertainmentMuteStatus`) update and return
    /// `(changed, VolumeUiEvent)`:
    /// - When `prev_muted != muted` after boot settle, marks `user_initiated = true` with
    ///   `VolumeEventOrigin::UserMute` so center-console Bose Mute visibly toggles in the Guest HUD.
    /// - During initial boot settle or unchanged status echoes, stays silent (`HardwareSync`).
    pub fn on_entertainment_mute(&mut self, muted: bool, now_ms: u64) -> (bool, VolumeUiEvent) {
        let prev_muted = self.music_muted;
        let _ = self.set_mute(muted);
        let changed = prev_muted != muted;
        let in_boot_settle = self
            .first_amp_rx_ms
            .map_or(now_ms < AMP_BOOT_SETTLE_MS, |t0| {
                now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS
            })
            || self
                .tau_gate
                .routed_at_ms()
                .is_some_and(|t0| now_ms.saturating_sub(t0) < AMP_BOOT_SETTLE_MS);
        let (user_initiated, origin) = if changed && !in_boot_settle {
            self.touch_sticky_latch(now_ms);
            (true, VolumeEventOrigin::UserMute)
        } else {
            (false, VolumeEventOrigin::HardwareSync)
        };
        (
            changed,
            self.volume_ui_event(AudioStream::Media, now_ms, user_initiated, origin),
        )
    }

    pub fn set_eq(
        &mut self,
        param: AudioEqParam,
        value: i8,
        reverse_active: bool,
    ) -> Result<Option<HwBusCommand>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        if param.is_bose_only() && !self.bose_amp {
            return Err(AckStatus::Unsupported);
        }
        if !param.is_valid(value) {
            return Err(AckStatus::InvalidValue);
        }
        self.eq.insert(param, value);
        if self.eq_live_tx_enabled && self.bose_amp && !self.stealth_muted {
            Ok(Some(HwBusCommand::TauEq { param, value }))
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
        self.stealth_muted || (self.music_muted && self.active_stream() == AudioStream::Media)
    }

    pub fn hw_target(&self) -> AudioHwTarget {
        let active = self.active_stream();
        let duck_db = match active {
            AudioStream::Call => 24,
            AudioStream::Voice => 18,
            AudioStream::Nav | AudioStream::Chime => 12,
            AudioStream::Media => 0,
        };
        // On Bose-amplified vehicles, the external Bose TAU owns normal entertainment mute
        // (`0x0187` on Private CAN). Mute TLV320 `Line Playback Switch` ONLY for `stealth_muted`
        // (Door-Open Pre-Wake) so CAN-side hardware mute/unmute transitions (`0x019b` / `0x01aa`)
        // can never leave the analog line-out latch stuck muted. Standard (non-Bose) vehicles
        // directly own both `stealth_muted` and `music_muted` on TLV320.
        let tlv_muted = if self.bose_amp {
            self.stealth_muted
        } else {
            self.is_muted_for_state()
        };
        AudioHwTarget {
            step: self.stream_volume(active),
            max_volume: self.max_volume(),
            muted: tlv_muted,
            duck_db,
            bose_amp: self.bose_amp,
        }
    }

    pub fn to_hal_event(&self, now_ms: u64) -> HalEvent {
        let active = self.active_stream();
        let latched = self.latched_stream(now_ms);
        HalEvent::Audio {
            active_stream: active,
            latched_stream: latched,
            volume: self.stream_volume(latched),
            media_volume: self.media_vol,
            nav_volume: self.nav_vol,
            call_volume: self.call_vol,
            max_volume: self.max_volume(),
            muted: self.music_muted,
            ducked: self.is_ducked(),
            mic_enabled: self.mic_enabled,
            bose_amp: self.bose_amp,
            eq: self.eq.clone(),
        }
    }
}

/// Map hardware volume step (`0..=max`) onto TI TLV320AIC310x ALSA `PCM` range (`0..=127`).
pub const fn volume_to_tlv320_pcm(step: u8, max_vol: u8) -> u8 {
    if max_vol == 0 {
        return 0;
    }
    let clamped = if step > max_vol { max_vol } else { step };
    ((clamped as u32 * 127 + (max_vol as u32 / 2)) / max_vol as u32) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tau_route_gate_stays_observe_only_during_stealth_and_routes_on_acc_on() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(1_000);
        gate.on_last_mode(CachedLastMode {
            ent_muted: false,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        });
        assert!(gate.poll_route(1_500, false).is_empty());
        assert!(!gate.routed);
        let cmds = gate.poll_route(1_505, true);
        assert_eq!(cmds.len(), 4);
        assert_eq!(
            cmds[1],
            HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: 0x03,
            }
        );
        assert_eq!(
            cmds[3],
            HwBusCommand::TauSetLastMode {
                active: LAST_MODE_SRC_CARPLAY,
                prev: 0x03,
                broadcast: 0x03,
            }
        );
    }

    #[test]
    fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias() {
        let mut std_audio = AudioController::new(false, false);
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Centerpoint, 1, false),
            Err(AckStatus::Unsupported)
        );
        assert_eq!(
            std_audio.set_eq(AudioEqParam::Bass, 2, true),
            Err(AckStatus::InhibitedByReverse)
        );
        assert!(std_audio.set_eq(AudioEqParam::Bass, 2, false).is_ok());

        std_audio.set_mute(true);
        assert!(std_audio.is_muted_for_state());
        let tx = std_audio.set_focus(AudioStream::Voice, true, 100);
        assert!(!std_audio.is_muted_for_state());
        assert_eq!(tx, vec![HwBusCommand::MicPower(true)]);
        let tx_off = std_audio.set_focus(AudioStream::Voice, false, 500);
        assert_eq!(tx_off, vec![HwBusCommand::MicPower(false)]);

        // Standard (non-Bose) TLV320 tracks `music_muted`; Bose TLV320 mutes ONLY for `stealth_muted`.
        assert!(std_audio.hw_target().muted);
        let mut bose_audio = AudioController::new(true, false);
        bose_audio.set_mute(true);
        assert!(bose_audio.is_muted_for_state());
        assert!(!bose_audio.hw_target().muted);
        bose_audio.set_stealth_muted(true);
        assert!(bose_audio.hw_target().muted);
        bose_audio.set_stealth_muted(false);
        assert!(!bose_audio.hw_target().muted);
    }

    #[test]
    fn tau_route_gate_soft_unmutes_when_last_mode_ent_muted() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(800);
        gate.on_last_mode(CachedLastMode {
            ent_muted: true,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        });
        let cmds = gate.poll_route(810, true);
        assert_eq!(
            cmds,
            vec![
                HwBusCommand::TauMute {
                    muted: true,
                    mute_type: MUTE_TYPE_EVENT,
                },
                HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: 0x03,
                },
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_EVENT,
                },
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
                HwBusCommand::TauSetLastMode {
                    active: LAST_MODE_SRC_CARPLAY,
                    prev: 0x03,
                    broadcast: 0x03,
                },
            ]
        );
    }

    #[test]
    fn siri_focus_switch_amp_status_suppresses_volume_hud_and_ent_mute_emits_user_mute() {
        let mut audio = AudioController::new(true, false);
        // Settle initial boot burst at t=1_000 ms
        let boot_ui = audio.on_amp_volume_status(AudioStream::Media, Some(18), Some(false), 1_000);
        assert!(!boot_ui.user_initiated);

        // Start Siri (`Voice` focus) at t=5_000 ms -> TAU responds with 0x019b at t=5_150 & t=5_300:
        // even a 2nd frame on the same `Voice` stream with changed vol within 600 ms MUST stay silent!
        let _ = audio.set_focus(AudioStream::Voice, true, 5_000);
        let ui1 = audio.on_amp_volume_status(AudioStream::Voice, Some(15), None, 5_150);
        assert!(!ui1.user_initiated);
        assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
        let ui2 = audio.on_amp_volume_status(AudioStream::Voice, Some(16), None, 5_300);
        assert!(!ui2.user_initiated);
        assert_eq!(ui2.event_origin, VolumeEventOrigin::HardwareSync);

        // After 600 ms grace expires (t=5_700), genuine external volume change emits user_initiated=true!
        let ui3 = audio.on_amp_volume_status(AudioStream::Voice, Some(17), None, 5_700);
        assert!(ui3.user_initiated);
        assert_eq!(ui3.event_origin, VolumeEventOrigin::HardwareSync);

        // Ending Siri at t=8_000 ms also suppresses the return-to-Media 0x019b echo within 600 ms.
        let _ = audio.set_focus(AudioStream::Voice, false, 8_000);
        let ui4 = audio.on_amp_volume_status(AudioStream::Media, Some(19), None, 8_200);
        assert!(!ui4.user_initiated);

        // Bose center-console Mute (`0x01aa`) after boot settle emits UserMute when flipped,
        // and stays HardwareSync when unchanged!
        let (ch_on, mute_on) = audio.on_entertainment_mute(true, 10_000);
        assert!(ch_on);
        assert!(mute_on.user_initiated);
        assert_eq!(mute_on.event_origin, VolumeEventOrigin::UserMute);
        assert!(mute_on.music_muted);

        let (ch_dup, mute_dup) = audio.on_entertainment_mute(true, 10_100);
        assert!(!ch_dup);
        assert!(!mute_dup.user_initiated);
        assert_eq!(mute_dup.event_origin, VolumeEventOrigin::HardwareSync);

        let (ch_off, mute_off) = audio.on_entertainment_mute(false, 10_500);
        assert!(ch_off);
        assert!(mute_off.user_initiated);
        assert_eq!(mute_off.event_origin, VolumeEventOrigin::UserMute);
        assert!(!mute_off.music_muted);
    }
}
