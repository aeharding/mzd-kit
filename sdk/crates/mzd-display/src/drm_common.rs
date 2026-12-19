// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared DRM/KMS discovery, VSync telemetry, and double-buffer page-flip ownership state.

use std::os::unix::io::RawFd;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

/// Native Mazda Connect Gen-1 7" LVDS panel width (`800` px).
pub const DEFAULT_WIDTH: u32 = mzd_protocol::DISPLAY_SHM_WIDTH;
/// Native Mazda Connect Gen-1 7" LVDS panel height (`480` px).
pub const DEFAULT_HEIGHT: u32 = mzd_protocol::DISPLAY_SHM_HEIGHT;
/// Pixel count of one `800×480` framebuffer (`384,000` pixels).
pub const PIXEL_COUNT: usize = mzd_protocol::DISPLAY_SHM_PIXEL_COUNT;

/// FourCC code `'XR24'` (`DRM_FORMAT_XRGB8888` / `GBM_FORMAT_XRGB8888`).
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// FourCC code `'AR24'` (`DRM_FORMAT_ARGB8888` / `GBM_FORMAT_ARGB8888`).
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// FourCC code `'NV12'` (`DRM_FORMAT_NV12`, semi-planar YUV 4:2:0 linear).
pub const DRM_FORMAT_NV12: u32 = 0x3231_564e;

/// Single-plane or multi-plane DMABUF slot descriptor for zero-GPU KMS overlay scanout
/// (e.g. i.MX6Q IPU1 `DP-FG` atomic `NV12` overlay for settled fullscreen video).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectOverlaySlotDesc {
    /// Borrowed DMABUF file descriptor (read strictly during registration).
    pub dmabuf_fd: RawFd,
    /// Active frame width in pixels (e.g. `800`).
    pub width: u32,
    /// Active frame height in pixels (e.g. `480`).
    pub height: u32,
    /// DRM FourCC code (e.g. [`DRM_FORMAT_NV12`]).
    pub fourcc: u32,
    /// Plane 0 (luma / packed RGB) stride in bytes (e.g. `800`).
    pub y_stride: u32,
    /// Plane 1 (interleaved UV chroma) byte offset (`0` for single-plane formats, `384_000` for `800×480` NV12).
    pub u_offset: u32,
    /// Plane 1 (chroma) stride in bytes (`0` for single-plane formats, `800` for `800×480` NV12).
    pub uv_stride: u32,
}

/// Validate a [`DirectOverlaySlotDesc`] and construct the 4-plane `(handles_mask, pitches, offsets)`
/// layout for `drmModeAddFB2`.
///
/// For `DRM_FORMAT_NV12`, verifies 8-byte alignment required by i.MX6Q IPUv3 IDMAC (`y_stride`,
/// `uv_stride`, and `u_offset`) and non-zero chroma layout.
pub fn validate_direct_overlay_slot(
    desc: &DirectOverlaySlotDesc,
) -> Result<(usize, [u32; 4], [u32; 4]), &'static str> {
    if desc.dmabuf_fd < 0 {
        return Err("invalid negative dmabuf_fd");
    }
    if desc.width == 0 || desc.height == 0 {
        return Err("zero overlay slot dimensions");
    }
    if desc.y_stride == 0 {
        return Err("zero y_stride");
    }
    if desc.fourcc == DRM_FORMAT_NV12 {
        if desc.uv_stride == 0 || desc.u_offset == 0 {
            return Err("NV12 slot requires non-zero u_offset and uv_stride");
        }
        if (desc.u_offset & 7) != 0 || (desc.y_stride & 7) != 0 || (desc.uv_stride & 7) != 0 {
            return Err("NV12 slot strides and u_offset must be 8-byte aligned for IPUv3 IDMAC");
        }
        if desc.y_stride < desc.width || desc.uv_stride < desc.width {
            return Err("NV12 stride smaller than frame width");
        }
        Ok((
            2,
            [desc.y_stride, desc.uv_stride, 0, 0],
            [0, desc.u_offset, 0, 0],
        ))
    } else {
        Ok((1, [desc.y_stride, 0, 0, 0], [0, 0, 0, 0]))
    }
}

/// Deduplicate GEM handles imported for a direct overlay pool and exclude any handles currently
/// owned by the GBM swapchain so `DRM_IOCTL_GEM_CLOSE` never double-closes or tears down a live
/// primary scanout buffer.
pub fn dedup_overlay_gem_handles(handles: &[u32], gbm_handles: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(handles.len());
    for &h in handles {
        if h == 0 || gbm_handles.contains(&h) || out.contains(&h) {
            continue;
        }
        out.push(h);
    }
    out
}

