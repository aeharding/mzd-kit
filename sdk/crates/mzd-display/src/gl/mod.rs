// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct 60 fps OpenGL ES 2.0 / offscreen GL display surface (`GlDisplay`).
//!
//! Feature-gated behind the `gl` feature (enabled by default; opt out via
//! `default-features = false` for pure 2D [`crate::Display`] binaries with zero GL/EGL code).
//!
//! Backends (auto-detected by [`GlDisplay::open`], strictly **zero X11 / XWayland**):
//! - **Mazda Linux (`$MZD_DRM_DEVICE` or `/dev/dri/card0..=card7` LVDS scan):** direct
//!   `imx-drm` + GBM + Vivante GC2000 EGL/GLES 2.0 with non-blocking VSync page-flip
//!   primitives (`drm_fd()` + `begin_flip()` / `poll_flip()`), zero double-compositor, zero
//!   build-time Mesa/EGL `.so` links, and zero hot-loop heap allocations.
//! - **`mzd-vm` on macOS (`$MZD_SIM_DISPLAY_SHM`):** offscreen CGL OpenGL 2.1 `800×480` FBO
//!   presented directly into `DisplayShmGuest` (zero external crates).
//! - **`mzd-vm` on Linux (`$MZD_SIM_DISPLAY_SHM`):** surfaceless EGL (`EGL_PLATFORM_SURFACELESS_MESA`
//!   / `EGL_PLATFORM_DEVICE_EXT`, strictly zero X11!) `800×480` pbuffer or offscreen FBO
//!   presented directly into `DisplayShmGuest`.

#[cfg(target_os = "linux")]
mod drm_egl;
#[cfg(target_os = "linux")]
mod sim_linux;
#[cfg(target_os = "macos")]
mod sim_macos;

use crate::drm_common::{
    env_sim_display_shm, DirectOverlaySlotDesc, DisplayBackendKind, FlipSubmission, SwapTelemetry,
    DEFAULT_HEIGHT, DEFAULT_WIDTH,
};
use crate::error::DisplayError;
use core::ffi::{c_char, c_void};
use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::time::Duration;

/// Configuration for [`GlDisplay::open_with_config`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlConfig {
    /// Minimum depth buffer bits (`0`, `16`, or `24`; default `0` for 2D/UI compositors).
    pub depth_bits: u8,
    /// Minimum stencil buffer bits (`0` or `8`; default `0`).
    pub stencil_bits: u8,
}

impl GlConfig {
    /// Validate requested attachment bit depths fail-closed before touching EGL/CGL.
    pub fn validate(&self) -> Result<(), DisplayError> {
        if self.depth_bits > 32 {
            return Err(DisplayError::InvalidInput(format!(
                "unsupported depth_bits={} (expected 0..=32)",
                self.depth_bits
            )));
        }
        if self.stencil_bits > 8 {
            return Err(DisplayError::InvalidInput(format!(
                "unsupported stencil_bits={} (expected 0..=8)",
                self.stencil_bits
            )));
        }
        Ok(())
    }
}

enum InnerGl {
    #[cfg(target_os = "linux")]
    DrmEgl(Box<drm_egl::DrmEglDisplay>),
    #[cfg(target_os = "linux")]
    SimLinux(Box<sim_linux::SimLinuxGl>),
    #[cfg(target_os = "macos")]
    SimMacos(Box<sim_macos::SimMacosGl>),
}

/// Zero-opinion, 60 fps OpenGL ES 2.0 / GL surface for Mazda Connect Gen-1 and `mzd-vm`.
///
/// Threading contract: create, render, flip, and drop on the single UI compositor thread so
/// EGL / CGL context thread-locality is preserved.
///
/// # Non-Blocking VSync Example
///
/// ```no_run
/// use mzd_display::{FlipSubmission, GlConfig, GlDisplay};
///
/// let mut display = GlDisplay::open_with_config(GlConfig {
///     depth_bits: 0,
///     stencil_bits: 0,
/// })?;
/// let _target_fbo = display.default_framebuffer();
/// let _gl_clear = display.get_proc_address("glClear");
///
/// match display.begin_flip()? {
///     FlipSubmission::Pending => {
///         if let Some(_telem) = display.poll_flip()? {}
///     }
///     FlipSubmission::Completed(_telem) => {}
/// }
/// # Ok::<(), mzd_display::DisplayError>(())
/// ```
pub struct GlDisplay {
    inner: InnerGl,
}

