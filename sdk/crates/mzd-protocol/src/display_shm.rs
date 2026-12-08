// SPDX-License-Identifier: GPL-3.0-or-later
//! Simulator-only language-agnostic `800×480` shared-memory display contract (`display.shm`).
//!
//! Exported strictly by `mzd-vm` via `$MZD_SIM_DISPLAY_SHM` (NEVER created by `mzdd` on real car
//! hardware, where Guests render directly via DRM/GBM/GLES2 on `$MZD_DRM_DEVICE`).
//!
//! Layout is byte-for-byte identical to `struct mzd_display_shm_hdr` in `sdk/include/mzd.h`
//! (64-byte header at offset `0`, followed by two page-aligned `800×480×4 = 1,536,000 B`
//! ping-pong framebuffer slots starting at offset `4096`, total `3,076,096 B`):
//!
//! - Supports both `DISPLAY_PIXFMT_XRGB8888` (`1`, `0x00RRGGBB` LE — native DRM/softbuffer)
//!   and `DISPLAY_PIXFMT_RGBA8888` (`2`, `[R, G, B, A]` byte order).
//! - Any Guest in Rust, C11, C++, or Zig can `mmap(MAP_SHARED)` `$MZD_SIM_DISPLAY_SHM`, draw into
//!   the back slot `1 - (active_slot & 1)`, and flip `active_slot` + `seq` via the seqlock
//!   protocol (`odd` during header update, `even` when published) for tear-free capture by both
//!   `mzd-vm run --gui` and headless `mzd-vm screenshot`.

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{fence, AtomicU32, Ordering};

/// Little-endian magic `"MZDF"` (`0x4644_5A4D`).
pub const DISPLAY_SHM_MAGIC: u32 = u32::from_le_bytes(*b"MZDF");
pub const DISPLAY_SHM_VERSION: u16 = 1;
pub const DISPLAY_SHM_HEADER_SIZE: u16 = 64;

/// Fixed Mazda Connect Gen-1 display geometry (`800×480`).
pub const DISPLAY_SHM_WIDTH: u32 = 800;
pub const DISPLAY_SHM_HEIGHT: u32 = 480;
pub const DISPLAY_SHM_STRIDE_BYTES: u32 = DISPLAY_SHM_WIDTH * 4;

/// Pixel format: `0x00RRGGBB` little-endian (`[B, G, R, X]`).
pub const DISPLAY_PIXFMT_XRGB8888: u32 = 1;
/// Pixel format: packed `[R, G, B, A]` bytes.
pub const DISPLAY_PIXFMT_RGBA8888: u32 = 2;

/// Page-aligned offset of framebuffer slot 0.
pub const DISPLAY_SHM_SLOT0_OFFSET: usize = 4096;
/// Byte size of one `800×480×4` framebuffer slot (`1,536,000 B` = exact `375 × 4096 B` pages).
pub const DISPLAY_SHM_SLOT_STRIDE_BYTES: usize =
    (DISPLAY_SHM_WIDTH as usize) * (DISPLAY_SHM_HEIGHT as usize) * 4;
/// Total `display.shm` mapping size (`4096 + 2 * 1,536,000 = 3,076,096 B`).
pub const DISPLAY_SHM_TOTAL_BYTES: usize =
    DISPLAY_SHM_SLOT0_OFFSET + 2 * DISPLAY_SHM_SLOT_STRIDE_BYTES;

/// Pixel count of one `800×480` framebuffer (`384,000` pixels).
pub const DISPLAY_SHM_PIXEL_COUNT: usize =
    (DISPLAY_SHM_WIDTH as usize) * (DISPLAY_SHM_HEIGHT as usize);

/// Exact 64-byte C-ABI header at byte offset `0` of `$MZD_SIM_DISPLAY_SHM`
/// (`struct mzd_display_shm_hdr` in `sdk/include/mzd.h`).
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayShmHeader {
    pub magic: u32,
    pub version: u16,
    pub size_bytes: u16,
    /// Monotonic even/odd seqlock frame counter (`0` = no Guest frame presented yet;
    /// odd = header flip in progress; even >= 2 = stable published frame).
    pub seq: u32,
    pub flags: u32,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub pixel_format: u32,
    pub active_slot: u32,
    pub slot_stride_bytes: u32,
    pub _reserved: [u8; 24],
}

