// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified Mazda Gen-1 Audio Normalizer (Bose/External TAU + Non-Bose TI TLV320AIC310x).
//!
//! Encapsulates:
//! - Bose/TAU strict observe-only boot routing (`0x0242` / `600 ms` fallback -> `0x0187` + `0x01b4`
//!   + `0x0240`, ZERO bus TX during stealth pre-wake!)
//! - Stock per-stream Bose/TAU source/interrupt switching (`Call BTHF 0x13 > Voice RINGTONE 0x18 >
//!   Nav NAVI interrupt 0x0187 [a0,4d,03,01] > Media CMUMEDIA 0x10`) + 3 s `volume_hud_hold` latch
//! - Non-Bose `StandardLine` `AudioDspRouter` (priority arbitration, polite ducking, prompt floor `4`,
//!   Music-only mute invariant, stealth mute, `MSG_MIC_PWR_EN` auto-management)
//! - Verified `VBS_AM` `0x0189` EQ controller (rejects Bose-only params on StandardLine & blocks in Reverse)

use crate::vip::{AmpStatus2, LastModeStatus, VipMessage, AMP_MAX_VOLUME, MSG_MIC_PWR_EN};
use mzd_protocol::{
    AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream, CapabilitySupport, HalEvent,
};
use std::collections::BTreeMap;

// Verified Stock Mazda 74.00.324A VBS_AM MsgIDs & constants
pub const VBS_CMD_PREFIX: u8 = 0xa0;
pub const MSG_AM_VOLUME_MUTE: u16 = 0x0187;
pub const MSG_AM_AUDIO_SETTINGS: u16 = 0x0189;
pub const MSG_AM_SOURCE_SELECT: u16 = 0x01b4;
pub const MSG_AM_SET_LAST_MODE: u16 = 0x0240;
pub const MSG_AM_GET_LAST_MODE: u16 = 0x0241;

pub const SUBCMD_MUTE: u8 = 0x24;
pub const SUBCMD_VOLUME: u8 = 0x25;
pub const SUBCMD_NAVI_INTERRUPT: u8 = 0x4d;
pub const SUBCMD_SOURCE_SELECT: u8 = 0x68;

pub const MUTE_ACTION_UNMUTE: u8 = 0x01;
pub const MUTE_ACTION_MUTE: u8 = 0x02;
pub const MUTE_TYPE_SOFT: u8 = 0x01;
pub const MUTE_TYPE_EVENT: u8 = 0x02;

pub const NAVI_INTERRUPT_OFF: u8 = 0x01;
pub const NAVI_INTERRUPT_ON_NO_DUCK: u8 = 0x03;

pub const AUDIO_SRC_NONE: u8 = 0x00;
pub const AUDIO_SRC_CMUMEDIA: u8 = 0x10;
pub const AUDIO_SRC_BTHF: u8 = 0x13;
pub const AUDIO_SRC_RINGTONE_PROMPT: u8 = 0x18;
pub const LAST_MODE_SRC_CARPLAY: u8 = 0x23;

/// Wait timeout for `0x0242` (`LastModeStatus`) after VBS Ready before falling back to `off_src = 0x00`.
pub const TAU_LAST_MODE_WAIT_TIMEOUT_MS: u64 = 600;

/// Sticky volume-knob latch window (`2500 ms`) after a prompt/call ends.
pub const STICKY_LATCH_MS: u64 = 2_500;

/// Minimum audible step for Nav/Voice/Call prompts (`4`).
pub const PROMPT_MIN_VOLUME: u8 = 4;

/// Verified `VBS_AM` `0x0189` parameter wire IDs.
pub const fn eq_param_wire_id(param: AudioEqParam) -> u8 {
    match param {
        AudioEqParam::Bass => 0x2c,
        AudioEqParam::Treble => 0x2e,
        AudioEqParam::Fade => 0x30,
        AudioEqParam::Balance => 0x32,
        AudioEqParam::SpeedVolume => 0x34,
        AudioEqParam::Centerpoint => 0x83,
        AudioEqParam::Audiopilot => 0x84,
    }
}

