// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure 2D / CPU framebuffer [`Display`] surface (zero EGL, zero Mesa, zero libdrm, zero X11).
//!
//! Auto-detects the runtime environment in [`Display::open`]:
//! - Inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM` set): writes directly into `mzd_protocol::DisplayShmGuest`.
//! - On Mazda Linux (`$MZD_DRM_DEVICE` or `/dev/dri/card0..=card7` KMS scan preferring LVDS):
//!   allocates double-buffered `XRGB8888` dumb buffers using pure `libc` DRM ioctls (`mmap64`-safe
//!   on 32-bit ARMv7) and presents via `DRM_IOCTL_MODE_SETCRTC` with clean `drop_master()` /
//!   `reclaim_master()` for `EvtYieldDrmMaster`.

use crate::drm_common::{env_sim_display_shm, DisplayBackendKind, DEFAULT_HEIGHT, DEFAULT_WIDTH};
use crate::error::DisplayError;
use mzd_protocol::DisplayShmGuest;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};

enum InnerDisplay {
    SimShm(SimShmDisplay),
    #[cfg(target_os = "linux")]
    DrmKms(Box<linux_drm::DrmDumbDisplay>),
}

/// Pure 2D CPU framebuffer display surface (`800×480` on Mazda Connect Gen-1).
///
/// Zero EGL, Mesa, libdrm, or X11 dependencies — ideal for minimal 2D Guests, diagnostic tools,
/// and recovery UIs that render into a CPU pixel buffer.
pub struct Display {
    inner: InnerDisplay,
}

impl Display {
    /// Auto-detect and open the active display surface.
    ///
    /// - When `$MZD_SIM_DISPLAY_SHM` is set and non-empty (inside `mzd-vm`), opens the
    ///   ping-pong `display.shm` framebuffer.
    /// - Otherwise on Linux, opens `$MZD_DRM_DEVICE` (falling back to scanning
    ///   `/dev/dri/card0..=card7` for a connected KMS node, preferring LVDS).
    pub fn open() -> Result<Self, DisplayError> {
        if let Some(shm_path) = env_sim_display_shm() {
            return Self::open_sim_shm(&shm_path);
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: InnerDisplay::DrmKms(Box::new(linux_drm::DrmDumbDisplay::open_auto()?)),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(DisplayError::NoBackend(
                "set $MZD_SIM_DISPLAY_SHM (run inside mzd-vm) on non-Linux hosts".to_string(),
            ))
        }
    }

    /// Explicitly open a `mzd-vm` `$MZD_SIM_DISPLAY_SHM` framebuffer at `path`.
    pub fn open_sim_shm(path: &Path) -> Result<Self, DisplayError> {
        let guest = DisplayShmGuest::open(path)?;
        Ok(Self {
            inner: InnerDisplay::SimShm(SimShmDisplay {
                guest,
                path: path.to_path_buf(),
                master_held: true,
            }),
        })
    }

    /// Explicitly open a Linux DRM/KMS device node (e.g. `/dev/dri/card1`) using pure `libc`
    /// dumb-buffer ioctls.
    #[cfg(target_os = "linux")]
    pub fn open_drm_path(path: &Path) -> Result<Self, DisplayError> {
        Ok(Self {
            inner: InnerDisplay::DrmKms(Box::new(linux_drm::DrmDumbDisplay::open_path(path)?)),
        })
    }

