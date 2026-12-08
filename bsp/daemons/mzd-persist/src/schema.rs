// SPDX-License-Identifier: GPL-3.0-or-later
//! Versioned persistent schemas for user settings (#1, #2, #14) and CarPlay/HomeKit pairings.
//!
//! All types use `#[serde(default)]` for forward-compatible upgrades and include
//! deterministic `sanitize()` clamping so corrupted or hand-edited values never
//! push unsafe backlight/tuner/timing parameters onto Mazda hardware.

use crate::integrity::zeroize_string;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Broadcast radio band persisted in [`TunerSettings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TunerBand {
    Fm,
    Am,
}

/// Mazda vehicle customization keys persisted in [`VehiclePreferences`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VehicleSettingKey {
    WalkAwayLock,
    ThreeBlinkTurnSignal,
    AutoHeadlightSensitivity,
    HudHeight,
    InteriorLightTimeoutSec,
    AutoRelockTimeSec,
    RainSensingWipers,
    DoorLockMode,
    HudBrightness,
    HudTilt,
}

impl VehicleSettingKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WalkAwayLock => "walk_away_lock",
            Self::ThreeBlinkTurnSignal => "three_blink_turn_signal",
            Self::AutoHeadlightSensitivity => "auto_headlight_sensitivity",
            Self::HudHeight => "hud_height",
            Self::InteriorLightTimeoutSec => "interior_light_timeout_sec",
            Self::AutoRelockTimeSec => "auto_relock_time_sec",
            Self::RainSensingWipers => "rain_sensing_wipers",
            Self::DoorLockMode => "door_lock_mode",
            Self::HudBrightness => "hud_brightness",
            Self::HudTilt => "hud_tilt",
        }
    }
}

/// Typed persisted vehicle setting value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VehicleSettingValue {
    Bool(bool),
    Int(i32),
}

/// Schema version for `settings.glp`.
pub const SETTINGS_SCHEMA_V1: u32 = 1;

/// Schema version for `carplay_pairings.glp`.
pub const CARPLAY_PAIRINGS_SCHEMA_V1: u32 = 1;

/// Maximum FM/AM preset slots stored.
pub const MAX_RADIO_PRESETS: usize = 18;

/// Maximum LVDS hardware backlight brightness (`lvds_uart::encode_brightness_cmd(0..=10000)`).
pub const MAX_BACKLIGHT_LEVEL: u16 = 10_000;

/// FM band legal tuning bounds (kHz, ITU/US).
pub const FM_MIN_KHZ: u32 = 87_500;
pub const FM_MAX_KHZ: u32 = 108_000;

/// AM band legal tuning bounds (kHz).
pub const AM_MIN_KHZ: u32 = 530;
pub const AM_MAX_KHZ: u32 = 1_710;

/// Maximum persisted `VehiclePreferences` entries.
pub const MAX_VEHICLE_PREFERENCES: usize = 64;

/// Maximum UTF-8 character length for a `VehiclePreferences` key.
pub const MAX_VEHICLE_PREF_KEY_LEN: usize = 64;

/// Maximum paired iOS CarPlay/HomeKit controllers stored in `CarPlayPairingRegistry`.
pub const MAX_PAIRED_CONTROLLERS: usize = 32;

// ── 1. User Settings (FM Presets, Night Trim #1, Commander #2, Audio, Vehicle) ─

/// Top-level persisted Greenlight OS user settings (schema v1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSettings {
    pub tuner: TunerSettings,
    pub display: DisplaySettings,
    pub commander: CommanderSettings,
    pub audio: AudioSettings,
    pub vehicle: VehiclePreferences,
}

impl UserSettings {
    /// Clamp and normalize all user settings into hardware-safe bounds.
    pub fn sanitize(&mut self) {
        self.tuner.sanitize();
        self.display.sanitize();
        self.commander.sanitize();
        self.audio.sanitize();
        self.vehicle.sanitize();
    }
}

/// Saved radio preset entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioPreset {
    pub slot: u8,
    pub band: TunerBand,
    pub freq_khz: u32,
    #[serde(default)]
    pub label: Option<String>,
}

/// FM/AM tuner & presets state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TunerSettings {
    pub active_band: TunerBand,
    pub last_freq_khz: u32,
    pub presets: Vec<RadioPreset>,
}

impl Default for TunerSettings {
    fn default() -> Self {
        Self {
            active_band: TunerBand::Fm,
            last_freq_khz: 89_900,
            presets: Vec::new(),
        }
    }
}

impl TunerSettings {
    pub fn sanitize(&mut self) {
        self.last_freq_khz = clamp_freq(self.active_band, self.last_freq_khz);
        let mut dedup: BTreeMap<u8, RadioPreset> = BTreeMap::new();
        for mut p in self.presets.drain(..) {
            if usize::from(p.slot) >= MAX_RADIO_PRESETS {
                continue;
            }
            p.freq_khz = clamp_freq(p.band, p.freq_khz);
            if let Some(ref mut lbl) = p.label {
                let trimmed = lbl.trim();
                if trimmed.is_empty() {
                    p.label = None;
                } else {
                    *lbl = trimmed.chars().take(32).collect();
                }
            }
            dedup.insert(p.slot, p);
        }
        self.presets = dedup.into_values().collect();
    }

    pub fn set_preset(
        &mut self,
        slot: u8,
        band: TunerBand,
        freq_khz: u32,
        label: Option<String>,
    ) -> bool {
        if usize::from(slot) >= MAX_RADIO_PRESETS {
            return false;
        }
        let preset = RadioPreset {
            slot,
            band,
            freq_khz: clamp_freq(band, freq_khz),
            label: label.and_then(|s| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.chars().take(32).collect())
                }
            }),
        };
        if let Some(existing) = self.presets.iter_mut().find(|p| p.slot == slot) {
            *existing = preset;
        } else {
            self.presets.push(preset);
            self.presets.sort_by_key(|p| p.slot);
        }
        true
    }

    pub fn remove_preset(&mut self, slot: u8) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| p.slot != slot);
        self.presets.len() != before
    }

    pub fn preset(&self, slot: u8) -> Option<&RadioPreset> {
        self.presets.iter().find(|p| p.slot == slot)
    }
}

fn clamp_freq(band: TunerBand, khz: u32) -> u32 {
    match band {
        TunerBand::Fm => khz.clamp(FM_MIN_KHZ, FM_MAX_KHZ),
        TunerBand::Am => khz.clamp(AM_MIN_KHZ, AM_MAX_KHZ),
    }
}

/// Auto Screen-Off inactivity timeout options (Issue #1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoScreenOff {
    #[default]
    Off,
    Sec15,
    Sec30,
    Sec60,
    Sec120,
}

impl AutoScreenOff {
    pub fn timeout_secs(self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::Sec15 => Some(15),
            Self::Sec30 => Some(30),
            Self::Sec60 => Some(60),
            Self::Sec120 => Some(120),
        }
    }
}

/// Illumination gating for Auto Screen-Off (Issue #1: CAN `MSG_CAN_DAY_MODE` vs Always).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScreenOffGate {
    /// Active only when CAN headlights / night mode (`MSG_CAN_DAY_MODE`) is asserted.
    #[default]
    NightOnly,
    /// Active regardless of ambient/headlight state.
    Always,
}

/// Default POSIX timezone string for Greenlight OS (matches `/init` default).
pub const DEFAULT_TIMEZONE: &str = "CST6CDT,M3.2.0,M11.1.0";

/// Maximum byte/character length for a persisted `timezone` string.
pub const MAX_TIMEZONE_LEN: usize = 64;

/// WPA2-PSK legal ASCII passphrase bounds (IEEE 802.11i).
pub const WPA2_PSK_MIN_LEN: usize = 8;
pub const WPA2_PSK_MAX_LEN: usize = 63;

/// Display illumination override mode (Issue #1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IlluminationMode {
    /// Follow live VIP `MSG_CAN_DAY_MODE (0x00e0)` CAN headlight state.
    #[default]
    Auto,
    /// Force Night Obsidian theme & night brightness.
    Night,
    /// Force Day Porcelain theme & day brightness.
    Day,
}

/// Sanitize a POSIX/IANA timezone string, falling back to [`DEFAULT_TIMEZONE`] if invalid.
/// Allows only safe ASCII `[A-Za-z0-9_/:,+-.]` with zero control/whitespace/shell metacharacters,
/// rejecting leading `/` and `..` path traversal segments.
pub fn sanitize_timezone(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_TIMEZONE_LEN
        || trimmed.starts_with('/')
        || trimmed.contains("..")
        || !trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/' | b':' | b',' | b'+' | b'-' | b'.')
        })
    {
        return DEFAULT_TIMEZONE.to_string();
    }
    trimmed.to_string()
}

/// Validate a WPA2-PSK passphrase (`8..=63` printable non-whitespace ASCII, zero control/newline chars
/// so `hostapd.conf` line injection is impossible).
pub fn validate_wpa2_passphrase(psk: &str) -> Result<(), String> {
    if !(WPA2_PSK_MIN_LEN..=WPA2_PSK_MAX_LEN).contains(&psk.len()) {
        return Err(format!(
            "wifi_wpa2_passphrase must be {WPA2_PSK_MIN_LEN}..={WPA2_PSK_MAX_LEN} ASCII bytes"
        ));
    }
    if !psk.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(
            "wifi_wpa2_passphrase must contain only printable non-whitespace ASCII characters"
                .to_string(),
        );
    }
    Ok(())
}

/// Generate a cryptographically random per-car CarPlay Wi-Fi WPA2-PSK passphrase from OS CSPRNG
/// (`getrandom(2)` on Linux with `/dev/urandom` fallback) using rejection sampling over an
/// unambiguous 57-character alphanumeric alphabet (20 chars ≈ 116.7 bits of entropy; zero bias,
/// zero hardcoded fallback, RAII-zeroized buffer on all return/error paths).
pub fn generate_wpa2_passphrase() -> Result<String, String> {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    const TARGET_LEN: usize = 20;
    // Largest multiple of ALPHABET.len() (57) <= 256 is 228 (4 * 57) for unbiased rejection sampling.
    const LIMIT: u8 = ((256usize / ALPHABET.len()) * ALPHABET.len()) as u8;

    let mut out = String::with_capacity(TARGET_LEN);
    let mut buf = crate::integrity::ZeroizingBytes::from_vec(vec![0u8; 64]);
    while out.len() < TARGET_LEN {
        fill_csprng_bytes(&mut buf)?;
        for &b in buf.iter() {
            if b < LIMIT {
                out.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
                if out.len() == TARGET_LEN {
                    break;
                }
            }
        }
    }
    validate_wpa2_passphrase(&out)?;
    Ok(out)
}

fn fill_csprng_bytes(dst: &mut [u8]) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let mut filled = 0usize;
        let mut use_urandom = false;
        while filled < dst.len() {
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_getrandom,
                    dst[filled..].as_mut_ptr(),
                    dst.len() - filled,
                    0u32,
                )
            };
            if rc > 0 {
                filled += rc as usize;
                continue;
            }
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ENOSYS) => {
                    use_urandom = true;
                    break;
                }
                _ => return Err(format!("getrandom(2) failed for Wi-Fi PSK: {err}")),
            }
        }
        if !use_urandom {
            return Ok(());
        }
    }

    use std::fs::File;
    use std::io::Read;
    let mut urandom = File::open("/dev/urandom")
        .map_err(|e| format!("failed to open /dev/urandom for Wi-Fi PSK: {e}"))?;
    urandom
        .read_exact(dst)
        .map_err(|e| format!("failed reading /dev/urandom for Wi-Fi PSK: {e}"))
}

fn default_timezone() -> String {
    DEFAULT_TIMEZONE.to_string()
}

/// Display, Night Trim, and Auto Screen-Off preferences (Issue #1).
/// Note: `#[serde(default)]` without `deny_unknown_fields` preserves backward compatibility
/// with older vaults that still contain removed legacy keys (such as `"reverse_guides"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplaySettings {
    /// Target daylight LVDS backlight (`0..=10000`, Stock Mazda 74.00.324A `DP0` default `5000`).
    pub day_brightness: u16,
    /// Target night LVDS backlight (`0..=10000`, Stock Mazda 74.00.324A `NP0` default `150`).
    pub night_brightness: u16,
    /// Fine Night Trim adjustment applied on top of `night_brightness` (`-1000..=1000`).
    pub night_trim_offset: i16,
    /// Auto Screen-Off timeout (`Off`, `15s`, `30s`, `60s`, `2m`).
    pub auto_screen_off: AutoScreenOff,
    /// Whether Auto Screen-Off is gated on CAN night mode or always enabled.
    pub auto_screen_off_gate: ScreenOffGate,
    /// Wake display automatically during upcoming turn-by-turn navigation maneuvers.
    pub wake_for_nav_guidance: bool,
    /// Whether volume knob adjustments wake a dark screen or stay audio-only.
    pub wake_on_audio_volume: bool,
    /// Hardware + compositor scrim ramp duration in milliseconds (`100..=3000`, default `800`).
    pub backlight_ramp_ms: u16,
    /// Manual Day/Night illumination override (`Auto`, `Night`, `Day`).
    #[serde(default)]
    pub illumination_mode: IlluminationMode,
    /// Top-bar clock format (`false` = 12-hour, `true` = 24-hour).
    #[serde(default)]
    pub time_format_24h: bool,
    /// POSIX/IANA timezone string applied to the system clock (e.g. `"CST6CDT,M3.2.0,M11.1.0"`).
    #[serde(default = "default_timezone")]
    pub timezone: String,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            day_brightness: 5_000,
            night_brightness: 150,
            night_trim_offset: 0,
            auto_screen_off: AutoScreenOff::Off,
            auto_screen_off_gate: ScreenOffGate::NightOnly,
            wake_for_nav_guidance: true,
            wake_on_audio_volume: false,
            backlight_ramp_ms: 800,
            illumination_mode: IlluminationMode::Auto,
            time_format_24h: false,
            timezone: default_timezone(),
        }
    }
}

