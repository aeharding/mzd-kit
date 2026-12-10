// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared DRM/KMS discovery, VSync telemetry, and double-buffer page-flip ownership state.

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
