// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-libc Linux `/dev/fb0` framebuffer scanout backend for `mzd-boot` Stage 2 & Stock `3.0.35`
//! PID-1 (`mxc_ipuv3_fb`).
//!
//! Zero external crate dependencies; blits any canonical 800×480 `XRGB8888` [`crate::render::Canvas`]
//! framebuffer cleanly onto both 32-bpp (`XRGB8888`/`XBGR8888`) and 16-bpp (`RGB565`) `/dev/fb0`
//! scanout buffers, forcing `mxcfb_set_par()` (`FB_ACTIVATE_FORCE`) + `FBIOBLANK(POWERDOWN ->
//! UNBLANK)` so Stock `3.0.35` `mxc_ipuv3_fb` (`late_init=1`) always locks IPU1/LDB pixel clocks
//! before MAX9259 LVDS wake.

use crate::render::{SCREEN_H, SCREEN_W};

/// Convert an `XRGB8888` pixel to 16-bit `RGB565` (used by Stock `3.0.35` `mxcfb` when `bpp == 16`).
#[inline]
pub const fn xrgb8888_to_rgb565(px: u32) -> u16 {
    let r = ((px >> 16) & 0xff) as u16;
    let g = ((px >> 8) & 0xff) as u16;
    let b = (px & 0xff) as u16;
    ((r & 0xf8) << 8) | ((g & 0xfc) << 3) | (b >> 3)
}

/// Convert an `XRGB8888` pixel to `XBGR8888` when `/dev/fb0` reports `var.red.offset == 0`.
#[inline]
pub const fn xrgb8888_to_xbgr8888(px: u32) -> u32 {
    let r = (px >> 16) & 0xff;
    let g = (px >> 8) & 0xff;
    let b = px & 0xff;
    (b << 16) | (g << 8) | r
}

/// Return `true` iff `/dev/fb0` must issue `FBIOPAN_DISPLAY` to lock scanout to page 0.
///
/// Once page 0 (`xoffset == 0 && yoffset == 0`) has been panned cleanly on the first frame,
/// subsequent incremental menu redraws skip `FBIOPAN_DISPLAY` to avoid Stock `3.0.35`
/// `mxc_ipuv3_fb` blocking vsync waits (~16.7 ms) on every Commander rotary click.
#[inline]
pub const fn should_pan_fb0(panned_to_origin: bool, xoffset: u32, yoffset: u32) -> bool {
    !panned_to_origin || xoffset != 0 || yoffset != 0
}

/// Convert one `XRGB8888` scanline into `XBGR8888` in an L1-cached row buffer before bulk blit.
#[inline]
pub fn convert_row_xrgb8888_to_xbgr8888(src: &[u32], dst: &mut [u32]) {
    for (out, &px) in dst.iter_mut().zip(src.iter()) {
        *out = xrgb8888_to_xbgr8888(px);
    }
}

/// Convert one `XRGB8888` scanline into `RGB565` in an L1-cached row buffer before bulk blit.
#[inline]
pub fn convert_row_xrgb8888_to_rgb565(src: &[u32], dst: &mut [u16]) {
    for (out, &px) in dst.iter_mut().zip(src.iter()) {
        *out = xrgb8888_to_rgb565(px);
    }
}

/// Best-effort Linux `/dev/fb0` scanout presenter accepting any canonical 800×480 `XRGB8888` slice.
///
/// Degrades cleanly to a no-op if `/dev/fb0` is absent or has an unsupported geometry so
/// storage/NAND operations never fail on headless or test hosts.
pub struct Fb0Display {
    #[cfg(target_os = "linux")]
    inner: Option<linux_fb0::Fb0Handle>,
}

impl Fb0Display {
    /// Open and initialize `/dev/fb0` best-effort (no-op on non-Linux hosts).
    pub fn open_best_effort() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                inner: linux_fb0::Fb0Handle::open(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    /// Return `true` iff `/dev/fb0` was opened, modeset, and mapped cleanly on Linux.
    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Blit a canonical `800×480` `XRGB8888` frame (e.g. `&canvas.pixels`) to `/dev/fb0` and pan.
    pub fn present(&mut self, frame: &[u32]) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            fb.blit_xrgb8888(frame);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = frame;
    }

    /// Blit a canonical [`crate::render::Canvas`] directly to `/dev/fb0`.
    pub fn present_canvas(&mut self, canvas: &crate::render::Canvas) {
        self.present(&canvas.pixels);
    }