// Compile-time ABI proofs matching `sdk/include/mzd.h` byte-for-byte.
const _: () = {
    assert!(size_of::<DisplayShmHeader>() == 64);
    assert!(align_of::<DisplayShmHeader>() == 64);
    assert!(offset_of!(DisplayShmHeader, magic) == 0);
    assert!(offset_of!(DisplayShmHeader, version) == 4);
    assert!(offset_of!(DisplayShmHeader, size_bytes) == 6);
    assert!(offset_of!(DisplayShmHeader, seq) == 8);
    assert!(offset_of!(DisplayShmHeader, flags) == 12);
    assert!(offset_of!(DisplayShmHeader, width) == 16);
    assert!(offset_of!(DisplayShmHeader, height) == 20);
    assert!(offset_of!(DisplayShmHeader, stride_bytes) == 24);
    assert!(offset_of!(DisplayShmHeader, pixel_format) == 28);
    assert!(offset_of!(DisplayShmHeader, active_slot) == 32);
    assert!(offset_of!(DisplayShmHeader, slot_stride_bytes) == 36);
    assert!(offset_of!(DisplayShmHeader, _reserved) == 40);
    assert!(DISPLAY_SHM_SLOT_STRIDE_BYTES == 1_536_000);
    assert!(DISPLAY_SHM_TOTAL_BYTES == 3_076_096);
};

impl Default for DisplayShmHeader {
    fn default() -> Self {
        Self {
            magic: DISPLAY_SHM_MAGIC,
            version: DISPLAY_SHM_VERSION,
            size_bytes: DISPLAY_SHM_HEADER_SIZE,
            seq: 0,
            flags: 0,
            width: DISPLAY_SHM_WIDTH,
            height: DISPLAY_SHM_HEIGHT,
            stride_bytes: DISPLAY_SHM_STRIDE_BYTES,
            pixel_format: DISPLAY_PIXFMT_XRGB8888,
            active_slot: 0,
            slot_stride_bytes: DISPLAY_SHM_SLOT_STRIDE_BYTES as u32,
            _reserved: [0; 24],
        }
    }
}

impl DisplayShmHeader {
    /// Validate magic, version, header size, geometry, pixel format, and slot index.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.magic == DISPLAY_SHM_MAGIC
            && self.version == DISPLAY_SHM_VERSION
            && self.size_bytes == DISPLAY_SHM_HEADER_SIZE
            && self.width == DISPLAY_SHM_WIDTH
            && self.height == DISPLAY_SHM_HEIGHT
            && self.stride_bytes == DISPLAY_SHM_STRIDE_BYTES
            && self.slot_stride_bytes == DISPLAY_SHM_SLOT_STRIDE_BYTES as u32
            && self.active_slot <= 1
            && matches!(
                self.pixel_format,
                DISPLAY_PIXFMT_XRGB8888 | DISPLAY_PIXFMT_RGBA8888
            )
    }
}

/// Word indices into the 64-byte `DisplayShmHeader` (`[AtomicU32; 16]`).
const W_MAGIC: usize = 0;
const W_VER_SIZE: usize = 1;
const W_SEQ: usize = 2;
const W_FLAGS: usize = 3;
const W_WIDTH: usize = 4;
const W_HEIGHT: usize = 5;
const W_STRIDE: usize = 6;
const W_PIXFMT: usize = 7;
const W_ACTIVE_SLOT: usize = 8;
const W_SLOT_STRIDE: usize = 9;

#[inline]
const fn expected_ver_size_word() -> u32 {
    u32::from_ne_bytes([
        DISPLAY_SHM_VERSION as u8,
        (DISPLAY_SHM_VERSION >> 8) as u8,
        DISPLAY_SHM_HEADER_SIZE as u8,
        (DISPLAY_SHM_HEADER_SIZE >> 8) as u8,
    ])
}

/// Host-side (`mzd-vm`) owner / reader for `$MZD_SIM_DISPLAY_SHM`.
///
/// Created by `mzd-vm run` (`create()`) or opened read-only by `mzd-vm screenshot` (`open_readonly()`).
pub struct DisplayShmHost {
    ptr: *mut u8,
    _file: File,
}

unsafe impl Send for DisplayShmHost {}
unsafe impl Sync for DisplayShmHost {}

