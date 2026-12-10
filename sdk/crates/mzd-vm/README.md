# `mzd-vm`

One-command virtual **Gen-1 Mazda Connect** CMU runner with built-in `PROTOCOL_V1` simulator, zero-X11 native graphical window (`--gui`: macOS Cocoa, Linux Wayland-only, Windows Win32), headless PNG screenshots (`--screenshot-on-end`, `mzd-vm screenshot`), scripted event injection (`--script`), and optional Cortex-A9 Docker cgroups isolation (`--docker`).

## Install

```bash
# With native graphical 800x480 simulator (default)
cargo install mzd-vm

# Headless-only (zero GUI dependencies — ideal for CI / SSH)
cargo install mzd-vm --no-default-features
```

## Quickstart

```bash
# Run a Guest interactively in the native 800x480 virtual CMU window
mzd-vm run --gui -- cargo run --bin <your-guest>

# Headless scripted verification + PNG screenshot (works on CI & SSH)
mzd-vm run --script scenario.txt --screenshot-on-end out.png -- cargo run --bin <your-guest>

# Run live PROTOCOL_V1 conformance checks against the built-in simulator
mzd-vm run -- mzd-check live --test-sim-interlocks
```

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](https://github.com/aeharding/mzd-kit/blob/main/docs/BUILD_AN_OS.md) for the full Guest developer workflow.