impl GlDisplay {
    /// Auto-detect and open the active GL surface with default [`GlConfig`] (`depth_bits = 0`,
    /// `stencil_bits = 0`).
    pub fn open() -> Result<Self, DisplayError> {
        Self::open_with_config(GlConfig::default())
    }

    /// Auto-detect and open the active GL surface with explicit [`GlConfig`]
    /// (`depth_bits` / `stencil_bits`).
    pub fn open_with_config(config: GlConfig) -> Result<Self, DisplayError> {
        config.validate()?;
        if let Some(shm_path) = env_sim_display_shm() {
            return Self::open_sim_shm(&shm_path, config);
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: InnerGl::DrmEgl(Box::new(drm_egl::DrmEglDisplay::open_auto(config)?)),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(DisplayError::NoBackend(
                "set $MZD_SIM_DISPLAY_SHM (run inside mzd-vm) on non-Linux hosts".to_string(),
            ))
        }
    }

    /// Explicitly open an offscreen GL surface presenting into a `mzd-vm` `display.shm` at `path`.
    pub fn open_sim_shm(path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        config.validate()?;
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: InnerGl::SimMacos(Box::new(sim_macos::SimMacosGl::open(path, config)?)),
            })
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: InnerGl::SimLinux(Box::new(sim_linux::SimLinuxGl::open(path, config)?)),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = path;
            Err(DisplayError::NoBackend(
                "GlDisplay offscreen sim backend requires macOS or Linux".to_string(),
            ))
        }
    }

    /// Explicitly open a Linux DRM/KMS + GBM + EGL/GLES 2.0 surface on `card_path`
    /// (e.g. `/dev/dri/card1`).
    #[cfg(target_os = "linux")]
    pub fn open_drm_path(card_path: &Path, config: GlConfig) -> Result<Self, DisplayError> {
        config.validate()?;
        Ok(Self {
            inner: InnerGl::DrmEgl(Box::new(drm_egl::DrmEglDisplay::open_path(
                card_path, config,
            )?)),
        })
    }

    /// Active surface width in pixels (`800` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn width(&self) -> u32 {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.width(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => DEFAULT_WIDTH,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => DEFAULT_WIDTH,
        }
    }

    /// Active surface height in pixels (`480` on Mazda Connect Gen-1 & `mzd-vm`).
    #[inline]
    pub fn height(&self) -> u32 {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.height(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => DEFAULT_HEIGHT,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => DEFAULT_HEIGHT,
        }
    }

    /// Active transport backend ([`DisplayBackendKind::SimShm`] or [`DisplayBackendKind::DrmKms`]).
    #[inline]
    pub fn backend(&self) -> DisplayBackendKind {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(_) => DisplayBackendKind::DrmKms,
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => DisplayBackendKind::SimShm,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => DisplayBackendKind::SimShm,
        }
    }

    /// Underlying DRM device node path or `display.shm` path.
    #[inline]
    pub fn device_path(&self) -> &Path {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.device_path(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.device_path(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.device_path(),
        }
    }

    /// Human-readable GL/EGL/CGL renderer identification string.
    #[inline]
    pub fn renderer_info(&self) -> &str {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.renderer_info(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.renderer_info(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.renderer_info(),
        }
    }

    /// `true` when the active context is OpenGL ES 2.0 (Linux DRM/EGL & Linux surfaceless EGL);
    /// `false` on desktop OpenGL 2.1 (macOS offscreen CGL).
    #[inline]
    pub fn is_gles(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(_) | InnerGl::SimLinux(_) => true,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Target OpenGL framebuffer object handle for final frame output.
    ///
    /// - Returns `0` on Linux DRM/GBM/EGL and Linux EGL Pbuffer surfaces.
    /// - Returns the offscreen `800×480` FBO handle on macOS CGL (and Linux surfaceless FBO
    ///   fallback).
    ///
    /// `GlDisplay` leaves this framebuffer bound after `open()`, `make_current()`, and each flip,
    /// so single-pass renderers need not bind any FBO; multi-pass FBO renderers should bind
    /// `display.default_framebuffer()` for their final composite pass.
    #[inline]
    pub fn default_framebuffer(&self) -> u32 {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(_) => 0,
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.default_framebuffer(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.default_framebuffer(),
        }
    }

    /// Returns `true` while DRM master is held (not yielded via [`Self::drop_master`]).
    #[inline]
    pub fn is_master(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.is_master(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.is_master(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.is_master(),
        }
    }

    /// Returns `true` while an asynchronous kernel `drmModePageFlip` is in flight.
    ///
    /// When `true`, callers should include [`Self::drm_fd`] in their `poll()` set and call
    /// [`Self::poll_flip`] before submitting the next frame.
    #[inline]
    pub fn is_flip_pending(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.is_flip_pending(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => false,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Raw Linux DRM master file descriptor for unified `poll()` event loops (input + HAL + VSync)
    /// and raw DRM escape hatches. Returns `None` under `mzd-vm` (`SimShm`).
    #[inline]
    pub fn drm_fd(&self) -> Option<RawFd> {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => Some(d.drm_fd()),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => None,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => None,
        }
    }

    /// Raw initialized `EGLDisplay` handle (`*mut c_void`) for zero-copy `mzd-dmabuf-egl`
    /// integration (`EglDmabufImporter::for_display`). Returns `None` on macOS CGL.
    ///
    /// **Drop-order invariant:** callers MUST destroy any `EGLImageKHR` / `EglDmabufImporter`
    /// created against this `EGLDisplay` strictly BEFORE dropping [`GlDisplay`].
    #[inline]
    pub fn egl_display(&self) -> Option<*mut c_void> {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => Some(d.egl_display()),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => Some(s.egl_display()),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => None,
        }
    }

    /// Raw `gbm_device*` handle (`*mut c_void`) on Linux DRM/GBM, or `None` under `mzd-vm`.
    #[inline]
    pub fn gbm_device(&self) -> Option<*mut c_void> {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => Some(d.gbm_device()),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => None,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => None,
        }
    }

    /// Resolve an OpenGL ES 2.0 / OpenGL / EGL function pointer by name.
    ///
    /// Zero heap allocations for symbol names up to 127 bytes.
    pub fn get_proc_address(&self, name: &str) -> *const c_void {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.get_proc_address(name),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.get_proc_address(name),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.get_proc_address(name),
        }
    }

    /// Make this display's GL context current on the calling thread and bind
    /// [`Self::default_framebuffer`].
    pub fn make_current(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.make_current(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.make_current(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.make_current(),
        }
    }

    /// Submit the rendered frame without blocking on hardware VSync.
    ///
    /// - On Linux DRM/GBM steady-state frames: submits `eglSwapBuffers` + `drmModePageFlip` and
    ///   immediately returns [`FlipSubmission::Pending`] so callers can `poll()` touch/Commander
    ///   input (`input.sock`), HAL (`hal.sock`), and VSync (`drm_fd()`) together with `< 3.3 ms`
    ///   touch latency and `60.0 fps / 0 missed_vsync`.
    /// - On initial modeset, CRTC recovery, or `mzd-vm` (`SimShm`): presents immediately and
    ///   returns [`FlipSubmission::Completed`].
    ///
    /// Zero hot-loop heap allocations.
    pub fn begin_flip(&mut self) -> Result<FlipSubmission, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.begin_flip(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.present().map(FlipSubmission::Completed),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.present().map(FlipSubmission::Completed),
        }
    }

    /// Non-blocking check for completion of an in-flight [`Self::begin_flip`].
    ///
    /// Drains kernel `DRM_EVENT_FLIP_COMPLETE` when `drm_fd()` is readable (`poll(..., 0)`),
    /// releases the superseded scanout GBM BO strictly AFTER VSync latch, and returns
    /// `Ok(Some(telemetry))`. Returns `Ok(None)` if no flip is pending or VSync has not yet fired.
    pub fn poll_flip(&mut self) -> Result<Option<SwapTelemetry>, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.poll_flip(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => Ok(None),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => Ok(None),
        }
    }

    /// Bounded blocking wait (up to `timeout`) for an in-flight [`Self::begin_flip`] to complete.
    ///
    /// Returns `Ok(None)` if no flip is pending or `timeout` elapses before VSync arrives (keeping
    /// both active and pending scanout BOs safely pinned).
    pub fn wait_flip(&mut self, timeout: Duration) -> Result<Option<SwapTelemetry>, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.wait_flip(timeout),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {
                let _ = timeout;
                Ok(None)
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {
                let _ = timeout;
                Ok(None)
            }
        }
    }

    /// Convenience synchronous frame presentation (`begin_flip()` + bounded `100 ms` VSync wait).
    ///
    /// Zero hot-loop heap allocations. For concurrent input + VSync polling, prefer
    /// [`Self::begin_flip`] + [`Self::drm_fd`] + [`Self::poll_flip`].
    pub fn swap_buffers(&mut self) -> Result<SwapTelemetry, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.swap_buffers(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => s.present(),
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => s.present(),
        }
    }

    /// Relinquish DRM master cleanly (e.g. on `EvtYieldDrmMaster` before replying `CmdDrmYielded`
    /// within `150 ms`) while keeping the EGL/GL context, compiled shaders, textures, and FBOs
    /// alive.
    ///
    /// On Linux DRM/GBM, drains any in-flight VSync flip first (up to `100 ms`) before issuing
    /// `DRM_IOCTL_DROP_MASTER`. Idempotent if already dropped.
    pub fn drop_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.drop_master(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => {
                s.drop_master();
                Ok(())
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => {
                s.drop_master();
                Ok(())
            }
        }
    }

    /// Reclaim DRM master after `mzdd` finishes Reverse failover and `CmdClaimDrmMaster`
    /// succeeds. The next flip automatically re-applies `drmModeSetCrtc` before resuming 60 fps
    /// `drmModePageFlip`. Idempotent if already master.
    pub fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.reclaim_master(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(s) => {
                s.reclaim_master();
                Ok(())
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(s) => {
                s.reclaim_master();
                Ok(())
            }
        }
    }
}

