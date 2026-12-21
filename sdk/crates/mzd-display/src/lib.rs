// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-display` — Zero-opinion, zero-X11 display surface for `mzd-kit` Guests.
//!
//! Write **one** renderer that runs identically both on real Mazda Connect Gen-1 hardware
//! (`$MZD_DRM_DEVICE` / scanned `imx-drm` 7" LVDS `800×480 @ 60 Hz`) and on your development
//! machine inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM`, macOS CGL or Linux surfaceless EGL —
//! **strictly zero X11 / XWayland**):
//!
//! - [`Display`]: Pure 2D / CPU framebuffer (`present_xrgb8888`, `present_rgba8888`,
//!   `drop_master`, `reclaim_master`). Zero EGL, Mesa, or `libdrm` dependencies — pure `libc`
//!   DRM dumb-buffer ioctls on Linux and `DisplayShmGuest` under `mzd-vm`. Disable the `gl`
//!   feature (`default-features = false`) for minimal 2D-only binaries.
//! - [`GlDisplay`] *(feature `gl`, enabled by default)*: Direct 60 fps OpenGL ES 2.0 / offscreen
//!   GL surface exposing `width()`, `height()`, configurable [`GlConfig`] (`depth_bits` /
//!   `stencil_bits`), raw escape hatches (`drm_fd()`, `egl_display()`, `gbm_device()`,
//!   `get_proc_address()` for zero-copy `mzd-dmabuf-egl` & arbitrary GLSL ES 1.00 shaders/FBOs),
//!   **non-blocking VSync page-flip primitives** (`drm_fd()` + `begin_flip()` / `poll_flip()`),
//!   `swap_buffers()` convenience, `drop_master()` / `reclaim_master()`, and zero hot-loop
//!   allocations.
//!
//! # Pure 2D Example
//!
//! ```no_run
//! use mzd_display::{Display, PIXEL_COUNT};
//!
//! let mut display = Display::open()?;
//! let frame = vec![0x0013_1B29u32; PIXEL_COUNT];
//! display.present_xrgb8888(&frame)?;
//! # Ok::<(), mzd_display::DisplayError>(())
//! ```

pub mod display;
pub mod drm_common;
pub mod error;
#[cfg(feature = "gl")]
pub mod gl;
pub mod yield_ctrl;