pub const fn eq_param_bounds(param: AudioEqParam) -> (i8, i8, bool) {
    match param {
        AudioEqParam::Bass | AudioEqParam::Treble => (-6, 6, false),
        AudioEqParam::Fade | AudioEqParam::Balance => (-8, 8, false),
        AudioEqParam::SpeedVolume => (0, 7, false),
        AudioEqParam::Centerpoint | AudioEqParam::Audiopilot => (0, 1, true),
    }
}

pub fn encode_eq_cmd(param: AudioEqParam, value: i8) -> VipMessage {
    let wire_val = match param {
        AudioEqParam::Bass | AudioEqParam::Treble => (value + 6).clamp(0, 12) as u8,
        AudioEqParam::Fade | AudioEqParam::Balance => (value + 8).clamp(0, 16) as u8,
        AudioEqParam::SpeedVolume => value.clamp(0, 7) as u8,
        AudioEqParam::Centerpoint | AudioEqParam::Audiopilot => u8::from(value != 0),
    };
    VipMessage::new(
        MSG_AM_AUDIO_SETTINGS,
        &[VBS_CMD_PREFIX, eq_param_wire_id(param), wire_val],
    )
}

pub fn encode_tau_mute_cmd(muted: bool, mute_type: u8) -> VipMessage {
    VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[
            VBS_CMD_PREFIX,
            SUBCMD_MUTE,
            if muted {
                MUTE_ACTION_MUTE
            } else {
                MUTE_ACTION_UNMUTE
            },
            mute_type,
        ],
    )
}

pub fn encode_tau_volume_cmd(level: u8) -> VipMessage {
    VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[VBS_CMD_PREFIX, SUBCMD_VOLUME, level.min(AMP_MAX_VOLUME)],
    )
}

pub fn encode_source_select_cmd(new_src: u8, old_src: u8) -> VipMessage {
    VipMessage::new(
        MSG_AM_SOURCE_SELECT,
        &[VBS_CMD_PREFIX, SUBCMD_SOURCE_SELECT, new_src, old_src],
    )
}

pub fn encode_navi_interrupt_cmd(active: bool) -> VipMessage {
    VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[
            VBS_CMD_PREFIX,
            SUBCMD_NAVI_INTERRUPT,
            if active {
                NAVI_INTERRUPT_ON_NO_DUCK
            } else {
                NAVI_INTERRUPT_OFF
            },
            0x01,
        ],
    )
}

/// Observe-only boot gate for Bose/TAU `CMUMEDIA` routing (`0x0242` or `600 ms` fallback).
/// Never emits any `0x0187`/`0x01b4`/`0x0240` TX while `audio_allowed == false` (stealth pre-wake).
#[derive(Debug, Default, Clone)]
pub struct TauRouteGate {
    pub routed: bool,
    wait_started_ms: Option<u64>,
    cached_last_mode: Option<LastModeStatus>,
}

impl TauRouteGate {
    pub fn on_vbs_ready(&mut self, now_ms: u64) {
        self.wait_started_ms.get_or_insert(now_ms);
    }

    pub fn on_last_mode(&mut self, lm: LastModeStatus) {
        self.cached_last_mode = Some(lm);
    }