/// Pending asynchronous KMS flip kind governing `PageFlipTracker` GBM BO release & `DP-FG` state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PendingFlipKind {
    #[default]
    None,
    /// Normal GLES primary-plane page flip (`overlay_active == false`).
    GlesPrimary,
    /// Zero-GPU `DP-FG` overlay-only atomic flip (Primary `front_bo` stays pinned!).
    OverlayOnly,
    /// Single atomic commit flipping Primary to a new GLES FB AND disabling `DP-FG` (`FB_ID=0`).
    GlesWithOverlayDisable,
}

/// Pure-Rust state machine coordinating `DP-FG` atomic overlay activity with Primary GBM BO flips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OverlayFlipState {
    overlay_active: bool,
    pending: PendingFlipKind,
}

impl OverlayFlipState {
    pub const fn new() -> Self {
        Self {
            overlay_active: false,
            pending: PendingFlipKind::None,
        }
    }

    pub const fn is_overlay_active(&self) -> bool {
        self.overlay_active
    }

    pub const fn pending_kind(&self) -> PendingFlipKind {
        self.pending
    }

    pub fn on_gles_flip_submitted(&mut self) {
        self.pending = PendingFlipKind::GlesPrimary;
    }

    pub fn on_overlay_flip_submitted(&mut self) {
        self.overlay_active = true;
        self.pending = PendingFlipKind::OverlayOnly;
    }

    pub fn on_gles_exit_flip_submitted(&mut self) {
        self.pending = PendingFlipKind::GlesWithOverlayDisable;
    }

    /// Complete the in-flight flip at kernel VSync.
    /// Returns `true` iff a Primary-plane GBM BO flip completed and `PageFlipTracker::on_flip_completed()`
    /// should release the superseded Primary `front_bo` (`false` for pure `DP-FG` overlay flips!).
    pub fn on_flip_completed(&mut self) -> bool {
        match core::mem::take(&mut self.pending) {
            PendingFlipKind::GlesPrimary => true,
            PendingFlipKind::OverlayOnly => false,
            PendingFlipKind::GlesWithOverlayDisable => {
                self.overlay_active = false;
                true
            }
            PendingFlipKind::None => false,
        }
    }

    pub fn on_overlay_disabled_sync(&mut self) {
        self.overlay_active = false;
        if self.pending == PendingFlipKind::OverlayOnly
            || self.pending == PendingFlipKind::GlesWithOverlayDisable
        {
            self.pending = PendingFlipKind::None;
        }
    }

    pub fn reset(&mut self) {
        self.overlay_active = false;
        self.pending = PendingFlipKind::None;
    }
}

/// VSync miss threshold in microseconds (Mazda 7" LVDS runs at `60.011 Hz` = `16,664 us` nominal).
pub const VSYNC_MISS_THRESHOLD_US: u64 = 17_500;

/// Maximum number of `/dev/dri/cardN` indices scanned (`card0..=card7`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MAX_DRM_CARD_SCAN: usize = 8;

/// Bounded retry budget while waiting for `imx-drm` to finish binding behind `etnaviv`.
#[cfg(target_os = "linux")]
pub(crate) const KMS_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(1_000);
#[cfg(target_os = "linux")]
pub(crate) const KMS_DISCOVERY_POLL: Duration = Duration::from_millis(5);

/// Active display transport backend selected by `open()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackendKind {
    /// Host simulator ping-pong shared memory (`$MZD_SIM_DISPLAY_SHM`, exported by `mzd-vm`).
    SimShm,
    /// Real Linux DRM/KMS display node (`$MZD_DRM_DEVICE` or scanned `imx-drm` LVDS card).
    DrmKms,
}

/// Candidate probe result for `/dev/dri/card0..=card7` KMS node selection.
///
/// On real Mazda i.MX6Q hardware with Vivante GC2000 enabled, `etnaviv` probes first and
/// claims `card0` (`0` connectors) while `imx-drm` binds ~125 ms later on `card1`.
/// Always scan `card0..=card7`, skip render-only nodes (`!has_kms`), and prefer connected LVDS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmCardProbe {
    pub card_index: usize,
    pub has_kms: bool,
    pub is_lvds: bool,
}

/// Select the best KMS `/dev/dri/cardN` index from probed cards (prefer connected LVDS,
/// else first connected KMS card; never select a 0-connector render node like `etnaviv`).
pub fn select_kms_card(probes: &[DrmCardProbe]) -> Option<usize> {
    probes
        .iter()
        .find(|p| p.has_kms && p.is_lvds)
        .or_else(|| probes.iter().find(|p| p.has_kms))
        .map(|p| p.card_index)
}

/// Per-frame presentation timing telemetry returned by `poll_flip()` / `swap_buffers()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwapTelemetry {
    /// Elapsed microseconds between consecutive kernel VSync completions (or consecutive
    /// simulator presentations). `0` on the very first frame or immediately after reclaim.
    pub frame_delta_us: u64,
    /// `true` strictly when `frame_delta_us > VSYNC_MISS_THRESHOLD_US` (`17,500 us`).
    pub missed_vsync: bool,
    /// Elapsed microseconds spent submitting/waiting for GPU + VSync completion.
    pub gpu_wait_us: u64,
}

