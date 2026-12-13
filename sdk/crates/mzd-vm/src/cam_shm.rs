// SPDX-License-Identifier: GPL-3.0-or-later
//! Simulated `/run/mzd/camera.shm` 2-slot ping-pong `RGB565` publisher for `mzd-vm`.
//!
//! Implements the exact frozen Layer-1 `mzd-cam` shared-memory ABI (`struct mzd_cam_shm_hdr` /
//! [`CamShmHeader`] in `mzd_protocol::dmabuf` and `bsp/daemons/mzd-cam/cam_shm_rgb565.h`):
//! - `[0 .. 64)`: 64-byte `"GLPR"` header (`0x474C5052`), `provider_kind = 3`, `pixel_format = 1`
//! - `[4096 .. 696320)`: Slot 0 (`720×480` RGB565 little-endian = `691,200 B`, stride `692,224 B`)
//! - `[696320 .. 1388544)`: Slot 1 (`720×480` RGB565 little-endian = `691,200 B`, stride `692,224 B`)
//! - Total size: `1,388,544 B` (`0x153000`), permissions `0640` (owned by `mzd-vm`, read-only to Guests).

use mzd_protocol::{
    CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC, CAM_SHM_PROVIDER_MZD_CAM,
    CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT_STRIDE_BYTES,
    CAM_SHM_SLOT0_OFFSET, CAM_SHM_TOTAL_BYTES, CamShmHeader,
};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::offset_of;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering, fence};

/// Native NTSC simulated camera width matching `mzd-cam`'s `CAM_SHM_FALLBACK_W`
/// (`720 × 480 × 2 = 691,200 B <= CAM_SHM_SLOT_STRIDE_BYTES = 692,224 B`).
pub const CAM_SHM_SIM_W: u32 = 720;
/// Native NTSC simulated camera height matching `mzd-cam`'s `CAM_SHM_FALLBACK_H`.
pub const CAM_SHM_SIM_H: u32 = 480;
/// Nominal simulated NTSC Backup Camera cadence (`30.0 fps`, tenths of fps).
pub const CAM_SHM_SIM_FPS_X10: u32 = 300;
/// Exact byte length of one `720×480` little-endian `RGB565` frame (`691,200 B`).
pub const CAM_SHM_SIM_FRAME_BYTES: usize = (CAM_SHM_SIM_W as usize) * (CAM_SHM_SIM_H as usize) * 2;

const W_MAGIC: usize = 0;
const W_ACTIVE: usize = 1;
const W_FRAME_SEQ: usize = 2;
const W_WIDTH: usize = 3;
const W_HEIGHT: usize = 4;
const W_FPS_X10: usize = 5;
const W_PROVIDER_KIND: usize = 6;
const W_DEMAND: usize = 7;
const W_DIRECT_FB: usize = 8;
const W_CAMERA_SIGNAL_STATE: usize = 9;
const W_ACTIVE_SLOT: usize = 10;
const W_PIXEL_FORMAT: usize = 11;
const W_SLOT_STRIDE_BYTES: usize = 12;

// Compile-time ABI proof pinning every header word index to `mzd_protocol::CamShmHeader`.
const _: () = {
    assert!(CAM_SHM_HEADER_SIZE == 64);
    assert!(CAM_SHM_SIM_FRAME_BYTES == 691_200);
    assert!(CAM_SHM_SIM_FRAME_BYTES <= CAM_SHM_SLOT_STRIDE_BYTES);
    assert!(offset_of!(CamShmHeader, magic) == W_MAGIC * 4);
    assert!(offset_of!(CamShmHeader, active) == W_ACTIVE * 4);
    assert!(offset_of!(CamShmHeader, frame_seq) == W_FRAME_SEQ * 4);
    assert!(offset_of!(CamShmHeader, width) == W_WIDTH * 4);
    assert!(offset_of!(CamShmHeader, height) == W_HEIGHT * 4);
    assert!(offset_of!(CamShmHeader, fps_x10) == W_FPS_X10 * 4);
    assert!(offset_of!(CamShmHeader, provider_kind) == W_PROVIDER_KIND * 4);
    assert!(offset_of!(CamShmHeader, demand) == W_DEMAND * 4);
    assert!(offset_of!(CamShmHeader, direct_fb) == W_DIRECT_FB * 4);
    assert!(offset_of!(CamShmHeader, camera_signal_state) == W_CAMERA_SIGNAL_STATE * 4);
    assert!(offset_of!(CamShmHeader, active_slot) == W_ACTIVE_SLOT * 4);
    assert!(offset_of!(CamShmHeader, pixel_format) == W_PIXEL_FORMAT * 4);
    assert!(offset_of!(CamShmHeader, slot_stride_bytes) == W_SLOT_STRIDE_BYTES * 4);
};

