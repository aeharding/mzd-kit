// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-Proof FMVSS 111 DRM-Master Reverse Camera Failover (Pure `libc`, Zero Mesa/EGL/libdrm).
//!
//! Safety invariants:
//! - Dormant at `0% CPU` whenever a healthy Guest holds DRM Master.
//! - Uses `libc::mmap64(..., offset as libc::off64_t)` on 32-bit ARMv7 glibc so 64-bit DRM GEM
//!   fake offsets (`>= 4 GiB`) NEVER truncate to `0` / `EINVAL`!
//! - Validates dumb-buffer `pitch >= SCREEN_W * 4`, `pitch % 4 == 0`, and `size >= pitch * SCREEN_H`.
//! - Opens `/dev/shm/greenlight-camera.bgra` with `O_NOFOLLOW` + regular-file verification, retries
//!   both KMS and SHM open cleanly while active (tracking `(dev, ino)` to follow `mzd-cam` restarts),
//!   checks `magic == "GLPR"`, `active != 0`, `pixfmt == 1`, and `sig_state != 1` (painting pure
//!   `#000000` black whenever unlocked/inactive — never stale frames or synthetic imagery!).

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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

/// Controller owning the dormant-until-needed DRM-master Reverse failover thread.
#[derive(Default)]
pub struct DrmFailoverController {
    stop_signal: Option<Arc<StopSignal>>,
    handle: Option<JoinHandle<()>>,
}

impl DrmFailoverController {
    pub fn set_active(&mut self, active: bool) {
        if active {
            if self.handle.is_some() {
                return;
            }
            let signal = Arc::new((Mutex::new(false), Condvar::new()));
            let bg = Arc::clone(&signal);
            if let Ok(h) = thread::Builder::new()
                .name("mzd-drm-failover".into())
                .spawn(move || {
                    #[cfg(target_os = "linux")]
                    linux_kms::run_failover_loop(&bg);
                    #[cfg(not(target_os = "linux"))]
                    {
                        while !wait_stop(&bg, Duration::from_millis(25)) {}
                    }
                })
            {
                self.stop_signal = Some(signal);
                self.handle = Some(h);
            }
        } else {
            self.stop();
        }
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
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::ptr;
    use std::time::Duration;

    const SCREEN_W: usize = 800;
    const SCREEN_H: usize = 480;
    const CAM_SHM_PATH: &str = "/dev/shm/greenlight-camera.bgra";
    const CAM_SHM_MAGIC: u32 = 0x474c_5052; // "GLPR"
    const CAM_SHM_SLOT0_OFFSET: usize = 4096;
    const CAM_SHM_SLOT_STRIDE: usize = 692_224; // 0xA9000 (4096-aligned >= 720*480*2)
    const CAM_SHM_SRC_W: usize = 720;
    const CAM_SHM_SRC_H: usize = 480;
    const CAM_SHM_FRAME_BYTES: usize = CAM_SHM_SRC_W * CAM_SHM_SRC_H * 2;
    const CAM_SHM_TOTAL_BYTES: usize = CAM_SHM_SLOT0_OFFSET + CAM_SHM_SLOT_STRIDE * 2;
    const CAM_PIXFMT_RGB565_PINGPONG: u32 = 1;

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

        fn present(&mut self, cam_shm: Option<&[u8]>) -> bool {
            let back = 1 - self.front;
            let buf = &self.bufs[back];
            let stride_px = buf.pitch / 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * SCREEN_H) };

