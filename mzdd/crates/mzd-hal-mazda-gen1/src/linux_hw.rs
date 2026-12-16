// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`LinuxAccGpio`]: pre-opened `GPIO106` (`DI_ACC_SENSE`, active-low) `pread` edge poller
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port
//! - [`GnssUartPort`]: receive-only UART3 (`/dev/ttymxc2`, 115200 8N1) ST Teseo II `STA8088` GNSS port

use crate::sdlp::{decode_sdlp_payload, SdlpDecoder, SdlpMessage, SdlpStats};
use crate::vip::{
    linux::{open_gpio_input_file, pread_gpio_bool},
    HW_ACC_SENSE_GPIO, HW_REVERSE_GPIO, HW_RS485_BUF_EN_GPIO,
};
use mzd_protocol::{TimeObservation, TimeSource};
use mzdd_core::audio::{volume_to_tlv320_pcm, AudioHwTarget};
use mzdd_core::gnss::{GnssEpoch, GnssNmeaParser};
use mzdd_core::power::AccGpioDebouncer;
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::reverse::GpioFaultFilter;
use mzdd_core::time::civil_to_utc_ms;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

pub const ALSA_CONTROL_DEV: &str = "/dev/snd/controlC0";
pub const ALSA_CTL_LINE_PLAYBACK_SWITCH: &str = "Line Playback Switch";
pub const ALSA_CTL_PCM_PLAYBACK_VOLUME: &str = "PCM Playback Volume";
pub const UART3_GNSS_DEV: &str = "/dev/ttymxc2";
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

/// Retry reopening an unavailable `GPIO106` sysfs node every `100` `5 ms` ticks (`500 ms`) so
/// non-Mazda / faulted hosts incur zero per-tick path allocations while still recovering loudly.
const ACC_GPIO_REOPEN_TICKS: u8 = 100;

/// Pre-opened FD `GPIO106` (`DI_ACC_SENSE`, active-low) edge poller using 1-syscall `pread`
/// (`0` heap allocs/tick in steady state; 3-sample / `15 ms` glitch debounce).
pub struct LinuxAccGpio {
    gpio: u32,
    file: Option<File>,
    reopen_countdown: u8,
    debouncer: AccGpioDebouncer,
}

impl LinuxAccGpio {
    /// Open Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`), seeding the debouncer with the synchronous
    /// boot-time `init_acc_on` reading so any `OFF -> ON` flip during worker startup is caught
    /// cleanly as an edge on the first `15 ms` of polling.
    pub fn open_default(init_acc_on: bool) -> Self {
        Self::open(HW_ACC_SENSE_GPIO, init_acc_on)
    }