/// Pack a `0x00RRGGBB` XRGB8888 pixel into native `RGB565` (`R5:G6:B5`), matching
/// `cam_pack_rgb565()` in `bsp/daemons/mzd-cam/cam_shm_rgb565.h`.
#[inline]
pub const fn xrgb8888_to_rgb565(px: u32) -> u16 {
    let r = (px >> 16) & 0xFF;
    let g = (px >> 8) & 0xFF;
    let b = px & 0xFF;
    (((r >> 3) << 11) | ((g >> 2) << 5) | (b >> 3)) as u16
}

/// Convert an `XRGB8888` framebuffer into packed little-endian `RGB565` bytes.
pub fn encode_xrgb_to_rgb565_le(src_xrgb: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src_xrgb.len() * 2);
    for &px in src_xrgb {
        out.extend_from_slice(&xrgb8888_to_rgb565(px).to_le_bytes());
    }
    out
}

/// Layer-1 simulated `mzd-cam` shared-memory host owning `<run_dir>/camera.shm`.
pub struct CameraShmPublisher {
    ptr: *mut u8,
    _file: File,
    seq: u32,
    next_slot: u32,
}

// SAFETY: `CameraShmPublisher` exclusively owns its page-aligned `MAP_SHARED` mapping and is
// driven from the single `SimServerHandle` background thread (and cleaned up on `Drop`).
unsafe impl Send for CameraShmPublisher {}

