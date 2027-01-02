// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic Audio Normalizer (Bose/External TAU + Standard Line DSP, EQ, & Auto Mic Bias).

mod amp_sync;
mod controller;
mod media;
mod router;
mod state;
mod tau_gate;
mod tau_tx;
mod tau_types;
#[cfg(test)]
mod tests;

pub use controller::{AmpStatus2Outcome, AudioController, AudioHwTarget};
pub(crate) use media::MediaInput;
pub use router::TauAudioStreamRouter;
pub use tau_gate::TauRouteGate;
pub use tau_types::{
    AmpTrimDecision, CachedLastMode, TauRouteEmission, TauRoutePhase, TauRouteReason,
};

use mzd_protocol::{
    AudioEqParam, AMP_MAX_VOLUME_BOSE, PROMPT_MIN_VOLUME as PROTO_PROMPT_MIN_VOL,
    STICKY_LATCH_MS as PROTO_STICKY_LATCH_MS,
};

pub const AMP_MAX_VOLUME: u8 = AMP_MAX_VOLUME_BOSE;
pub const MUTE_TYPE_SOFT: u8 = 0x01;
pub const MUTE_TYPE_EVENT: u8 = 0x02;

pub const AUDIO_SRC_NONE: u8 = 0x00;
pub const AUDIO_SRC_FM: u8 = 0x03;
pub const AUDIO_SRC_CMUMEDIA: u8 = 0x10;
pub const AUDIO_SRC_BTHF: u8 = 0x13;
pub const AUDIO_SRC_RINGTONE_PROMPT: u8 = 0x18;
pub const LAST_MODE_SRC_CARPLAY: u8 = 0x23;

/// Minimum spacing (`60 ms`) between consecutive CAN0 audio control frames (`0x0187` EventMute ON
/// -> `0x01B4` SourceSelect CMUMEDIA -> `0x0187` EventMute OFF [-> `0x0187` SoftMute OFF]) so
/// Renesas VIP's 10 ms CAN0 TX loop drains every frame onto Private CAN0 without `EventMute OFF`
/// overwriting `RAM[0x1bde]`.
pub const TAU_ROUTE_CMD_SPACING_MS: u64 = 60;
/// Bounded closed-loop retry offsets (ms from Attempt #1 start) when neither `0x019D`
/// (`SoundSelect_Status` `active_src == 0x10 CMUMEDIA`) nor a post-route non-zero `0x019B`
/// volume ACK confirms TAU accepted `CMUMEDIA`. Cancelled immediately on confirmation.
pub const TAU_ROUTE_RETRY_OFFSETS_MS: [u64; 4] = [600, 1_400, 2_600, 4_200];
/// Minimum post-ACC elapsed time (`200 ms`) required to trust a post-ACC `0x0195` (`TAU_Status`
/// `connect_standby == 1`) when no preceding `Standby`/`Disconnected` (`0`/`2`) or `bose=false`
/// boot transient was observed (guards against stale pre-ACC VIP snapshots).
pub const TAU_PREWAKE_MIN_CONNECT_ELAPSED_MS: u64 = 200;
/// Wait timeout for `0x0242` (`LastModeStatus`) / `0x0195` ready after VBS Ready before falling
/// back cleanly.
pub const TAU_LAST_MODE_WAIT_TIMEOUT_MS: u64 = 600;
/// Calm settle (`100 ms`) after post-ACC `0x019c` (`AmpTrim { bose_amp: true }`) arrives so
/// TAU & Bose MS-CAN handshake is 100% ready before emitting `CMUMEDIA` routing.
pub const TAU_POST_BOSE_WAKE_SETTLE_MS: u64 = 100;
/// Minimum post-ACC elapsed time (`400 ms`) required to trust a post-ACC `AmpTrim { bose_amp: true }`
/// when no preceding `bose=false` boot transient was observed (guards against stale pre-ACC echoes).
pub const TAU_PREWAKE_BOSE_MIN_ELAPSED_MS: u64 = 400;
/// Bounded fallback deadline (`1,200 ms`) after Door-Open Pre-Wake / Quiesce ACC-ON when Bose is
/// expected (`bose_expected == true`) and `0x019c` does not arrive (e.g. bench / no-CAN / slow amp).
pub const TAU_PREWAKE_BOSE_FALLBACK_MS: u64 = 1_200;
/// Bounded settle (`900 ms`) after Door-Open Pre-Wake / Quiesce ACC-ON when non-Bose is expected
/// (`bose_expected == false`) so internal TAU finishes cold power-on before `CMUMEDIA` routing.
pub const TAU_PREWAKE_NONBOSE_SETTLE_MS: u64 = 900;
/// Post-ACC transient suppression window (`2,000 ms`) during which a `T_acc + ~225 ms`
/// `AmpTrim { bose_amp: false }` boot blip is deferred when Bose is expected (prevents spurious
/// `bose_amp=false` UI / `SET_NAV_SPLIT` bounce; falls back cleanly to non-Bose if unrefuted at 2 s).
pub const TAU_BOSE_TRANSIENT_SUPPRESS_MS: u64 = 2_000;
/// Sticky volume-knob latch window (`2500 ms`) after a prompt/call ends.
pub const STICKY_LATCH_MS: u64 = PROTO_STICKY_LATCH_MS as u64;
/// Minimum audible step for Nav/Voice/Call prompts (`4`).
pub const PROMPT_MIN_VOLUME: u8 = PROTO_PROMPT_MIN_VOL;
/// Initial TAU `0x019b` boot-burst deglitching window (`500 ms`): swallows double-`0x019b`
/// boot reports so the volume overlay NEVER pops up unsolicited at boot.
pub const AMP_BOOT_SETTLE_MS: u64 = 500;
/// Post-focus-switch grace window (`600 ms`) during which Bose TAU `0x019b` volume and mute
/// stream-sync echoes triggered by `set_focus(Voice/Nav/Call)` (including Bose's two-frame
/// muted `Voice -> Media` return) stay `user_initiated = false` (`HardwareSync`) so tapping Siri
/// or starting/ending a prompt never pops up a spurious Volume or Mute HUD.
pub const FOCUS_SWITCH_AMP_GRACE_MS: u64 = 600;
/// Pending EQ TX settle window (`450 ms`): protects freshly transmitted `0x0189` EQ updates
/// against stale in-flight TAU `0x019c` status echoes snapping UI sliders back to prior values.
pub const EQ_TX_SETTLE_MS: u64 = 450;

/// Single-source-of-truth wrapper around [`AudioEqParam::bounds`] & [`AudioEqParam::is_bose_only`].
pub const fn eq_param_bounds(param: AudioEqParam) -> (i8, i8, bool) {
    let (min, max) = param.bounds();
    (min, max, param.is_bose_only())
}