impl DisplaySettings {
    pub fn sanitize(&mut self) {
        self.day_brightness = self.day_brightness.min(MAX_BACKLIGHT_LEVEL);
        self.night_brightness = self.night_brightness.min(MAX_BACKLIGHT_LEVEL);
        self.night_trim_offset = self.night_trim_offset.clamp(-1000, 1000);
        self.backlight_ramp_ms = self.backlight_ramp_ms.clamp(100, 3000);
        self.timezone = sanitize_timezone(&self.timezone);
    }

    /// Compute the effective night LVDS brightness after applying `night_trim_offset`.
    pub fn effective_night_brightness(&self) -> u16 {
        let adjusted = i32::from(self.night_brightness) + i32::from(self.night_trim_offset);
        adjusted.clamp(0, i32::from(MAX_BACKLIGHT_LEVEL)) as u16
    }
}

/// Commander `Home` button mapping inside CarPlay (Issue #2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum HomeButtonMode {
    /// Short press sends CarPlay `AC Home` (0x0223); long press (~600 ms) exits to Greenlight Home.
    #[default]
    StockMazda,
    /// Short press immediately exits CarPlay to Greenlight Home.
    ShortGreenlight,
}

/// Configurable action bound to the Commander `Favorites ★` button (Issue #2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FavoritesAction {
    /// Single-press instant toggle between CarPlay <-> Greenlight Home (recommended default).
    #[default]
    ToggleCarPlayHome,
    /// Open native radio/favorites list.
    NativeFavorites,
    /// Manually toggle screen-off (night driving quick blackout).
    ToggleScreenOff,
    /// Trigger manual Black-Box Flight Recorder bookmark (`glctl mark`).
    BookmarkFlightRecorder,
}