impl DisplayShmHost {
    /// Create and initialize `<run_dir>/display.shm` (`O_NOFOLLOW`, `0660`, zeroed slots).
    pub fn create(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o660)
            .open(path)?;
        if unsafe { libc::fchmod(file.as_raw_fd(), 0o660) } != 0 {
            return Err(io::Error::last_os_error());
        }
        file.set_len(DISPLAY_SHM_TOTAL_BYTES as u64)?;
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                DISPLAY_SHM_TOTAL_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Zero header and framebuffers, then initialize canonical header words.
        unsafe {
            ptr::write_bytes(mapped as *mut u8, 0, DISPLAY_SHM_TOTAL_BYTES);
        }
        let words: &[AtomicU32; 16] = unsafe { &*(mapped as *const [AtomicU32; 16]) };
        words[W_MAGIC].store(DISPLAY_SHM_MAGIC, Ordering::Relaxed);
        words[W_VER_SIZE].store(expected_ver_size_word(), Ordering::Relaxed);
        words[W_FLAGS].store(0, Ordering::Relaxed);
        words[W_WIDTH].store(DISPLAY_SHM_WIDTH, Ordering::Relaxed);
        words[W_HEIGHT].store(DISPLAY_SHM_HEIGHT, Ordering::Relaxed);
        words[W_STRIDE].store(DISPLAY_SHM_STRIDE_BYTES, Ordering::Relaxed);
        words[W_PIXFMT].store(DISPLAY_PIXFMT_XRGB8888, Ordering::Relaxed);
        words[W_ACTIVE_SLOT].store(0, Ordering::Relaxed);
        words[W_SLOT_STRIDE].store(DISPLAY_SHM_SLOT_STRIDE_BYTES as u32, Ordering::Relaxed);
        words[W_SEQ].store(0, Ordering::Release);