impl CameraShmPublisher {
    /// Create and initialize `<run_dir>/camera.shm` (`O_NOFOLLOW | O_CLOEXEC`, `0640`,
    /// `1,388,544 B`, zeroed ping-pong slots, canonical `GLPR` header).
    pub fn create(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o640)
            .open(path)?;
        // SAFETY: `file.as_raw_fd()` is a valid open descriptor owned by `file`.
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o640) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.set_len(CAM_SHM_TOTAL_BYTES as u64)?;
        // SAFETY: `file` is sized to `CAM_SHM_TOTAL_BYTES` and mapped `PROT_READ | PROT_WRITE`.
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                CAM_SHM_TOTAL_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `mapped` points to `CAM_SHM_TOTAL_BYTES` writable, page-aligned bytes.
        unsafe {
            ptr::write_bytes(mapped as *mut u8, 0, CAM_SHM_TOTAL_BYTES);
        }
        let host = Self {
            ptr: mapped as *mut u8,
            _file: file,
            seq: 0,
            next_slot: 0,
        };
        let words = host.header_words();
        words[W_MAGIC].store(CAM_SHM_MAGIC, Ordering::Relaxed);
        words[W_ACTIVE].store(0, Ordering::Relaxed);
        words[W_FRAME_SEQ].store(0, Ordering::Relaxed);
        words[W_WIDTH].store(CAM_SHM_SIM_W, Ordering::Relaxed);
        words[W_HEIGHT].store(CAM_SHM_SIM_H, Ordering::Relaxed);
        words[W_FPS_X10].store(CAM_SHM_SIM_FPS_X10, Ordering::Relaxed);
        words[W_PROVIDER_KIND].store(CAM_SHM_PROVIDER_MZD_CAM, Ordering::Relaxed);
        words[W_DEMAND].store(0, Ordering::Relaxed);
        words[W_DIRECT_FB].store(0, Ordering::Relaxed);
        words[W_CAMERA_SIGNAL_STATE].store(CAM_SHM_SIGNAL_UNKNOWN, Ordering::Relaxed);
        words[W_ACTIVE_SLOT].store(0, Ordering::Relaxed);
        words[W_PIXEL_FORMAT].store(CAM_PIXFMT_RGB565_PINGPONG, Ordering::Relaxed);
        words[W_SLOT_STRIDE_BYTES].store(CAM_SHM_SLOT_STRIDE_BYTES as u32, Ordering::Relaxed);
        fence(Ordering::Release);

        Ok(host)
    }

    #[inline]
    fn header_words(&self) -> &[AtomicU32; 16] {
        // SAFETY: `self.ptr` is page-aligned (`>= 4096`) and valid for `CAM_SHM_TOTAL_BYTES >= 64`.
        unsafe { &*(self.ptr as *const [AtomicU32; 16]) }
    }

    /// Read current `CamShmHeader::demand` flag (`!= 0` while consumer/failover requires frames).
    #[inline]
    pub fn demand(&self) -> u32 {
        self.header_words()[W_DEMAND].load(Ordering::Acquire)
    }

    /// Drive `CamShmHeader::demand` (mirrors `mzdd`'s `CamDemandDriver` on Reverse transitions).
    #[inline]
    pub fn set_demand(&self, demanded: bool) {
        self.header_words()[W_DEMAND].store(u32::from(demanded), Ordering::Release);
    }

    /// Publish one packed little-endian `RGB565` frame into the inactive ping-pong slot and
    /// atomically advance `frame_seq` + `active = 1` using the exact `cam_shm_publish_slot_with_fps`
    /// barrier order (`pixels -> Release -> metadata -> Release -> frame_seq/active -> Release`).
    pub fn publish_rgb565_frame(
        &mut self,
        rgb565_le: &[u8],
        width: u32,
        height: u32,
        fps_x10: u32,
        signal_state: u32,
    ) -> u32 {
        let expected_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(2);
        debug_assert_eq!(rgb565_le.len(), expected_bytes);
        debug_assert!(expected_bytes <= CAM_SHM_SLOT_STRIDE_BYTES);
        if rgb565_le.len() != expected_bytes || expected_bytes > CAM_SHM_SLOT_STRIDE_BYTES {
            return self.seq;
        }

        let slot = self.next_slot & 1;
        let slot_off = CAM_SHM_SLOT0_OFFSET + (slot as usize) * CAM_SHM_SLOT_STRIDE_BYTES;
        // SAFETY: `slot` is `0` or `1`, `expected_bytes <= CAM_SHM_SLOT_STRIDE_BYTES`, so
        // `slot_off + expected_bytes <= CAM_SHM_TOTAL_BYTES`, and `slot` is the inactive buffer.
        unsafe {
            ptr::copy_nonoverlapping(rgb565_le.as_ptr(), self.ptr.add(slot_off), expected_bytes);
        }

        let next_seq = self.seq.wrapping_add(1).max(1);
        fence(Ordering::Release);
        {
            let words = self.header_words();
            words[W_MAGIC].store(CAM_SHM_MAGIC, Ordering::Relaxed);
            words[W_WIDTH].store(width, Ordering::Relaxed);
            words[W_HEIGHT].store(height, Ordering::Relaxed);
            words[W_FPS_X10].store(
                if fps_x10 > 0 {
                    fps_x10
                } else {
                    CAM_SHM_SIM_FPS_X10
                },
                Ordering::Relaxed,
            );
            words[W_PROVIDER_KIND].store(CAM_SHM_PROVIDER_MZD_CAM, Ordering::Relaxed);
            words[W_CAMERA_SIGNAL_STATE].store(signal_state, Ordering::Relaxed);
            words[W_ACTIVE_SLOT].store(slot, Ordering::Relaxed);
            words[W_PIXEL_FORMAT].store(CAM_PIXFMT_RGB565_PINGPONG, Ordering::Relaxed);
            words[W_SLOT_STRIDE_BYTES].store(CAM_SHM_SLOT_STRIDE_BYTES as u32, Ordering::Relaxed);
            fence(Ordering::Release);

            words[W_FRAME_SEQ].store(next_seq, Ordering::Release);
            words[W_ACTIVE].store(1, Ordering::Release);
            fence(Ordering::Release);
        }

        self.seq = next_seq;
        self.next_slot = 1 - slot;
        self.seq
    }

    /// Reflect camera signal loss (`NoSignal`): mark SHM inactive and signal unlocked (`1`)
    /// without advancing `frame_seq`, matching `mzd-cam` so consumers never render stale frames.
    pub fn set_no_signal(&self) {
        let words = self.header_words();
        words[W_CAMERA_SIGNAL_STATE].store(CAM_SHM_SIGNAL_WARMING, Ordering::Release);
        words[W_ACTIVE].store(0, Ordering::Release);
        fence(Ordering::Release);
    }

    /// Mark camera SHM idle when neither Reverse nor external `demand` is active.
    pub fn set_idle(&self, signal_state: u32) {
        let words = self.header_words();
        words[W_ACTIVE].store(0, Ordering::Release);
        words[W_CAMERA_SIGNAL_STATE].store(signal_state, Ordering::Release);
        fence(Ordering::Release);
    }

    /// Read a snapshot of the 64-byte [`CamShmHeader`] (useful for unit tests and diagnostics).
    pub fn read_header(&self) -> CamShmHeader {
        let w = self.header_words();
        fence(Ordering::Acquire);
        CamShmHeader {
            magic: w[W_MAGIC].load(Ordering::Relaxed),
            active: w[W_ACTIVE].load(Ordering::Relaxed),
            frame_seq: w[W_FRAME_SEQ].load(Ordering::Relaxed),
            width: w[W_WIDTH].load(Ordering::Relaxed),
            height: w[W_HEIGHT].load(Ordering::Relaxed),
            fps_x10: w[W_FPS_X10].load(Ordering::Relaxed),
            provider_kind: w[W_PROVIDER_KIND].load(Ordering::Relaxed),
            demand: w[W_DEMAND].load(Ordering::Relaxed),
            direct_fb: w[W_DIRECT_FB].load(Ordering::Relaxed),
            camera_signal_state: w[W_CAMERA_SIGNAL_STATE].load(Ordering::Relaxed),
            active_slot: w[W_ACTIVE_SLOT].load(Ordering::Relaxed),
            pixel_format: w[W_PIXEL_FORMAT].load(Ordering::Relaxed),
            slot_stride_bytes: w[W_SLOT_STRIDE_BYTES].load(Ordering::Relaxed),
            reserved_tail: [
                w[13].load(Ordering::Relaxed),
                w[14].load(Ordering::Relaxed),
                w[15].load(Ordering::Relaxed),
            ],
        }
    }
}