/// Commander knob & button ergonomics preferences (Issue #2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommanderSettings {
    pub home_button_mode: HomeButtonMode,
    pub favorites_action: FavoritesAction,
    /// Hold threshold for long-press detection (`250..=1500` ms, default `600`).
    pub long_press_ms: u16,
}

impl Default for CommanderSettings {
    fn default() -> Self {
        Self {
            home_button_mode: HomeButtonMode::StockMazda,
            favorites_action: FavoritesAction::ToggleCarPlayHome,
            long_press_ms: 600,
        }
    }
}

impl CommanderSettings {
    pub fn sanitize(&mut self) {
        self.long_press_ms = self.long_press_ms.clamp(250, 1500);
    }
}

/// Last active primary audio source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioSource {
    #[default]
    CarPlay,
    FmRadio,
    UsbMedia,
}

/// Persisted audio volume/mute/source state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub media_volume: u8,
    pub nav_volume: u8,
    pub voice_volume: u8,
    pub muted: bool,
    pub last_source: AudioSource,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            media_volume: 24,
            nav_volume: 28,
            voice_volume: 30,
            muted: false,
            last_source: AudioSource::CarPlay,
        }
    }
}

impl AudioSettings {
    pub fn sanitize(&mut self) {
        self.media_volume = self.media_volume.min(63);
        self.nav_volume = self.nav_volume.min(63);
        self.voice_volume = self.voice_volume.min(63);
    }
}

