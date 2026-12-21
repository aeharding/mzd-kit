# `mzd-dmabuf-egl`

Zero-opinion, zero-copy Vivante GC2000 (i.MX6Q Etnaviv) DMABUF `EGLImageKHR` importer and Fork A `SOCK_SEQPACKET` client for [`mzd-kit`](https://github.com/aeharding/mzd-kit).

Connect any Rust compositor or embedded UI directly to Layer-1 media daemons — `/run/mzd/video.sock` (`mzd-vpu`, CODA960 `NV12`/`YU12`) and `/run/mzd/camera.sock` (`mzd-cam`, IPU2 IC `RG16`) — with zero windowing, zero UI chrome, and zero build-time EGL/GLES link dependencies.

## Features

- **Fork A L1-bound `SOCK_SEQPACKET` client (`DmabufIpcClient`):** Non-blocking `connect()`, `SCM_RIGHTS` -> `OwnedFd` reception (`MSG_CMSG_CLOEXEC`), zero FD leaks on malformed/excess descriptors, and non-blocking `DMABUF_CMD_RELEASE` acks.
- **VSYNC-safe generation ring (`DmabufSlotRing`):** Latest-frame-wins depth-1 pending queue, scanout-pinned `displayed` slot across GPU render + VSYNC, two-phase bind (`peek_pending` -> `commit_bound` / `reject_pending`), zero-alloc post-VSYNC retirement, and monotonic `generation` counters preventing recycled FD aliasing.
- **Vivante GC2000-verified `EGLImageKHR` importer (`EglDmabufImporter`):**
  - `NV12` / `YU12` -> `GL_TEXTURE_EXTERNAL_OES` with ITU-R BT.709 limited-range cosited chroma hints.
  - `RG16` (`DRM_FORMAT_RGB565`) -> `GL_TEXTURE_2D` with `DRM_FORMAT_MOD_LINEAR` (and automatic fallback retry without modifier attributes if rejected).
  - Preserves `GL_ACTIVE_TEXTURE` across binding and guarantees `eglDestroyImageKHR` runs strictly before closing underlying DMABUF FDs.
- **GLSL ES 1.00 reference shaders (`shaders`):** `FULLSCREEN_QUAD_VERT`, `EXTERNAL_OES_FRAG`, and `TEXTURE_2D_FRAG` (attributes `aPos`, `aUv`; uniforms `uUvCrop`, `uTex`, `uFlipY`, `uAlpha`) compliant with `mzd-check glsl` and GC2000 hardware limits.
- **Cross-platform Guest builds:** Gate `mzd-dmabuf-egl` under `[target.'cfg(target_os = "linux")'.dependencies]` in your Guest `Cargo.toml` and construct with `DmabufTextureStream::new_disconnected(resolve_video_sock_path(), importer, tex_id)` so your OS starts cleanly even before `mzd-vpu` binds `/run/mzd/video.sock`!
- **Strict drop order:** Always drop `DmabufTextureStream` and `EglDmabufImporter` **before** dropping `mzd_display::GlDisplay` so `eglDestroyImageKHR` runs while the `EGLDisplay` is still valid (see [`sdk/templates/hello-gles2/src/main.rs`](../../templates/hello-gles2/src/main.rs)).

## Quick Example

```rust,no_run
use mzd_dmabuf_egl::{DmabufTextureStream, EglDmabufImporter, TextureTarget};

// After creating a GLES 2.0 context and texture name `tex_id` (`glGenTextures`):
# let tex_id: u32 = 1;
# #[cfg(target_os = "linux")]
# fn run(tex_id: u32) -> Result<(), Box<dyn std::error::Error>> {
let importer = unsafe { EglDmabufImporter::from_current_egl()? };
let mut stream = DmabufTextureStream::connect_video(importer, tex_id)?;

// Per compositor frame:
if let Some(frame) = stream.poll_and_bind()? {
    match frame.texture_target {
        TextureTarget::ExternalOes => { /* draw with shaders::EXTERNAL_OES_FRAG */ }
        TextureTarget::Texture2d => { /* draw with shaders::TEXTURE_2D_FRAG */ }
    }
    // For standard bottom-up OpenGL quads (aUv.y = 1 at top), pass `uv_crop_bottom_up()` with
    // `uFlipY = 0.0` so macroblock-padded NV12 crops (e.g. 800x480 in 800x496) stay crop-exact:
    let _uv_crop = frame.uv_crop_bottom_up();
}
// After eglSwapBuffers() / DRM page-flip VSYNC completion:
stream.on_post_vsync_swap();
# Ok(())
# }
```

## Documentation & License

- **Compiler-synced Rust API reference & cookbook:** [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md)
- **Developer onboarding & GLES2 starter:** [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md), [`sdk/templates/hello-gles2/`](../../templates/hello-gles2/)
- **License:** GPL-3.0-or-later.
