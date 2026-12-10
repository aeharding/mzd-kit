# `mzd-pack`

Zero-kernel-compile, sub-second Guest & composable sidecar overlay packer for **Gen-1 Mazda Connect** ([`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit)).

Combines a cryptographically pinned `mzd-kit-base-<ver>.tar.zst` (verified against `mzd-kit.lock`) with a compiled ARMv7 Guest binary, optional `[[layers]]` sidecars (such as [`aeharding/cprxd`](https://github.com/aeharding/cprxd)), and assets declared in `mzd-guest.toml` — producing verified FAT32 **Live-USB** folders and/or **Split-TOOB** dual-boot bundles in under a second.

## Install

```bash
cargo install mzd-pack
```

## Quickstart

```bash
# 1. Pin mzd-kit-base (and optional sidecar layers) in mzd-kit.lock
mzd-pack lock --base mzd-kit-base-0.2.0.tar.zst --kit-version 0.2.0 \
  --profile fastboot-emmc-boot1 --out mzd-kit.lock

# 2. Pack your ARMv7 Guest binary onto a FAT32 Live-USB folder (< 1 s)
mzd-pack pack --guest mzd-guest.toml --lock mzd-kit.lock \
  --base mzd-kit-base-0.2.0.tar.zst \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> \
  --format live-usb --out dist/live-usb

# 3. Verify SHA-256 checksums and cmu-boot.toml before copying to a FAT32 thumb drive
mzd-pack verify --dir dist/live-usb
```

## Safety & Versioning

- `#![forbid(unsafe_code)]`, zero external crate bloat beyond `mzd-boot-kexec` & `mzd-option-a2-ffx00`.
- Rejects symlinks, path traversal, non-ARM32 ELFs, protected Layer-1 overwrites, and Split-TOOB IBC ceiling overflows fail-closed.
- Emits `MZD_COMPAT_WARN` diagnostics when `mzd-kit.lock`, `mzd-kit-base` `manifest.json`, and Guest Cargo SDK crates drift out of the [`PROTOCOL_V1` compatibility matrix](https://github.com/aeharding/mzd-kit/blob/main/docs/VERSIONING.md).

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](https://github.com/aeharding/mzd-kit/blob/main/docs/BUILD_AN_OS.md) to get started.