/// Persisted Mazda vehicle settings mapped cleanly to `greenlight_hal::VehicleSettingKey`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VehiclePreferences {
    pub entries: BTreeMap<String, VehicleSettingValue>,
}

impl VehiclePreferences {
    pub fn key_name(key: VehicleSettingKey) -> &'static str {
        key.as_str()
    }

    pub fn set(&mut self, key: VehicleSettingKey, value: VehicleSettingValue) {
        self.entries.insert(Self::key_name(key).to_string(), value);
        self.sanitize();
    }

    pub fn get(&self, key: VehicleSettingKey) -> Option<&VehicleSettingValue> {
        self.entries.get(Self::key_name(key))
    }

    /// Enforce bounded entry count and key lengths, dropping empty or control-character keys.
    pub fn sanitize(&mut self) {
        let mut clean = BTreeMap::new();
        for (raw_k, val) in std::mem::take(&mut self.entries) {
            if clean.len() >= MAX_VEHICLE_PREFERENCES {
                break;
            }
            let trimmed = raw_k.trim();
            if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
                continue;
            }
            let key: String = trimmed.chars().take(MAX_VEHICLE_PREF_KEY_LEN).collect();
            clean.insert(key, val);
        }
        self.entries = clean;
    }
}

// ── 2. Structured HomeKit / Wireless CarPlay Pairing Keys ────────────────────

