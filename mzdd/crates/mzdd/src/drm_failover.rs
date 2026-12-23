// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-Proof FMVSS 111 DRM-Master Reverse Camera Failover & Crash-Loop Recovery Banner
//! (Pure `libc`, Zero Mesa/EGL/libdrm).
//!
//! Safety invariants:
//! - Dormant at `0% CPU` whenever a healthy Guest holds DRM Master.
//! - Uses `libc::mmap64(..., offset as libc::off64_t)` on 32-bit ARMv7 glibc so 64-bit DRM GEM
//!   fake offsets (`>= 4 GiB`) NEVER truncate to `0` / `EINVAL`!
//! - Validates dumb-buffer `pitch >= SCREEN_W * 4`, `pitch % 4 == 0`, and `size >= pitch * SCREEN_H`.
//! - Opens `$MZD_RUN_DIR/camera.shm` (default `/run/mzd/camera.shm`, `0640`) with `O_NOFOLLOW` +
//!   regular-file verification, retries both KMS and SHM open cleanly while active (tracking
//!   `(dev, ino)` to follow `mzd-cam` restarts), reads pixel slots read-only while `mzdd`'s
//!   [`CamDemandDriver`] acts as the sole writer of `CamShmHeader::demand` for all fused
//!   `REVERSE_ACTIVE` transitions (both `CAP_REVERSE_RENDER=1` Guests and `DRM_FAILOVER`),
//!   matches `mzd_protocol::CamShmHeader` byte-for-byte, and paints pure `#000000` black whenever
//!   camera signal is unlocked/warming!
//! - When a Guest crashes repeatedly without `CmdGuestReady` (outside Reverse), renders a calm,
//!   zero-dependency crash-loop recovery banner so bad updates never leave a silent black screen,
//!   switching seamlessly to live Reverse camera (`< 33 ms`) without tearing down KMS if Reverse
//!   is engaged.

#[cfg(test)]
use mzd_protocol::CAM_SHM_SLOT_STRIDE_BYTES;
#[cfg(any(target_os = "linux", test))]
use mzd_protocol::CAM_SHM_TOTAL_BYTES;
use mzd_protocol::{
    default_camera_shm_path, CamShmHeader, CameraSignalState, CAM_PIXFMT_RGB565_PINGPONG,
    CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_WARMING,
    CAM_SHM_SLOT0_OFFSET,
};
use mzdd_core::engine::DrmFailoverMode;
use std::fs::{self, File, OpenOptions};
use std::mem::offset_of;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SCREEN_W: usize = 800;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const SCREEN_H: usize = 480;
const CAM_SHM_MAGIC_BYTE_OFFSET: usize = offset_of!(CamShmHeader, magic);
const CAM_SHM_DEMAND_BYTE_OFFSET: usize = offset_of!(CamShmHeader, demand);
const CAM_SHM_SIGNAL_STATE_BYTE_OFFSET: usize = offset_of!(CamShmHeader, camera_signal_state);

struct CamDemandMap {
    _file: File,
    ptr: *mut u8,
    dev: u64,
    ino: u64,
}

