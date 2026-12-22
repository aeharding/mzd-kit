# `mzd-vm`

One-command virtual **Gen-1 Mazda Connect** CMU runner with built-in `PROTOCOL_V1` simulator, zero-X11 native graphical window (`--gui`: macOS Cocoa, Linux Wayland-only, Windows Win32), headless PNG screenshots (`--screenshot-on-end`, `mzd-vm screenshot`), scripted event injection (`--script`), and optional Cortex-A9 Docker cgroups isolation (`--docker`).

## Install

```bash
# With native graphical 800x480 simulator (default)
cargo install mzd-vm

# Headless-only (zero GUI dependencies — ideal for CI / SSH)
cargo install mzd-vm --no-default-features

# Or install directly from a local mzd-kit checkout:
cargo install --path sdk/crates/mzd-vm
```

## Quickstart

```bash
# Run a Guest interactively in the native 800x480 virtual CMU window (pass --bose off for Standard amp trim)
mzd-vm run --gui -- cargo run --bin <your-guest>
mzd-vm run --gui --bose off -- cargo run --bin <your-guest>

# Persist $MZD_GUEST_DIR across simulator runs (defaults to <run-dir>/guest-data unless --data-dir is passed)
mzd-vm run --gui --data-dir ./guest-data -- cargo run --bin <your-guest>

# Headless scripted verification + PNG screenshot (works on CI & SSH)
# Use --exit-after-script so mzd-vm captures --screenshot-on-end BEFORE stopping the Guest!
mzd-vm run --script scenario.txt --exit-after-script --screenshot-on-end out.png -- cargo run --bin <your-guest>

# Run live PROTOCOL_V1 conformance checks against the built-in simulator
mzd-vm run -- mzd-check live --test-sim-interlocks
```

`--script` supports interactive inputs (`dial`, `button`, `touch`), vehicle & trim events (`reverse`, `camera`, `night`, `tuner`, `vehicle`, `bose`, `battery`, `acc`, `door-wake`, `time`), extended telemetry (`powertrain`, mergeable `eco`/`energy-economy`, `maintenance`), Bluetooth pairing (`bt-ssp`, `bt-device`), and synchronization (`wait-ready`, `sleep`, `screenshot`).

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md) for the compiler-synced `--script` DSL reference and full Guest developer workflow.