/// A paired iOS CarPlay / HomeKit controller record (HAP Ed25519 long-term public key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedController {
    /// HAP controller identifier (UUID or UTF-8 ID).
    pub controller_id: String,
    /// Controller Ed25519 long-term public key (64 hex chars = 32 bytes).
    pub ltpk_hex: String,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub bt_mac: Option<String>,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub paired_epoch_s: u64,
    #[serde(default)]
    pub last_seen_epoch_s: u64,
}

/// Structured CarPlay / HomeKit identity and controller pairing key registry (`0600` on disk).
///
/// Implements redacted [`fmt::Debug`] (never logs `accessory_ltsk_hex`) and zeroes out the
/// long-term secret key buffer on [`Drop`].
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarPlayPairingRegistry {
    /// Accessory HAP pairing ID (e.g. `"AA:BB:CC:DD:EE:FF"`).
    #[serde(default)]
    pub accessory_id: Option<String>,
    /// Accessory Ed25519 long-term secret key (64 hex chars = 32 bytes).
    #[serde(default)]
    pub accessory_ltsk_hex: Option<String>,
    /// Accessory Ed25519 long-term public key (64 hex chars = 32 bytes).
    #[serde(default)]
    pub accessory_ltpk_hex: Option<String>,
    /// Per-car CSPRNG-generated CarPlay Wi-Fi AP WPA2-PSK passphrase (redacted in `Debug`,
    /// zeroized on `Drop`; replaces hardcoded `greenlight2026`).
    #[serde(default)]
    pub wifi_wpa2_passphrase: Option<String>,
    /// Paired iOS controllers sorted by `controller_id`.
    #[serde(default)]
    pub controllers: Vec<PairedController>,
}

