# `mzd-check`

1:1 static ABI, Vivante GC2000 GLSL ES 1.00, manifest/package, and live `PROTOCOL_V1` conformance checker for **Gen-1 Mazda Connect** ([`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit)).

Runs identically on macOS/Linux hosts (against `mzd-vm` / `mzdd-sim`) and directly on Mazda Connect Gen-1 hardware (`/run/mzd`).

## Install

```bash
cargo install mzd-check
# Or install directly from a local mzd-kit checkout:
cargo install --path sdk/crates/mzd-check
```

## Commands

```bash
# Static ARMv7 ELF check (ARMv7-A hard-float, max GLIBC <= 2.34, 0 libatomic, 0 banned hardware paths)
mzd-check elf target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34

# Vivante GC2000 GLSL ES 1.00 shader hygiene & resource budget check
mzd-check glsl shaders/*.frag shaders/*.vert

# Validate mzd-guest.toml schema & safety constraints standalone
mzd-check manifest mzd-guest.toml

# Validate mzd-guest.toml + compiled Guest binary + PROTOCOL_V1 version compatibility + required lock layers
mzd-check package mzd-guest.toml --lock mzd-kit.lock \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34

# Live /run/mzd/* binary C-ABI conformance (seqlock latency, input.sock, hal.sock, Reverse interlocks)
mzd-check live --run-dir "$MZD_RUN_DIR" --test-sim-interlocks
```

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md) and [`docs/VERSIONING.md`](../../../docs/VERSIONING.md).