pub use display::Display;
pub use drm_common::{
    compute_swap_telemetry, select_kms_card, DirectOverlaySlotDesc, DisplayBackendKind,
    DrmCardProbe, FlipSubmission, PageFlipTracker, SwapTelemetry, DEFAULT_HEIGHT, DEFAULT_WIDTH,
    DRM_FORMAT_ARGB8888, DRM_FORMAT_NV12, DRM_FORMAT_XRGB8888, PIXEL_COUNT,
    VSYNC_MISS_THRESHOLD_US,
};
pub use error::DisplayError;
#[cfg(feature = "gl")]
pub use gl::{GlConfig, GlDisplay};
pub use yield_ctrl::{CooperativeDrmYield, DrmMasterControl};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drm_common::validate_drm_device_str;
    use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_PIXEL_COUNT, ENV_SIM_DISPLAY_SHM};
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mzd-display-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: Option<&std::ffi::OsStr>) -> Self {
            let prev = std::env::var_os(key);
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    // ── 1. KMS Discovery & Validation Tests ──────────────────────────────────

    #[test]
    fn select_kms_card_skips_etnaviv_render_node_and_prefers_lvds() {
        // Real Mazda GC2000 boot: etnaviv probes first on card0 (0 connectors),
        // imx-drm binds ~125 ms later on card1 (LVDS).
        assert_eq!(
            select_kms_card(&[
                DrmCardProbe {
                    card_index: 0,
                    has_kms: false,
                    is_lvds: false,
                },
                DrmCardProbe {
                    card_index: 1,
                    has_kms: true,
                    is_lvds: true,
                },
            ]),
            Some(1)
        );

        // Prefer LVDS even if a non-LVDS KMS card appears earlier.
        assert_eq!(
            select_kms_card(&[
                DrmCardProbe {
                    card_index: 0,
                    has_kms: true,
                    is_lvds: false,
                },
                DrmCardProbe {
                    card_index: 2,
                    has_kms: true,
                    is_lvds: true,
                },
            ]),
            Some(2)
        );

        // Fallback to first connected KMS card when no LVDS connector exists.
        assert_eq!(
            select_kms_card(&[
                DrmCardProbe {
                    card_index: 0,
                    has_kms: false,
                    is_lvds: false,
                },
                DrmCardProbe {
                    card_index: 3,
                    has_kms: true,
                    is_lvds: false,
                },
            ]),
            Some(3)
        );

        // Render-only etnaviv alone -> None (triggers bounded retry).
        assert_eq!(
            select_kms_card(&[DrmCardProbe {
                card_index: 0,
                has_kms: false,
                is_lvds: false,
            }]),
            None
        );
    }

    #[test]
    fn validate_drm_device_env_rejects_traversal_and_non_card_paths() {
        assert_eq!(
            validate_drm_device_str("/dev/dri/card1"),
            Some("/dev/dri/card1")
        );
        assert_eq!(
            validate_drm_device_str("  /dev/dri/card7\n"),
            Some("/dev/dri/card7")
        );
        assert_eq!(validate_drm_device_str("/dev/dri/card"), None);
        assert_eq!(validate_drm_device_str("/dev/dri/card1/../card2"), None);
        assert_eq!(validate_drm_device_str("/dev/dri/renderD128"), None);
        assert_eq!(validate_drm_device_str("/tmp/fake"), None);
        assert_eq!(validate_drm_device_str(""), None);
    }

    // ── 2. VSync Telemetry & Double-Buffer PageFlipTracker Tests ─────────────

    #[test]
    fn swap_telemetry_and_page_flip_tracker_invariants() {
        let nominal = compute_swap_telemetry(16_664, 3_200);
        assert!(!nominal.missed_vsync);
        assert_eq!(nominal.frame_delta_us, 16_664);
        assert_eq!(nominal.gpu_wait_us, 3_200);

        assert!(!compute_swap_telemetry(VSYNC_MISS_THRESHOLD_US, 0).missed_vsync);
        assert!(compute_swap_telemetry(VSYNC_MISS_THRESHOLD_US + 1, 0).missed_vsync);

        let mut tracker = PageFlipTracker::<u32>::new();
        assert!(!tracker.has_pending_flip());
        assert_eq!(tracker.on_initial_modeset(10), None);

        // Submit flip -> prior front BO (10) stays pinned until kernel VSync completion!
        tracker.on_flip_submitted(11);
        assert!(tracker.has_pending_flip());
        assert_eq!(tracker.on_flip_completed(), Some(10));
        assert!(!tracker.has_pending_flip());

        // SetCrtc recovery replaces front immediately and returns superseded front.
        assert_eq!(tracker.on_set_crtc_recovery(12), Some(11));

        // Teardown with pending flip returns both BOs cleanly.
        tracker.on_flip_submitted(13);
        assert_eq!(tracker.take_all(), (Some(12), Some(13)));
        assert!(!tracker.has_pending_flip());
    }

    // ── 3. Pure 2D Display (SimShm) Round-Trip & Master Yield/Reclaim Tests ──

    #[test]
    fn display_2d_auto_detects_sim_shm_presents_xrgb_rgba_and_handles_master_yield() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("2d");
        let shm_path = dir.join("display.shm");
        let host = DisplayShmHost::create(&shm_path).unwrap();

        let _env = EnvVarGuard::set(ENV_SIM_DISPLAY_SHM, Some(shm_path.as_os_str()));
        let mut disp = Display::open().expect("Display::open() via $MZD_SIM_DISPLAY_SHM");
        assert_eq!(disp.backend(), DisplayBackendKind::SimShm);
        assert_eq!(disp.width(), DEFAULT_WIDTH);
        assert_eq!(disp.height(), DEFAULT_HEIGHT);
        assert_eq!(disp.device_path(), shm_path.as_path());
        assert_eq!(disp.drm_fd(), None);
        assert!(disp.is_master());

        // Wrong slice lengths must fail closed with InvalidInput.
        assert!(matches!(
            disp.present_xrgb8888(&[0u32; 16]),
            Err(DisplayError::InvalidInput(_))
        ));
        assert!(matches!(
            disp.present_rgba8888(&[0u8; 16]),
            Err(DisplayError::InvalidInput(_))
        ));

        // Present XRGB8888 via fixed-size array coercion (`&[u32; 800 * 480]`) and verify host readback.
        let mut xrgb = vec![0x0010_2030u32; PIXEL_COUNT];
        xrgb[0] = 0xFFAA_BBCC;
        xrgb[PIXEL_COUNT - 1] = 0x00DE_ADBE;
        disp.present_xrgb8888(&xrgb).unwrap();

        let mut out = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert_eq!(host.read_latest_xrgb(&mut out), Some(2));
        assert_eq!(out[0], 0x00AA_BBCC);
        assert_eq!(out[1], 0x0010_2030);
        assert_eq!(out[PIXEL_COUNT - 1], 0x00DE_ADBE);

        // Present RGBA8888 and verify RGB channel mapping.
        let mut rgba = vec![0u8; PIXEL_COUNT * 4];
        rgba[0..4].copy_from_slice(&[0x12, 0x34, 0x56, 0xFF]);
        let last = (PIXEL_COUNT - 1) * 4;
        rgba[last..last + 4].copy_from_slice(&[0xFE, 0xDC, 0xBA, 0x80]);
        disp.present_rgba8888(&rgba).unwrap();

        assert_eq!(host.read_latest_xrgb(&mut out), Some(4));
        assert_eq!(out[0], 0x0012_3456);
        assert_eq!(out[PIXEL_COUNT - 1], 0x00FE_DCBA);

        // Cooperative EvtYieldDrmMaster -> drop_master() -> MasterDropped -> reclaim_master().
        disp.drop_master().unwrap();
        assert!(!disp.is_master());
        // Idempotent second drop_master.
        disp.drop_master().unwrap();
        assert!(matches!(
            disp.present_xrgb8888(&xrgb),
            Err(DisplayError::MasterDropped)
        ));
        assert!(matches!(
            disp.present_rgba8888(&rgba),
            Err(DisplayError::MasterDropped)
        ));

        disp.reclaim_master().unwrap();
        assert!(disp.is_master());
        // Idempotent second reclaim_master.
        disp.reclaim_master().unwrap();
        disp.present_xrgb8888(&xrgb).unwrap();
        assert_eq!(host.read_latest_xrgb(&mut out), Some(6));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn display_rejects_symlink_and_missing_backend_fail_closed() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("2d-err");
        let valid_path = dir.join("valid.shm");
        let _host = DisplayShmHost::create(&valid_path).unwrap();
        let link_path = dir.join("link.shm");
        std::os::unix::fs::symlink(&valid_path, &link_path).unwrap();

        assert!(matches!(
            Display::open_sim_shm(&link_path),
            Err(DisplayError::Io(_))
        ));

        #[cfg(not(target_os = "linux"))]
        {
            let _env = EnvVarGuard::set(ENV_SIM_DISPLAY_SHM, None);
            assert!(matches!(Display::open(), Err(DisplayError::NoBackend(_))));
            #[cfg(feature = "gl")]
            assert!(matches!(GlDisplay::open(), Err(DisplayError::NoBackend(_))));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 4. GlDisplay Tests (feature = "gl") ──────────────────────────────────

    #[cfg(feature = "gl")]
    #[test]
    fn flip_rgba_rows_in_place_handles_even_and_odd_heights_without_allocs() {
        // 2x2: row 0 = [1,2,3,4 | 5,6,7,8], row 1 = [9,10,11,12 | 13,14,15,16]
        let mut even: Vec<u8> = (1u8..=16).collect();
        crate::gl::flip_rgba_rows_in_place(&mut even, 2, 2);
        assert_eq!(
            even,
            vec![9, 10, 11, 12, 13, 14, 15, 16, 1, 2, 3, 4, 5, 6, 7, 8]
        );

        // 1x3: middle row stays untouched
        let mut odd = vec![1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3];
        crate::gl::flip_rgba_rows_in_place(&mut odd, 1, 3);
        assert_eq!(odd, vec![3, 3, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1]);
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_config_validation_fails_closed() {
        assert!(GlConfig::default().validate().is_ok());
        assert!(GlConfig {
            depth_bits: 24,
            stencil_bits: 8,
        }
        .validate()
        .is_ok());
        assert!(matches!(
            GlConfig {
                depth_bits: 64,
                stencil_bits: 0,
            }
            .validate(),
            Err(DisplayError::InvalidInput(_))
        ));
        assert!(matches!(
            GlConfig {
                depth_bits: 16,
                stencil_bits: 16,
            }
            .validate(),
            Err(DisplayError::InvalidInput(_))
        ));
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_display_renders_offscreen_fbo_into_display_shm_with_y_flip_and_master_handoff() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("gl-sim");
        let shm_path = dir.join("display.shm");
        let host = DisplayShmHost::create(&shm_path).unwrap();

        let _env = EnvVarGuard::set(ENV_SIM_DISPLAY_SHM, Some(shm_path.as_os_str()));
        let mut disp = match GlDisplay::open_with_config(GlConfig {
            depth_bits: 24,
            stencil_bits: 8,
        }) {
            Ok(d) => d,
            #[cfg(target_os = "linux")]
            Err(DisplayError::LibraryLoad(msg)) => {
                // Minimal ARMv7/Linux cross-build container without Mesa libEGL installed:
                // verify fail-closed error cleanly instead of panicking.
                assert!(!msg.is_empty());
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("GlDisplay::open_with_config failed unexpectedly: {e}"),
        };

        assert_eq!(disp.backend(), DisplayBackendKind::SimShm);
        assert_eq!(disp.width(), DEFAULT_WIDTH);
        assert_eq!(disp.height(), DEFAULT_HEIGHT);
        assert_eq!(disp.drm_fd(), None);
        assert_eq!(disp.gbm_device(), None);
        assert!(!disp.renderer_info().is_empty());
        assert!(!disp.is_flip_pending());
        assert!(disp.is_master());
        #[cfg(target_os = "macos")]
        {
            assert!(!disp.is_gles());
            assert_eq!(disp.egl_display(), None);
            assert_ne!(disp.default_framebuffer(), 0);
        }
        #[cfg(target_os = "linux")]
        {
            assert!(disp.is_gles());
            assert!(disp.egl_display().is_some());
        }

        // Load minimal GL functions solely through `GlDisplay::get_proc_address()` escape hatch!
        let load_fn = |name: &str| {
            let p = disp.get_proc_address(name);
            assert!(!p.is_null(), "missing GL proc: {name}");
            p
        };
        let gl_clear_color: unsafe extern "C" fn(f32, f32, f32, f32) =
            unsafe { core::mem::transmute(load_fn("glClearColor")) };
        let gl_clear: unsafe extern "C" fn(u32) =
            unsafe { core::mem::transmute(load_fn("glClear")) };
        let gl_enable: unsafe extern "C" fn(u32) =
            unsafe { core::mem::transmute(load_fn("glEnable")) };
        let gl_disable: unsafe extern "C" fn(u32) =
            unsafe { core::mem::transmute(load_fn("glDisable")) };
        let gl_scissor: unsafe extern "C" fn(i32, i32, i32, i32) =
            unsafe { core::mem::transmute(load_fn("glScissor")) };
        let gl_get_error: unsafe extern "C" fn() -> u32 =
            unsafe { core::mem::transmute(load_fn("glGetError")) };
        let gl_get_integerv: unsafe extern "C" fn(u32, *mut i32) =
            unsafe { core::mem::transmute(load_fn("glGetIntegerv")) };
        let gl_pixel_storei: unsafe extern "C" fn(u32, i32) =
            unsafe { core::mem::transmute(load_fn("glPixelStorei")) };

        const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
        const GL_DEPTH_BUFFER_BIT: u32 = 0x0000_0100;
        const GL_STENCIL_BUFFER_BIT: u32 = 0x0000_0400;
        const GL_SCISSOR_TEST: u32 = 0x0C11;
        const GL_PACK_ALIGNMENT: u32 = 0x0D05;
        const GL_FRAMEBUFFER_BINDING: u32 = 0x8CA6;

        // Default framebuffer must already be bound on open(), and caller GL_PACK_ALIGNMENT
        // must be preserved across begin_flip() / swap_buffers().
        unsafe {
            let mut fbo_bound: i32 = -1;
            gl_get_integerv(GL_FRAMEBUFFER_BINDING, &mut fbo_bound);
            assert_eq!(fbo_bound as u32, disp.default_framebuffer());
            gl_pixel_storei(GL_PACK_ALIGNMENT, 1);
        }

        // Paint full background pure RED, then paint OpenGL TOP-LEFT quadrant (y in [240..480])
        // pure BLUE via scissor so we prove exact bottom-up -> top-down Y-flip into display.shm!
        unsafe {
            gl_disable(GL_SCISSOR_TEST);
            gl_clear_color(1.0, 0.0, 0.0, 1.0);
            gl_clear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT);
            gl_enable(GL_SCISSOR_TEST);
            gl_scissor(0, 240, 400, 240);
            gl_clear_color(0.0, 0.0, 1.0, 1.0);
            gl_clear(GL_COLOR_BUFFER_BIT);
            gl_disable(GL_SCISSOR_TEST);
            assert_eq!(gl_get_error(), 0, "GL error during render");
        }

        // Exercise non-blocking begin_flip() + poll_flip() contract.
        let sub = disp.begin_flip().expect("begin_flip() into display.shm");
        assert!(matches!(sub, FlipSubmission::Completed(_)));
        assert_eq!(disp.poll_flip().unwrap(), None);
        unsafe {
            let mut pack_after: i32 = 0;
            gl_get_integerv(GL_PACK_ALIGNMENT, &mut pack_after);
            assert_eq!(
                pack_after, 1,
                "begin_flip() must restore caller GL_PACK_ALIGNMENT"
            );
            let mut fbo_after: i32 = -1;
            gl_get_integerv(GL_FRAMEBUFFER_BINDING, &mut fbo_after);
            assert_eq!(fbo_after as u32, disp.default_framebuffer());
        }

        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert_eq!(host.read_latest_xrgb(&mut frame), Some(2));
        // Top-left (row 0, col 10) must be pure BLUE (0x000000FF) after Y-flip!
        assert_eq!(frame[10], 0x0000_00FF, "top-left pixel must be BLUE");
        // Bottom-right (row 479, col 790) must be pure RED (0x00FF0000)!
        assert_eq!(
            frame[479 * 800 + 790],
            0x00FF_0000,
            "bottom-right pixel must be RED"
        );

        // Exercise swap_buffers() convenience with green clear.
        unsafe {
            gl_clear_color(0.0, 1.0, 0.0, 1.0);
            gl_clear(GL_COLOR_BUFFER_BIT);
        }
        let _telem = disp
            .swap_buffers()
            .expect("swap_buffers() into display.shm");
        assert_eq!(host.read_latest_xrgb(&mut frame), Some(4));
        assert_eq!(frame[0], 0x0000_FF00, "second frame must be GREEN");

        // Exercise drop_master() / reclaim_master() + make_current().
        disp.drop_master().unwrap();
        assert!(!disp.is_master());
        assert!(matches!(
            disp.begin_flip(),
            Err(DisplayError::MasterDropped)
        ));
        assert!(matches!(
            disp.swap_buffers(),
            Err(DisplayError::MasterDropped)
        ));
        disp.reclaim_master().unwrap();
        assert!(disp.is_master());
        disp.make_current().unwrap();
        let _telem2 = disp.swap_buffers().unwrap();
        assert_eq!(host.read_latest_xrgb(&mut frame), Some(6));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_display_supports_zero_depth_and_depth16_configs() {
        let dir = temp_dir("gl-cfgs");
        let shm_path = dir.join("display.shm");
        let _host = DisplayShmHost::create(&shm_path).unwrap();

        for cfg in [
            GlConfig {
                depth_bits: 0,
                stencil_bits: 0,
            },
            GlConfig {
                depth_bits: 16,
                stencil_bits: 0,
            },
            GlConfig {
                depth_bits: 0,
                stencil_bits: 8,
            },
        ] {
            match GlDisplay::open_sim_shm(&shm_path, cfg) {
                Ok(mut d) => {
                    assert_eq!(d.width(), 800);
                    assert_eq!(d.height(), 480);
                    d.swap_buffers().unwrap();
                }
                #[cfg(target_os = "linux")]
                Err(DisplayError::LibraryLoad(_)) => break,
                Err(e) => panic!("GlDisplay::open_sim_shm({cfg:?}) failed: {e}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_overlay_slot_validation_gem_dedup_and_flip_state_machine() {
        use crate::drm_common::{
            dedup_overlay_gem_handles, validate_direct_overlay_slot, OverlayFlipState,
            PendingFlipKind,
        };

        // 1. Valid 800x480 CODA960 linear NV12 slot passes 8-byte alignment & 2-plane layout
        let nv12_ok = DirectOverlaySlotDesc {
            dmabuf_fd: 17,
            width: 800,
            height: 480,
            fourcc: DRM_FORMAT_NV12,
            y_stride: 800,
            u_offset: 384_000,
            uv_stride: 800,
        };
        assert_eq!(
            validate_direct_overlay_slot(&nv12_ok),
            Ok((2, [800, 800, 0, 0], [0, 384_000, 0, 0]))
        );

        // Negative fd, misaligned u_offset, zero uv_stride fail closed
        assert!(validate_direct_overlay_slot(&DirectOverlaySlotDesc {
            dmabuf_fd: -1,
            ..nv12_ok
        })
        .is_err());
        assert!(validate_direct_overlay_slot(&DirectOverlaySlotDesc {
            u_offset: 384_004,
            ..nv12_ok
        })
        .is_err());
        assert!(validate_direct_overlay_slot(&DirectOverlaySlotDesc {
            uv_stride: 0,
            ..nv12_ok
        })
        .is_err());

        // Single-plane RGB slot validates cleanly as 1-plane
        let xrgb = DirectOverlaySlotDesc {
            dmabuf_fd: 18,
            width: 800,
            height: 480,
            fourcc: DRM_FORMAT_XRGB8888,
            y_stride: 3200,
            u_offset: 0,
            uv_stride: 0,
        };
        assert_eq!(
            validate_direct_overlay_slot(&xrgb),
            Ok((1, [3200, 0, 0, 0], [0, 0, 0, 0]))
        );

        // 2. GEM handle deduplication skips 0, duplicates, AND any live GBM swapchain handle
        assert_eq!(
            dedup_overlay_gem_handles(&[0, 10, 11, 10, 12, 7, 13], &[7, 11]),
            vec![10, 12, 13]
        );

        // 3. OverlayFlipState: pure DP-FG flips NEVER release Primary GBM front_bo;
        //    atomic exit flips release Primary front_bo AND clear overlay_active!
        let mut st = OverlayFlipState::new();
        assert!(!st.is_overlay_active());
        assert_eq!(st.pending_kind(), PendingFlipKind::None);

        // Normal GLES flip releases Primary BO
        st.on_gles_flip_submitted();
        assert!(st.on_flip_completed());
        assert!(!st.is_overlay_active());

        // DP-FG enter + steady-state slot swaps leave Primary BO pinned
        st.on_overlay_flip_submitted();
        assert!(st.is_overlay_active());
        assert_eq!(st.pending_kind(), PendingFlipKind::OverlayOnly);
        assert!(
            !st.on_flip_completed(),
            "pure DP-FG overlay flip MUST NOT release Primary GBM front_bo"
        );
        assert!(st.is_overlay_active());

        // Atomic exit back to GLES flips Primary + disables DP-FG together
        st.on_gles_exit_flip_submitted();
        assert_eq!(st.pending_kind(), PendingFlipKind::GlesWithOverlayDisable);
        assert!(st.on_flip_completed());
        assert!(!st.is_overlay_active());
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_display_sim_shm_direct_overlay_methods_fail_closed_cleanly() {
        let dir = temp_dir("gl-direct-ovl");
        let shm_path = dir.join("display.shm");
        let _host = DisplayShmHost::create(&shm_path).unwrap();

        match GlDisplay::open_sim_shm(&shm_path, GlConfig::default()) {
            Ok(mut disp) => {
                assert!(!disp.supports_direct_overlay());
                assert!(!disp.is_direct_overlay_active());
                let slot = DirectOverlaySlotDesc {
                    dmabuf_fd: 0,
                    width: 800,
                    height: 480,
                    fourcc: DRM_FORMAT_NV12,
                    y_stride: 800,
                    u_offset: 384_000,
                    uv_stride: 800,
                };
                assert!(!disp.register_direct_overlay_pool(&[slot]).unwrap());
                assert!(disp.begin_direct_overlay_flip(0).is_err());
                disp.clear_direct_overlay_pool();
                assert!(!disp.is_direct_overlay_active());
            }
            #[cfg(target_os = "linux")]
            Err(DisplayError::LibraryLoad(_)) => {}
            Err(e) => panic!("GlDisplay::open_sim_shm failed: {e}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_display_concurrent_open_render_drop_across_threads_is_safe() {
        let dir = temp_dir("gl-mt-stress");
        let probe_path = dir.join("probe.shm");
        let _probe_host = DisplayShmHost::create(&probe_path).unwrap();
        match GlDisplay::open_sim_shm(&probe_path, GlConfig::default()) {
            Ok(d) => drop(d),
            #[cfg(target_os = "linux")]
            Err(DisplayError::LibraryLoad(msg)) => {
                assert!(!msg.is_empty());
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("GlDisplay::open_sim_shm probe failed unexpectedly: {e}"),
        }

        // Exercise overlapping `open_sim_shm -> swap_buffers -> drop` across 4 concurrent threads
        // (regression test for process-global `EGL_PLATFORM_SURFACELESS_MESA` refcounting).
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let thread_dir = dir.clone();
            handles.push(std::thread::spawn(move || {
                let shm_path = thread_dir.join(format!("display-{tid}.shm"));
                let host = DisplayShmHost::create(&shm_path).unwrap();
                let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
                for iter in 0..8usize {
                    let mut disp = GlDisplay::open_sim_shm(&shm_path, GlConfig::default())
                        .unwrap_or_else(|e| {
                            panic!("thread {tid} iter {iter} open_sim_shm failed: {e}")
                        });
                    assert_eq!(disp.backend(), DisplayBackendKind::SimShm);
                    disp.swap_buffers().unwrap_or_else(|e| {
                        panic!("thread {tid} iter {iter} swap_buffers failed: {e}")
                    });
                    let seq = host.read_latest_xrgb(&mut frame).unwrap_or_else(|| {
                        panic!("thread {tid} iter {iter} missing presented frame")
                    });
                    assert!(seq >= 2);
                    drop(disp);
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "gl")]
    #[test]
    fn gl_display_renders_glsl_transcendental_sin_shader_on_sim_shm() {
        use core::ffi::{c_char, c_float, c_int, c_uint, c_void};

        let dir = temp_dir("gl-sin-shader");
        let shm_path = dir.join("display.shm");
        let host = DisplayShmHost::create(&shm_path).unwrap();
        let mut disp = match GlDisplay::open_sim_shm(&shm_path, GlConfig::default()) {
            Ok(d) => d,
            #[cfg(target_os = "linux")]
            Err(DisplayError::LibraryLoad(msg)) => {
                assert!(!msg.is_empty());
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("GlDisplay::open_sim_shm failed unexpectedly: {e}"),
        };

        let load_fn = |name: &str| {
            let p = disp.get_proc_address(name);
            assert!(!p.is_null(), "missing GL proc: {name}");
            p
        };
        let gl_create_shader: unsafe extern "C" fn(c_uint) -> c_uint =
            unsafe { core::mem::transmute(load_fn("glCreateShader")) };
        let gl_shader_source: unsafe extern "C" fn(
            c_uint,
            c_int,
            *const *const c_char,
            *const c_int,
        ) = unsafe { core::mem::transmute(load_fn("glShaderSource")) };
        let gl_compile_shader: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glCompileShader")) };
        let gl_get_shaderiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int) =
            unsafe { core::mem::transmute(load_fn("glGetShaderiv")) };
        let gl_delete_shader: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glDeleteShader")) };
        let gl_create_program: unsafe extern "C" fn() -> c_uint =
            unsafe { core::mem::transmute(load_fn("glCreateProgram")) };
        let gl_attach_shader: unsafe extern "C" fn(c_uint, c_uint) =
            unsafe { core::mem::transmute(load_fn("glAttachShader")) };
        let gl_bind_attrib_location: unsafe extern "C" fn(c_uint, c_uint, *const c_char) =
            unsafe { core::mem::transmute(load_fn("glBindAttribLocation")) };
        let gl_link_program: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glLinkProgram")) };
        let gl_get_programiv: unsafe extern "C" fn(c_uint, c_uint, *mut c_int) =
            unsafe { core::mem::transmute(load_fn("glGetProgramiv")) };
        let gl_delete_program: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glDeleteProgram")) };
        let gl_use_program: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glUseProgram")) };
        let gl_get_uniform_location: unsafe extern "C" fn(c_uint, *const c_char) -> c_int =
            unsafe { core::mem::transmute(load_fn("glGetUniformLocation")) };
        let gl_uniform1f: unsafe extern "C" fn(c_int, c_float) =
            unsafe { core::mem::transmute(load_fn("glUniform1f")) };
        let gl_gen_buffers: unsafe extern "C" fn(c_int, *mut c_uint) =
            unsafe { core::mem::transmute(load_fn("glGenBuffers")) };
        let gl_bind_buffer: unsafe extern "C" fn(c_uint, c_uint) =
            unsafe { core::mem::transmute(load_fn("glBindBuffer")) };
        let gl_buffer_data: unsafe extern "C" fn(c_uint, isize, *const c_void, c_uint) =
            unsafe { core::mem::transmute(load_fn("glBufferData")) };
        let gl_delete_buffers: unsafe extern "C" fn(c_int, *const c_uint) =
            unsafe { core::mem::transmute(load_fn("glDeleteBuffers")) };
        let gl_enable_vertex_attrib_array: unsafe extern "C" fn(c_uint) =
            unsafe { core::mem::transmute(load_fn("glEnableVertexAttribArray")) };
        let gl_vertex_attrib_pointer: unsafe extern "C" fn(
            c_uint,
            c_int,
            c_uint,
            u8,
            c_int,
            *const c_void,
        ) = unsafe { core::mem::transmute(load_fn("glVertexAttribPointer")) };
        let gl_draw_arrays: unsafe extern "C" fn(c_uint, c_int, c_int) =
            unsafe { core::mem::transmute(load_fn("glDrawArrays")) };
        let gl_get_error: unsafe extern "C" fn() -> c_uint =
            unsafe { core::mem::transmute(load_fn("glGetError")) };

        const GL_VERTEX_SHADER: c_uint = 0x8B31;
        const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
        const GL_COMPILE_STATUS: c_uint = 0x8B81;
        const GL_LINK_STATUS: c_uint = 0x8B82;
        const GL_ARRAY_BUFFER: c_uint = 0x8892;
        const GL_STATIC_DRAW: c_uint = 0x88E4;
        const GL_FLOAT: c_uint = 0x1406;
        const GL_TRIANGLE_STRIP: c_uint = 0x0005;

        const VERT: &str = "attribute vec2 aPos;\nattribute vec2 aUv;\nvarying vec2 vUv;\nvoid main() {\n  vUv = aUv;\n  gl_Position = vec4(aPos, 0.0, 1.0);\n}\n";
        // Exercises GLSL `sin()` transcendental lowering (regression test for Linux Mesa llvmpipe
        // ORCJIT resolving `sinf` from `RTLD_DEFAULT` when `libm.so.6` is promoted `RTLD_GLOBAL`).
        const FRAG: &str = "#ifdef GL_ES\nprecision mediump float;\n#endif\nvarying vec2 vUv;\nuniform float uPhase;\nvoid main() {\n  float s = 0.5 + 0.5 * sin(vUv.x * 6.28318 + uPhase);\n  gl_FragColor = vec4(s, 0.25, 1.0 - s, 1.0);\n}\n";

        let compile = |stage: c_uint, src: &str| -> c_uint {
            unsafe {
                let s = gl_create_shader(stage);
                let ptr = src.as_ptr() as *const c_char;
                let len = src.len() as c_int;
                gl_shader_source(s, 1, &ptr, &len);
                gl_compile_shader(s);
                let mut ok: c_int = 0;
                gl_get_shaderiv(s, GL_COMPILE_STATUS, &mut ok);
                assert_ne!(ok, 0, "shader stage 0x{stage:x} failed to compile");
                s
            }
        };

        let vs = compile(GL_VERTEX_SHADER, VERT);
        let fs = compile(GL_FRAGMENT_SHADER, FRAG);
        let quad: [c_float; 16] = [
            -1.0, -1.0, 0.0, 0.0, //
            1.0, -1.0, 1.0, 0.0, //
            -1.0, 1.0, 0.0, 1.0, //
            1.0, 1.0, 1.0, 1.0,
        ];
        let mut vbo: c_uint = 0;
        let prog = unsafe {
            let p = gl_create_program();
            gl_attach_shader(p, vs);
            gl_attach_shader(p, fs);
            gl_bind_attrib_location(p, 0, b"aPos\0".as_ptr() as *const c_char);
            gl_bind_attrib_location(p, 1, b"aUv\0".as_ptr() as *const c_char);
            gl_link_program(p);
            gl_delete_shader(vs);
            gl_delete_shader(fs);
            let mut ok: c_int = 0;
            gl_get_programiv(p, GL_LINK_STATUS, &mut ok);
            assert_ne!(ok, 0, "sin() GLSL program failed to link");

            gl_gen_buffers(1, &mut vbo);
            gl_bind_buffer(GL_ARRAY_BUFFER, vbo);
            gl_buffer_data(
                GL_ARRAY_BUFFER,
                core::mem::size_of_val(&quad) as isize,
                quad.as_ptr() as *const c_void,
                GL_STATIC_DRAW,
            );
            let stride = (4 * core::mem::size_of::<c_float>()) as c_int;
            let uv_off = (2 * core::mem::size_of::<c_float>()) as *const c_void;
            gl_enable_vertex_attrib_array(0);
            gl_vertex_attrib_pointer(0, 2, GL_FLOAT, 0, stride, core::ptr::null());
            gl_enable_vertex_attrib_array(1);
            gl_vertex_attrib_pointer(1, 2, GL_FLOAT, 0, stride, uv_off);
            gl_use_program(p);
            let u_phase = gl_get_uniform_location(p, b"uPhase\0".as_ptr() as *const c_char);
            gl_uniform1f(u_phase, 0.25);
            gl_draw_arrays(GL_TRIANGLE_STRIP, 0, 4);
            assert_eq!(gl_get_error(), 0, "GL error drawing sin() shader");
            p
        };

        disp.swap_buffers()
            .expect("swap_buffers() after sin() shader draw");
        let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
        assert_eq!(host.read_latest_xrgb(&mut frame), Some(2));
        // Quarter-wave (~x=200 -> sin(pi/2 + 0.25) > 0.9) and three-quarter-wave (~x=600 -> sin < -0.9)
        // must produce distinct non-black red/blue channels!
        let left_quarter = frame[240 * 800 + 200];
        let right_quarter = frame[240 * 800 + 600];
        assert_ne!(left_quarter, 0);
        assert_ne!(right_quarter, 0);
        assert_ne!(
            left_quarter, right_quarter,
            "sin() gradient across x must render distinct values"
        );

        unsafe {
            gl_delete_program(prog);
            gl_delete_buffers(1, &vbo);
        }
        drop(disp);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