    /// Clear `/dev/fb0` to solid black, pan to page 0, and issue `FBIOBLANK(FB_BLANK_POWERDOWN)`
    /// cleanly before LVDS blanking + reboot/kexec handoff so stale framebuffer pixels never
    /// linger across reset.
    pub fn blank_black(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            fb.blank_black();
        }
    }

    /// Re-expose `SCREEN_W` / `SCREEN_H` geometry expected by [`Self::present`].
    pub const fn expected_len() -> usize {
        SCREEN_W * SCREEN_H
    }
}

#[cfg(target_os = "linux")]
mod linux_fb0 {
    use super::{convert_row_xrgb8888_to_rgb565, convert_row_xrgb8888_to_xbgr8888, should_pan_fb0};
    use crate::render::{SCREEN_H, SCREEN_W};
    use std::ffi::{c_int, c_ulong, c_void};
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    // Linux UAPI `O_NOFOLLOW`: ARM32/AArch64 use 0o100000 (0o400000 is O_LARGEFILE on ARM!).
    #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
    pub(super) const O_NOFOLLOW: c_int = 0o100000;
    #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
    pub(super) const O_NOFOLLOW: c_int = 0o400000;
    const O_CLOEXEC: c_int = 0o2000000;

    pub(super) const FBIOGET_VSCREENINFO: c_ulong = 0x4600;
    pub(super) const FBIOPUT_VSCREENINFO: c_ulong = 0x4601;
    pub(super) const FBIOGET_FSCREENINFO: c_ulong = 0x4602;
    pub(super) const FBIOPAN_DISPLAY: c_ulong = 0x4606;
    pub(super) const FBIOBLANK: c_ulong = 0x4611;
    pub(super) const FB_ACTIVATE_NOW: u32 = 0;
    pub(super) const FB_ACTIVATE_FORCE: u32 = 128;
    pub(super) const FB_BLANK_UNBLANK: c_ulong = 0;
    pub(super) const FB_BLANK_POWERDOWN: c_ulong = 4;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 1;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FbBitfield {
        offset: u32,
        length: u32,
        msb_right: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FbVarScreeninfo {
        xres: u32,
        yres: u32,
        xres_virtual: u32,
        yres_virtual: u32,
        xoffset: u32,
        yoffset: u32,
        bits_per_pixel: u32,
        grayscale: u32,
        red: FbBitfield,
        green: FbBitfield,
        blue: FbBitfield,
        transp: FbBitfield,
        nonstd: u32,
        activate: u32,
        height: u32,
        width: u32,
        accel_flags: u32,
        pixclock: u32,
        left_margin: u32,
        right_margin: u32,
        upper_margin: u32,
        lower_margin: u32,
        hsync_len: u32,
        vsync_len: u32,
        sync: u32,
        vmode: u32,
        rotate: u32,
        colorspace: u32,
        reserved: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FbFixScreeninfo {
        id: [u8; 16],
        smem_start: c_ulong,
        smem_len: u32,
        type_: u32,
        type_aux: u32,
        visual: u32,
        xpanstep: u16,
        ypanstep: u16,
        ywrapstep: u16,
        _pad: u16,
        line_length: u32,
        mmio_start: c_ulong,
        mmio_len: u32,
        accel: u32,
        capabilities: u16,
        reserved: [u16; 2],
    }

    unsafe extern "C" {
        fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
        #[cfg(target_env = "musl")]
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        #[cfg(not(target_env = "musl"))]
        fn mmap64(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
    }

    #[inline]
    unsafe fn mmap_offset(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void {
        #[cfg(target_env = "musl")]
        {
            unsafe { mmap(addr, length, prot, flags, fd, offset) }
        }
        #[cfg(not(target_env = "musl"))]
        {
            unsafe { mmap64(addr, length, prot, flags, fd, offset) }
        }
    }

    pub(super) struct Fb0Handle {
        file: File,
        ptr: *mut u8,
        smem_len: usize,
        xres: usize,
        yres: usize,
        bpp: u32,
        line_length: usize,
        red_offset: u32,
        var: FbVarScreeninfo,
        panned_to_origin: bool,
    }

    impl Fb0Handle {
        pub(super) fn open() -> Option<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_CLOEXEC)
                .open("/dev/fb0")
                .ok()?;
            let fd = file.as_raw_fd();
            let mut var = FbVarScreeninfo::default();
            // SAFETY: Valid `/dev/fb0` fd and `FbVarScreeninfo` matches Linux UAPI layout.
            if unsafe { ioctl(fd, FBIOGET_VSCREENINFO, &mut var) } != 0 {
                return None;
            }
            // Force a real `mxcfb_set_par()` + IPU1/LDB clock bring-up on Stock 3.0.35
            // (`mxc_ipuv3_fb` boots with `late_init=1`, skipping modeset when kexec'd from a
            // headless boot). Cycling `POWERDOWN -> UNBLANK` also forces `cur_blank` transition so
            // `mxcfb_blank()` enables the LDB channel cleanly before MAX9259 LVDS wake!
            var.xoffset = 0;
            var.yoffset = 0;
            var.activate = FB_ACTIVATE_NOW | FB_ACTIVATE_FORCE;
            // SAFETY: Valid `/dev/fb0` fd and UAPI-matching `var` + standard fbdev blank ioctls.
            unsafe {
                let _ = ioctl(fd, FBIOPUT_VSCREENINFO, &mut var);
                let _ = ioctl(fd, FBIOBLANK, FB_BLANK_POWERDOWN);
            }
            thread::sleep(Duration::from_millis(10));
            // SAFETY: Valid `/dev/fb0` fd; re-read active `var`/`fix` after forced modeset.
            let mut fix: FbFixScreeninfo = unsafe { std::mem::zeroed() };
            unsafe {
                let _ = ioctl(fd, FBIOBLANK, FB_BLANK_UNBLANK);
            }
            if unsafe { ioctl(fd, FBIOGET_VSCREENINFO, &mut var) } != 0
                || unsafe { ioctl(fd, FBIOGET_FSCREENINFO, &mut fix) } != 0
            {
                return None;
            }
            var.xoffset = 0;
            var.yoffset = 0;
            let xres = var.xres as usize;
            let yres = var.yres as usize;
            let line_length = fix.line_length as usize;
            let smem_len = fix.smem_len as usize;
            if xres < 320
                || yres < 240
                || !matches!(var.bits_per_pixel, 16 | 32)
                || line_length < xres * (var.bits_per_pixel as usize / 8)
                || smem_len < line_length.saturating_mul(yres)
            {
                return None;
            }
            // SAFETY: Valid `/dev/fb0` fd and verified `smem_len`.
            let ptr = unsafe {
                mmap_offset(
                    ptr::null_mut(),
                    smem_len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    0,
                )
            };
            if ptr == MAP_FAILED {
                return None;
            }
            // Clear framebuffer to solid black immediately on open so unblanked scanout
            // never displays stale DDR3 contents prior to the first `present()`.
            // SAFETY: `ptr` is valid for `smem_len` writable bytes from `mmap_offset`.
            unsafe {
                ptr::write_bytes(ptr as *mut u8, 0, smem_len);
            }
            Some(Self {
                file,
                ptr: ptr as *mut u8,
                smem_len,
                xres,
                yres,
                bpp: var.bits_per_pixel,
                line_length,
                red_offset: var.red.offset,
                var,
                panned_to_origin: false,
            })
        }

        pub(super) fn blit_xrgb8888(&mut self, frame: &[u32]) {
            if frame.len() != SCREEN_W * SCREEN_H {
                return;
            }
            let copy_w = self.xres.min(SCREEN_W);
            let copy_h = self.yres.min(SCREEN_H);
            let dst_x0 = (self.xres.saturating_sub(copy_w)) / 2;
            let dst_y0 = (self.yres.saturating_sub(copy_h)) / 2;

            let mut row32 = [0u32; SCREEN_W];
            let mut row16 = [0u16; SCREEN_W];

            for y in 0..copy_h {
                let src_row = &frame[y * SCREEN_W..y * SCREEN_W + copy_w];
                let row_off = (dst_y0 + y) * self.line_length;
                if self.bpp == 32 {
                    let dst_off = row_off + dst_x0 * 4;
                    let byte_len = copy_w * 4;
                    if dst_off + byte_len <= self.smem_len {
                        let src_ptr = if self.red_offset == 0 {
                            convert_row_xrgb8888_to_xbgr8888(src_row, &mut row32[..copy_w]);
                            row32.as_ptr() as *const u8
                        } else {
                            src_row.as_ptr() as *const u8
                        };
                        // SAFETY: `dst_off + byte_len <= self.smem_len` and `src_ptr` points to
                        // `copy_w` initialized `u32` pixels (`byte_len` bytes) disjoint from
                        // `self.ptr`.
                        unsafe {
                            ptr::copy_nonoverlapping(src_ptr, self.ptr.add(dst_off), byte_len);
                        }
                    }
                } else {
                    let dst_off = row_off + dst_x0 * 2;
                    let byte_len = copy_w * 2;
                    if dst_off + byte_len <= self.smem_len {
                        convert_row_xrgb8888_to_rgb565(src_row, &mut row16[..copy_w]);
                        // SAFETY: `dst_off + byte_len <= self.smem_len` and `row16` holds
                        // `copy_w` initialized `u16` pixels (`byte_len` bytes) disjoint from
                        // `self.ptr`.
                        unsafe {
                            ptr::copy_nonoverlapping(
                                row16.as_ptr() as *const u8,
                                self.ptr.add(dst_off),
                                byte_len,
                            );
                        }
                    }
                }
            }
            if should_pan_fb0(self.panned_to_origin, self.var.xoffset, self.var.yoffset) {
                self.var.xoffset = 0;
                self.var.yoffset = 0;
                // Ensure active scanout points to page 0 once (or if offset drifted) without
                // stalling subsequent incremental menu redraws on `mxc_ipuv3_fb` vsync.
                // SAFETY: Valid `/dev/fb0` fd and UAPI-matching `self.var`.
                unsafe {
                    let _ = ioctl(self.file.as_raw_fd(), FBIOPAN_DISPLAY, &mut self.var);
                }
                self.panned_to_origin = true;
            }
        }

        pub(super) fn blank_black(&mut self) {
            self.var.xoffset = 0;
            self.var.yoffset = 0;
            // SAFETY: `self.ptr` is valid for `self.smem_len` writable bytes from `mmap_offset`,
            // and `self.file` is a valid open `/dev/fb0` fd.
            unsafe {
                ptr::write_bytes(self.ptr, 0, self.smem_len);
                let _ = ioctl(self.file.as_raw_fd(), FBIOPAN_DISPLAY, &mut self.var);
                let _ = ioctl(self.file.as_raw_fd(), FBIOBLANK, FB_BLANK_POWERDOWN);
            }
            self.panned_to_origin = false;
        }
    }

    impl Drop for Fb0Handle {
        fn drop(&mut self) {
            // SAFETY: Valid mapped framebuffer pointer of `self.smem_len` bytes.
            unsafe {
                let _ = munmap(self.ptr as *mut c_void, self.smem_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_format_conversions_match_rgb565_and_xbgr8888() {
        assert_eq!(xrgb8888_to_rgb565(0x00ff_ffff), 0xffff);
        assert_eq!(xrgb8888_to_rgb565(0x0000_0000), 0x0000);
        assert_eq!(xrgb8888_to_rgb565(0x00ff_0000), 0xf800);
        assert_eq!(xrgb8888_to_rgb565(0x0000_ff00), 0x07e0);
        assert_eq!(xrgb8888_to_rgb565(0x0000_00ff), 0x001f);
        assert_eq!(xrgb8888_to_xbgr8888(0x0012_3456), 0x0056_3412);
        assert_eq!(Fb0Display::expected_len(), 800 * 480);

        // Bulk scanline converters match per-pixel reference conversions bit-for-bit.
        let src = [
            0x0000_0000,
            0x00ff_0000,
            0x0000_ff00,
            0x0000_00ff,
            0x0012_3456,
        ];
        let mut xbgr = [0u32; 5];
        convert_row_xrgb8888_to_xbgr8888(&src, &mut xbgr);
        for (got, &px) in xbgr.iter().zip(src.iter()) {
            assert_eq!(*got, xrgb8888_to_xbgr8888(px));
        }
        let mut rgb565 = [0u16; 5];
        convert_row_xrgb8888_to_rgb565(&src, &mut rgb565);
        for (got, &px) in rgb565.iter().zip(src.iter()) {
            assert_eq!(*got, xrgb8888_to_rgb565(px));
        }

        // `FBIOPAN_DISPLAY` runs on first frame or non-zero offset, skipped on steady page-0 redraws.
        assert!(should_pan_fb0(false, 0, 0));
        assert!(!should_pan_fb0(true, 0, 0));
        assert!(should_pan_fb0(true, 0, 480));
        assert!(should_pan_fb0(true, 16, 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fbdev_uapi_constants_match_kernel_headers() {
        assert_eq!(linux_fb0::FBIOGET_VSCREENINFO, 0x4600);
        assert_eq!(linux_fb0::FBIOPUT_VSCREENINFO, 0x4601);
        assert_eq!(linux_fb0::FBIOGET_FSCREENINFO, 0x4602);
        assert_eq!(linux_fb0::FBIOPAN_DISPLAY, 0x4606);
        assert_eq!(linux_fb0::FBIOBLANK, 0x4611);
        assert_eq!(linux_fb0::FB_ACTIVATE_NOW, 0);
        assert_eq!(linux_fb0::FB_ACTIVATE_FORCE, 128);
        assert_eq!(linux_fb0::FB_BLANK_UNBLANK, 0);
        assert_eq!(linux_fb0::FB_BLANK_POWERDOWN, 4);
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        assert_eq!(linux_fb0::O_NOFOLLOW, 0o100000);
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        assert_eq!(linux_fb0::O_NOFOLLOW, 0o400000);
    }
}