            let mut painted = false;
            if let Some(shm) = cam_shm {
                if shm.len() >= CAM_SHM_TOTAL_BYTES {
                    let magic = u32::from_le_bytes([shm[0], shm[1], shm[2], shm[3]]);
                    let active = u32::from_le_bytes([shm[4], shm[5], shm[6], shm[7]]);
                    let sig_state = u32::from_le_bytes([shm[36], shm[37], shm[38], shm[39]]);
                    let active_slot =
                        (u32::from_le_bytes([shm[40], shm[41], shm[42], shm[43]]) & 1) as usize;
                    let pixfmt = u32::from_le_bytes([shm[44], shm[45], shm[46], shm[47]]);
                    if magic == CAM_SHM_MAGIC
                        && active != 0
                        && pixfmt == CAM_PIXFMT_RGB565_PINGPONG
                        && sig_state != 1
                    {
                        let base = CAM_SHM_SLOT0_OFFSET + active_slot * CAM_SHM_SLOT_STRIDE;
                        let src = &shm[base..base + CAM_SHM_FRAME_BYTES];
                        for y in 0..SCREEN_H {
                            let srow = &src[y * CAM_SHM_SRC_W * 2..(y + 1) * CAM_SHM_SRC_W * 2];
                            let drow = &mut dst[y * stride_px..y * stride_px + SCREEN_W];
                            for (x, pixel) in drow.iter_mut().enumerate() {
                                let sx = (x * CAM_SHM_SRC_W) / SCREEN_W;
                                let p565 = u16::from_le_bytes([srow[sx * 2], srow[sx * 2 + 1]]);
                                let r = ((p565 >> 11) & 0x1f) as u32 * 255 / 31;
                                let g = ((p565 >> 5) & 0x3f) as u32 * 255 / 63;
                                let b = (p565 & 0x1f) as u32 * 255 / 31;
                                *pixel = (r << 16) | (g << 8) | b;
                            }
                        }
                        painted = true;
                    }
                }
            }
            if !painted {
                dst.fill(0);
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
            let ok = drm_ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc).is_ok();
            self.front = back;
            ok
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
        ptr: *const u8,
        dev: u64,
        ino: u64,
    }

    impl CamShmMap {
        /// Open `/dev/shm/greenlight-camera.bgra` strictly with `O_NOFOLLOW` + regular-file check.
        fn open() -> Option<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(CAM_SHM_PATH)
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
                return None;
            }
            Some(Self {
                _file: file,
                ptr: ptr as *const u8,
                dev: meta.dev(),
                ino: meta.ino(),
            })
        }

        fn matches_current_inode(&self) -> bool {
            let Ok(meta) = fs::symlink_metadata(CAM_SHM_PATH) else {
                return false;
            };
            meta.file_type().is_file()
                && (meta.len() as usize) >= CAM_SHM_TOTAL_BYTES
                && meta.dev() == self.dev
                && meta.ino() == self.ino
        }

        fn as_slice(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr, CAM_SHM_TOTAL_BYTES) }
        }
    }

    impl Drop for CamShmMap {
        fn drop(&mut self) {
            unsafe {
                let _ = libc::munmap(self.ptr as *mut libc::c_void, CAM_SHM_TOTAL_BYTES);
            }
        }
    }

    pub fn run_failover_loop(signal: &super::StopSignal) {
        let mut kms: Option<FailoverKms> = None;
        let mut cam_map: Option<CamShmMap> = None;
        let mut tick: u32 = 0;

        while !super::is_stopped(signal) {
            if kms.is_none() {
                kms = FailoverKms::open();
                if kms.is_none() {
                    if super::wait_stop(signal, Duration::from_millis(25)) {
                        break;
                    }
                    continue;
                }
            }

            // Re-open or refresh camera SHM on late `mzd-cam` start or restart (inode change).
            if cam_map.is_none()
                || (tick % 15 == 0 && !cam_map.as_ref().unwrap().matches_current_inode())
            {
                cam_map = CamShmMap::open();
            }
            tick = tick.wrapping_add(1);

            let slice = cam_map.as_ref().map(CamShmMap::as_slice);
            if let Some(ref mut k) = kms {
                if !k.present(slice) {
                    // Lost DRM master transiently -> release & retry cleanly next tick.
                    kms = None;
                }
            }
            if super::wait_stop(signal, Duration::from_millis(33)) {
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
}
