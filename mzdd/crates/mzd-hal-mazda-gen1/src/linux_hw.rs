// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port

use crate::sdlp::{decode_sdlp_payload, SdlpDecoder, SdlpMessage, SdlpStats};
use crate::vip::{
    linux::{open_gpio_input_file, pread_gpio_bool},
    HW_REVERSE_GPIO, HW_RS485_BUF_EN_GPIO,
};
use mzd_protocol::{TimeObservation, TimeSource};
use mzdd_core::audio::{volume_to_tlv320_pcm, AudioHwTarget};
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::reverse::GpioFaultFilter;
use mzdd_core::time::civil_to_utc_ms;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

pub const UART5_RDS_DEV: &str = "/dev/ttymxc4";
/// Primary Mazda Connect Gen-1 TI WL1285Q SoftGemini BT/Wi-Fi coex sysfs control node.
pub const WL12XX_BT_COEX_DEFAULT_PATH: &str =
    "/sys/bus/platform/devices/wl12xx.0.auto/bt_coex_state";

/// Write WL1285Q `bt_coex_state` to a specific sysfs/debugfs path (`O_NOFOLLOW | O_CLOEXEC`):
/// - `wifi_priority == true`  -> `"0\n"` (silence BT coex arbitration for uncontested 2.4 GHz Wi-Fi)
/// - `wifi_priority == false` -> `"1\n"` (enable BT/Wi-Fi coex — default & mandatory during BT pairing)
pub fn write_bt_coex_to_path(path: &Path, wifi_priority: bool) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let val: &[u8] = if wifi_priority { b"0\n" } else { b"1\n" };
    f.write_all(val)
}

