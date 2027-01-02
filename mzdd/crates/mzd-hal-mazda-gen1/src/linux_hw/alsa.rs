// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-`libc` direct `/dev/snd/controlC0` ALSA control client and coalescing async worker
//! for the TI TLV320AIC310x codec (`SNDRV_CTL_IOCTL_ELEM_{INFO,WRITE}`).

use mzdd_core::audio::AudioHwTarget;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

pub const ALSA_CONTROL_DEV: &str = "/dev/snd/controlC0";
pub const ALSA_CTL_LINE_PLAYBACK_SWITCH: &str = "Line Playback Switch";
pub const ALSA_CTL_PCM_PLAYBACK_VOLUME: &str = "PCM Playback Volume";
/// Stock Mazda Connect unity DAC gain (`0.0 dB`) for TI TLV320AIC310x on BOTH Bose and non-Bose trims.
pub const TLV320_PCM_UNITY: u8 = 127;

pub(super) const SNDRV_CTL_ELEM_IFACE_MIXER: i32 = 2;
const SNDRV_CTL_ELEM_TYPE_BOOLEAN: i32 = 1;
const SNDRV_CTL_ELEM_TYPE_INTEGER: i32 = 2;
pub(super) const SNDRV_CTL_ELEM_ID_NAME_MAXLEN: usize = 44;
const SNDRV_CTL_MAX_VALUES: usize = 128;

const fn linux_iowr_u32(ty: u8, nr: u8, size: usize) -> u32 {
    (3u32 << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)
}

/// Linux UAPI `struct snd_ctl_elem_id` (`<sound/asound.h>`, 64 bytes on ARMv7/ARM64/x86_64).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SndCtlElemId {
    pub(super) numid: u32,
    pub(super) iface: i32,
    pub(super) device: u32,
    pub(super) subdevice: u32,
    pub(super) name: [u8; SNDRV_CTL_ELEM_ID_NAME_MAXLEN],
    pub(super) index: u32,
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
pub(super) struct SndCtlElemInfo {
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
pub(super) struct SndCtlElemValue {
    id: SndCtlElemId,
    indirect: u32,
    value: SndCtlElemValueData,
    reserved: [u8; 128],
}

pub(super) const SNDRV_CTL_IOCTL_ELEM_INFO_U32: u32 =
    linux_iowr_u32(b'U', 0x11, std::mem::size_of::<SndCtlElemInfo>());
pub(super) const SNDRV_CTL_IOCTL_ELEM_WRITE_U32: u32 =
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

pub(super) fn make_mixer_elem_id(name: &str) -> io::Result<SndCtlElemId> {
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
pub(super) fn clamp_alsa_integer(
    val: libc::c_long,
    min: libc::c_long,
    max: libc::c_long,
) -> libc::c_long {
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

/// Pure ALSA control-delta calculation for TI TLV320AIC310x card 0.
///
/// Matches Stock Mazda Connect behavior: `PCM Playback Volume` stays at unity (`127`, `0.0 dB`)
/// unconditionally on BOTH Bose and non-Bose trims (master speaker attenuation is owned by TAU/amp).
/// Written once on initial apply to guarantee unity gain; subsequent updates touch only
/// `Line Playback Switch` when `muted` changes.
pub(super) fn compute_alsa_ops(t: AudioHwTarget, prev: Option<AudioHwTarget>) -> (bool, bool, u8) {
    let mute_changed = prev.map_or(true, |p| p.muted != t.muted);
    let vol_changed = prev.is_none();
    (mute_changed, vol_changed, TLV320_PCM_UNITY)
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
        let (mute_changed, vol_changed, pcm) = compute_alsa_ops(t, prev);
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