    /// Active display width in pixels (`800` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn width(&self) -> u32 {
        match &self.inner {
            InnerDisplay::SimShm(_) => DEFAULT_WIDTH,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.width,
        }
    }

    /// Active display height in pixels (`480` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn height(&self) -> u32 {
        match &self.inner {
            InnerDisplay::SimShm(_) => DEFAULT_HEIGHT,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.height,
        }
    }

    /// Active transport backend ([`DisplayBackendKind::SimShm`] or [`DisplayBackendKind::DrmKms`]).
    #[inline]
    pub fn backend(&self) -> DisplayBackendKind {
        match &self.inner {
            InnerDisplay::SimShm(_) => DisplayBackendKind::SimShm,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(_) => DisplayBackendKind::DrmKms,
        }
    }

    /// Underlying device or shared-memory file path.
    #[inline]
    pub fn device_path(&self) -> &Path {
        match &self.inner {
            InnerDisplay::SimShm(s) => &s.path,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => &d.path,
        }
    }

    /// Raw Linux DRM file descriptor, or `None` when running on `$MZD_SIM_DISPLAY_SHM`.
    #[inline]
    pub fn drm_fd(&self) -> Option<RawFd> {
        match &self.inner {
            InnerDisplay::SimShm(_) => None,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => Some(d.drm_fd()),
        }
    }

    /// Returns `true` while this display holds DRM master (i.e. not yielded via `drop_master()`).
    #[inline]
    pub fn is_master(&self) -> bool {
        match &self.inner {
            InnerDisplay::SimShm(s) => s.master_held,
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.master_held,
        }
    }

    /// Present a `width() * height()` slice of `XRGB8888` (`0x00RRGGBB`) pixels (accepts
    /// `&[u32; 800 * 480]` directly via array-to-slice coercion as well as `&[u32]`).
    ///
    /// Zero heap allocations in the hot loop.
    pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        let expected = (self.width() as usize).saturating_mul(self.height() as usize);
        if pixels.len() != expected {
            return Err(DisplayError::InvalidInput(format!(
                "expected {expected} XRGB8888 pixels ({}x{}), got {}",
                self.width(),
                self.height(),
                pixels.len()
            )));
        }
        match &mut self.inner {
            InnerDisplay::SimShm(s) => s.present_xrgb8888(pixels),
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.present_xrgb8888(pixels),
        }
    }

    /// Present a `width() * height() * 4` byte slice of packed `RGBA8888` (`[R, G, B, A]`) pixels.
    ///
    /// Zero heap allocations in the hot loop.
    pub fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        let expected = (self.width() as usize)
            .saturating_mul(self.height() as usize)
            .saturating_mul(4);
        if bytes.len() != expected {
            return Err(DisplayError::InvalidInput(format!(
                "expected {expected} RGBA8888 bytes ({}x{}x4), got {}",
                self.width(),
                self.height(),
                bytes.len()
            )));
        }
        match &mut self.inner {
            InnerDisplay::SimShm(s) => s.present_rgba8888(bytes),
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.present_rgba8888(bytes),
        }
    }

    /// Relinquish DRM master cleanly (e.g. upon `EvtYieldDrmMaster` before replying
    /// `CmdDrmYielded` within `150 ms` for FMVSS 111 Reverse failover).
    ///
    /// Idempotent if already dropped. Subsequent `present_*` calls fail with
    /// [`DisplayError::MasterDropped`] until [`Self::reclaim_master`] succeeds.
    pub fn drop_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            InnerDisplay::SimShm(s) => {
                s.master_held = false;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.drop_master(),
        }
    }

    /// Reclaim DRM master after `mzdd` finishes Reverse failover and `CmdClaimDrmMaster`
    /// succeeds. Idempotent if already master; the next `present_*` restores CRTC scanout.
    pub fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            InnerDisplay::SimShm(s) => {
                s.master_held = true;
                Ok(())
            }
            #[cfg(target_os = "linux")]
            InnerDisplay::DrmKms(d) => d.reclaim_master(),
        }
    }
}

impl crate::DrmMasterControl for Display {
    #[inline]
    fn is_master(&self) -> bool {
        Display::is_master(self)
    }

    #[inline]
    fn drop_master(&mut self) -> Result<(), DisplayError> {
        Display::drop_master(self)
    }

    #[inline]
    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        Display::reclaim_master(self)
    }
}

struct SimShmDisplay {
    guest: DisplayShmGuest,
    path: PathBuf,
    master_held: bool,
}