impl crate::DrmMasterControl for GlDisplay {
    #[inline]
    fn is_master(&self) -> bool {
        GlDisplay::is_master(self)
    }

    #[inline]
    fn drop_master(&mut self) -> Result<(), DisplayError> {
        GlDisplay::drop_master(self)
    }

    #[inline]
    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        GlDisplay::reclaim_master(self)
    }
}

impl GlDisplay {
    /// Returns `true` iff hardware zero-GPU atomic overlay scanout (e.g. i.MX6Q IPU1 `DP-FG`
    /// supporting linear `DRM_FORMAT_NV12`) is available on the active CRTC.
    ///
    /// Always `false` under `mzd-vm` (`SimShm`) or when the KMS driver lacks atomic overlay support.
    #[inline]
    pub fn supports_direct_overlay(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.supports_direct_overlay(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => false,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Returns `true` while the hardware overlay plane (`DP-FG`) is actively scanning out (or
    /// pending enable/disable). Calling [`Self::begin_flip`] while `true` performs a single
    /// tear-free atomic commit that flips the Primary GLES FB AND disables the overlay together.
    #[inline]
    pub fn is_direct_overlay_active(&self) -> bool {
        match &self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.is_direct_overlay_active(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => false,
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => false,
        }
    }

    /// Import a pool of DMABUF slots ONCE (`DRM_IOCTL_PRIME_FD_TO_HANDLE` + `drmModeAddFB2`) for
    /// zero-GPU atomic overlay scanout via [`Self::begin_direct_overlay_flip`].
    ///
    /// - Clears any prior registered overlay pool safely before importing the new pool.
    /// - Returns `Ok(true)` if all slots were imported and bound to KMS framebuffers.
    /// - Returns `Ok(false)` if direct overlay is unsupported on this backend/CRTC or the slot
    ///   pixel format is not supported by the hardware overlay plane (caller keeps using GLES).
    /// - On any error, cleans up all partially imported FBs & GEM handles (zero leaks).
    pub fn register_direct_overlay_pool(
        &mut self,
        slots: &[DirectOverlaySlotDesc],
    ) -> Result<bool, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.register_direct_overlay_pool(slots),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {
                let _ = slots;
                Ok(false)
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {
                let _ = slots;
                Ok(false)
            }
        }
    }

    /// Synchronously disable any active hardware overlay plane (`FB_ID = 0, CRTC_ID = 0`) and
    /// release all cached KMS framebuffers & deduplicated GEM handles.
    ///
    /// Also invoked automatically inside [`Self::drop_master`] (before relinquishing DRM master)
    /// and [`Drop`]. Callers re-entering direct scanout after `reclaim_master()` should call
    /// [`Self::register_direct_overlay_pool`] again when the video pool is active.
    pub fn clear_direct_overlay_pool(&mut self) {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.clear_direct_overlay_pool(),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {}
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {}
        }
    }

    /// Submit a zero-GPU asynchronous atomic flip of the hardware overlay plane (`DP-FG`) to the
    /// registered DMABUF FB at `slot_index` (`DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT`).
    ///
    /// Performs zero `eglSwapBuffers` / GPU work and leaves the Primary plane's GBM `front_bo`
    /// pinned underneath so transitioning back to GLES via [`Self::begin_flip`] is a single
    /// blink-free atomic commit.
    pub fn begin_direct_overlay_flip(
        &mut self,
        slot_index: usize,
    ) -> Result<FlipSubmission, DisplayError> {
        match &mut self.inner {
            #[cfg(target_os = "linux")]
            InnerGl::DrmEgl(d) => d.begin_direct_overlay_flip(slot_index),
            #[cfg(target_os = "linux")]
            InnerGl::SimLinux(_) => {
                let _ = slot_index;
                Err(DisplayError::Drm(
                    "direct KMS overlay unsupported on SimLinux backend".to_string(),
                ))
            }
            #[cfg(target_os = "macos")]
            InnerGl::SimMacos(_) => {
                let _ = slot_index;
                Err(DisplayError::Drm(
                    "direct KMS overlay unsupported on SimMacos backend".to_string(),
                ))
            }
        }
    }
}

/// Flip an `RGBA8888` image vertically in-place (OpenGL bottom-up -> `display.shm` top-down)
/// with strictly zero heap allocations.
pub(crate) fn flip_rgba_rows_in_place(buf: &mut [u8], width: usize, height: usize) {
    let row_bytes = width.saturating_mul(4);
    if row_bytes == 0 || height < 2 || buf.len() < row_bytes.saturating_mul(height) {
        return;
    }
    let half = height / 2;
    let (top_half, bot_half) = buf.split_at_mut(half * row_bytes);
    let bot_offset = (height - 2 * half) * row_bytes;
    let bot_rows = &mut bot_half[bot_offset..bot_offset + half * row_bytes];
    for y in 0..half {
        let top_row = &mut top_half[y * row_bytes..(y + 1) * row_bytes];
        let bot_y = half - 1 - y;
        let bot_row = &mut bot_rows[bot_y * row_bytes..(bot_y + 1) * row_bytes];
        top_row.swap_with_slice(bot_row);
    }
}

/// Convert a NUL-terminated GL string pointer safely into an owned `String`.
pub(crate) unsafe fn cstr_to_string(ptr: *const u8) -> String {
    if ptr.is_null() {
        return "unknown".to_string();
    }
    let mut len = 0usize;
    while len < 8192 && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = core::slice::from_raw_parts(ptr, len);
    String::from_utf8_lossy(slice).into_owned()
}

/// Invoke a C symbol lookup closure with a NUL-terminated ASCII name using a stack buffer
/// (zero heap allocation for symbol names up to 127 bytes).
pub(crate) fn with_c_symbol<F>(name: &str, f: F) -> *const c_void
where
    F: FnOnce(*const c_char) -> *const c_void,
{
    let bytes = name.as_bytes();
    if bytes.contains(&0) {
        return core::ptr::null();
    }
    if bytes.len() < 128 {
        let mut buf = [0u8; 128];
        buf[..bytes.len()].copy_from_slice(bytes);
        f(buf.as_ptr() as *const c_char)
    } else if let Ok(cstr) = CString::new(name) {
        f(cstr.as_ptr())
    } else {
        core::ptr::null()
    }
}
