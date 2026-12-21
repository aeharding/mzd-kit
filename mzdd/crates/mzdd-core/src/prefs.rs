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
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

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
    /// Latched once a real OEM backup camera (`CameraSignalState::Locked`) has ever been observed
    /// on this vehicle so `CameraPowerPolicy` keeps the 6 V rear camera rail warm below 15 km/h
    /// even across `IDLE_STREAMOFF` and on forward-pullout drives (stays `false` on cameraless/bench CMUs).
    pub camera_ever_detected: bool,
    /// Persisted Mazda ADD HUD equipment state observed passively from HEC `0x0124`/`0x0134`:
    /// `None` (unknown/legacy), `Some(true)` (HUD-equipped car -> pre-enable on cold boot),
    /// `Some(false)` (non-HUD car -> stay fail-closed with zero `0x0145` TX).
    pub hud_equipped: Option<bool>,
    /// Persisted Mazda i-ELOOP equipment state observed passively from `0x0123 BF10`, `0x0153`,
    /// `0x0112`, `0x0147`, or `0x0149`: `None` (unknown/legacy), `Some(true)` (i-ELOOP equipped
    /// -> pre-seed `regen_type = 2` + `EEM_VALID_REGEN_EQUIP` on cold boot), `Some(false)`
    /// (explicit `0x0123 BF10 regen_type == 0` non-i-ELOOP car).
    pub ieloop_equipped: Option<bool>,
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
            camera_ever_detected: false,
            hud_equipped: None,
            ieloop_equipped: None,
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
        let _ = writeln!(
            out,
            "camera_ever_detected={}",
            u8::from(self.camera_ever_detected)
        );
        match self.hud_equipped {
            Some(true) => {
                let _ = writeln!(out, "hud_equipped=1");
            }
            Some(false) => {
                let _ = writeln!(out, "hud_equipped=0");
            }
            None => {
                let _ = writeln!(out, "hud_equipped=none");
            }
        }
        match self.ieloop_equipped {
            Some(true) => {
                let _ = writeln!(out, "ieloop_equipped=1");
            }
            Some(false) => {
                let _ = writeln!(out, "ieloop_equipped=0");
            }
            None => {
                let _ = writeln!(out, "ieloop_equipped=none");
            }
        }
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
                "camera_ever_detected" => {
                    prefs.camera_ever_detected = matches!(val, "1" | "true");
                }
                "hud_equipped" => match val {
                    "1" | "true" => prefs.hud_equipped = Some(true),
                    "0" | "false" => prefs.hud_equipped = Some(false),
                    "none" => prefs.hud_equipped = None,
                    _ => {}
                },
                "ieloop_equipped" => match val {
                    "1" | "true" => prefs.ieloop_equipped = Some(true),
                    "0" | "false" => prefs.ieloop_equipped = Some(false),
                    "none" => prefs.ieloop_equipped = None,
                    _ => {}
                },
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
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing symlinked or non-directory prefs parent {}",
                            parent.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
            }
            Err(e) => return Err(e),
        }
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
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)?;
        dir.sync_all()?;
        Ok(())
    }
}

struct PrefsWriterState {
    pending: Option<(PathBuf, HwPrefs)>,
    submitted_gen: u64,
    completed_gen: u64,
    stop: bool,
}