/// Result of a non-blocking [`crate::GlDisplay::begin_flip`] submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlipSubmission {
    /// An asynchronous kernel `drmModePageFlip` is in flight. Poll `drm_fd()` for `POLLIN`
    /// alongside input/HAL sockets, then call `poll_flip()` to complete it without blocking.
    Pending,
    /// Presentation completed synchronously (initial `drmModeSetCrtc`, CRTC recovery, or
    /// `mzd-vm` offscreen FBO readback into `$MZD_SIM_DISPLAY_SHM`).
    Completed(SwapTelemetry),
}

/// Build a [`SwapTelemetry`] sample from frame delta and GPU/VSync wait microseconds.
///
/// Flags `missed_vsync` strictly when `frame_delta_us > VSYNC_MISS_THRESHOLD_US` (`17,500 us`).
#[inline]
pub fn compute_swap_telemetry(frame_delta_us: u64, gpu_wait_us: u64) -> SwapTelemetry {
    SwapTelemetry {
        frame_delta_us,
        missed_vsync: frame_delta_us > VSYNC_MISS_THRESHOLD_US,
        gpu_wait_us,
    }
}

/// Pure-Rust scanout BO ownership state machine for `drmModePageFlip` VSync flips.
///
/// Enforces the double-buffer safety invariant:
/// - `front_bo` (currently scanning out) is NEVER released when a page flip times out.
/// - `pending_bo` (submitted to `drmModePageFlip`) is promoted to `front_bo` and the old
///   `front_bo` is returned for `gbm_surface_release_buffer` ONLY when the kernel page-flip
///   completion handler actually fires.
#[derive(Debug, Clone, Copy)]
pub struct PageFlipTracker<B: Copy> {
    front_bo: Option<B>,
    pending_bo: Option<B>,
}

impl<B: Copy> Default for PageFlipTracker<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: Copy> PageFlipTracker<B> {
    pub const fn new() -> Self {
        Self {
            front_bo: None,
            pending_bo: None,
        }
    }

    pub const fn has_pending_flip(&self) -> bool {
        self.pending_bo.is_some()
    }

    /// Record the initial `drmModeSetCrtc` scanout buffer (or first modeset after reclaim).
    pub fn on_initial_modeset(&mut self, bo: B) -> Option<B> {
        self.front_bo.replace(bo)
    }

    /// Record a BO submitted to `drmModePageFlip` (prior `front_bo` stays pinned until VSync).
    pub fn on_flip_submitted(&mut self, next_bo: B) {
        debug_assert!(self.pending_bo.is_none(), "overlapping page flip submitted");
        self.pending_bo = Some(next_bo);
    }

    /// Called ONLY after `drmHandleEvent` / `page_flip_handler` confirms kernel VSync latch.
    /// Promotes `pending_bo` to `front_bo` and returns the superseded `front_bo` to release.
    pub fn on_flip_completed(&mut self) -> Option<B> {
        if let Some(next_bo) = self.pending_bo.take() {
            self.front_bo.replace(next_bo)
        } else {
            None
        }
    }

    /// Recovery path when `drmModePageFlip` fails immediately and `drmModeSetCrtc` takes over.
    /// Returns any superseded `front_bo` to release.
    pub fn on_set_crtc_recovery(&mut self, next_bo: B) -> Option<B> {
        self.front_bo.replace(next_bo)
    }

    /// Peek active `(front_bo, pending_bo)` handles without transferring ownership.
    pub const fn active_handles(&self) -> (Option<B>, Option<B>) {
        (self.front_bo, self.pending_bo)
    }

    /// Take both BOs during surface teardown so each locked GBM BO is released cleanly.
    pub fn take_all(&mut self) -> (Option<B>, Option<B>) {
        (self.front_bo.take(), self.pending_bo.take())
    }
}

/// Read `$MZD_SIM_DISPLAY_SHM` if set and non-empty.
pub(crate) fn env_sim_display_shm() -> Option<PathBuf> {
    std::env::var_os(mzd_protocol::ENV_SIM_DISPLAY_SHM)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Validate a `$MZD_DRM_DEVICE` path string strictly (`/dev/dri/card<digits>`, no `..` or slash).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn validate_drm_device_str(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let suffix = trimmed.strip_prefix("/dev/dri/card")?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(trimmed)
}

/// Read and validate `$MZD_DRM_DEVICE` if present.
#[cfg(target_os = "linux")]
pub(crate) fn env_drm_device() -> Option<PathBuf> {
    let raw = std::env::var(mzd_protocol::ENV_DRM_DEVICE).ok()?;
    validate_drm_device_str(&raw).map(PathBuf::from)
}
