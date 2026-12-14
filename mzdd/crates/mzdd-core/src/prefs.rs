// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency atomic Layer-1 hardware preference persistence (`hw-prefs.cfg`).
//!
//! Persists single-owner Mazda hardware policies (`night_mode`, `day_pct`, `night_pct`,
//! `night_trim`, `screen_off_timeout`, `wake_for_nav`, per-stream volume, `music_muted`, EQ)
//! using a flat `key=value` file written atomically via `O_CREAT | O_EXCL | O_NOFOLLOW`
//! (`0600`) + `fsync` + `rename` + parent dir `fsync`. ZERO `serde`/`serde_json`.

use mzd_protocol::{
    AudioEqParam, NightModePolicy, BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN, PROMPT_MIN_VOLUME,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Hard size cap when reading `hw-prefs.cfg` (`16 KiB` — protects against malformed files).
const MAX_PREFS_FILE_BYTES: u64 = 16 * 1024;

/// Single-owner Layer-1 persisted display & audio hardware preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwPrefs {
    pub night_mode: NightModePolicy,
    pub day_pct: u8,
    pub night_pct: u8,
    /// Explicit Stock `74.00.324A` night trim step (`-5..=+5`), or `None` when driven by `night_pct`.
    pub night_trim_step: Option<i8>,
    pub screen_off_timeout_s: u16,
    pub wake_for_nav: bool,
    pub media_vol: u8,
    pub nav_vol: u8,
    pub call_vol: u8,
    pub music_muted: bool,
    pub eq: BTreeMap<AudioEqParam, i8>,
}

impl Default for HwPrefs {
    fn default() -> Self {
        let mut eq = BTreeMap::new();
        for p in [
            AudioEqParam::Bass,
            AudioEqParam::Treble,
            AudioEqParam::Fade,
            AudioEqParam::Balance,
            AudioEqParam::SpeedVolume,
            AudioEqParam::Centerpoint,
            AudioEqParam::Audiopilot,
        ] {
            eq.insert(p, 0);
        }
        Self {
            night_mode: NightModePolicy::Auto,
            day_pct: 50,
            night_pct: 50,
            night_trim_step: Some(0),
            screen_off_timeout_s: 0,
            wake_for_nav: true,
            media_vol: 24,
            nav_vol: 28,
            call_vol: 30,
            music_muted: false,
            eq,
        }
    }
}

impl HwPrefs {
    /// Sanitize all loaded values into safe hardware bounds.
    pub fn sanitize(&mut self, max_volume: u8) {
        let max_v = max_volume.clamp(PROMPT_MIN_VOLUME, 100);
        self.day_pct = self.day_pct.min(100);
        self.night_pct = self.night_pct.min(100);
        if let Some(step) = self.night_trim_step {
            self.night_trim_step = Some(step.clamp(BRIGHTNESS_STEP_MIN, BRIGHTNESS_STEP_MAX));
        }
        self.media_vol = self.media_vol.min(max_v);
        self.nav_vol = self.nav_vol.clamp(PROMPT_MIN_VOLUME, max_v);
        self.call_vol = self.call_vol.clamp(PROMPT_MIN_VOLUME, max_v);
        for (&param, val) in &mut self.eq {
            *val = param.clamp(*val);
        }
    }

    pub fn encode(&self) -> String {
        let mut out = String::with_capacity(384);
        let mode = match self.night_mode {
            NightModePolicy::Auto => "auto",
            NightModePolicy::Day => "day",
            NightModePolicy::Night => "night",
        };
        let _ = writeln!(out, "version=1");
        let _ = writeln!(out, "night_mode={mode}");
        let _ = writeln!(out, "day_pct={}", self.day_pct);
        let _ = writeln!(out, "night_pct={}", self.night_pct);
        if let Some(step) = self.night_trim_step {
            let _ = writeln!(out, "night_trim={step}");
        } else {
            let _ = writeln!(out, "night_trim=none");
        }
        let _ = writeln!(out, "screen_off_timeout={}", self.screen_off_timeout_s);
        let _ = writeln!(out, "wake_for_nav={}", u8::from(self.wake_for_nav));
        let _ = writeln!(out, "media_vol={}", self.media_vol);
        let _ = writeln!(out, "nav_vol={}", self.nav_vol);
        let _ = writeln!(out, "call_vol={}", self.call_vol);
        let _ = writeln!(out, "music_muted={}", u8::from(self.music_muted));
        for (&param, &val) in &self.eq {
            let name = match param {
                AudioEqParam::Bass => "eq_bass",
                AudioEqParam::Treble => "eq_treble",
                AudioEqParam::Fade => "eq_fade",
                AudioEqParam::Balance => "eq_balance",
                AudioEqParam::SpeedVolume => "eq_speed_volume",
                AudioEqParam::Centerpoint => "eq_centerpoint",
                AudioEqParam::Audiopilot => "eq_audiopilot",
            };
            let _ = writeln!(out, "{name}={val}");
        }
        out
    }