        Ok(Self {
            ptr: mapped as *mut u8,
            _file: file,
        })
    }

    /// Open an existing `display.shm` strictly read-only (`O_NOFOLLOW`, validated size & magic).
    pub fn open_readonly(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() < DISPLAY_SHM_TOTAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "display.shm invalid or too small ({} < {DISPLAY_SHM_TOTAL_BYTES})",
                    meta.len()
                ),
            ));
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                DISPLAY_SHM_TOTAL_BYTES,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let host = Self {
            ptr: mapped as *mut u8,
            _file: file,
        };
        if host.read_header().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "display.shm header failed magic/version/geometry validation",
            ));
        }
        Ok(host)
    }

    /// Read a consistent snapshot of the 64-byte [`DisplayShmHeader`].
    pub fn read_header(&self) -> Option<DisplayShmHeader> {
        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        for _ in 0..64 {
            let s1 = words[W_SEQ].load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let magic = words[W_MAGIC].load(Ordering::Relaxed);
            let ver_size = words[W_VER_SIZE].load(Ordering::Relaxed);
            let flags = words[W_FLAGS].load(Ordering::Relaxed);
            let width = words[W_WIDTH].load(Ordering::Relaxed);
            let height = words[W_HEIGHT].load(Ordering::Relaxed);
            let stride_bytes = words[W_STRIDE].load(Ordering::Relaxed);
            let pixel_format = words[W_PIXFMT].load(Ordering::Relaxed);
            let active_slot = words[W_ACTIVE_SLOT].load(Ordering::Relaxed);
            let slot_stride_bytes = words[W_SLOT_STRIDE].load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let s2 = words[W_SEQ].load(Ordering::Relaxed);
            if s1 == s2 {
                let vs = ver_size.to_ne_bytes();
                let hdr = DisplayShmHeader {
                    magic,
                    version: u16::from_le_bytes([vs[0], vs[1]]),
                    size_bytes: u16::from_le_bytes([vs[2], vs[3]]),
                    seq: s1,
                    flags,
                    width,
                    height,
                    stride_bytes,
                    pixel_format,
                    active_slot,
                    slot_stride_bytes,
                    _reserved: [0; 24],
                };
                return hdr.is_valid().then_some(hdr);
            }
        }
        None
    }

    /// Return the current published frame sequence number (`0` if no Guest frame presented yet).
    #[inline]
    pub fn current_seq(&self) -> u32 {
        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        words[W_SEQ].load(Ordering::Acquire)
    }

    /// Copy the latest consistent `800×480` Guest frame into `dst_xrgb` (`0x00RRGGBB` pixels).
    ///
    /// Returns `Some(seq)` when a valid Guest frame (`seq >= 2`) was copied tear-free, or `None`
    /// if no frame has been presented yet (`seq == 0`), the header is invalid, `dst_xrgb` is too
    /// small, or the writer flipped across all retry attempts.
    pub fn read_latest_xrgb(&self, dst_xrgb: &mut [u32]) -> Option<u32> {
        if dst_xrgb.len() < DISPLAY_SHM_PIXEL_COUNT {
            return None;
        }
        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        for _ in 0..8 {
            let s1 = words[W_SEQ].load(Ordering::Acquire);
            if s1 == 0 {
                return None;
            }
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let magic = words[W_MAGIC].load(Ordering::Relaxed);
            let ver_size = words[W_VER_SIZE].load(Ordering::Relaxed);
            let width = words[W_WIDTH].load(Ordering::Relaxed);
            let height = words[W_HEIGHT].load(Ordering::Relaxed);
            let stride = words[W_STRIDE].load(Ordering::Relaxed);
            let pixfmt = words[W_PIXFMT].load(Ordering::Relaxed);
            let slot = words[W_ACTIVE_SLOT].load(Ordering::Relaxed);
            let slot_stride = words[W_SLOT_STRIDE].load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if words[W_SEQ].load(Ordering::Relaxed) != s1 {
                continue;
            }
            if magic != DISPLAY_SHM_MAGIC
                || ver_size != expected_ver_size_word()
                || width != DISPLAY_SHM_WIDTH
                || height != DISPLAY_SHM_HEIGHT
                || stride != DISPLAY_SHM_STRIDE_BYTES
                || slot_stride != DISPLAY_SHM_SLOT_STRIDE_BYTES as u32
                || slot > 1
            {
                return None;
            }

            let slot_off =
                DISPLAY_SHM_SLOT0_OFFSET + (slot as usize) * DISPLAY_SHM_SLOT_STRIDE_BYTES;
            let src_ptr = unsafe { self.ptr.add(slot_off) } as *const u8;
            match pixfmt {
                DISPLAY_PIXFMT_XRGB8888 => {
                    // Use atomic relaxed loads (slot is 4096-aligned, 384k u32 pixels) so concurrent
                    // cross-process shared memory reads are strictly UB-free under Rust's memory model.
                    let src_words: &[AtomicU32] = unsafe {
                        std::slice::from_raw_parts(
                            src_ptr as *const AtomicU32,
                            DISPLAY_SHM_PIXEL_COUNT,
                        )
                    };
                    for (dst, src) in dst_xrgb[..DISPLAY_SHM_PIXEL_COUNT]
                        .iter_mut()
                        .zip(src_words.iter())
                    {
                        *dst = src.load(Ordering::Relaxed) & 0x00FF_FFFF;
                    }
                }
                DISPLAY_PIXFMT_RGBA8888 => {
                    let src_words: &[AtomicU32] = unsafe {
                        std::slice::from_raw_parts(
                            src_ptr as *const AtomicU32,
                            DISPLAY_SHM_PIXEL_COUNT,
                        )
                    };
                    for (dst, src) in dst_xrgb[..DISPLAY_SHM_PIXEL_COUNT]
                        .iter_mut()
                        .zip(src_words.iter())
                    {
                        let [r, g, b, _a] = src.load(Ordering::Relaxed).to_ne_bytes();
                        *dst = (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
                    }
                }
                _ => return None,
            }

            fence(Ordering::Acquire);
            let s2 = words[W_SEQ].load(Ordering::Relaxed);
            if s1 == s2 {
                return Some(s1);
            }
        }
        None
    }
}

impl Drop for DisplayShmHost {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, DISPLAY_SHM_TOTAL_BYTES);
        }
    }
}

/// Guest-side (`hello-cmu` / custom OS) writer for `$MZD_SIM_DISPLAY_SHM`.
///
/// Only active when `$MZD_SIM_DISPLAY_SHM` is present in the environment (i.e. inside `mzd-vm`).
pub struct DisplayShmGuest {
    ptr: *mut u8,
    _file: File,
}

unsafe impl Send for DisplayShmGuest {}

impl DisplayShmGuest {
    /// Open `$MZD_SIM_DISPLAY_SHM` if set and non-empty; returns `Ok(None)` on real car hardware.
    pub fn open_from_env() -> io::Result<Option<Self>> {
        match std::env::var_os(crate::ENV_SIM_DISPLAY_SHM) {
            Some(path) if !path.is_empty() => Self::open(Path::new(&path)).map(Some),
            _ => Ok(None),
        }
    }