/// Non-blocking coalescing background writer for `hw-prefs.cfg` (mirrors `AsyncAlsaWorker`).
///
/// Rapid volume-knob detents, SWC presses, and EQ/brightness updates overwrite `pending` in
/// `< 1 us` without ever stalling `mzdd`'s main `epoll` reactor (keeping Reverse failover,
/// 100 Hz LVDS touch, and ALSA latency-free). The worker thread (`mzd-prefs`, spawned lazily on
/// first submit) commits each coalesced snapshot atomically (`f.sync_all() + rename + dir.sync_all()`),
/// and [`Self::flush_blocking`] provides a synchronous durability barrier strictly before ACC-OFF
/// `PowerdownReady`/`PowerHold(false)`, reboots, or shutdown.
pub struct AsyncHwPrefsWriter {
    shared: Arc<(Mutex<PrefsWriterState>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Default for AsyncHwPrefsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncHwPrefsWriter {
    pub fn new() -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(PrefsWriterState {
                    pending: None,
                    submitted_gen: 0,
                    completed_gen: 0,
                    stop: false,
                }),
                Condvar::new(),
            )),
            handle: None,
        }
    }

    fn ensure_worker_started(&mut self) -> bool {
        if self.handle.is_some() {
            return true;
        }
        let shared = Arc::clone(&self.shared);
        match thread::Builder::new()
            .name("mzd-prefs".to_string())
            .spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let (job, gen) = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while st.pending.is_none() && !st.stop {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        if let Some((path, prefs)) = st.pending.take() {
                            (Some((path, prefs)), st.submitted_gen)
                        } else if st.stop {
                            break;
                        } else {
                            continue;
                        }
                    };
                    if let Some((path, prefs)) = job {
                        if let Err(e) = prefs.save_file_atomic(&path) {
                            eprintln!("mzdd: failed to persist hw-prefs {}: {e}", path.display());
                        }
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if gen > st.completed_gen {
                            st.completed_gen = gen;
                        }
                        cv.notify_all();
                    }
                }
            }) {
            Ok(h) => {
                self.handle = Some(h);
                true
            }
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-prefs worker (falling back to sync): {e}");
                false
            }
        }
    }

    /// Enqueue the latest `HwPrefs` snapshot for immediate coalesced background persistence.
    pub fn submit(&mut self, path: PathBuf, prefs: HwPrefs) {
        if !self.ensure_worker_started() {
            if let Err(e) = prefs.save_file_atomic(&path) {
                eprintln!("mzdd: failed to persist hw-prefs {}: {e}", path.display());
            }
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.submitted_gen = st.submitted_gen.saturating_add(1);
        st.pending = Some((path, prefs));
        cv.notify_one();
    }

    /// Block until every previously submitted `HwPrefs` snapshot has finished its atomic disk write.
    pub fn flush_blocking(&self) {
        if self.handle.is_none() {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let target = st.submitted_gen;
        while st.completed_gen < target || st.pending.is_some() {
            if st.stop && st.pending.is_none() {
                break;
            }
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for AsyncHwPrefsWriter {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let (lock, cv) = &*self.shared;
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.stop = true;
                cv.notify_all();
            }
            let _ = h.join();
        }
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
            camera_ever_detected: true,
            hud_equipped: Some(true),
            ieloop_equipped: Some(true),
            ..HwPrefs::default()
        };
        prefs.eq.insert(AudioEqParam::Bass, -3);
        prefs.eq.insert(AudioEqParam::Centerpoint, 1);

        prefs.save_file_atomic(&path).expect("atomic save");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let loaded = HwPrefs::load_file(&path, 63).expect("load");
        assert_eq!(loaded, prefs);
        assert!(loaded.camera_ever_detected);
        assert_eq!(loaded.hud_equipped, Some(true));
        assert_eq!(loaded.ieloop_equipped, Some(true));

        // Explicit hud_equipped/ieloop_equipped values and legacy hw-prefs.cfg without them
        // decode cleanly (false / None).
        let legacy = HwPrefs::decode("version=1\nday_pct=70\n", 63);
        assert!(!legacy.camera_ever_detected);
        assert_eq!(legacy.hud_equipped, None);
        assert_eq!(legacy.ieloop_equipped, None);
        assert_eq!(legacy.day_pct, 70);
        let no_hud = HwPrefs::decode("version=1\nhud_equipped=0\nieloop_equipped=false\n", 63);
        assert_eq!(no_hud.hud_equipped, Some(false));
        assert_eq!(no_hud.ieloop_equipped, Some(false));
        let yes_ieloop = HwPrefs::decode("version=1\nieloop_equipped=true\n", 63);
        assert_eq!(yes_ieloop.ieloop_equipped, Some(true));
        let unk_hud = HwPrefs::decode("version=1\nhud_equipped=none\nieloop_equipped=none\n", 63);
        assert_eq!(unk_hud.hud_equipped, None);
        assert_eq!(unk_hud.ieloop_equipped, None);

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

    #[test]
    fn async_hw_prefs_writer_coalesces_burst_flushes_durably_and_rejects_symlink_parent() {
        use std::os::unix::fs::symlink;

        let base =
            std::env::temp_dir().join(format!("mzd-async-prefs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real_dir = base.join("system");
        fs::create_dir_all(&real_dir).unwrap();
        let path = real_dir.join("hw-prefs.cfg");

        // Rapid burst of 20 volume detents coalesces onto background mzd-prefs writer;
        // flush_blocking() guarantees the latest snapshot is durably on disk.
        let mut writer = AsyncHwPrefsWriter::new();
        for vol in 23..=42u8 {
            let prefs = HwPrefs {
                media_vol: vol,
                day_pct: 80,
                ..HwPrefs::default()
            };
            writer.submit(path.clone(), prefs);
        }
        writer.flush_blocking();
        let loaded = HwPrefs::load_file(&path, 63).expect("load coalesced prefs");
        assert_eq!(loaded.media_vol, 42);
        assert_eq!(loaded.day_pct, 80);
        drop(writer);

        // P2-2: symlinked parent directory fails closed BEFORE writing or touching target!
        let sym_parent = base.join("sym-system");
        symlink(&real_dir, &sym_parent).unwrap();
        let err = HwPrefs::default()
            .save_file_atomic(&sym_parent.join("must-not-exist.cfg"))
            .unwrap_err();
        assert!(
            err.raw_os_error() == Some(libc::ELOOP) || err.kind() == io::ErrorKind::InvalidInput,
            "expected ELOOP/InvalidInput on symlink parent, got {err:?}"
        );
        assert!(
            !real_dir.join("must-not-exist.cfg").exists(),
            "symlinked parent must be rejected BEFORE creating any file"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