    pub fn open(gpio: u32, init_acc_on: bool) -> Self {
        let file = open_gpio_input_file(gpio);
        if file.is_none() {
            eprintln!("mzd-rev-gpio: failed to open /sys/class/gpio/gpio{gpio}/value (will retry)");
        }
        Self {
            gpio,
            reopen_countdown: if file.is_some() {
                0
            } else {
                ACC_GPIO_REOPEN_TICKS
            },
            file,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[cfg(test)]
    fn from_file(gpio: u32, file: File, init_acc_on: bool) -> Self {
        Self {
            gpio,
            file: Some(file),
            reopen_countdown: 0,
            debouncer: AccGpioDebouncer::new(init_acc_on),
        }
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    #[inline]
    pub fn confirmed_acc_on(&self) -> bool {
        self.debouncer.confirmed_acc_on()
    }

    /// Poll `GPIO106` via `pread` and return `Some(acc_on)` strictly on a debounced edge.
    #[inline]
    pub fn poll_edge(&mut self) -> Option<bool> {
        if self.file.is_none() {
            if self.reopen_countdown > 0 {
                self.reopen_countdown -= 1;
                return self.debouncer.sample_raw_high(Err(()));
            }
            self.file = open_gpio_input_file(self.gpio);
            if self.file.is_some() {
                eprintln!(
                    "mzd-rev-gpio: recovered /sys/class/gpio/gpio{}/value",
                    self.gpio
                );
            } else {
                self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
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
            self.reopen_countdown = ACC_GPIO_REOPEN_TICKS;
        }
        self.debouncer.sample_raw_high(reading)
    }
}

const SNDRV_CTL_ELEM_IFACE_MIXER: i32 = 2;
const SNDRV_CTL_ELEM_TYPE_BOOLEAN: i32 = 1;
const SNDRV_CTL_ELEM_TYPE_INTEGER: i32 = 2;
const SNDRV_CTL_ELEM_ID_NAME_MAXLEN: usize = 44;
const SNDRV_CTL_MAX_VALUES: usize = 128;

const fn linux_iowr_u32(ty: u8, nr: u8, size: usize) -> u32 {
    (3u32 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

/// Linux UAPI `struct snd_ctl_elem_id` (`<sound/asound.h>`, 64 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; SNDRV_CTL_ELEM_ID_NAME_MAXLEN],
    index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemInfoInteger {
    min: libc::c_long,
    max: libc::c_long,
    step: libc::c_long,
}

#[repr(C)]
#[derive(Clone, Copy)]
union SndCtlElemInfoValue {
    integer: SndCtlElemInfoInteger,
    integer64: [i64; 3],
    reserved: [u8; 128],
}

/// Linux UAPI `struct snd_ctl_elem_info` (`<sound/asound.h>`, 272 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemInfo {
    id: SndCtlElemId,
    elem_type: i32,
    access: u32,
    count: u32,
    owner: libc::pid_t,
    value: SndCtlElemInfoValue,
    reserved: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy)]
union SndCtlElemValueData {
    integer: [libc::c_long; SNDRV_CTL_MAX_VALUES],
    integer64: [i64; 64],
    bytes: [u8; 512],
}

/// Linux UAPI `struct snd_ctl_elem_value` (`<sound/asound.h>`: 712 B on ARMv7 EABI, 1224 B on 64-bit).
#[repr(C)]
#[derive(Clone, Copy)]
struct SndCtlElemValue {
    id: SndCtlElemId,
    indirect: u32,
    value: SndCtlElemValueData,
    reserved: [u8; 128],
}

const SNDRV_CTL_IOCTL_ELEM_INFO_U32: u32 =
    linux_iowr_u32(b'U', 0x11, std::mem::size_of::<SndCtlElemInfo>());
const SNDRV_CTL_IOCTL_ELEM_WRITE_U32: u32 =
    linux_iowr_u32(b'U', 0x13, std::mem::size_of::<SndCtlElemValue>());

// Compile-time Linux UAPI `<sound/asound.h>` ABI verification (ARMv7 & 64-bit).
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemId>() == 64);
    assert!(core::mem::offset_of!(SndCtlElemId, numid) == 0);
    assert!(core::mem::offset_of!(SndCtlElemId, iface) == 4);
    assert!(core::mem::offset_of!(SndCtlElemId, name) == 16);
    assert!(core::mem::offset_of!(SndCtlElemId, index) == 60);
    assert!(std::mem::size_of::<SndCtlElemInfo>() == 272);
    assert!(core::mem::offset_of!(SndCtlElemInfo, elem_type) == 64);
    assert!(core::mem::offset_of!(SndCtlElemInfo, count) == 72);
    assert!(core::mem::offset_of!(SndCtlElemInfo, value) == 80);
    assert!(SNDRV_CTL_IOCTL_ELEM_INFO_U32 == 0xc110_5511);
};

#[cfg(target_arch = "arm")]
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemValue>() == 712);
    assert!(core::mem::offset_of!(SndCtlElemValue, value) == 72);
    assert!(SNDRV_CTL_IOCTL_ELEM_WRITE_U32 == 0xc2c8_5513);
};

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<SndCtlElemValue>() == 1224);
    assert!(core::mem::offset_of!(SndCtlElemValue, value) == 72);
    assert!(SNDRV_CTL_IOCTL_ELEM_WRITE_U32 == 0xc4c8_5513);
};

fn make_mixer_elem_id(name: &str) -> io::Result<SndCtlElemId> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= SNDRV_CTL_ELEM_ID_NAME_MAXLEN || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid ALSA mixer element name '{name}'"),
        ));
    }
    let mut id: SndCtlElemId = unsafe { std::mem::zeroed() };
    id.iface = SNDRV_CTL_ELEM_IFACE_MIXER;
    id.name[..bytes.len()].copy_from_slice(bytes);
    Ok(id)
}

#[derive(Clone, Copy)]
struct AlsaElemSpec {
    id: SndCtlElemId,
    elem_type: i32,
    count: usize,
    min: libc::c_long,
    max: libc::c_long,
}

