# `hello-gles2` — Minimal 60 fps OpenGL ES 2.0 + DMABUF Starter

Minimal copy-pasteable GPU Guest for [`mzd-kit`](../../../README.md) with **zero external GL loader crates** and **zero JSON**, running identically on macOS (`mzd-vm` offscreen OpenGL 2.1 CGL), Linux (`mzd-vm` surfaceless EGL), and physical Mazda Connect Gen-1 hardware (`imx-drm` + GBM + Vivante GC2000 GLES 2.0):

1. **`mzd-display::GlDisplay`** — opens the `800×480` GL surface (`display.default_framebuffer()` + `display.get_proc_address(...)` + `display.swap_buffers()`).
2. **Cross-platform `#ifdef GL_ES` GLSL ES 1.00 shaders** — compile cleanly on macOS OpenGL 2.1 CGL, pass `mzd-check glsl`, and run at 60 fps on Vivante GC2000.
3. **`mzd-display::CooperativeDrmYield`** — handles `EvtYieldDrmMaster -> drop_master() -> CmdDrmYielded -> CmdClaimDrmMaster -> reclaim_master()` automatically for FMVSS 111 Reverse and BootPrompt.
4. **Linux zero-copy `/run/mzd/video.sock` binding (`#[cfg(target_os = "linux")]`)** — wires `mzd-dmabuf-egl` (`EglDmabufImporter::for_display` + `DmabufTextureStream::new_disconnected`) with **strict drop order** (DMABUF stream & GL resources dropped strictly before `GlDisplay`).

## Build, Verify & Run

```bash
# Unit test shader compilation, GlDisplay offscreen rendering & CooperativeDrmYield
cargo test -p hello-gles2

# Static GC2000 GLSL ES 1.00 + manifest verification
mzd-check glsl sdk/templates/hello-gles2/src/main.rs
mzd-check manifest sdk/templates/hello-gles2/mzd-guest.toml

# Run interactively in the native 800x480 mzd-vm window
mzd-vm run --gui -- cargo run -p hello-gles2

# Cross-compile for Mazda Connect Gen-1 (ARMv7, inside rust:1-bullseye)
cargo build --release --target armv7-unknown-linux-gnueabihf -p hello-gles2
```

See [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md) for the compiler-synced Rust API reference and [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md) for the complete cross-compile & packaging guide.