/// Single-writer Layer-1 `wl12xx/bt_coex_state` updater (Fork B).
/// Probes the canonical Mazda platform node first, then falls back to wl12xx platform / wlcore debugfs.
pub fn write_wl12xx_bt_coex(wifi_priority: bool) -> bool {
    let default = Path::new(WL12XX_BT_COEX_DEFAULT_PATH);
    if write_bt_coex_to_path(default, wifi_priority).is_ok() {
        return true;
    }
    if let Ok(entries) = fs::read_dir("/sys/bus/platform/devices") {
        for ent in entries.flatten() {
            let name = ent.file_name();
            if name.to_string_lossy().starts_with("wl12xx") {
                let candidate = ent.path().join("bt_coex_state");
                if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                    return true;
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir("/sys/kernel/debug/ieee80211") {
        for ent in entries.flatten() {
            let candidate = ent.path().join("wlcore/bt_coex_state");
            if write_bt_coex_to_path(&candidate, wifi_priority).is_ok() {
                return true;
            }
        }
    }
    false
}

/// Best-effort read of Mazda Gen-1 eMMC `boot1` capacity (`/sys/block/mmcblk0boot1/size` in 512 B sectors).
pub fn detect_boot1_bytes() -> u64 {
    let Ok(raw) = fs::read_to_string("/sys/block/mmcblk0boot1/size") else {
        return 0;
    };
    raw.trim()
        .parse::<u64>()
        .ok()
        .map_or(0, |sectors| sectors.saturating_mul(512))
}

/// Pre-opened FD `GPIO43` (`DI_VIP_SHIFTR`) poller using 1-syscall `pread` (0 heap allocs at 200 Hz).
pub struct LinuxReverseGpio {
    gpio: u32,
    file: Option<File>,
    filter: GpioFaultFilter,
}

impl LinuxReverseGpio {
    pub fn open_default() -> Self {
        Self::open(HW_REVERSE_GPIO)
    }

    pub fn open(gpio: u32) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        let initial = file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false);
        Self {
            gpio,
            file,
            filter: GpioFaultFilter::new(initial),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn poll(&mut self) -> bool {
        if self.file.is_none() {
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            }
        }
        let reading = self
            .file
            .as_ref()
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .ok_or(());
        if reading.is_err() && self.file.is_some() {
            eprintln!("mzd-rev-gpio: pread failed on gpio{}; reopening", self.gpio);
            self.file = None;
        }
        self.filter.sample(reading)
    }
}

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
        if let Err(e) = thread::Builder::new()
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
            })
        {
            eprintln!("mzd-alsa: failed to spawn ALSA worker thread: {e}");
        }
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
        match Command::new("amixer")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => match child.wait() {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    eprintln!("mzd-alsa: amixer {:?} exited with {status}", args);
                }
                Err(e) => {
                    eprintln!("mzd-alsa: amixer {:?} wait failed: {e}", args);
                }
            },
            Err(e) => {
                eprintln!("mzd-alsa: failed to spawn amixer {:?}: {e}", args);
            }
        }
    }

    fn apply_target(t: AudioHwTarget, prev: Option<AudioHwTarget>) {
        let pcm = volume_to_tlv320_pcm(t.step, t.max_volume).to_string();
        let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
        let vol_changed = prev.map_or(true, |p| p.step != t.step || p.max_volume != t.max_volume);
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

/// Receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) RS-485 `jciTds` SDLP reader with
/// `GPIO102` (`DO_RS485_BUF_EN`) driven LOW for RX enable.
pub struct Rs485RdsPort {
    file: File,
    decoder: SdlpDecoder,
    rx_buf: [u8; 512],
}

impl Rs485RdsPort {
    pub fn open_default() -> Option<Self> {
        Self::open_default_result().ok()
    }

    pub fn open_default_result() -> io::Result<Self> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_RS485_BUF_EN_GPIO}"));
        if !dir.exists() {
            let _ = fs::write(
                "/sys/class/gpio/export",
                format!("{HW_RS485_BUF_EN_GPIO}\n"),
            );
        }
        let _ = fs::write(dir.join("direction"), "out\n");
        let _ = fs::write(dir.join("value"), "0\n");

        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`), matching Stock
        // `svcjcitds.so` `openDevice()` plus symlink/exec safety.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(UART5_RDS_DEV)?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
            if libc::cfsetispeed(&mut tio, libc::B500000) != 0
                || libc::cfsetospeed(&mut tio, libc::B500000) != 0
            {
                return Err(io::Error::last_os_error());
            }
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1; // 100 ms read timeout for clean thread exit on shutdown
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &tio) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic SDLP decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            decoder: SdlpDecoder::new(),
            rx_buf: [0u8; 512],
        }
    }

    #[inline]
    pub const fn stats(&self) -> SdlpStats {
        self.decoder.stats()
    }

    /// Read available UART5 bytes, run the zero-alloc SDLP framing/CRC state machine, and append
    /// any decoded 4-block RDS/RBDS groups (from `msg_id = 0x01`) into `out`.
    ///
    /// Returns the number of raw wire bytes read (0 on 100 ms idle timeout or transient error).
    pub fn poll_rds_groups_into(&mut self, out: &mut Vec<RdsRawGroup>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => return 0,
        };
        let chunk = &self.rx_buf[..n];
        self.decoder.feed_bytes_ref(chunk, |res| {
            if let Ok(frame) = res {
                if let Ok(SdlpMessage::RdsTmc(tmc)) = decode_sdlp_payload(frame) {
                    out.extend(tmc.groups());
                }
            }
        });
        n
    }
}

/// Linux UAPI `struct rtc_time` (`<linux/rtc.h>`, 36 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LinuxRtcTime {
    tm_sec: libc::c_int,
    tm_min: libc::c_int,
    tm_hour: libc::c_int,
    tm_mday: libc::c_int,
    tm_mon: libc::c_int,
    tm_year: libc::c_int,
    tm_wday: libc::c_int,
    tm_yday: libc::c_int,
    tm_isdst: libc::c_int,
}

/// `_IOR('p', 0x09, struct rtc_time)` (`0x80247009` on ARM/ARM64/x86_64 Linux).
const RTC_RD_TIME: libc::Ioctl = 0x8024_7009u32 as libc::Ioctl;
pub const RTC0_DEV_PATH: &str = "/dev/rtc0";

/// Strictly read-only probe of Linux hardware RTC (`/dev/rtc0`, i.MX6Q SNVS RTC) via `RTC_RD_TIME`.
///
/// Reports the raw hardware observation honestly with zero opinionated date filtering (even `1970-01-01`
/// is reported as-is so Guests decide policy). Returns `None` when the device node is absent.
/// Layer 1 NEVER calls `RTC_SET_TIME` or `clock_settime()`.
pub fn read_rtc_observation(path: &Path, observed_mono_ms: u64) -> Option<TimeObservation> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms)),
    };
    let mut rt = LinuxRtcTime::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), RTC_RD_TIME, &mut rt) };
    if rc != 0 {
        return Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms));
    }
    let year = 1900i32.checked_add(rt.tm_year);
    let month = u32::try_from(rt.tm_mon + 1).ok();
    let day = u32::try_from(rt.tm_mday).ok();
    let hour = u32::try_from(rt.tm_hour).ok();
    let min = u32::try_from(rt.tm_min).ok();
    let sec = u32::try_from(rt.tm_sec).ok();
    let utc_ms = match (year, month, day, hour, min, sec) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) => {
            civil_to_utc_ms(y, mo, d, h, mi, s, 0)
        }
        _ => None,
    };
    match utc_ms {
        Some(ms) => Some(TimeObservation {
            source: TimeSource::Rtc,
            valid: true,
            observed_mono_ms,
            utc_ms: Some(ms),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(1_000),
        }),
        None => Some(TimeObservation::invalid(TimeSource::Rtc, observed_mono_ms)),
    }
}

/// Read-only boot observation from `/dev/rtc0` (returns `None` when `/dev/rtc0` is absent).
pub fn read_rtc0_observation(observed_mono_ms: u64) -> Option<TimeObservation> {
    read_rtc_observation(Path::new(RTC0_DEV_PATH), observed_mono_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt_coex_writer_writes_exact_polarity_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!("mzd-coex-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let node = dir.join("bt_coex_state");
        fs::write(&node, b"1\n").unwrap();

        write_bt_coex_to_path(&node, true).expect("wifi_priority=true");
        assert_eq!(fs::read_to_string(&node).unwrap(), "0\n");

        write_bt_coex_to_path(&node, false).expect("wifi_priority=false");
        assert_eq!(fs::read_to_string(&node).unwrap(), "1\n");

        let link = dir.join("bt_coex_symlink");
        std::os::unix::fs::symlink(&node, &link).unwrap();
        assert!(
            write_bt_coex_to_path(&link, true).is_err(),
            "O_NOFOLLOW must reject symlinked bt_coex_state node"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rs485_rds_port_decodes_sdlp_0x01_groups_from_stream() {
        use crate::sdlp::{encode_rds_tmc_payload, encode_sdlp_frame, SDLP_MSG_RDS_TMC};
        let dir = std::env::temp_dir().join(format!("mzd-sdlp-port-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("uart5_capture.bin");

        let groups = [
            RdsRawGroup {
                block_a: 0x54A1,
                block_b: 0x00A0,
                block_c: 0x0000,
                block_d: u16::from_be_bytes(*b"KE"),
            },
            RdsRawGroup {
                block_a: 0x54A1,
                block_b: 0x00A1,
                block_c: 0x0000,
                block_d: u16::from_be_bytes(*b"XP"),
            },
        ];
        let payload = encode_rds_tmc_payload([0; 5], &groups).unwrap();
        let wire = encode_sdlp_frame(SDLP_MSG_RDS_TMC, 0, 1, &payload).unwrap();
        fs::write(&path, &wire).unwrap();

        let file = File::open(&path).unwrap();
        let mut port = Rs485RdsPort::from_file(file);
        let mut out = Vec::new();
        let n = port.poll_rds_groups_into(&mut out);
        assert_eq!(n, wire.len());
        assert_eq!(out, groups);
        assert_eq!(port.stats().frames_ok, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