/// Pure-`libc` direct `/dev/snd/controlC0` ALSA control client (`SNDRV_CTL_IOCTL_ELEM_{INFO,WRITE}`).
///
/// Eliminates per-volume-tick `fork+exec("amixer")` + `libasound` dynamic linker jitter while
/// keeping Layer 1 strictly `libc`-only (`0` new `DT_NEEDED` libraries).
pub struct AlsaControlDevice {
    file: File,
    line_switch: Option<AlsaElemSpec>,
    pcm_volume: Option<AlsaElemSpec>,
}

impl AlsaControlDevice {
    pub fn open_default() -> io::Result<Self> {
        Self::open(Path::new(ALSA_CONTROL_DEV))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self {
            file,
            line_switch: None,
            pcm_volume: None,
        })
    }

    fn query_elem(&self, name: &str) -> io::Result<AlsaElemSpec> {
        let mut info: SndCtlElemInfo = unsafe { std::mem::zeroed() };
        info.id = make_mixer_elem_id(name)?;
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::Ioctl::from(SNDRV_CTL_IOCTL_ELEM_INFO_U32),
                &mut info,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = info.count as usize;
        if count == 0 || count > SNDRV_CTL_MAX_VALUES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ALSA element '{name}' reported invalid value count {count}"),
            ));
        }
        let (min, max) = if info.elem_type == SNDRV_CTL_ELEM_TYPE_INTEGER {
            let int_info = unsafe { info.value.integer };
            (int_info.min, int_info.max)
        } else {
            (0, 1)
        };
        Ok(AlsaElemSpec {
            id: info.id,
            elem_type: info.elem_type,
            count,
            min,
            max,
        })
    }

    fn write_elem_all(&self, spec: &AlsaElemSpec, value: libc::c_long) -> io::Result<()> {
        let mut req: SndCtlElemValue = unsafe { std::mem::zeroed() };
        req.id = spec.id;
        unsafe {
            for slot in &mut req.value.integer[..spec.count] {
                *slot = value;
            }
        }
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                libc::Ioctl::from(SNDRV_CTL_IOCTL_ELEM_WRITE_U32),
                &mut req,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn set_line_mute(&mut self, muted: bool) -> io::Result<()> {
        let spec = match self.line_switch {
            Some(s) => s,
            None => {
                let s = self.query_elem(ALSA_CTL_LINE_PLAYBACK_SWITCH)?;
                if s.elem_type != SNDRV_CTL_ELEM_TYPE_BOOLEAN {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ALSA '{ALSA_CTL_LINE_PLAYBACK_SWITCH}' expected BOOLEAN (1), got type {}",
                            s.elem_type
                        ),
                    ));
                }
                self.line_switch = Some(s);
                s
            }
        };
        self.write_elem_all(&spec, if muted { 0 } else { 1 })
    }

    pub fn set_pcm_volume(&mut self, level: u8) -> io::Result<()> {
        let spec = match self.pcm_volume {
            Some(s) => s,
            None => {
                let s = self.query_elem(ALSA_CTL_PCM_PLAYBACK_VOLUME)?;
                if s.elem_type != SNDRV_CTL_ELEM_TYPE_INTEGER {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ALSA '{ALSA_CTL_PCM_PLAYBACK_VOLUME}' expected INTEGER (2), got type {}",
                            s.elem_type
                        ),
                    ));
                }
                self.pcm_volume = Some(s);
                s
            }
        };
        let clamped = clamp_alsa_integer(libc::c_long::from(level), spec.min, spec.max);
        self.write_elem_all(&spec, clamped)
    }
}

#[inline]
fn clamp_alsa_integer(val: libc::c_long, min: libc::c_long, max: libc::c_long) -> libc::c_long {
    if min <= max {
        val.clamp(min, max)
    } else {
        val
    }
}

#[derive(Default)]
struct AlsaQueueState {
    pending: Option<AudioHwTarget>,
    stop: bool,
}

