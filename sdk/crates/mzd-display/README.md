# `mzd-display`

Zero-opinion, zero-X11 display surface for [`mzd-kit`](https://github.com/aeharding/mzd-kit) Guests.

Write **one** renderer that runs identically both on physical Mazda Connect Gen-1 hardware (`800×480 @ 60 Hz` 7″ LVDS on `$MZD_DRM_DEVICE`) and locally inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM`) — with zero windowing chrome, zero X11 / XWayland dependencies, zero build-time Mesa/EGL `.so` links, and zero hot-loop heap allocations.

## Two Surfaces

1. **`Display::open()` — Pure 2D / CPU Framebuffer (Zero EGL / Mesa / libdrm):**
   - `present_xrgb8888(&[u32])` (accepts `&[u32; 800 * 480]`) and `present_rgba8888(&[u8])`.
   - Under `mzd-vm`: writes directly into `mzd_protocol::DisplayShmGuest`.
   - On Mazda Linux: pure `libc` `DRM_IOCTL_MODE_CREATE_DUMB` + `DRM_IOCTL_MODE_SETCRTC` (`mmap64`-safe on 32-bit ARMv7) scanning `/dev/dri/card0..=card7` (`count_connectors > 0`, preferring LVDS) with clean `drop_master()` / `reclaim_master()` for `EvtYieldDrmMaster`.
   - Pure 2D binaries can disable the `gl` feature (`default-features = false`) so zero GL/EGL/GBM code is compiled.

2. **`GlDisplay::open()` — Direct 60 fps OpenGL ES 2.0 / Offscreen GL (`feature = "gl"`, default):**
   - Configurable [`GlConfig`] (`depth_bits`, `stencil_bits`), `width()`, `height()`, `default_framebuffer()`, `renderer_info()`, `is_gles()`.
   - Raw escape hatches for zero-copy `mzd-dmabuf-egl` & arbitrary GLSL ES 1.00 shaders/FBOs: `drm_fd()`, `egl_display()`, `gbm_device()`, `get_proc_address()`.
   - **Non-blocking VSync page-flip primitives:** `drm_fd()` + `begin_flip()` + `poll_flip()` so callers can `poll()` touch/Commander input (`input.sock`), HAL (`hal.sock`), and VSync together without blocking (preserving `3.3 ms` touch latency & `60.0 fps / 0 missed_vsync`).
   - Convenience `swap_buffers()` and clean `drop_master()` / `reclaim_master()`.
   - On Mazda Linux: direct `imx-drm` + GBM + Vivante GC2000 EGL/GLES 2.0 (zero double-compositor, `is_gles() == true`).
   - Under `mzd-vm`: macOS offscreen CGL (`OpenGL.framework`, OpenGL 2.1 with `is_gles() == false` — guard GLSL `precision` qualifiers with `#ifdef GL_ES` so one shader runs identically on macOS CGL and GC2000!) and Linux surfaceless EGL (`EGL_PLATFORM_SURFACELESS_MESA` / `EGL_PLATFORM_DEVICE_EXT`, **strictly zero X11**!) presenting `800×480` directly into `DisplayShmGuest`.

3. **`CooperativeDrmYield` & `DrmMasterControl` — Zero-Alloc FMVSS 111 / BootPrompt Handover:**
   - Implemented for both `Display` and `GlDisplay`. Handles `EvtYieldDrmMaster -> drop_master() -> CmdDrmYielded -> poll_reclaim() -> CmdClaimDrmMaster -> reclaim_master()` cleanly in ~10 lines (see [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md#13-cooperative-fmvss-111-reverse--bootprompt-drm-handover-10-lines)).

## Quick Examples

### Pure 2D CPU Framebuffer (`default-features = false`)

```rust,no_run
use mzd_display::{Display, PIXEL_COUNT};

let mut display = Display::open()?;
let frame = vec![0x0013_1B29u32; PIXEL_COUNT];
display.present_xrgb8888(&frame)?;

// Cooperative FMVSS 111 Reverse handoff on EvtYieldDrmMaster:
display.drop_master()?;
// ... reply CmdDrmYielded; wait for Reverse exit & CmdClaimDrmMaster ...
display.reclaim_master()?;
# Ok::<(), mzd_display::DisplayError>(())
```

### Non-Blocking 60 fps OpenGL ES 2.0 (`feature = "gl"`)

```rust,no_run
use mzd_display::{FlipSubmission, GlConfig, GlDisplay};

let mut display = GlDisplay::open_with_config(GlConfig {
    depth_bits: 0,
    stencil_bits: 0,
})?;
let _target_fbo = display.default_framebuffer(); // 0 on DRM/GBM & EGL pbuffer; offscreen FBO on macOS CGL
let _gl_clear = display.get_proc_address("glClear");

// Submit without blocking on VSync:
match display.begin_flip()? {
    FlipSubmission::Pending => {
        // Poll `display.drm_fd()` alongside input.sock + hal.sock, then call:
        if let Some(_telem) = display.poll_flip()? {
            // Post-VSync: safe to release superseded DMABUFs!
        }
    }
    FlipSubmission::Completed(_telem) => {}
}
# Ok::<(), mzd_display::DisplayError>(())
```

## Documentation & License

- **Compiler-synced Rust API reference & cookbook:** [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md)
- **Developer onboarding & starters:** [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md), [`sdk/templates/hello-cmu/`](../../templates/hello-cmu/), [`sdk/templates/hello-gles2/`](../../templates/hello-gles2/)
- **License:** GPL-3.0-or-later.