    /// Emit `CMUMEDIA` routing frames once VBS is ready and `audio_allowed == true` (ACC ON).
    pub fn poll_route(&mut self, now_ms: u64, audio_allowed: bool) -> Vec<VipMessage> {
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
        let mut frames = Vec::with_capacity(4);
        let (off_src, set_last_mode) = match self.cached_last_mode {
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
                (off, set_lm)
            }
            None => (AUDIO_SRC_NONE, None),
        };
        frames.push(encode_tau_mute_cmd(true, MUTE_TYPE_EVENT));
        frames.push(encode_source_select_cmd(AUDIO_SRC_CMUMEDIA, off_src));
        frames.push(encode_tau_mute_cmd(false, MUTE_TYPE_EVENT));
        if let Some((a, prev, bcast)) = set_last_mode {
            frames.push(VipMessage::new(MSG_AM_SET_LAST_MODE, &[a, prev, bcast]));
        }
        frames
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

/// Stock Bose/TAU per-stream source & interrupt transition state machine.
#[derive(Debug, Default, Clone)]
pub struct TauAudioStreamRouter {
    current: TauActiveMode,
}

impl TauAudioStreamRouter {
    pub fn sync(
        &mut self,
        cmumedia_routed: bool,
        active_stream: AudioStream,
        hud_hold: bool,
    ) -> Vec<VipMessage> {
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
            (TauActiveMode::Media, TauActiveMode::Nav) => out.push(encode_navi_interrupt_cmd(true)),
            (TauActiveMode::Nav, TauActiveMode::Media) => {
                out.push(encode_navi_interrupt_cmd(false))
            }
            (TauActiveMode::Media, TauActiveMode::Voice) => {
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_RINGTONE_PROMPT,
                    AUDIO_SRC_CMUMEDIA,
                ));
            }
            (TauActiveMode::Voice, TauActiveMode::Media) => {
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_CMUMEDIA,
                    AUDIO_SRC_RINGTONE_PROMPT,
                ));
            }
            (TauActiveMode::Media, TauActiveMode::Call) => {
                out.push(encode_source_select_cmd(AUDIO_SRC_BTHF, AUDIO_SRC_CMUMEDIA));
            }
            (TauActiveMode::Call, TauActiveMode::Media) => {
                out.push(encode_source_select_cmd(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_BTHF));
            }
            (TauActiveMode::Nav, TauActiveMode::Voice) => {
                out.push(encode_navi_interrupt_cmd(false));
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_RINGTONE_PROMPT,
                    AUDIO_SRC_CMUMEDIA,
                ));
            }
            (TauActiveMode::Nav, TauActiveMode::Call) => {
                out.push(encode_navi_interrupt_cmd(false));
                out.push(encode_source_select_cmd(AUDIO_SRC_BTHF, AUDIO_SRC_CMUMEDIA));
            }
            (TauActiveMode::Voice, TauActiveMode::Nav) => {
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_CMUMEDIA,
                    AUDIO_SRC_RINGTONE_PROMPT,
                ));
                out.push(encode_navi_interrupt_cmd(true));
            }
            (TauActiveMode::Call, TauActiveMode::Nav) => {
                out.push(encode_source_select_cmd(AUDIO_SRC_CMUMEDIA, AUDIO_SRC_BTHF));
                out.push(encode_navi_interrupt_cmd(true));
            }
            (TauActiveMode::Voice, TauActiveMode::Call) => {
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_BTHF,
                    AUDIO_SRC_RINGTONE_PROMPT,
                ));
            }
            (TauActiveMode::Call, TauActiveMode::Voice) => {
                out.push(encode_source_select_cmd(
                    AUDIO_SRC_RINGTONE_PROMPT,
                    AUDIO_SRC_BTHF,
                ));
            }
            _ => {}
        }
        out
    }
}

/// Hardware audio target update pushed to the coalescing ALSA worker (non-Bose) or VIP SPI (Bose).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHwTarget {
    pub step: u8,
    pub max_volume: u8,
    pub muted: bool,
    pub duck_db: u8,
    pub bose_amp: bool,
}