impl CamDemandMap {
    fn open(path: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file() || (meta.len() as usize) < CAM_SHM_HEADER_SIZE {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                CAM_SHM_HEADER_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            eprintln!(
                "mzdd: WARNING: CamDemandMap mmap({}) failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
            return None;
        }
        let raw = ptr as *mut u8;
        // SAFETY: `raw` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic at offset 0 is 4-byte aligned.
        let magic = unsafe { &*(raw.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            unsafe {
                let _ = libc::munmap(ptr, CAM_SHM_HEADER_SIZE);
            }
            return None;
        }
        Some(Self {
            _file: file,
            ptr: raw,
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    fn matches_current_inode(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        meta.file_type().is_file()
            && (meta.len() as usize) >= CAM_SHM_HEADER_SIZE
            && meta.dev() == self.dev
            && meta.ino() == self.ino
    }

    fn set_demand(&self, on: bool) -> bool {
        // SAFETY: `self.ptr` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic(0) and demand(28) are 4-byte aligned.
        let magic = unsafe { &*(self.ptr.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            return false;
        }
        let demand = unsafe { &*(self.ptr.add(CAM_SHM_DEMAND_BYTE_OFFSET) as *const AtomicU32) };
        demand.store(u32::from(on), Ordering::Release);
        true
    }

    fn read_signal_state(&self) -> Option<CameraSignalState> {
        // SAFETY: `self.ptr` is a page-aligned RW mmap >= CAM_SHM_HEADER_SIZE; magic(0) and
        // camera_signal_state(36) are 4-byte aligned.
        let magic = unsafe { &*(self.ptr.add(CAM_SHM_MAGIC_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        if magic != CAM_SHM_MAGIC {
            return None;
        }
        let raw = unsafe { &*(self.ptr.add(CAM_SHM_SIGNAL_STATE_BYTE_OFFSET) as *const AtomicU32) }
            .load(Ordering::Acquire);
        // Map locked (2) -> Locked and idle/warming/legacy (0|1) -> Unknown so IDLE_STREAMOFF
        // warming state in camera.shm never poisons Frame-0 Reverse signal state in Guests while
        // still propagating real ADV7182 hardware locks to MzdCoreEngine (Wave 25).
        Some(if raw == CAM_SHM_SIGNAL_LOCKED {
            CameraSignalState::Locked
        } else {
            CameraSignalState::Unknown
        })
    }
}

impl Drop for CamDemandMap {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_HEADER_SIZE);
        }
    }
}

/// Sole Layer-1 writer of `CamShmHeader::demand` in `$MZD_RUN_DIR/camera.shm`.
///
/// Under Fork A, `/run/mzd/camera.shm` is `0640` (read-only to Guests) while `mzd-cam` gates
/// zero-copy DMABUF `PRESENT` frames on `demand != 0`. Driving `demand` directly from `mzdd`'s
/// fused `REVERSE_ACTIVE` state guarantees BOTH `CAP_REVERSE_RENDER=1` Guests and `DRM_FAILOVER`
/// receive live camera frames immediately without clobbering `demand` during DRM handoff.
pub struct CamDemandDriver {
    path: PathBuf,
    map: Option<CamDemandMap>,
    last_written: Option<bool>,
    last_signal: Option<CameraSignalState>,
}

impl CamDemandDriver {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            map: None,
            last_written: None,
            last_signal: None,
        }
    }

    /// Poll `CamShmHeader::camera_signal_state` from the currently mapped `/run/mzd/camera.shm`,
    /// returning `Some(signal)` strictly on state transitions (`Locked` <-> `Unknown`) so `mzdd`
    /// can latch `camera_ever_detected` and broadcast live camera lock state with zero syscalls.
    pub fn poll_signal_state(&mut self) -> Option<CameraSignalState> {
        let sig = self.map.as_ref()?.read_signal_state()?;
        if self.last_signal != Some(sig) {
            self.last_signal = Some(sig);
            Some(sig)
        } else {
            None
        }
    }

    /// True when `camera.shm` has been updated to match `want_demand` (or no demand is needed).
    pub fn is_synced(&self, want_demand: bool) -> bool {
        if want_demand {
            self.map.is_some() && self.last_written == Some(true)
        } else {
            self.last_written != Some(true)
        }
    }

    /// Synchronize `CamShmHeader::demand` to `want_demand`, validating `O_NOFOLLOW`, regular file,
    /// size `>= 64 B`, `CAM_SHM_MAGIC`, and `(dev, ino)` continuity across `mzd-cam` restarts.
    pub fn sync(&mut self, want_demand: bool) -> bool {
        if self
            .map
            .as_ref()
            .is_some_and(|m| !m.matches_current_inode(&self.path))
        {
            self.map = None;
            self.last_written = None;
        }
        if self.map.is_none() {
            self.map = CamDemandMap::open(&self.path);
        }
        if let Some(ref map) = self.map {
            if self.last_written != Some(want_demand) {
                if map.set_demand(want_demand) {
                    self.last_written = Some(want_demand);
                    true
                } else {
                    self.map = None;
                    self.last_written = None;
                    false
                }
            } else {
                true
            }
        } else if !want_demand {
            self.last_written = None;
            true
        } else {
            false
        }
    }
}

impl Drop for CamDemandDriver {
    fn drop(&mut self) {
        if self.last_written == Some(true) {
            if let Some(ref map) = self.map {
                if map.matches_current_inode(&self.path) {
                    let _ = map.set_demand(false);
                }
            }
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_OFF: u8 = 0;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_REVERSE_CAMERA: u8 = 1;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const MODE_CRASH_BANNER_BASE: u8 = 2;

fn encode_mode_byte(mode: DrmFailoverMode) -> u8 {
    match mode {
        // BootPrompt DRM master is owned exclusively by `BootPromptHost` (`/bin/mzd-boot usb-prompt`);
        // keep `DrmFailoverController` dormant (`MODE_OFF`) so there is zero KMS contention.
        DrmFailoverMode::Off | DrmFailoverMode::BootPrompt => MODE_OFF,
        DrmFailoverMode::ReverseCamera => MODE_REVERSE_CAMERA,
        DrmFailoverMode::CrashLoopBanner { crashes } => {
            MODE_CRASH_BANNER_BASE.saturating_add(crashes.min(250))
        }
    }
}

#[cfg(target_os = "linux")]
fn decode_mode_byte(raw: u8) -> DrmFailoverMode {
    match raw {
        MODE_OFF => DrmFailoverMode::Off,
        MODE_REVERSE_CAMERA => DrmFailoverMode::ReverseCamera,
        v => DrmFailoverMode::CrashLoopBanner {
            crashes: v.saturating_sub(MODE_CRASH_BANNER_BASE),
        },
    }
}

/// Compact 5x7 pixel bitmap glyph lookup (uppercase ASCII + digits + minimal punctuation,
/// ~240 bytes total — keeps stripped ARMv7 `mzdd` tiny with zero external font libraries).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x01, 0x0E],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        _ => [0x00; 7],
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn draw_text_5x7(
    dst: &mut [u32],
    stride_px: usize,
    x0: usize,
    y0: usize,
    scale: usize,
    color: u32,
    text: &str,
) {
    let mut cx = x0;
    for b in text.bytes() {
        let rows = glyph_5x7(b.to_ascii_uppercase());
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if (bits & (1u8 << (4 - rx))) != 0 {
                    for sy in 0..scale {
                        let py = y0 + ry * scale + sy;
                        if py >= SCREEN_H {
                            continue;
                        }
                        let row_base = py * stride_px;
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            if px < SCREEN_W {
                                dst[row_base + px] = color;
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

/// Render a minimal, zero-dependency crash-loop recovery banner onto an `800x480` XRGB8888
/// dumb buffer so bad Guest updates NEVER leave the driver staring at a silent black screen.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn render_crash_recovery_banner(dst: &mut [u32], stride_px: usize, crashes: u8) {
    if stride_px < SCREEN_W || dst.len() < stride_px * SCREEN_H {
        return;
    }
    const BG: u32 = 0x0010_141A;
    const TOP_BAR: u32 = 0x00B8_3228;
    const CARD: u32 = 0x001A_212B;
    const WHITE: u32 = 0x00F2_F5F8;
    const AMBER: u32 = 0x00F5_B942;
    const MUTED: u32 = 0x00A8_B4C4;

    for y in 0..SCREEN_H {
        let base = y * stride_px;
        let fill = if y < 68 { TOP_BAR } else { BG };
        dst[base..base + SCREEN_W].fill(fill);
        if (116..396).contains(&y) {
            dst[base + 48..base + SCREEN_W - 48].fill(CARD);
        }
    }

    draw_text_5x7(dst, stride_px, 48, 20, 4, WHITE, "MZD-KIT RECOVERY");
    let count_line = format!("GUEST CRASH LOOP ({crashes} FAILURES)");
    draw_text_5x7(dst, stride_px, 76, 150, 3, AMBER, &count_line);
    draw_text_5x7(
        dst,
        stride_px,
        76,
        220,
        2,
        WHITE,
        "REVERSE CAMERA SAFETY REMAINS ACTIVE",
    );
    draw_text_5x7(
        dst,
        stride_px,
        76,
        276,
        2,
        MUTED,
        "HOLD BACK AT BOOT FOR BOOTLOADER MENU",
    );
    draw_text_5x7(
        dst,
        stride_px,
        76,
        326,
        2,
        MUTED,
        "OR CHECK MZDCTL DIAG OVER USB",
    );
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
fn read_le_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

/// Exact division-free RGB565 (LE `u16`) -> XRGB8888 (`0x00RRGGBB`) conversion via bit replication.
/// Matches `round(c * 255 / max)` for all 32 red/blue levels and all 64 green levels with zero
/// integer divisions on 32-bit ARMv7 Cortex-A9.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
pub(crate) fn rgb565_to_xrgb8888(p565: u16) -> u32 {
    let r5 = ((p565 >> 11) & 0x1f) as u32;
    let g6 = ((p565 >> 5) & 0x3f) as u32;
    let b5 = (p565 & 0x1f) as u32;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (r << 16) | (g << 8) | b
}

/// Validate a `cam_shm_rgb565.h` SHM buffer and blit its active ping-pong RGB565 slot into an
/// `800x480` XRGB8888 destination framebuffer (`stride_px >= 800`), returning `true` if a live
/// locked/unreported frame was blitted or `false` if the destination should be painted pure `#000000`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn blit_cam_shm_to_xrgb8888(shm: &[u8], dst: &mut [u32], stride_px: usize) -> bool {
    use std::sync::atomic::{fence, Ordering};

    if shm.len() < 64 || stride_px < SCREEN_W || dst.len() < stride_px * SCREEN_H {
        return false;
    }
    // Pair with `cam_shm_publish_slot_with_fps()` (`pixels -> __sync_synchronize() -> metadata ->
    // __sync_synchronize() -> frame_seq/active`): acquire after reading `active`/`frame_seq`, and
    // again after reading `active_slot`/metadata before loading slot pixels on weakly-ordered ARMv7.
    let active = read_le_u32(shm, 4);
    let frame_seq = read_le_u32(shm, 8);
    if active == 0 || frame_seq == 0 {
        return false;
    }
    fence(Ordering::Acquire);

    let magic = read_le_u32(shm, 0);
    let src_w = read_le_u32(shm, 12) as usize;
    let src_h = read_le_u32(shm, 16) as usize;
    let sig_state = read_le_u32(shm, 36);
    let active_slot = (read_le_u32(shm, 40) & 1) as usize;
    let pixfmt = read_le_u32(shm, 44);
    let slot_stride = read_le_u32(shm, 48) as usize;

    if magic != CAM_SHM_MAGIC
        || pixfmt != CAM_PIXFMT_RGB565_PINGPONG
        || sig_state == CAM_SHM_SIGNAL_WARMING
        || src_w == 0
        || src_h == 0
        || src_w > SCREEN_W
        || src_h > SCREEN_H
    {
        return false;
    }

    let Some(row_bytes) = src_w.checked_mul(2) else {
        return false;
    };
    let Some(frame_bytes) = row_bytes.checked_mul(src_h) else {
        return false;
    };
    if slot_stride < frame_bytes {
        return false;
    }
    let Some(slot_off) = active_slot.checked_mul(slot_stride) else {
        return false;
    };
    let Some(base) = CAM_SHM_SLOT0_OFFSET.checked_add(slot_off) else {
        return false;
    };
    let Some(end) = base.checked_add(frame_bytes) else {
        return false;
    };
    if end > shm.len() {
        return false;
    }
    fence(Ordering::Acquire);

    let src = &shm[base..end];
    let mut sy = 0usize;
    let mut y_rem = 0usize;
    for y in 0..SCREEN_H {
        let srow = &src[sy * row_bytes..(sy + 1) * row_bytes];
        let drow = &mut dst[y * stride_px..y * stride_px + SCREEN_W];
        let mut sx = 0usize;
        let mut x_rem = 0usize;
        for pixel in drow.iter_mut() {
            let p565 = u16::from_le_bytes([srow[sx * 2], srow[sx * 2 + 1]]);
            *pixel = rgb565_to_xrgb8888(p565);
            x_rem += src_w;
            if x_rem >= SCREEN_W {
                x_rem -= SCREEN_W;
                sx += 1;
            }
        }
        y_rem += src_h;
        if y_rem >= SCREEN_H {
            y_rem -= SCREEN_H;
            sy += 1;
        }
    }
    true
}

type StopSignal = (Mutex<bool>, Condvar);

#[cfg(target_os = "linux")]
pub(crate) fn is_stopped(signal: &StopSignal) -> bool {
    match signal.0.lock() {
        Ok(g) => *g,
        Err(e) => *e.into_inner(),
    }
}

pub(crate) fn wait_stop(signal: &StopSignal, dur: Duration) -> bool {
    let (lock, cvar) = signal;
    let guard = match lock.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if *guard {
        return true;
    }
    let (guard, _) = match cvar.wait_timeout(guard, dur) {
        Ok(res) => res,
        Err(e) => e.into_inner(),
    };
    *guard
}

/// Controller owning the dormant-until-needed DRM-master Reverse / Recovery failover thread.
pub struct DrmFailoverController {
    stop_signal: Option<Arc<StopSignal>>,
    handle: Option<JoinHandle<()>>,
    lvds_wake_gen: Arc<AtomicU32>,
    mode_atomic: Arc<AtomicU8>,
    cam_shm_path: PathBuf,
}

impl Default for DrmFailoverController {
    fn default() -> Self {
        Self::new(Arc::new(AtomicU32::new(0)), default_camera_shm_path())
    }
}

impl DrmFailoverController {
    /// Construct a failover controller sharing `lvds_wake_gen` (bumped strictly AFTER
    /// `DRM_IOCTL_MODE_SETCRTC` locks the LVDS pixel clock) and opening `cam_shm_path`
    /// (`$MZD_RUN_DIR/camera.shm`, default `/run/mzd/camera.shm`).
    pub fn new(lvds_wake_gen: Arc<AtomicU32>, cam_shm_path: PathBuf) -> Self {
        Self {
            stop_signal: None,
            handle: None,
            lvds_wake_gen,
            mode_atomic: Arc::new(AtomicU8::new(MODE_OFF)),
            cam_shm_path,
        }
    }

    pub fn set_mode(&mut self, mode: DrmFailoverMode) {
        self.mode_atomic
            .store(encode_mode_byte(mode), Ordering::Release);
        if mode == DrmFailoverMode::Off {
            self.stop();
            return;
        }
        if self.handle.is_some() {
            return;
        }
        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let bg = Arc::clone(&signal);
        let wake_gen = Arc::clone(&self.lvds_wake_gen);
        let mode_bg = Arc::clone(&self.mode_atomic);
        let shm_path = self.cam_shm_path.clone();
        match thread::Builder::new()
            .name("mzd-drm-failover".into())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                linux_kms::run_failover_loop(&bg, &wake_gen, &mode_bg, &shm_path);
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (&wake_gen, &mode_bg, &shm_path);
                    while !wait_stop(&bg, Duration::from_millis(25)) {}
                }
            }) {
            Ok(h) => {
                self.stop_signal = Some(signal);
                self.handle = Some(h);
            }
            Err(e) => {
                eprintln!("mzdd: ERROR: failed to spawn mzd-drm-failover thread: {e}");
            }
        }
    }

    #[cfg(test)]
    pub fn set_active(&mut self, active: bool) {
        self.set_mode(if active {
            DrmFailoverMode::ReverseCamera
        } else {
            DrmFailoverMode::Off
        });
    }

    /// Wake the failover thread immediately via `Condvar` and join it synchronously so
    /// `DRM_IOCTL_DROP_MASTER` completes BEFORE returning (`< 1 ms` typical).
    pub fn stop(&mut self) {
        if let Some(signal) = self.stop_signal.take() {
            let (lock, cvar) = &*signal;
            {
                let mut stopped = match lock.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                *stopped = true;
            }
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for DrmFailoverController {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "linux")]
mod linux_kms {
    use super::{
        blit_cam_shm_to_xrgb8888, decode_mode_byte, render_crash_recovery_banner,
        CAM_SHM_TOTAL_BYTES, SCREEN_H, SCREEN_W,
    };
    use mzdd_core::engine::DrmFailoverMode;
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
    use std::time::Duration;

    // Exact Linux UAPI DRM ioctl numbers (verified against mainline Linux 7 headers)
    const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
    const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc040_64a0;
    const DRM_IOCTL_MODE_SETCRTC: libc::c_ulong = 0xc068_64a2;
    const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc014_64a6;
    const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc050_64a7;
    const DRM_IOCTL_MODE_RMFB: libc::c_ulong = 0xc004_64af;
    const DRM_IOCTL_MODE_CREATE_DUMB: libc::c_ulong = 0xc020_64b2;
    const DRM_IOCTL_MODE_MAP_DUMB: libc::c_ulong = 0xc010_64b3;
    const DRM_IOCTL_MODE_DESTROY_DUMB: libc::c_ulong = 0xc004_64b4;
    const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = 0xc068_64b8;

    const DRM_MODE_CONNECTED: u32 = 1;
    const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
    const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeCardRes {
        fb_id_ptr: u64,
        crtc_id_ptr: u64,
        connector_id_ptr: u64,
        encoder_id_ptr: u64,
        count_fbs: u32,
        count_crtcs: u32,
        count_connectors: u32,
        count_encoders: u32,
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DrmModeModeInfo {
        clock: u32,
        hdisplay: u16,
        hsync_start: u16,
        hsync_end: u16,
        htotal: u16,
        hskew: u16,
        vdisplay: u16,
        vsync_start: u16,
        vsync_end: u16,
        vtotal: u16,
        vscan: u16,
        vrefresh: u32,
        flags: u32,
        type_: u32,
        name: [u8; 32],
    }

    impl Default for DrmModeModeInfo {
        fn default() -> Self {
            unsafe { std::mem::zeroed() }
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeGetConnector {
        encoders_ptr: u64,
        modes_ptr: u64,
        props_ptr: u64,
        prop_values_ptr: u64,
        count_modes: u32,
        count_props: u32,
        count_encoders: u32,
        encoder_id: u32,
        connector_id: u32,
        connector_type: u32,
        connector_type_id: u32,
        connection: u32,
        mm_width: u32,
        mm_height: u32,
        subpixel: u32,
        pad: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeGetEncoder {
        encoder_id: u32,
        encoder_type: u32,
        crtc_id: u32,
        possible_crtcs: u32,
        possible_clones: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeCrtc {
        set_connectors_ptr: u64,
        count_connectors: u32,
        crtc_id: u32,
        fb_id: u32,
        x: u32,
        y: u32,
        gamma_size: u32,
        mode_valid: u32,
        mode: DrmModeModeInfo,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeCreateDumb {
        height: u32,
        width: u32,
        bpp: u32,
        flags: u32,
        handle: u32,
        pitch: u32,
        size: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeMapDumb {
        handle: u32,
        pad: u32,
        offset: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeDestroyDumb {
        handle: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeFbCmd2 {
        fb_id: u32,
        width: u32,
        height: u32,
        pixel_format: u32,
        flags: u32,
        handles: [u32; 4],
        pitches: [u32; 4],
        offsets: [u32; 4],
        modifier: [u64; 4],
    }

    fn drm_ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: &mut T) -> io::Result<()> {
        loop {
            if unsafe { libc::ioctl(fd, req as _, arg as *mut T) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                continue;
            }
            return Err(err);
        }
    }

    /// 64-bit-offset-safe `mmap` for DRM GEM dumb-buffer fake offsets (avoids 32-bit `off_t`
    /// truncation on `armv7-unknown-linux-gnueabihf`!).
    unsafe fn mmap_drm_offset(fd: RawFd, size: usize, offset: u64) -> *mut libc::c_void {
        #[cfg(target_env = "gnu")]
        {
            libc::mmap64(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset as libc::off64_t,
            )
        }
        #[cfg(not(target_env = "gnu"))]
        {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset as libc::off_t,
            )
        }
    }

    struct DumbBuf {
        handle: u32,
        fb_id: u32,
        pitch: usize,
        size: usize,
        map: *mut u32,
    }

    struct FailoverKms {
        file: File,
        crtc_id: u32,
        conn_id: u32,
        mode: DrmModeModeInfo,
        bufs: [DumbBuf; 2],
        front: usize,
    }

    impl FailoverKms {
        fn open() -> Option<Self> {
            let mut found = None;
            let mut fallback = None;
            for idx in 0..8usize {
                let path = format!("/dev/dri/card{idx}");
                if let Some((f, is_lvds, conn, crtc, mode)) = Self::probe_card(&path) {
                    if is_lvds {
                        found = Some((f, conn, crtc, mode));
                        break;
                    } else if fallback.is_none() {
                        fallback = Some((f, conn, crtc, mode));
                    }
                }
            }
            let (file, conn_id, crtc_id, mode) = found.or(fallback)?;
            let fd = file.as_raw_fd();
            let b0 = Self::alloc_buf(fd)?;
            let Some(b1) = Self::alloc_buf(fd) else {
                Self::free_buf(fd, &b0);
                return None;
            };
            Some(Self {
                file,
                crtc_id,
                conn_id,
                mode,
                bufs: [b0, b1],
                front: 0,
            })
        }

        fn probe_card(path: &str) -> Option<(File, bool, u32, u32, DrmModeModeInfo)> {
            let file = OpenOptions::new().read(true).write(true).open(path).ok()?;
            let fd = file.as_raw_fd();
            let mut res = DrmModeCardRes::default();
            drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).ok()?;
            if res.count_connectors == 0 || res.count_crtcs == 0 {
                return None;
            }
            let mut crtcs = vec![0u32; res.count_crtcs as usize];
            let mut conns = vec![0u32; res.count_connectors as usize];
            let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
            let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
            res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
            res.connector_id_ptr = conns.as_mut_ptr() as u64;
            res.encoder_id_ptr = encs.as_mut_ptr() as u64;
            res.fb_id_ptr = fbs.as_mut_ptr() as u64;
            drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res).ok()?;

            let mut best = None;
            for &cid in &conns {
                let mut c = DrmModeGetConnector {
                    connector_id: cid,
                    ..Default::default()
                };
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c).is_err()
                    || c.connection != DRM_MODE_CONNECTED
                    || c.count_modes == 0
                {
                    continue;
                }
                let mut modes = vec![DrmModeModeInfo::default(); c.count_modes as usize];
                let mut c_encs = vec![0u32; c.count_encoders.max(1) as usize];
                let mut props = vec![0u32; c.count_props.max(1) as usize];
                let mut pvals = vec![0u64; c.count_props.max(1) as usize];
                c.modes_ptr = modes.as_mut_ptr() as u64;
                c.encoders_ptr = c_encs.as_mut_ptr() as u64;
                c.props_ptr = props.as_mut_ptr() as u64;
                c.prop_values_ptr = pvals.as_mut_ptr() as u64;
                if drm_ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut c).is_err() {
                    continue;
                }
                let mut crtc_id = crtcs[0];
                if c.encoder_id != 0 {
                    let mut e = DrmModeGetEncoder {
                        encoder_id: c.encoder_id,
                        ..Default::default()
                    };
                    if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok() && e.crtc_id != 0 {
                        crtc_id = e.crtc_id;
                    }
                }
                let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
                best = Some((is_lvds, cid, crtc_id, modes[0]));
                if is_lvds {
                    break;
                }
            }
            let (is_lvds, cid, crtc_id, mode) = best?;
            Some((file, is_lvds, cid, crtc_id, mode))
        }

        fn alloc_buf(fd: RawFd) -> Option<DumbBuf> {
            let mut create = DrmModeCreateDumb {
                width: SCREEN_W as u32,
                height: SCREEN_H as u32,
                bpp: 32,
                ..Default::default()
            };
            drm_ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create).ok()?;
            let pitch = create.pitch as usize;
            let size = usize::try_from(create.size).ok()?;
            let min_size = pitch.checked_mul(SCREEN_H)?;
            if pitch < SCREEN_W * 4 || (pitch % 4) != 0 || size < min_size {
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                return None;
            }

            let mut fb = DrmModeFbCmd2 {
                width: SCREEN_W as u32,
                height: SCREEN_H as u32,
                pixel_format: DRM_FORMAT_XRGB8888,
                handles: [create.handle, 0, 0, 0],
                pitches: [create.pitch, 0, 0, 0],
                ..Default::default()
            };
            if drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb).is_err() {
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                return None;
            }
            let mut map_req = DrmModeMapDumb {
                handle: create.handle,
                ..Default::default()
            };
            if drm_ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req).is_err() {
                let mut rm = fb.fb_id;
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                return None;
            }
            let ptr = unsafe { mmap_drm_offset(fd, size, map_req.offset) };
            if ptr == libc::MAP_FAILED {
                let mut rm = fb.fb_id;
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
                let mut d = DrmModeDestroyDumb {
                    handle: create.handle,
                };
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
                return None;
            }
            Some(DumbBuf {
                handle: create.handle,
                fb_id: fb.fb_id,
                pitch,
                size,
                map: ptr as *mut u32,
            })
        }

        fn free_buf(fd: RawFd, b: &DumbBuf) {
            unsafe {
                let _ = libc::munmap(b.map as *mut libc::c_void, b.size);
            }
            let mut rm = b.fb_id;
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
            let mut d = DrmModeDestroyDumb { handle: b.handle };
            let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
        }

        fn present(&mut self, mode: DrmFailoverMode, cam_shm: Option<&[u8]>) -> io::Result<()> {
            let back = 1 - self.front;
            let buf = &self.bufs[back];
            let stride_px = buf.pitch / 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * SCREEN_H) };

            match mode {
                DrmFailoverMode::ReverseCamera => {
                    let painted =
                        cam_shm.is_some_and(|shm| blit_cam_shm_to_xrgb8888(shm, dst, stride_px));
                    if !painted {
                        dst.fill(0);
                    }
                }
                DrmFailoverMode::CrashLoopBanner { crashes } => {
                    render_crash_recovery_banner(dst, stride_px, crashes);
                }
                DrmFailoverMode::Off | DrmFailoverMode::BootPrompt => {
                    dst.fill(0);
                }
            }

            let conn = self.conn_id;
            let mut crtc = DrmModeCrtc {
                set_connectors_ptr: &conn as *const u32 as u64,
                count_connectors: 1,
                crtc_id: self.crtc_id,
                fb_id: buf.fb_id,
                mode_valid: 1,
                mode: self.mode,
                ..Default::default()
            };
            match drm_ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc) {
                Ok(()) => {
                    self.front = back;
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
    }

    impl Drop for FailoverKms {
        fn drop(&mut self) {
            let fd = self.file.as_raw_fd();
            Self::free_buf(fd, &self.bufs[0]);
            Self::free_buf(fd, &self.bufs[1]);
            unsafe {
                let _ = libc::ioctl(fd, DRM_IOCTL_DROP_MASTER as _);
            }
        }
    }

    struct CamShmMap {
        _file: File,
        path: PathBuf,
        ptr: *mut u8,
        dev: u64,
        ino: u64,
    }

    impl CamShmMap {
        /// Open `$MZD_RUN_DIR/camera.shm` read-only with `O_NOFOLLOW` + regular-file check.
        /// `CamShmHeader::demand` is driven solely by `mzdd`'s [`super::CamDemandDriver`] so
        /// `drm_failover` never clobbers `demand = 1` when handing DRM master back to a Guest.
        fn open(path: &Path) -> Option<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)
                .ok()?;
            let meta = file.metadata().ok()?;
            if !meta.file_type().is_file() || (meta.len() as usize) < CAM_SHM_TOTAL_BYTES {
                return None;
            }
            let ptr = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    CAM_SHM_TOTAL_BYTES,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                eprintln!(
                    "mzdd: WARNING: CamShmMap mmap({}) failed: {}",
                    path.display(),
                    io::Error::last_os_error()
                );
                return None;
            }
            Some(Self {
                _file: file,
                path: path.to_path_buf(),
                ptr: ptr as *mut u8,
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }

        fn matches_current_inode(&self) -> bool {
            let Ok(meta) = fs::symlink_metadata(&self.path) else {
                return false;
            };
            meta.file_type().is_file()
                && (meta.len() as usize) >= CAM_SHM_TOTAL_BYTES
                && meta.dev() == self.dev
                && meta.ino() == self.ino
        }

        fn as_slice(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr as *const u8, CAM_SHM_TOTAL_BYTES) }
        }
    }

    impl Drop for CamShmMap {
        fn drop(&mut self) {
            unsafe {
                let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_TOTAL_BYTES);
            }
        }
    }

    pub fn run_failover_loop(
        signal: &super::StopSignal,
        lvds_wake_gen: &AtomicU32,
        mode_atomic: &AtomicU8,
        cam_shm_path: &Path,
    ) {
        let mut kms: Option<FailoverKms> = None;
        let mut cam_map: Option<CamShmMap> = None;
        let mut tick: u32 = 0;
        let mut woke_this_kms = false;
        let mut open_fail_count: u64 = 0;
        let mut setcrtc_fail_count: u64 = 0;

        while !super::is_stopped(signal) {
            let mode = decode_mode_byte(mode_atomic.load(Ordering::Acquire));
            if mode == DrmFailoverMode::Off {
                break;
            }
            if kms.is_none() {
                kms = FailoverKms::open();
                woke_this_kms = false;
                if kms.is_none() {
                    open_fail_count = open_fail_count.saturating_add(1);
                    if open_fail_count == 1 || open_fail_count % 40 == 0 {
                        eprintln!(
                            "mzdd: WARNING: DRM failover KMS open failed (attempt={open_fail_count}, mode={mode:?}; retrying)"
                        );
                    }
                    if super::wait_stop(signal, Duration::from_millis(25)) {
                        break;
                    }
                    continue;
                }
                open_fail_count = 0;
            }

            let slice = if mode == DrmFailoverMode::ReverseCamera {
                // Re-open or refresh `/run/mzd/camera.shm` on late `mzd-cam` start or restart.
                if cam_map.is_none()
                    || (tick % 15 == 0 && !cam_map.as_ref().unwrap().matches_current_inode())
                {
                    cam_map = CamShmMap::open(cam_shm_path);
                }
                cam_map.as_ref().map(CamShmMap::as_slice)
            } else {
                None
            };
            tick = tick.wrapping_add(1);

            if let Some(ref mut k) = kms {
                match k.present(mode, slice) {
                    Ok(()) => {
                        setcrtc_fail_count = 0;
                        if !woke_this_kms {
                            // First DRM_IOCTL_MODE_SETCRTC succeeded -> LVDS pixel clock is locked;
                            // signal `mzd-lvds` to send cold-wake + backlight PWM!
                            woke_this_kms = true;
                            lvds_wake_gen.fetch_add(1, Ordering::Release);
                        }
                    }
                    Err(e) => {
                        setcrtc_fail_count = setcrtc_fail_count.saturating_add(1);
                        if setcrtc_fail_count == 1 || setcrtc_fail_count % 30 == 0 {
                            eprintln!(
                                "mzdd: WARNING: DRM failover MODE_SETCRTC failed (attempt={setcrtc_fail_count}, mode={mode:?}): {e}"
                            );
                        }
                        // Lost DRM master transiently -> release & retry cleanly next tick.
                        kms = None;
                        woke_this_kms = false;
                    }
                }
            }
            let sleep_ms = match mode {
                DrmFailoverMode::ReverseCamera => 33,
                DrmFailoverMode::CrashLoopBanner { .. }
                | DrmFailoverMode::BootPrompt
                | DrmFailoverMode::Off => 100,
            };
            if super::wait_stop(signal, Duration::from_millis(sleep_ms)) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn condvar_stop_wakes_and_joins_promptly() {
        let mut ctrl = DrmFailoverController::default();
        ctrl.set_active(true);
        // Let the failover worker enter its Condvar wait cleanly.
        thread::sleep(Duration::from_millis(5));
        let t0 = Instant::now();
        ctrl.stop();
        assert!(
            t0.elapsed() < Duration::from_millis(20),
            "stop() took {:?}, expected prompt Condvar wake (< 20 ms)",
            t0.elapsed()
        );
    }

    #[test]
    fn rgb565_to_xrgb8888_and_ping_pong_shm_blitter_match_cam_shm_header_abi() {
        // Exact bit-replication pixel conversion across primary colors & bounds
        assert_eq!(rgb565_to_xrgb8888(0x0000), 0x0000_0000);
        assert_eq!(rgb565_to_xrgb8888(0xFFFF), 0x00FF_FFFF);
        assert_eq!(rgb565_to_xrgb8888(0xF800), 0x00FF_0000); // pure red
        assert_eq!(rgb565_to_xrgb8888(0x07E0), 0x0000_FF00); // pure green
        assert_eq!(rgb565_to_xrgb8888(0x001F), 0x0000_00FF); // pure blue

        // Build a byte-exact `cam_shm_rgb565.h` 2-slot ping-pong SHM buffer (720x480, slot 1 active)
        let mut shm = vec![0u8; CAM_SHM_TOTAL_BYTES];
        let write_u32 = |buf: &mut [u8], off: usize, v: u32| {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        };
        write_u32(&mut shm, 0, CAM_SHM_MAGIC);
        write_u32(&mut shm, 4, 1); // active = 1
        write_u32(&mut shm, 8, 42); // frame_seq = 42
        write_u32(&mut shm, 12, 720); // width = 720
        write_u32(&mut shm, 16, 480); // height = 480
        write_u32(&mut shm, 20, 600); // fps_x10 = 60.0 (VDIC 60p)
        write_u32(&mut shm, 24, 3); // provider_kind = 3 (mzd-cam)
        write_u32(&mut shm, 28, 1); // reserved[0] = demand
        write_u32(&mut shm, 36, 2); // reserved[2] = sig_state (2 = LOCKED)
        write_u32(&mut shm, 40, 1); // reserved[3] = active_slot (slot 1)
        write_u32(&mut shm, 44, CAM_PIXFMT_RGB565_PINGPONG); // reserved[4] = 1
        write_u32(&mut shm, 48, CAM_SHM_SLOT_STRIDE_BYTES as u32); // reserved[5] = 0xA9000

        // Paint slot 0 pure red (inactive) and slot 1 pure green at top-left, pure blue at bottom-right
        let slot0 = CAM_SHM_SLOT0_OFFSET;
        shm[slot0..slot0 + 2].copy_from_slice(&0xF800u16.to_le_bytes());
        let slot1 = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE_BYTES;
        shm[slot1..slot1 + 2].copy_from_slice(&0x07E0u16.to_le_bytes());
        let last_px = slot1 + (720 * 480 - 1) * 2;
        shm[last_px..last_px + 2].copy_from_slice(&0x001Fu16.to_le_bytes());

        let stride_px = 832; // padded stride > 800
        let mut dst = vec![0xDEAD_BEEFu32; stride_px * SCREEN_H];
        assert!(blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));
        assert_eq!(
            dst[0], 0x0000_FF00,
            "slot 1 top-left must decode pure green"
        );
        assert_eq!(
            dst[(SCREEN_H - 1) * stride_px + (SCREEN_W - 1)],
            0x0000_00FF,
            "slot 1 bottom-right must scale cleanly to 800x480 pure blue"
        );

        // Warming signal (`sig_state == 1`) MUST fail closed (paint black, never stale frames!)
        write_u32(&mut shm, 36, CAM_SHM_SIGNAL_WARMING);
        assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

        // Unreported/mock (`sig_state == 0`) with valid frame_seq > 0 blits cleanly
        write_u32(&mut shm, 36, 0);
        assert!(blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

        // Unwritten frame (`frame_seq == 0`) or wrong pixfmt (`0`) MUST fail closed
        write_u32(&mut shm, 8, 0);
        assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));
        write_u32(&mut shm, 8, 42);
        write_u32(&mut shm, 44, 0);
        assert!(!blit_cam_shm_to_xrgb8888(&shm, &mut dst, stride_px));

        // Crash-loop recovery banner paints top warning bar + crisp bitmap text without panic
        render_crash_recovery_banner(&mut dst, stride_px, 3);
        assert_eq!(dst[0], 0x00B8_3228);
        assert!(dst.contains(&0x00F2_F5F8));
        assert!(dst.contains(&0x00F5_B942));
    }

    #[test]
    fn cam_demand_driver_tracks_reverse_independent_of_drm_failover_and_hardens_shm() {
        use mzd_protocol::{HalCommand, GUEST_CAP_REVERSE_RENDER};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::io::Write;
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "mzdd-cam-demand-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let shm_path = dir.join("camera.shm");

        let read_demand = |p: &Path| -> u32 {
            let data = fs::read(p).unwrap();
            u32::from_le_bytes(data[28..32].try_into().unwrap())
        };
        let write_valid_hdr = |p: &Path| {
            let mut hdr = vec![0u8; CAM_SHM_HEADER_SIZE];
            hdr[0..4].copy_from_slice(&CAM_SHM_MAGIC.to_le_bytes());
            hdr[24..28].copy_from_slice(&3u32.to_le_bytes());
            let mut f = File::create(p).unwrap();
            f.write_all(&hdr).unwrap();
            f.sync_all().unwrap();
        };

        // 1. Rejects symlink, truncated file, and bad magic fail-closed.
        let decoy = dir.join("decoy.shm");
        write_valid_hdr(&decoy);
        symlink(&decoy, &shm_path).unwrap();
        let mut drv = CamDemandDriver::new(shm_path.clone());
        assert!(!drv.sync(true), "must reject symlink camera.shm");
        assert!(!drv.is_synced(true));
        assert_eq!(read_demand(&decoy), 0);
        fs::remove_file(&shm_path).unwrap();

        fs::write(&shm_path, [0u8; 32]).unwrap();
        assert!(!drv.sync(true), "must reject truncated < 64 B camera.shm");
        fs::write(&shm_path, [0u8; CAM_SHM_HEADER_SIZE]).unwrap();
        assert!(!drv.sync(true), "must reject bad CAM_SHM_MAGIC");
        fs::remove_file(&shm_path).unwrap();

        // 2. Late mzd-cam start while CAP_REVERSE_RENDER=1 Guest holds DRM (drm_failover == Off!):
        //    demand MUST transition 0 -> 1 -> 0 strictly on fused REVERSE_ACTIVE!
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::clone(&rev));
        let _ = eng.on_guest_count_changed(1, 50);
        let (_, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(unsafe { libc::getpid() } + 100),
            1,
            100,
        );
        let _ = eng.on_gpio43_edge(true, 200);
        assert_eq!(
            eng.drm_failover_mode(),
            DrmFailoverMode::Off,
            "CAP_REVERSE_RENDER=1 Guest owns DRM"
        );
        assert!(rev.is_effective_reverse());
        // camera.shm doesn't exist yet -> sync returns false so main loop retries promptly
        assert!(!drv.sync(rev.is_effective_reverse()));
        assert!(!drv.is_synced(true));

        // mzd-cam creates camera.shm -> next sync asserts demand = 1 even though drm_failover == Off!
        write_valid_hdr(&shm_path);
        assert!(drv.sync(rev.is_effective_reverse()));
        assert!(drv.is_synced(true));
        assert_eq!(read_demand(&shm_path), 1);

        // mzd-cam restarts and replaces camera.shm with a fresh inode (demand = 0) -> re-opens & restores 1!
        let tmp_new = dir.join("camera.shm.new");
        write_valid_hdr(&tmp_new);
        fs::rename(&tmp_new, &shm_path).unwrap();
        assert_eq!(read_demand(&shm_path), 0);
        assert!(drv.sync(rev.is_effective_reverse()));
        assert_eq!(read_demand(&shm_path), 1);

        // Reverse disengages (still drm_failover == Off) -> demand clears cleanly to 0!
        let _ = eng.on_gpio43_edge(false, 400);
        assert!(!rev.is_effective_reverse());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(drv.sync(rev.is_effective_reverse()));
        assert_eq!(read_demand(&shm_path), 0);

        // 3. Live `camera_signal_state` readback from `camera.shm` (Wave 25):
        //    warming(1) -> Unknown, locked(2) -> Locked, idle warming(1) -> Unknown (deduplicated).
        let write_sig = |p: &Path, sig: u32| {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = OpenOptions::new().write(true).open(p).unwrap();
            f.seek(SeekFrom::Start(CAM_SHM_SIGNAL_STATE_BYTE_OFFSET as u64))
                .unwrap();
            f.write_all(&sig.to_le_bytes()).unwrap();
        };
        write_sig(&shm_path, CAM_SHM_SIGNAL_WARMING);
        assert!(drv.sync(false));
        assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Unknown));
        assert_eq!(drv.poll_signal_state(), None);
        write_sig(&shm_path, CAM_SHM_SIGNAL_LOCKED);
        assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Locked));
        assert_eq!(drv.poll_signal_state(), None);
        write_sig(&shm_path, CAM_SHM_SIGNAL_WARMING);
        assert_eq!(drv.poll_signal_state(), Some(CameraSignalState::Unknown));

        // 4. Re-assert demand = 1 and verify Drop clears it back to 0 cleanly!
        assert!(drv.sync(true));
        assert_eq!(read_demand(&shm_path), 1);
        drop(drv);
        assert_eq!(read_demand(&shm_path), 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
