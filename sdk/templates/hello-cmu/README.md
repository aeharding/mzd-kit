# `hello-cmu` — Minimal 2D `mzd-kit` Guest Starter (Rust & C11)

Copy-pasteable 2D starter showing the core Layer-2 `/run/mzd/*` binary contracts and zero-opinion `mzd-display` rendering with **zero JSON** (`src/main.rs` holds the concise runtime loop; `src/ui.rs` renders the 3-page ISO 15008 showcase UI using pure-Rust `ab_glyph` for embedded Inter anti-aliased typography; C11 lives in `c/hello_cmu.c`):

1. **`mzd-display::Display`** (`default-features = false`, zero EGL/Mesa/X11) — renders the same ISO 15008 `800×480` XRGB8888 dashboard both inside `mzd-vm` (`$MZD_SIM_DISPLAY_SHM`) and on physical Mazda Connect Gen-1 7″ LVDS glass (`$MZD_DRM_DEVICE` pure-`libc` DRM dumb buffers).
2. **`mzd-display::CooperativeDrmYield`** — zero-allocation cooperative FMVSS 111 Reverse / BootPrompt DRM master handoff (`EvtYieldDrmMaster -> drop_master() -> CmdDrmYielded -> CmdClaimDrmMaster -> reclaim_master()`).
3. **`state.shm`** (`< 50 ns`) — lock-free 64-byte `MZDS` seqlock polling for FMVSS 111 Reverse & telemetry.
4. **`input.sock`** (`< 5 µs`) — 16-byte binary Commander rotary, steering/console buttons, and LVDS touch (`AsRawFd` in unified `poll(2)`).
5. **`hal.sock`** — 16-byte binary C-ABI + TLV commands (`SetBrightness`, `SetVolume`, `GuestReady`, `DrmYielded`, `ClaimDrmMaster`, `PowerdownReady`) with ACK verification.
6. **Readiness & quiesce handoff** — renders Frame 0, sends `CmdGuestReady` (`caps = 0`, safe-by-default Reverse failover) over `hal.sock` so Layer 1 `mzdd` atomically writes `$MZD_RUN_DIR/healthy`, and replies `CmdPowerdownReady` on `EvtShutdownRequested`.

> Building a 60 fps OpenGL ES 2.0 / zero-copy DMABUF video OS instead? Start with [`sdk/templates/hello-gles2/`](../hello-gles2/). For compiler-synced Rust API signatures, see [`docs/RUST_SDK.md`](../../../docs/RUST_SDK.md) and [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md).

## Build & Run (Rust)

```bash
# Run built-in Rust + C11 end-to-end tests against an in-process mock mzdd
cargo test -p hello-cmu

# Run inside the native 800x480 mzd-vm simulator
mzd-vm run --gui -- cargo run -p hello-cmu

# Cross-compile for Mazda Connect Gen-1 (ARMv7)
cargo build --release --target armv7-unknown-linux-gnueabihf -p hello-cmu
```

## Build & Run (C11 via `sdk/include/mzd.h`)

```bash
# Host build (macOS or Linux)
cc -std=c11 -Wall -Wextra -Werror -Wpedantic \
  -I sdk/include sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c

# Run against a live mzdd or mzd-vm session
MZD_RUN_DIR=/tmp/mzd-sim ./hello-cmu-c

# Cross-compile for Mazda Connect Gen-1 (ARMv7)
arm-linux-gnueabihf-gcc -std=c11 -Wall -Wextra -Werror -Wpedantic -O2 \
  -I sdk/include sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c-armv7
```

## Manifest (`mzd-guest.toml`)

`mzd-guest.toml` declares the Guest's ID, entrypoint, runtime options (including optional `mzdd = false`), display geometry (`800×480 @ 60 Hz`), and storage quota for packaging and validation. Guests run with full Linux root freedom above the unbrickable boot/USB boundary (no `[permissions]` sandbox wall).