impl Drop for CameraShmPublisher {
    fn drop(&mut self) {
        self.set_idle(CAM_SHM_SIGNAL_UNKNOWN);
        // SAFETY: `self.ptr` was returned by `libc::mmap` with length `CAM_SHM_TOTAL_BYTES`.
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_TOTAL_BYTES);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{CAM_SHM_FILE, CAM_SHM_SIGNAL_LOCKED, endpoint_path};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU32;

    fn temp_cam_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/mzd-vm-cam-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp cam dir");
        dir
    }

    #[test]
    fn xrgb8888_to_rgb565_packs_primary_and_gray_colors_accurately() {
        assert_eq!(xrgb8888_to_rgb565(0x0000_0000), 0x0000);
        assert_eq!(xrgb8888_to_rgb565(0x00FF_FFFF), 0xFFFF);
        assert_eq!(xrgb8888_to_rgb565(0x00FF_0000), 0xF800);
        assert_eq!(xrgb8888_to_rgb565(0x0000_FF00), 0x07E0);
        assert_eq!(xrgb8888_to_rgb565(0x0000_00FF), 0x001F);
        assert_eq!(xrgb8888_to_rgb565(0x00C0_C0C0), 0xC618);
    }

    #[test]
    fn camera_shm_publisher_layout_ping_pong_and_no_signal_match_abi() {
        let dir = temp_cam_dir("abi");
        let path = endpoint_path(&dir, CAM_SHM_FILE);
        let mut pub_shm = CameraShmPublisher::create(&path).expect("create camera.shm");

        let meta = fs::metadata(&path).expect("metadata");
        assert_eq!(meta.len() as usize, CAM_SHM_TOTAL_BYTES);
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);

        let init = pub_shm.read_header();
        assert_eq!(init.magic, CAM_SHM_MAGIC);
        assert_eq!(init.active, 0);
        assert_eq!(init.frame_seq, 0);
        assert_eq!(init.width, CAM_SHM_SIM_W);
        assert_eq!(init.height, CAM_SHM_SIM_H);
        assert_eq!(init.provider_kind, CAM_SHM_PROVIDER_MZD_CAM);
        assert_eq!(init.pixel_format, CAM_PIXFMT_RGB565_PINGPONG);
        assert_eq!(init.slot_stride_bytes as usize, CAM_SHM_SLOT_STRIDE_BYTES);

        // Publish Frame 1 -> Slot 0 with pure red (0xF800), Frame 2 -> Slot 1 with pure blue (0x001F)
        let red_frame = encode_xrgb_to_rgb565_le(&vec![
            0x00FF_0000u32;
            (CAM_SHM_SIM_W * CAM_SHM_SIM_H) as usize
        ]);
        let blue_frame = encode_xrgb_to_rgb565_le(&vec![
            0x0000_00FFu32;
            (CAM_SHM_SIM_W * CAM_SHM_SIM_H) as usize
        ]);

        let seq1 = pub_shm.publish_rgb565_frame(
            &red_frame,
            CAM_SHM_SIM_W,
            CAM_SHM_SIM_H,
            CAM_SHM_SIM_FPS_X10,
            CAM_SHM_SIGNAL_LOCKED,
        );
        assert_eq!(seq1, 1);
        let h1 = pub_shm.read_header();
        assert_eq!(h1.active, 1);
        assert_eq!(h1.frame_seq, 1);
        assert_eq!(h1.active_slot, 0);
        assert_eq!(h1.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);

        let seq2 = pub_shm.publish_rgb565_frame(
            &blue_frame,
            CAM_SHM_SIM_W,
            CAM_SHM_SIM_H,
            CAM_SHM_SIM_FPS_X10,
            CAM_SHM_SIGNAL_LOCKED,
        );
        assert_eq!(seq2, 2);
        let h2 = pub_shm.read_header();
        assert_eq!(h2.active, 1);
        assert_eq!(h2.frame_seq, 2);
        assert_eq!(h2.active_slot, 1);

        // Verify both ping-pong slots hold distinct intact RGB565 payloads on disk.
        let raw = fs::read(&path).expect("read camera.shm");
        assert_eq!(raw.len(), CAM_SHM_TOTAL_BYTES);
        assert_eq!(
            u16::from_le_bytes([raw[CAM_SHM_SLOT0_OFFSET], raw[CAM_SHM_SLOT0_OFFSET + 1]]),
            0xF800
        );
        let slot1_off = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE_BYTES;
        assert_eq!(
            u16::from_le_bytes([raw[slot1_off], raw[slot1_off + 1]]),
            0x001F
        );

        // NoSignal clears active=0 and sets unlocked/warming=1 without advancing frame_seq.
        pub_shm.set_no_signal();
        let h_ns = pub_shm.read_header();
        assert_eq!(h_ns.active, 0);
        assert_eq!(h_ns.camera_signal_state, CAM_SHM_SIGNAL_WARMING);
        assert_eq!(h_ns.frame_seq, 2);

        drop(pub_shm);
        let _ = fs::remove_dir_all(&dir);
    }
}