/// Non-blocking coalescing ALSA worker for TI TLV320AIC310x card 0 (never stalls VIP/reactor).
///
/// Drives `/dev/snd/controlC0` directly via Linux UAPI `SNDRV_CTL_IOCTL_ELEM_{INFO,WRITE}`
/// (zero `fork+exec("amixer")`, zero `libasound`).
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
                let mut ctl: Option<AlsaControlDevice> = None;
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
                        if Self::apply_target(&mut ctl, t, last) {
                            last = Some(t);
                        }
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

    fn apply_target(
        ctl: &mut Option<AlsaControlDevice>,
        t: AudioHwTarget,
        prev: Option<AudioHwTarget>,
    ) -> bool {
        let pcm = volume_to_tlv320_pcm(t.step, t.max_volume);
        let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
        let vol_changed =
            !t.bose_amp && prev.map_or(true, |p| p.step != t.step || p.max_volume != t.max_volume);
        if !mute_changed && !vol_changed {
            return true;
        }
        if ctl.is_none() {
            match AlsaControlDevice::open_default() {
                Ok(dev) => *ctl = Some(dev),
                Err(e) => {
                    eprintln!("mzd-alsa: failed to open {ALSA_CONTROL_DEV}: {e}");
                    return false;
                }
            }
        }
        let Some(dev) = ctl.as_mut() else {
            return false;
        };
        let mut ok = true;
        if t.muted {
            if mute_changed {
                if let Err(e) = dev.set_line_mute(true) {
                    eprintln!("mzd-alsa: {ALSA_CTL_LINE_PLAYBACK_SWITCH} mute failed: {e}");
                    ok = false;
                }
            }
            if ok && vol_changed {
                if let Err(e) = dev.set_pcm_volume(pcm) {
                    eprintln!("mzd-alsa: {ALSA_CTL_PCM_PLAYBACK_VOLUME}={pcm} failed: {e}");
                    ok = false;
                }
            }
        } else {
            if vol_changed {
                if let Err(e) = dev.set_pcm_volume(pcm) {
                    eprintln!("mzd-alsa: {ALSA_CTL_PCM_PLAYBACK_VOLUME}={pcm} failed: {e}");
                    ok = false;
                }
            }
            if ok && mute_changed {
                if let Err(e) = dev.set_line_mute(false) {
                    eprintln!("mzd-alsa: {ALSA_CTL_LINE_PLAYBACK_SWITCH} unmute failed: {e}");
                    ok = false;
                }
            }
        }
        if !ok {
            // Drop cached FD & numids so a subsequent update reopens / re-queries cleanly.
            *ctl = None;
        }
        ok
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

/// Strictly receive-only UART3 (`/dev/ttymxc2`, 115200 8N1 raw) ST Teseo II `STA8088` GNSS reader.
///
/// Opens the serial port strictly with `O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC` (zero writes
/// possible to receiver flash/config) and feeds checksum-verified 1 Hz NMEA-0183 epochs through
/// [`GnssNmeaParser`] (producing both `EvtTimeObservation` and `EvtGnssFix`).
pub struct GnssUartPort {
    file: File,
    parser: GnssNmeaParser,
    rx_buf: [u8; 512],
}

impl GnssUartPort {
    pub fn open_default() -> io::Result<Self> {
        Self::open(Path::new(UART3_GNSS_DEV))
    }

    pub fn open(path: &Path) -> io::Result<Self> {
        // Strictly receive-only (`O_RDONLY | O_NOCTTY | O_NOFOLLOW | O_CLOEXEC`) — kernel rejects
        // any write syscall with EBADF so receiver flash/NVRAM can never be mutated.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let fd = file.as_raw_fd();
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD;
            tio.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
            if libc::cfsetispeed(&mut tio, libc::B115200) != 0
                || libc::cfsetospeed(&mut tio, libc::B115200) != 0
            {
                return Err(io::Error::last_os_error());
            }
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1; // 100 ms idle timeout for clean epoch flush & shutdown
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &tio) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self::from_file(file))
    }

    /// Wrap an already-opened readable file/pipe/PTY for deterministic GNSS decode testing.
    pub fn from_file(file: File) -> Self {
        Self {
            file,
            parser: GnssNmeaParser::default(),
            rx_buf: [0u8; 512],
        }
    }

    #[cfg(test)]
    fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.file.as_raw_fd()
    }

    /// Read available UART3 bytes, run [`GnssNmeaParser`], and append completed epochs into `out`.
    /// On a 100 ms idle timeout (`read == 0`), flushes any pending epoch that has been quiet for
    /// `>= 150 ms` (handling receivers that omit `$xxVTG`).
    pub fn poll_epochs_into(&mut self, now_mono_ms: u64, out: &mut Vec<GnssEpoch>) -> usize {
        out.clear();
        let n = match self.file.read(&mut self.rx_buf) {
            Ok(n) if n > 0 => n,
            _ => {
                self.parser.flush_if_idle(now_mono_ms, 150, out);
                return 0;
            }
        };
        self.parser
            .push_bytes_into(&self.rx_buf[..n], now_mono_ms, out);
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

    #[test]
    fn alsa_control_uapi_elem_id_clamping_and_symlink_safety() {
        let line_id = make_mixer_elem_id(ALSA_CTL_LINE_PLAYBACK_SWITCH).expect("line id");
        assert_eq!(line_id.numid, 0);
        assert_eq!(line_id.iface, SNDRV_CTL_ELEM_IFACE_MIXER);
        assert_eq!(
            &line_id.name[..ALSA_CTL_LINE_PLAYBACK_SWITCH.len()],
            ALSA_CTL_LINE_PLAYBACK_SWITCH.as_bytes()
        );
        assert_eq!(line_id.name[ALSA_CTL_LINE_PLAYBACK_SWITCH.len()], 0);

        let pcm_id = make_mixer_elem_id(ALSA_CTL_PCM_PLAYBACK_VOLUME).expect("pcm id");
        assert_eq!(pcm_id.iface, SNDRV_CTL_ELEM_IFACE_MIXER);
        assert_eq!(
            &pcm_id.name[..ALSA_CTL_PCM_PLAYBACK_VOLUME.len()],
            ALSA_CTL_PCM_PLAYBACK_VOLUME.as_bytes()
        );
        assert_eq!(pcm_id.name[ALSA_CTL_PCM_PLAYBACK_VOLUME.len()], 0);

        // Reject empty, NUL-containing, or >= 44-byte control names.
        assert!(make_mixer_elem_id("").is_err());
        assert!(make_mixer_elem_id("PCM\0Volume").is_err());
        assert!(make_mixer_elem_id(&"A".repeat(SNDRV_CTL_ELEM_ID_NAME_MAXLEN)).is_err());

        // Range clamping bounds TLV320 PCM values safely.
        assert_eq!(clamp_alsa_integer(200, 0, 127), 127);
        assert_eq!(clamp_alsa_integer(-5, 0, 127), 0);
        assert_eq!(clamp_alsa_integer(84, 0, 127), 84);

        // `O_NOFOLLOW` rejects symlinked control nodes; regular file fails ioctl cleanly (ENOTTY).
        let dir = std::env::temp_dir().join(format!("mzd-alsa-ctl-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let regular = dir.join("not-a-control");
        fs::write(&regular, b"").unwrap();
        let link = dir.join("controlC0-link");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert!(AlsaControlDevice::open(&link).is_err());
        let mut dev = AlsaControlDevice::open(&regular).expect("open regular");
        assert!(dev.set_line_mute(true).is_err());
        assert!(dev.set_pcm_volume(100).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_acc_gpio_pread_inverts_active_low_and_debounces_edges() {
        let dir = std::env::temp_dir().join(format!("mzd-acc-gpio-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let val_path = dir.join("value");
        // Start in Door-Open Pre-Wake: raw sysfs "1\n" => ACC OFF (false).
        fs::write(&val_path, b"1\n").unwrap();
        let f = File::open(&val_path).unwrap();
        let mut acc = LinuxAccGpio::from_file(HW_ACC_SENSE_GPIO, f, false);
        assert!(acc.is_open());
        assert!(!acc.confirmed_acc_on());

        // Steady raw "1\n" emits no edges.
        for _ in 0..5 {
            assert_eq!(acc.poll_edge(), None);
        }

        // Flip raw "0\n" (ACC ON): first 2 polls debounce, 3rd emits Some(true).
        fs::write(&val_path, b"0\n").unwrap();
        assert_eq!(acc.poll_edge(), None);
        assert_eq!(acc.poll_edge(), None);
        assert_eq!(acc.poll_edge(), Some(true));
        assert!(acc.confirmed_acc_on());
        // Steady raw "0\n" emits zero further edges (bench CMU / driving).
        for _ in 0..5 {
            assert_eq!(acc.poll_edge(), None);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gnss_uart_port_real_pty_115200_readonly_sta8088_decode_and_checksum_gate() {
        use mzd_protocol::{is_valid_gnss_nmea_sentence, GnssFixQuality};
        use std::ffi::CStr;
        use std::os::unix::io::FromRawFd;

        // Allocate a real POSIX PTY pair (`posix_openpt` + `grantpt` + `unlockpt` + `ptsname`).
        let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master_fd >= 0, "posix_openpt failed");
        let mut master = unsafe { File::from_raw_fd(master_fd) };
        assert_eq!(unsafe { libc::grantpt(master_fd) }, 0, "grantpt failed");
        assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0, "unlockpt failed");
        let slave_ptr = unsafe { libc::ptsname(master_fd) };
        assert!(!slave_ptr.is_null(), "ptsname returned null");
        let slave_path = PathBuf::from(
            unsafe { CStr::from_ptr(slave_ptr) }
                .to_str()
                .expect("utf8 ptsname"),
        );

        // Symlink to the PTY slave MUST be rejected fail-closed (`O_NOFOLLOW`).
        let dir = std::env::temp_dir().join(format!("mzd-gnss-pty-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sym = dir.join("ttymxc2-link");
        std::os::unix::fs::symlink(&slave_path, &sym).unwrap();
        assert!(
            GnssUartPort::open(&sym).is_err(),
            "O_NOFOLLOW must reject symlinked GNSS TTY"
        );

        // Open real PTY slave via GnssUartPort (strictly O_RDONLY @ 115200 8N1 raw).
        let mut port = GnssUartPort::open(&slave_path).expect("open PTY slave");

        // Verify kernel termios is 115200 8N1 with zero hardware flow control.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(port.raw_fd(), &mut tio), 0);
            assert_eq!(libc::cfgetispeed(&tio), libc::B115200);
            assert_eq!(tio.c_cflag & libc::CSIZE, libc::CS8);
            assert_eq!(tio.c_cflag & libc::PARENB, 0);
            assert_eq!(tio.c_cflag & libc::CSTOPB, 0);
            assert_eq!(tio.c_cflag & libc::CRTSCTS, 0);
        }

        // Verify strictly read-only FD: any write MUST fail with EBADF (0 writes to STA8088!).
        let wr = unsafe { libc::write(port.raw_fd(), b"$PSTM\r\n".as_ptr().cast(), 7) };
        assert_eq!(wr, -1, "write to O_RDONLY GNSS serial FD must fail");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));

        // Feed realistic STA8088 burst: proprietary $PSTM*, bad-checksum $GPRMC, then valid
        // 1024-week rolled-over $GPRMC (2006-08-25 -> 2026-04-10) + $GPGGA + $GPVTG.
        fn nmea(body: &str) -> String {
            let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
            format!("${body}*{c:02X}\r\n")
        }
        let mut wire = String::new();
        wire.push_str("$PSTMCPU,100,-1,98*4E\r\n");
        wire.push_str(
            "$GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A*00\r\n",
        );
        wire.push_str(&nmea(
            "GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A",
        ));
        wire.push_str(&nmea(
            "GPGGA,153045.250,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,",
        ));
        wire.push_str(&nmea("GPVTG,180.25,T,,M,12.50,N,23.15,K,A"));
        master.write_all(wire.as_bytes()).unwrap();
        master.flush().unwrap();

        let mut epochs = Vec::new();
        for _ in 0..10 {
            let mut batch = Vec::new();
            port.poll_epochs_into(15_000, &mut batch);
            epochs.extend(batch);
            if !epochs.is_empty() {
                break;
            }
        }
        assert_eq!(epochs.len(), 1, "expected 1 completed STA8088 epoch");
        let ep = &epochs[0];
        assert!(ep.fix.has_valid_fix());
        assert_eq!(ep.fix.fix_quality, GnssFixQuality::Gps);
        assert_eq!(ep.fix.satellites, 9);
        assert_eq!(ep.fix.lat_e7, Some(342_402_940));
        assert_eq!(ep.fix.lon_e7, Some(-778_816_837));
        assert_eq!(ep.fix.alt_mm, Some(12_340));
        assert_eq!(ep.fix.speed_cm_s, Some(643));
        assert_eq!(ep.fix.heading_mdeg, Some(180_250));
        assert_eq!(ep.fix.hdop_e2, Some(125));
        assert_eq!(ep.fix.nmea_sentences.len(), 3);
        assert!(ep
            .fix
            .nmea_sentences
            .iter()
            .all(|s| is_valid_gnss_nmea_sentence(s)));
        let tobs = ep.time_obs.expect("EvtTimeObservation(Gnss) emitted");
        assert_eq!(tobs.source, TimeSource::Gnss);
        assert!(tobs.valid);
        assert_eq!(tobs.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));

        let _ = fs::remove_dir_all(&dir);
    }
}