/// Unified Bose + non-Bose Mazda audio & EQ controller.
#[derive(Debug, Clone)]
pub struct AudioController {
    bose_amp: bool,
    eq_live_tx_enabled: bool,
    media_vol: u8,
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
            tau_gate: TauRouteGate::default(),
            tau_router: TauAudioStreamRouter::default(),
        }
    }

    pub fn is_bose(&self) -> bool {
        self.bose_amp
    }

    pub fn max_volume(&self) -> u8 {
        if self.bose_amp {
            AMP_MAX_VOLUME
        } else {
            100
        }
    }

    pub fn set_bose_amp(&mut self, bose: bool) {
        if self.bose_amp == bose {
            return;
        }
        self.bose_amp = bose;
        let max = self.max_volume();
        self.media_vol = self.media_vol.min(max);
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

    pub fn set_volume_hud_hold(&mut self, active: bool) {
        self.volume_hud_hold = active;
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
            AudioStream::Media => self.media_vol = clamped,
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
    ) -> Vec<VipMessage> {
        let target = stream.unwrap_or_else(|| self.latched_stream(now_ms));
        if target != AudioStream::Media && self.sticky_stream.is_some() {
            self.sticky_stream = Some((target, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let applied = self.set_stream_vol_clamped(target, level);
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted && target == self.active_stream() {
            tx.push(encode_tau_volume_cmd(applied));
        }
        tx
    }

    pub fn adjust_volume(&mut self, delta: i32, now_ms: u64) -> Vec<VipMessage> {
        let target = self.latched_stream(now_ms);
        let cur = i32::from(self.stream_volume(target));
        let next = (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
        self.set_volume(next, Some(target), now_ms)
    }

    /// Music-only mute invariant: never mutes active Nav/Voice/Call prompts.
    pub fn set_mute(&mut self, muted: bool) -> Vec<VipMessage> {
        self.music_muted = muted;
        let mut tx = Vec::new();
        if self.bose_amp && !self.stealth_muted && self.active_stream() == AudioStream::Media {
            tx.push(encode_tau_mute_cmd(muted, MUTE_TYPE_SOFT));
        }
        tx
    }

    /// Arbitrate audio focus (`Call > Voice > Nav|Chime > Media`) and auto-manage `MSG_MIC_PWR_EN`.
    pub fn set_focus(&mut self, stream: AudioStream, active: bool, now_ms: u64) -> Vec<VipMessage> {
        let prev = self.active_stream();
        match stream {
            AudioStream::Call => self.call_active = active,
            AudioStream::Voice => self.voice_active = active,
            AudioStream::Nav => self.nav_active = active,
            AudioStream::Chime => self.chime_active = active,
            AudioStream::Media => {}
        }
        let next = self.active_stream();
        if prev != AudioStream::Media && next == AudioStream::Media {
            self.sticky_stream = Some((prev, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
        let mut tx = Vec::new();
        let want_mic = self.call_active || self.voice_active;
        if want_mic != self.mic_enabled {
            self.mic_enabled = want_mic;
            tx.push(VipMessage::ascii_bool(MSG_MIC_PWR_EN, want_mic));
        }
        if self.bose_amp && !self.stealth_muted {
            tx.extend(
                self.tau_router
                    .sync(self.tau_gate.routed, next, self.volume_hud_hold),
            );
        }
        tx
    }

    pub fn on_amp_status_2(&mut self, st: AmpStatus2, now_ms: u64) {
        let stream = AmpStatus2::resolve_stream(
            st.navi_vol_active.unwrap_or(false),
            st.bthf_vol_active.unwrap_or(false),
            st.ringtone_vol_active.unwrap_or(false),
        );
        if let Some(v) = st.volume {
            self.set_stream_vol_clamped(stream, v);
        }
        if let Some(m) = st.sw_mute {
            if stream == AudioStream::Media {
                self.music_muted = m;
            }
        }
        if stream != AudioStream::Media {
            self.sticky_stream = Some((stream, now_ms.saturating_add(STICKY_LATCH_MS)));
        }
    }

    pub fn set_eq(
        &mut self,
        param: AudioEqParam,
        value: i8,
        reverse_active: bool,
    ) -> Result<Option<VipMessage>, AckStatus> {
        if reverse_active {
            return Err(AckStatus::InhibitedByReverse);
        }
        let (min, max, bose_only) = eq_param_bounds(param);
        if bose_only && !self.bose_amp {
            return Err(AckStatus::Unsupported);
        }
        if value < min || value > max {
            return Err(AckStatus::InvalidValue);
        }
        self.eq.insert(param, value);
        if self.eq_live_tx_enabled && self.bose_amp && !self.stealth_muted {
            Ok(Some(encode_eq_cmd(param, value)))
        } else {
            Ok(None)
        }
    }

    pub fn eq_descriptors(&self) -> Vec<AudioEqDescriptor> {
        let mut out = Vec::with_capacity(7);
        for param in [
            AudioEqParam::Bass,
            AudioEqParam::Treble,
            AudioEqParam::Fade,
            AudioEqParam::Balance,
            AudioEqParam::SpeedVolume,
            AudioEqParam::Centerpoint,
            AudioEqParam::Audiopilot,
        ] {
            let (min, max, bose_only) = eq_param_bounds(param);
            let support = if bose_only && !self.bose_amp {
                CapabilitySupport::Unsupported
            } else {
                CapabilitySupport::Verified
            };
            out.push(AudioEqDescriptor {
                param,
                support,
                min,
                max,
                default: 0,
                live_tx: self.eq_live_tx_enabled && support == CapabilitySupport::Verified,
            });
        }
        out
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
        AudioHwTarget {
            step: self.stream_volume(active),
            max_volume: self.max_volume(),
            muted: self.is_muted_for_state(),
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

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;

    #[derive(Default)]
    struct AlsaQueueState {
        pending: Option<AudioHwTarget>,
        stop: bool,
    }

    /// Non-blocking coalescing ALSA worker for TI TLV320AIC310x card 0 (never stalls VIP/reactor).
    pub struct AsyncAlsaWorker {
        shared: Arc<(Mutex<AlsaQueueState>, Condvar)>,
    }

    impl AsyncAlsaWorker {
        pub fn spawn() -> Self {
            let shared = Arc::new((Mutex::new(AlsaQueueState::default()), Condvar::new()));
            let bg = Arc::clone(&shared);
            let _ = thread::Builder::new()
                .name("mzd-alsa".into())
                .spawn(move || {
                    let mut last: Option<AudioHwTarget> = None;
                    let (lock, cvar) = &*bg;
                    loop {
                        let target = {
                            let mut guard = match lock.lock() {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                            while guard.pending.is_none() && !guard.stop {
                                guard = match cvar.wait(guard) {
                                    Ok(g) => g,
                                    Err(_) => return,
                                };
                            }
                            if guard.stop {
                                return;
                            }
                            guard.pending.take()
                        };
                        if let Some(t) = target {
                            if last == Some(t) {
                                continue;
                            }
                            Self::apply_target(t, last);
                            last = Some(t);
                        }
                    }
                });
            Self { shared }
        }

        pub fn submit(&self, target: AudioHwTarget) {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut g) = lock.lock() {
                g.pending = Some(target);
                cvar.notify_one();
            }
        }

        fn run_amixer(args: &[&str]) {
            if let Ok(mut child) = Command::new("amixer")
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = child.wait();
            }
        }

        fn apply_target(t: AudioHwTarget, prev: Option<AudioHwTarget>) {
            let pcm = volume_to_tlv320_pcm(t.step, t.max_volume).to_string();
            let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
            let vol_changed =
                prev.map_or(true, |p| p.step != t.step || p.max_volume != t.max_volume);
            if t.muted {
                if mute_changed {
                    Self::run_amixer(&["-D", "hw:0", "sset", "Line", "mute"]);
                }
                if vol_changed && !t.bose_amp {
                    Self::run_amixer(&["-D", "hw:0", "sset", "PCM", &pcm]);
                }
            } else {
                if vol_changed && !t.bose_amp {
                    Self::run_amixer(&["-D", "hw:0", "sset", "PCM", &pcm]);
                }
                if mute_changed {
                    Self::run_amixer(&["-D", "hw:0", "sset", "Line", "unmute"]);
                }
            }
        }
    }

    impl Drop for AsyncAlsaWorker {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut g) = lock.lock() {
                g.stop = true;
                cvar.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tau_route_gate_stays_observe_only_during_stealth_and_routes_on_acc_on() {
        let mut gate = TauRouteGate::default();
        gate.on_vbs_ready(1_000);
        gate.on_last_mode(LastModeStatus {
            ent_muted: false,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        });
        // Stealth muted -> ZERO TX even with 0x0242 cached!
        assert!(gate.poll_route(1_500, false).is_empty());
        assert!(!gate.routed);
        // ACC ON -> routes immediately using cached 0x0242!
        let frames = gate.poll_route(1_505, true);
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[1].msg_id, MSG_AM_SOURCE_SELECT);
        assert_eq!(frames[1].payload_slice(), &[0xa0, 0x68, 0x10, 0x03]);
        assert_eq!(frames[3].msg_id, MSG_AM_SET_LAST_MODE);
        assert_eq!(frames[3].payload_slice(), &[0x23, 0x03, 0x03]);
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

        // Music mute does NOT mute Nav prompt; Voice auto-enables MSG_MIC_PWR_EN!
        std_audio.set_mute(true);
        assert!(std_audio.is_muted_for_state());
        let tx = std_audio.set_focus(AudioStream::Voice, true, 100);
        assert!(!std_audio.is_muted_for_state());
        assert_eq!(tx, vec![VipMessage::ascii_bool(MSG_MIC_PWR_EN, true)]);
        let tx_off = std_audio.set_focus(AudioStream::Voice, false, 500);
        assert_eq!(tx_off, vec![VipMessage::ascii_bool(MSG_MIC_PWR_EN, false)]);
    }
}