    pub fn decode(text: &str, max_volume: u8) -> Self {
        let mut prefs = Self::default();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "night_mode" => match val {
                    "auto" => prefs.night_mode = NightModePolicy::Auto,
                    "day" => prefs.night_mode = NightModePolicy::Day,
                    "night" => prefs.night_mode = NightModePolicy::Night,
                    _ => {}
                },
                "day_pct" => {
                    if let Ok(n) = val.parse::<u8>() {
                        prefs.day_pct = n;
                    }
                }
                "night_pct" => {
                    if let Ok(n) = val.parse::<u8>() {
                        prefs.night_pct = n;
                    }
                }
                "night_trim" => {
                    if val == "none" {
                        prefs.night_trim_step = None;
                    } else if let Ok(n) = val.parse::<i8>() {
                        prefs.night_trim_step = Some(n);
                    }
                }
                "screen_off_timeout" => {
                    if let Ok(n) = val.parse::<u16>() {
                        prefs.screen_off_timeout_s = n;
                    }
                }
                "wake_for_nav" => {
                    prefs.wake_for_nav = matches!(val, "1" | "true");
                }
                "media_vol" => {
                    if let Ok(n) = val.parse::<u8>() {
                        prefs.media_vol = n;
                    }
                }
                "nav_vol" => {
                    if let Ok(n) = val.parse::<u8>() {
                        prefs.nav_vol = n;
                    }
                }
                "call_vol" => {
                    if let Ok(n) = val.parse::<u8>() {
                        prefs.call_vol = n;
                    }
                }
                "music_muted" => {
                    prefs.music_muted = matches!(val, "1" | "true");
                }
                "eq_bass" => parse_eq(&mut prefs.eq, AudioEqParam::Bass, val),
                "eq_treble" => parse_eq(&mut prefs.eq, AudioEqParam::Treble, val),
                "eq_fade" => parse_eq(&mut prefs.eq, AudioEqParam::Fade, val),
                "eq_balance" => parse_eq(&mut prefs.eq, AudioEqParam::Balance, val),
                "eq_speed_volume" => parse_eq(&mut prefs.eq, AudioEqParam::SpeedVolume, val),
                "eq_centerpoint" => parse_eq(&mut prefs.eq, AudioEqParam::Centerpoint, val),
                "eq_audiopilot" => parse_eq(&mut prefs.eq, AudioEqParam::Audiopilot, val),
                _ => {}
            }
        }
        prefs.sanitize(max_volume);
        prefs
    }

    /// Load & sanitize `hw-prefs.cfg` strictly with `O_NOFOLLOW` + regular-file size cap.
    pub fn load_file(path: &Path, max_volume: u8) -> io::Result<Self> {
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let meta = f.metadata()?;
        if !meta.file_type().is_file() || meta.len() > MAX_PREFS_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hw-prefs file is not a bounded regular file",
            ));
        }
        let mut buf = String::new();
        f.read_to_string(&mut buf)?;
        Ok(Self::decode(&buf, max_volume))
    }

    /// Atomically write `hw-prefs.cfg` (`0600`, `O_CREAT | O_EXCL | O_NOFOLLOW` temp -> `fsync` ->
    /// `rename` -> parent dir `fsync`).
    pub fn save_file_atomic(&self, path: &Path) -> io::Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid prefs path"))?;
        let tmp_path: PathBuf = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp_path);

        let payload = self.encode();
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp_path)?;
            f.write_all(payload.as_bytes())?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(parent)?;
        dir.sync_all()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

fn parse_eq(eq: &mut BTreeMap<AudioEqParam, i8>, param: AudioEqParam, val: &str) {
    if let Ok(v) = val.parse::<i8>() {
        eq.insert(param, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn hw_prefs_roundtrip_atomic_save_and_sanitizes_corrupt_values() {
        let dir = std::env::temp_dir().join(format!("mzd-hwprefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("hw-prefs.cfg");

        let mut prefs = HwPrefs {
            night_mode: NightModePolicy::Night,
            day_pct: 72,
            night_pct: 30,
            night_trim_step: Some(-2),
            screen_off_timeout_s: 30,
            wake_for_nav: false,
            media_vol: 31,
            nav_vol: 25,
            call_vol: 40,
            music_muted: true,
            ..HwPrefs::default()
        };
        prefs.eq.insert(AudioEqParam::Bass, -3);
        prefs.eq.insert(AudioEqParam::Centerpoint, 1);

        prefs.save_file_atomic(&path).expect("atomic save");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = HwPrefs::load_file(&path, 63).expect("load");
        assert_eq!(loaded, prefs);

        // Corrupt out-of-range values clamp safely, while any representable u16 screen-off timeout is preserved!
        let corrupt = HwPrefs::decode(
            "night_trim=-99\nday_pct=250\nscreen_off_timeout=45\nmedia_vol=99\nnav_vol=0\neq_bass=42\n",
            63,
        );
        assert_eq!(corrupt.night_trim_step, Some(-5));
        assert_eq!(corrupt.day_pct, 100);
        assert_eq!(corrupt.screen_off_timeout_s, 45);
        assert_eq!(corrupt.media_vol, 63);
        assert_eq!(corrupt.nav_vol, PROMPT_MIN_VOLUME);
        assert_eq!(corrupt.eq.get(&AudioEqParam::Bass), Some(&6));

        // Unparseable screen_off_timeout falls back to 0 (disabled).
        let bad_timeout = HwPrefs::decode("screen_off_timeout=999999\n", 63);
        assert_eq!(bad_timeout.screen_off_timeout_s, 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