    /// Open a specific `display.shm` path read-write (`O_NOFOLLOW`, validated size & header).
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() < DISPLAY_SHM_TOTAL_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "display.shm invalid or too small ({} < {DISPLAY_SHM_TOTAL_BYTES})",
                    meta.len()
                ),
            ));
        }
        let mapped = unsafe {
            libc::mmap(
                ptr::null_mut(),
                DISPLAY_SHM_TOTAL_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let guest = Self {
            ptr: mapped as *mut u8,
            _file: file,
        };
        // Validate magic + geometry before exposing writable buffer.
        let words: &[AtomicU32; 16] = unsafe { &*(guest.ptr as *const [AtomicU32; 16]) };
        if words[W_MAGIC].load(Ordering::Acquire) != DISPLAY_SHM_MAGIC
            || words[W_VER_SIZE].load(Ordering::Relaxed) != expected_ver_size_word()
            || words[W_WIDTH].load(Ordering::Relaxed) != DISPLAY_SHM_WIDTH
            || words[W_HEIGHT].load(Ordering::Relaxed) != DISPLAY_SHM_HEIGHT
            || words[W_STRIDE].load(Ordering::Relaxed) != DISPLAY_SHM_STRIDE_BYTES
            || words[W_SLOT_STRIDE].load(Ordering::Relaxed) != DISPLAY_SHM_SLOT_STRIDE_BYTES as u32
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "display.shm header failed magic/version/geometry validation",
            ));
        }
        Ok(guest)
    }

    /// Return the currently inactive back-buffer slot index (`0` or `1`).
    #[inline]
    pub fn back_slot(&self) -> usize {
        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        ((words[W_ACTIVE_SLOT].load(Ordering::Acquire) & 1) ^ 1) as usize
    }

    /// Present an `800×480` `XRGB8888` (`0x00RRGGBB`) pixel slice into the back slot and flip
    /// atomically. Returns the published even sequence number.
    pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> io::Result<u32> {
        if pixels.len() != DISPLAY_SHM_PIXEL_COUNT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "expected {DISPLAY_SHM_PIXEL_COUNT} pixels, got {}",
                    pixels.len()
                ),
            ));
        }
        let slot = self.back_slot();
        let slot_off = DISPLAY_SHM_SLOT0_OFFSET + slot * DISPLAY_SHM_SLOT_STRIDE_BYTES;
        let dst_words: &[AtomicU32] = unsafe {
            std::slice::from_raw_parts(
                self.ptr.add(slot_off) as *const AtomicU32,
                DISPLAY_SHM_PIXEL_COUNT,
            )
        };
        for (dst, &px) in dst_words.iter().zip(pixels.iter()) {
            dst.store(px & 0x00FF_FFFF, Ordering::Relaxed);
        }
        Ok(self.commit_back_slot(slot as u32, DISPLAY_PIXFMT_XRGB8888))
    }

    /// Present an `800×480` `RGBA8888` (`[R, G, B, A]`) byte slice into the back slot and flip
    /// atomically. Returns the published even sequence number.
    pub fn present_rgba8888(&mut self, bytes: &[u8]) -> io::Result<u32> {
        if bytes.len() != DISPLAY_SHM_SLOT_STRIDE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "expected {DISPLAY_SHM_SLOT_STRIDE_BYTES} bytes, got {}",
                    bytes.len()
                ),
            ));
        }
        let slot = self.back_slot();
        let slot_off = DISPLAY_SHM_SLOT0_OFFSET + slot * DISPLAY_SHM_SLOT_STRIDE_BYTES;
        let dst_words: &[AtomicU32] = unsafe {
            std::slice::from_raw_parts(
                self.ptr.add(slot_off) as *const AtomicU32,
                DISPLAY_SHM_PIXEL_COUNT,
            )
        };
        for (dst, chunk) in dst_words.iter().zip(bytes.chunks_exact(4)) {
            let word = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            dst.store(word, Ordering::Relaxed);
        }
        Ok(self.commit_back_slot(slot as u32, DISPLAY_PIXFMT_RGBA8888))
    }

    fn commit_back_slot(&mut self, next_slot: u32, pixel_format: u32) -> u32 {
        let words: &[AtomicU32; 16] = unsafe { &*(self.ptr as *const [AtomicU32; 16]) };
        let cur = words[W_SEQ].load(Ordering::Relaxed);
        let odd = cur.wrapping_add(1) | 1;
        let even = odd.wrapping_add(1);
        let even = if even == 0 { 2 } else { even };

        // Release fence guarantees all back-slot pixel stores complete before flip begins.
        fence(Ordering::Release);
        words[W_SEQ].store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        words[W_PIXFMT].store(pixel_format, Ordering::Relaxed);
        words[W_ACTIVE_SLOT].store(next_slot & 1, Ordering::Relaxed);
        words[W_SEQ].store(even, Ordering::Release);
        even
    }
}