impl fmt::Debug for CarPlayPairingRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarPlayPairingRegistry")
            .field("accessory_id", &self.accessory_id)
            .field(
                "accessory_ltsk_hex",
                &self.accessory_ltsk_hex.as_ref().map(|_| "<redacted>"),
            )
            .field("accessory_ltpk_hex", &self.accessory_ltpk_hex)
            .field(
                "wifi_wpa2_passphrase",
                &self.wifi_wpa2_passphrase.as_ref().map(|_| "<redacted>"),
            )
            .field("controllers", &self.controllers)
            .finish()
    }
}

impl Drop for CarPlayPairingRegistry {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.accessory_ltsk_hex {
            zeroize_string(secret);
        }
        if let Some(ref mut psk) = self.wifi_wpa2_passphrase {
            zeroize_string(psk);
        }
    }
}

impl CarPlayPairingRegistry {
    /// Validate hex key lengths, WPA2 passphrase safety, controller count, non-empty IDs,
    /// and uniqueness of `controller_id`.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref k) = self.accessory_ltsk_hex {
            validate_hex_key("accessory_ltsk_hex", k, 64)?;
        }
        if let Some(ref k) = self.accessory_ltpk_hex {
            validate_hex_key("accessory_ltpk_hex", k, 64)?;
        }
        if let Some(ref psk) = self.wifi_wpa2_passphrase {
            validate_wpa2_passphrase(psk)?;
        }
        if self.controllers.len() > MAX_PAIRED_CONTROLLERS {
            return Err(format!(
                "paired controllers count {} exceeds cap {MAX_PAIRED_CONTROLLERS}",
                self.controllers.len()
            ));
        }
        let mut seen_ids = BTreeSet::new();
        for c in &self.controllers {
            if c.controller_id.trim().is_empty() {
                return Err("paired controller_id must not be empty".to_string());
            }
            if !seen_ids.insert(c.controller_id.as_str()) {
                return Err(format!(
                    "duplicate paired controller_id {:?}",
                    c.controller_id
                ));
            }
            validate_hex_key("controller.ltpk_hex", &c.ltpk_hex, 64)?;
        }
        Ok(())
    }

    /// Normalize hex key casing to lowercase and sort controllers deterministically.
    pub fn normalize(&mut self) {
        if let Some(ref mut k) = self.accessory_ltsk_hex {
            k.make_ascii_lowercase();
        }
        if let Some(ref mut k) = self.accessory_ltpk_hex {
            k.make_ascii_lowercase();
        }
        for c in &mut self.controllers {
            c.ltpk_hex.make_ascii_lowercase();
        }
        self.controllers
            .sort_by(|a, b| a.controller_id.cmp(&b.controller_id));
    }

    pub fn upsert_controller(&mut self, mut ctrl: PairedController) -> Result<(), String> {
        if ctrl.controller_id.trim().is_empty() {
            return Err("controller_id must not be empty".to_string());
        }
        ctrl.ltpk_hex.make_ascii_lowercase();
        validate_hex_key("controller.ltpk_hex", &ctrl.ltpk_hex, 64)?;
        if let Some(existing) = self
            .controllers
            .iter_mut()
            .find(|c| c.controller_id == ctrl.controller_id)
        {
            *existing = ctrl;
        } else {
            if self.controllers.len() >= MAX_PAIRED_CONTROLLERS {
                return Err(format!(
                    "paired controllers limit ({MAX_PAIRED_CONTROLLERS}) reached"
                ));
            }
            self.controllers.push(ctrl);
            self.controllers
                .sort_by(|a, b| a.controller_id.cmp(&b.controller_id));
        }
        Ok(())
    }

    pub fn remove_controller(&mut self, controller_id: &str) -> bool {
        let before = self.controllers.len();
        self.controllers
            .retain(|c| c.controller_id != controller_id);
        self.controllers.len() != before
    }

    pub fn find_controller(&self, controller_id: &str) -> Option<&PairedController> {
        self.controllers
            .iter()
            .find(|c| c.controller_id == controller_id)
    }
}

fn validate_hex_key(field: &str, s: &str, expected_len: usize) -> Result<(), String> {
    if s.len() != expected_len || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "{field} must be exactly {expected_len} hex characters"
        ));
    }
    Ok(())
}