impl SimShmDisplay {
    fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        self.guest.present_xrgb8888(pixels)?;
        Ok(())
    }

    fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
        if !self.master_held {
            return Err(DisplayError::MasterDropped);
        }
        self.guest.present_rgba8888(bytes)?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod linux_drm {
    use crate::drm_common::{
        env_drm_device, select_kms_card, DrmCardProbe, DRM_FORMAT_XRGB8888, KMS_DISCOVERY_POLL,
        KMS_DISCOVERY_TIMEOUT, MAX_DRM_CARD_SCAN,
    };
    use crate::error::DisplayError;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::size_of;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::thread;
    use std::time::Instant;

    // Exact Linux UAPI DRM ioctl numbers (verified against armhf & aarch64 <drm/drm.h>).
    const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x0000_641e;
    const DRM_IOCTL_DROP_MASTER: libc::c_ulong = 0x0000_641f;
    const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc040_64a0;
    const DRM_IOCTL_MODE_GETCRTC: libc::c_ulong = 0xc068_64a1;
    const DRM_IOCTL_MODE_SETCRTC: libc::c_ulong = 0xc068_64a2;
    const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc014_64a6;
    const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc050_64a7;
    const DRM_IOCTL_MODE_ADDFB: libc::c_ulong = 0xc01c_64ae;
    const DRM_IOCTL_MODE_RMFB: libc::c_ulong = 0xc004_64af;
    const DRM_IOCTL_MODE_CREATE_DUMB: libc::c_ulong = 0xc020_64b2;
    const DRM_IOCTL_MODE_MAP_DUMB: libc::c_ulong = 0xc010_64b3;
    const DRM_IOCTL_MODE_DESTROY_DUMB: libc::c_ulong = 0xc004_64b4;
    const DRM_IOCTL_MODE_ADDFB2: libc::c_ulong = 0xc068_64b8;

    const DRM_MODE_CONNECTED: u32 = 1;
    const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
    const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;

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
    #[derive(Clone, Copy, Default)]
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
    struct DrmModeFbCmd {
        fb_id: u32,
        width: u32,
        height: u32,
        pitch: u32,
        bpp: u32,
        depth: u32,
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

    // Compile-time Linux UAPI ABI size proofs (identical across ARMv7 and x86_64/aarch64).
    const _: () = {
        assert!(size_of::<DrmModeCardRes>() == 64);
        assert!(size_of::<DrmModeModeInfo>() == 68);
        assert!(size_of::<DrmModeGetConnector>() == 80);
        assert!(size_of::<DrmModeGetEncoder>() == 20);
        assert!(size_of::<DrmModeCrtc>() == 104);
        assert!(size_of::<DrmModeCreateDumb>() == 32);
        assert!(size_of::<DrmModeMapDumb>() == 16);
        assert!(size_of::<DrmModeDestroyDumb>() == 4);
        assert!(size_of::<DrmModeFbCmd>() == 28);
        assert!(size_of::<DrmModeFbCmd2>() == 104);
    };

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

    fn drm_ioctl_noarg(fd: RawFd, req: libc::c_ulong) -> io::Result<()> {
        loop {
            if unsafe { libc::ioctl(fd, req as _) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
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

    struct DiscoveredCard {
        file: File,
        conn_id: u32,
        crtc_id: u32,
        mode: DrmModeModeInfo,
    }

    pub struct DrmDumbDisplay {
        file: File,
        pub path: PathBuf,
        pub width: u32,
        pub height: u32,
        crtc_id: u32,
        conn_id: u32,
        mode: DrmModeModeInfo,
        saved_crtc: Option<DrmModeCrtc>,
        bufs: [DumbBuf; 2],
        front: usize,
        pub master_held: bool,
    }

    // SAFETY: `DrmDumbDisplay` owns its DRM master fd and private dumb-buffer mmap pointers.
    unsafe impl Send for DrmDumbDisplay {}

    impl DrmDumbDisplay {
        pub fn open_auto() -> Result<Self, DisplayError> {
            if let Some(env_path) = env_drm_device() {
                if let Ok(disp) = Self::open_path(&env_path) {
                    return Ok(disp);
                }
            }

            if !Path::new("/dev/dri").exists() {
                return Err(DisplayError::NoBackend(
                    "neither $MZD_SIM_DISPLAY_SHM nor /dev/dri is present".to_string(),
                ));
            }

            let t0 = Instant::now();
            let mut last_err =
                String::from("no connected KMS DRM display card found (card indices 0..=7)");

            loop {
                let mut probes = Vec::with_capacity(MAX_DRM_CARD_SCAN);
                let mut details: [Option<DiscoveredCard>; MAX_DRM_CARD_SCAN] =
                    std::array::from_fn(|_| None);

                for (idx, detail_slot) in details.iter_mut().enumerate() {
                    let path = PathBuf::from(format!("/dev/dri/card{idx}"));
                    let Ok(file) = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .custom_flags(libc::O_CLOEXEC)
                        .open(&path)
                    else {
                        continue;
                    };
                    match Self::probe_kms_fd(file.as_raw_fd()) {
                        Ok((is_lvds, conn_id, crtc_id, mode)) => {
                            probes.push(DrmCardProbe {
                                card_index: idx,
                                has_kms: true,
                                is_lvds,
                            });
                            *detail_slot = Some(DiscoveredCard {
                                file,
                                conn_id,
                                crtc_id,
                                mode,
                            });
                        }
                        Err(e) => {
                            probes.push(DrmCardProbe {
                                card_index: idx,
                                has_kms: false,
                                is_lvds: false,
                            });
                            last_err = format!("{}: {e}", path.display());
                        }
                    }
                }

                if let Some(chosen_idx) = select_kms_card(&probes) {
                    let path = PathBuf::from(format!("/dev/dri/card{chosen_idx}"));
                    if let Some(card) = details[chosen_idx].take() {
                        drop(details);
                        return Self::from_discovered(path, card);
                    }
                    return Self::open_path(&path);
                }

                if t0.elapsed() >= KMS_DISCOVERY_TIMEOUT {
                    return Err(DisplayError::NoBackend(format!(
                        "no connected KMS card across card0..={} after {} ms (last: {last_err})",
                        MAX_DRM_CARD_SCAN - 1,
                        t0.elapsed().as_millis()
                    )));
                }
                thread::sleep(KMS_DISCOVERY_POLL);
            }
        }

        pub fn open_path(path: &Path) -> Result<Self, DisplayError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open(path)
                .map_err(|e| DisplayError::Drm(format!("open {} failed: {e}", path.display())))?;
            let (_is_lvds, conn_id, crtc_id, mode) = Self::probe_kms_fd(file.as_raw_fd())?;
            Self::from_discovered(
                path.to_path_buf(),
                DiscoveredCard {
                    file,
                    conn_id,
                    crtc_id,
                    mode,
                },
            )
        }

        fn from_discovered(path: PathBuf, card: DiscoveredCard) -> Result<Self, DisplayError> {
            let fd = card.file.as_raw_fd();
            let width = u32::from(card.mode.hdisplay);
            let height = u32::from(card.mode.vdisplay);
            if width == 0 || height == 0 {
                return Err(DisplayError::Drm(format!(
                    "invalid KMS mode {}x{} on {}",
                    width,
                    height,
                    path.display()
                )));
            }

            // Probe kernel DRM master truthfully on open: `SET_MASTER` is a harmless no-op when
            // already held or acquires master if free, and returns EACCES/EBUSY without disturbing
            // Layer 1 when `mzdd` currently holds `DRM_FAILOVER` (e.g. cold-boot Reverse).
            let master_held = drm_ioctl_noarg(fd, DRM_IOCTL_SET_MASTER).is_ok();

            let mut saved = DrmModeCrtc {
                crtc_id: card.crtc_id,
                ..Default::default()
            };
            let saved_crtc = if master_held
                && drm_ioctl(fd, DRM_IOCTL_MODE_GETCRTC, &mut saved).is_ok()
                && saved.mode_valid != 0
                && saved.fb_id != 0
            {
                Some(saved)
            } else {
                None
            };

            let b0 = Self::alloc_buf(fd, width, height)?;
            let b1 = match Self::alloc_buf(fd, width, height) {
                Ok(b) => b,
                Err(e) => {
                    Self::free_buf(fd, &b0);
                    return Err(e);
                }
            };

            Ok(Self {
                file: card.file,
                path,
                width,
                height,
                crtc_id: card.crtc_id,
                conn_id: card.conn_id,
                mode: card.mode,
                saved_crtc,
                bufs: [b0, b1],
                front: 0,
                master_held,
            })
        }

        fn probe_kms_fd(fd: RawFd) -> Result<(bool, u32, u32, DrmModeModeInfo), DisplayError> {
            let mut res = DrmModeCardRes::default();
            drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
                .map_err(|e| DisplayError::Drm(format!("GETRESOURCES failed: {e}")))?;
            if res.count_connectors == 0 || res.count_crtcs == 0 {
                return Err(DisplayError::Drm(
                    "DRM device exposes no connectors or CRTCs".to_string(),
                ));
            }
            let mut crtcs = vec![0u32; res.count_crtcs as usize];
            let mut conns = vec![0u32; res.count_connectors as usize];
            let mut encs = vec![0u32; res.count_encoders.max(1) as usize];
            let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
            res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
            res.connector_id_ptr = conns.as_mut_ptr() as u64;
            res.encoder_id_ptr = encs.as_mut_ptr() as u64;
            res.fb_id_ptr = fbs.as_mut_ptr() as u64;
            drm_ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res)
                .map_err(|e| DisplayError::Drm(format!("GETRESOURCES(arrays) failed: {e}")))?;

            let n_crtcs = (res.count_crtcs as usize).min(crtcs.len());
            let n_conns = (res.count_connectors as usize).min(conns.len());
            let crtcs = &crtcs[..n_crtcs];
            let conns = &conns[..n_conns];
            if crtcs.is_empty() || conns.is_empty() {
                return Err(DisplayError::Drm(
                    "DRM device returned empty CRTCs or connectors".to_string(),
                ));
            }

            let mut best: Option<(bool, u32, u32, DrmModeModeInfo)> = None;
            for &cid in conns {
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
                let n_modes = (c.count_modes as usize).min(modes.len());
                if n_modes == 0 {
                    continue;
                }
                let modes = &modes[..n_modes];

                // Prefer native 800x480@60 LVDS mode, then 800x480, then preferred flag, else first.
                let chosen_mode = modes
                    .iter()
                    .find(|m| m.hdisplay == 800 && m.vdisplay == 480 && m.vrefresh >= 58)
                    .or_else(|| {
                        modes
                            .iter()
                            .find(|m| m.hdisplay == 800 && m.vdisplay == 480)
                    })
                    .or_else(|| {
                        modes
                            .iter()
                            .find(|m| (m.type_ & DRM_MODE_TYPE_PREFERRED) != 0)
                    })
                    .copied()
                    .unwrap_or(modes[0]);

                let mut crtc_id = crtcs[0];
                if c.encoder_id != 0 {
                    let mut e = DrmModeGetEncoder {
                        encoder_id: c.encoder_id,
                        ..Default::default()
                    };
                    if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok() {
                        if e.crtc_id != 0 {
                            crtc_id = e.crtc_id;
                        } else if e.possible_crtcs != 0 {
                            for (idx, &cr) in crtcs.iter().take(32).enumerate() {
                                if (e.possible_crtcs & (1u32 << idx)) != 0 {
                                    crtc_id = cr;
                                    break;
                                }
                            }
                        }
                    }
                } else if c.count_encoders > 0 {
                    let n_encs = (c.count_encoders as usize).min(c_encs.len());
                    for &eid in &c_encs[..n_encs] {
                        let mut e = DrmModeGetEncoder {
                            encoder_id: eid,
                            ..Default::default()
                        };
                        if drm_ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut e).is_ok()
                            && e.possible_crtcs != 0
                        {
                            for (idx, &cr) in crtcs.iter().take(32).enumerate() {
                                if (e.possible_crtcs & (1u32 << idx)) != 0 {
                                    crtc_id = cr;
                                    break;
                                }
                            }
                            break;
                        }
                    }
                }

                let is_lvds = c.connector_type == DRM_MODE_CONNECTOR_LVDS;
                let candidate = (is_lvds, cid, crtc_id, chosen_mode);
                if is_lvds {
                    best = Some(candidate);
                    break;
                } else if best.is_none() {
                    best = Some(candidate);
                }
            }

            best.ok_or_else(|| {
                DisplayError::Drm("no connected DRM display connector found".to_string())
            })
        }

        fn alloc_buf(fd: RawFd, width: u32, height: u32) -> Result<DumbBuf, DisplayError> {
            let w = width as usize;
            let h = height as usize;
            let mut create = DrmModeCreateDumb {
                width,
                height,
                bpp: 32,
                ..Default::default()
            };
            drm_ioctl(fd, DRM_IOCTL_MODE_CREATE_DUMB, &mut create).map_err(|e| {
                DisplayError::Drm(format!("CREATE_DUMB({width}x{height}) failed: {e}"))
            })?;

            let destroy_handle = |handle: u32| {
                let mut d = DrmModeDestroyDumb { handle };
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_DESTROY_DUMB, &mut d);
            };

            let pitch = create.pitch as usize;
            let size = usize::try_from(create.size).map_err(|_| {
                destroy_handle(create.handle);
                DisplayError::Drm("dumb buffer size overflows usize".to_string())
            })?;
            let Some(min_row) = w.checked_mul(4) else {
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(
                    "dumb buffer row width overflow".to_string(),
                ));
            };
            let Some(min_size) = pitch.checked_mul(h) else {
                destroy_handle(create.handle);
                return Err(DisplayError::Drm("dumb buffer size overflow".to_string()));
            };
            if pitch < min_row || (pitch % 4) != 0 || size < min_size {
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(format!(
                    "invalid dumb buffer geometry: pitch={pitch} size={size} for {width}x{height}"
                )));
            }

            let mut fb2 = DrmModeFbCmd2 {
                width,
                height,
                pixel_format: DRM_FORMAT_XRGB8888,
                handles: [create.handle, 0, 0, 0],
                pitches: [create.pitch, 0, 0, 0],
                ..Default::default()
            };
            let fb_id = if drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB2, &mut fb2).is_ok() {
                fb2.fb_id
            } else {
                let mut fb1 = DrmModeFbCmd {
                    width,
                    height,
                    pitch: create.pitch,
                    bpp: 32,
                    depth: 24,
                    handle: create.handle,
                    ..Default::default()
                };
                if let Err(e) = drm_ioctl(fd, DRM_IOCTL_MODE_ADDFB, &mut fb1) {
                    destroy_handle(create.handle);
                    return Err(DisplayError::Drm(format!("ADDFB2 and ADDFB failed: {e}")));
                }
                fb1.fb_id
            };

            let mut map_req = DrmModeMapDumb {
                handle: create.handle,
                ..Default::default()
            };
            if let Err(e) = drm_ioctl(fd, DRM_IOCTL_MODE_MAP_DUMB, &mut map_req) {
                let mut rm = fb_id;
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(format!("MAP_DUMB failed: {e}")));
            }

            let ptr = unsafe { mmap_drm_offset(fd, size, map_req.offset) };
            if ptr == libc::MAP_FAILED {
                let err = io::Error::last_os_error();
                let mut rm = fb_id;
                let _ = drm_ioctl(fd, DRM_IOCTL_MODE_RMFB, &mut rm);
                destroy_handle(create.handle);
                return Err(DisplayError::Drm(format!("mmap dumb buffer failed: {err}")));
            }

            Ok(DumbBuf {
                handle: create.handle,
                fb_id,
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

        #[inline]
        pub fn drm_fd(&self) -> RawFd {
            self.file.as_raw_fd()
        }

        pub fn present_xrgb8888(&mut self, pixels: &[u32]) -> Result<(), DisplayError> {
            if !self.master_held {
                return Err(DisplayError::MasterDropped);
            }
            let w = self.width as usize;
            let h = self.height as usize;
            let back = 1 - self.front;
            let buf = &self.bufs[back];
            let stride_px = buf.pitch / 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
            if stride_px == w {
                dst[..w * h].copy_from_slice(pixels);
            } else {
                for y in 0..h {
                    dst[y * stride_px..y * stride_px + w]
                        .copy_from_slice(&pixels[y * w..(y + 1) * w]);
                }
            }
            self.set_crtc_and_flip(back)
        }

        pub fn present_rgba8888(&mut self, bytes: &[u8]) -> Result<(), DisplayError> {
            if !self.master_held {
                return Err(DisplayError::MasterDropped);
            }
            let w = self.width as usize;
            let h = self.height as usize;
            let back = 1 - self.front;
            let buf = &self.bufs[back];
            let stride_px = buf.pitch / 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(buf.map, stride_px * h) };
            for y in 0..h {
                let src_row = &bytes[y * w * 4..(y + 1) * w * 4];
                let dst_row = &mut dst[y * stride_px..y * stride_px + w];
                for (px, rgba) in dst_row.iter_mut().zip(src_row.chunks_exact(4)) {
                    *px =
                        (u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]);
                }
            }
            self.set_crtc_and_flip(back)
        }

        fn set_crtc_and_flip(&mut self, back: usize) -> Result<(), DisplayError> {
            let conn = self.conn_id;
            let mut crtc = DrmModeCrtc {
                set_connectors_ptr: &conn as *const u32 as u64,
                count_connectors: 1,
                crtc_id: self.crtc_id,
                fb_id: self.bufs[back].fb_id,
                mode_valid: 1,
                mode: self.mode,
                ..Default::default()
            };
            drm_ioctl(self.file.as_raw_fd(), DRM_IOCTL_MODE_SETCRTC, &mut crtc).map_err(|e| {
                DisplayError::Drm(format!(
                    "DRM_IOCTL_MODE_SETCRTC(crtc={}, fb={}) failed: {e}",
                    self.crtc_id, self.bufs[back].fb_id
                ))
            })?;
            self.front = back;
            Ok(())
        }

        pub fn drop_master(&mut self) -> Result<(), DisplayError> {
            if !self.master_held {
                return Ok(());
            }
            drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_DROP_MASTER)
                .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_DROP_MASTER failed: {e}")))?;
            self.master_held = false;
            Ok(())
        }

        pub fn reclaim_master(&mut self) -> Result<(), DisplayError> {
            if self.master_held {
                return Ok(());
            }
            drm_ioctl_noarg(self.file.as_raw_fd(), DRM_IOCTL_SET_MASTER)
                .map_err(|e| DisplayError::Drm(format!("DRM_IOCTL_SET_MASTER failed: {e}")))?;
            self.master_held = true;
            Ok(())
        }
    }

    impl Drop for DrmDumbDisplay {
        fn drop(&mut self) {
            let fd = self.file.as_raw_fd();
            if self.master_held {
                if let Some(mut saved) = self.saved_crtc.take() {
                    let conn = self.conn_id;
                    saved.set_connectors_ptr = &conn as *const u32 as u64;
                    saved.count_connectors = 1;
                    let _ = drm_ioctl(fd, DRM_IOCTL_MODE_SETCRTC, &mut saved);
                }
            }
            Self::free_buf(fd, &self.bufs[0]);
            Self::free_buf(fd, &self.bufs[1]);
            if self.master_held {
                let _ = drm_ioctl_noarg(fd, DRM_IOCTL_DROP_MASTER);
            }
        }
    }
}