impl Drop for DisplayShmGuest {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::munmap(self.ptr as *mut libc::c_void, DISPLAY_SHM_TOTAL_BYTES);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_path(label: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mzd-display-shm-{}-{}-{n}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ping_pong_xrgb_and_rgba_roundtrip_and_readonly_capture() {
        let dir = temp_path("roundtrip");
        let path = dir.join("display.shm");

        let host = DisplayShmHost::create(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660, "display.shm must have 0660 permissions");

        let mut out = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert_eq!(host.read_latest_xrgb(&mut out), None);
        assert_eq!(host.current_seq(), 0);

        let mut guest = DisplayShmGuest::open(&path).unwrap();
        assert_eq!(guest.back_slot(), 1);

        // Frame 1: XRGB8888 (slot 1)
        let mut frame1 = vec![0x0011_2233u32; DISPLAY_SHM_PIXEL_COUNT];
        frame1[0] = 0xFFAB_CDEF; // top byte must be masked cleanly to 0x00ABCDEF
        frame1[DISPLAY_SHM_PIXEL_COUNT - 1] = 0x00DE_ADBE;
        let seq1 = guest.present_xrgb8888(&frame1).unwrap();
        assert_eq!(seq1, 2);
        assert_eq!(guest.back_slot(), 0);

        let ro = DisplayShmHost::open_readonly(&path).unwrap();
        assert_eq!(ro.read_latest_xrgb(&mut out), Some(2));
        assert_eq!(out[0], 0x00AB_CDEF);
        assert_eq!(out[1], 0x0011_2233);
        assert_eq!(out[DISPLAY_SHM_PIXEL_COUNT - 1], 0x00DE_ADBE);

        // Frame 2: RGBA8888 (slot 0)
        let mut frame2 = vec![0u8; DISPLAY_SHM_SLOT_STRIDE_BYTES];
        // Pixel 0 = (R=0x12, G=0x34, B=0x56, A=0xFF) -> 0x00123456
        frame2[0..4].copy_from_slice(&[0x12, 0x34, 0x56, 0xFF]);
        // Last pixel = (R=0xFE, G=0xDC, B=0xBA, A=0x80) -> 0x00FEDCBA
        let last = DISPLAY_SHM_SLOT_STRIDE_BYTES - 4;
        frame2[last..last + 4].copy_from_slice(&[0xFE, 0xDC, 0xBA, 0x80]);
        let seq2 = guest.present_rgba8888(&frame2).unwrap();
        assert_eq!(seq2, 4);
        assert_eq!(guest.back_slot(), 1);

        assert_eq!(host.read_latest_xrgb(&mut out), Some(4));
        assert_eq!(out[0], 0x0012_3456);
        assert_eq!(out[DISPLAY_SHM_PIXEL_COUNT - 1], 0x00FE_DCBA);

        let hdr = ro.read_header().expect("valid header");
        assert_eq!(hdr.magic, DISPLAY_SHM_MAGIC);
        assert_eq!(hdr.seq, 4);
        assert_eq!(hdr.active_slot, 0);
        assert_eq!(hdr.pixel_format, DISPLAY_PIXFMT_RGBA8888);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlink_truncated_and_bad_magic_files() {
        let dir = temp_path("failclosed");
        let valid_path = dir.join("valid.shm");
        let _host = DisplayShmHost::create(&valid_path).unwrap();

        let link_path = dir.join("link.shm");
        symlink(&valid_path, &link_path).unwrap();
        assert!(DisplayShmHost::open_readonly(&link_path).is_err());
        assert!(DisplayShmGuest::open(&link_path).is_err());
        assert!(DisplayShmHost::create(&link_path).is_err());

        let trunc_path = dir.join("trunc.shm");
        std::fs::write(&trunc_path, b"MZDF").unwrap();
        assert!(DisplayShmHost::open_readonly(&trunc_path).is_err());
        assert!(DisplayShmGuest::open(&trunc_path).is_err());

        let bad_magic_path = dir.join("badmagic.shm");
        let f = File::create(&bad_magic_path).unwrap();
        f.set_len(DISPLAY_SHM_TOTAL_BYTES as u64).unwrap();
        assert!(DisplayShmHost::open_readonly(&bad_magic_path).is_err());
        assert!(DisplayShmGuest::open(&bad_magic_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
