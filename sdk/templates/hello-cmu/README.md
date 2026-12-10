# `hello-cmu` — Minimal `mzd-kit` Guest Starter (Rust & C11)

Copy-pasteable starter showing the core Layer-2 `/run/mzd/*` binary contracts with **zero JSON** and **zero external crates beyond `libc`**:

1. **`state.shm`** (`< 50 ns`) — lock-free 64-byte `MZDS` seqlock polling for FMVSS 111 Reverse & telemetry.
2. **`input.sock`** (`< 5 µs`) — 16-byte binary Commander/Volume rotary, steering/console buttons, and LVDS touch.
3. **`hal.sock`** — 16-byte binary C-ABI + TLV commands (`SetBrightness`, `SetVolume`, `GuestReady`, `PowerdownReady`) with ACK verification.
4. **Readiness & quiesce handoff** — sends `CmdGuestReady` (`caps = 0`, fail-safe Reverse failover) over `hal.sock` so Layer 1 `mzdd` atomically writes `$MZD_RUN_DIR/healthy` (settling the A/B boot slot and stopping the early `DO_WDI` kicker while keeping `/run/mzd` read-only to Guests), and replies `CmdPowerdownReady` on `EvtShutdownRequested`.

## Build & Run (Rust)

```bash
# Run built-in Rust + C11 end-to-end tests against an in-process mock mzdd
cargo test -p hello-cmu

# Run against a live mzdd or mzdd-sim session
MZD_RUN_DIR=/tmp/mzd-sim cargo run -p hello-cmu

# Cross-compile for Mazda Connect Gen-1 (ARMv7)
cargo build --release --target armv7-unknown-linux-gnueabihf -p hello-cmu
```

## Build & Run (C11 via `sdk/include/mzd.h`)

```bash
# Host build (macOS or Linux)
cc -std=c11 -Wall -Wextra -Werror -Wpedantic \
  -I sdk/include sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c

# Run against a live mzdd or mzdd-sim session
MZD_RUN_DIR=/tmp/mzd-sim ./hello-cmu-c

# Cross-compile for Mazda Connect Gen-1 (ARMv7)
arm-linux-gnueabihf-gcc -std=c11 -Wall -Wextra -Werror -Wpedantic -O2 \
  -I sdk/include sdk/templates/hello-cmu/c/hello_cmu.c -o hello-cmu-c-armv7
```

## Manifest (`mzd-guest.toml`)

`mzd-guest.toml` declares the Guest's ID, entrypoint, display geometry (`800×480 @ 60 Hz`), storage quota, and required `/run/mzd/*` socket permissions for packaging and validation.
