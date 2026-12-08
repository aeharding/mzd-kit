> **Building a custom Mazda OS on `mzd-kit`?** Start with [`docs/BUILD_AN_OS.md`](docs/BUILD_AN_OS.md).

# mzd-kit — Engineering & Safety Invariants (`AGENTS.md`)

All contributors and automated tools working in `mzd-kit` **must** obey every rule in this file without exception.

---

## 1. Zero-Brick Hardware Invariants (Non-Negotiable)

1. **SPI-NOR (`mtd0..mtd8`, `ecspi1`, `spidev0.0`) Is Permanently Off-Limits for Writes:**
   - Never open any `/dev/mtd*`, `/dev/mtdblock*`, or `/dev/spidev0*` device for writing (`O_RDWR`, `O_WRONLY`), and never invoke `flash_erase`, `flashcp`, `nandwrite`, or `mtd_debug`.
   - Read-only SHA-256 preflight verification of `mtd0`, `mtd1`, `mtd2`, and `mtd3` is permitted strictly to verify the multi-region bootloader allowlist before touching `/dev/ffx00` or `/dev/mmcblk0`.
2. **OCOTP eFuses Are Permanently Off-Limits:**
   - Never enable or write to `ocotp` / `/sys/bus/nvmem` / eFuse registers.
3. **`mmcblk0p2` (`/tmp/mnt/data_persist`) Is Immutable:**
   - Never move, resize, reformat, or alter the start sector, length, or MBR type of `mmcblk0p2`.
   - When shrinking `mmcblk0p1` (`resources`), `mmcblk0p3` (`ext4`) must be carved strictly from sectors previously owned by `mmcblk0p1`.
4. **Atomic NAND Stage-0 Commit & 100% Factory Revert:**
   - Any modification to `/dev/ffx00` must preserve Stock's kernel/cmdline/initrd sectors intact, verify every written payload sector before flipping Sector 0 last, and retain verified factory Sector 0 + factory MBR backups for bit-exact uninstall.
5. **Renesas VIP Watchdog Keepalive During Flash Operations:**
   - Any PID-1 helper exceeding ~5 seconds must maintain the Renesas VIP MCU SPI heartbeat (`/dev/spidev1.0`, `0x0030`) and `DO_WDI` handling so the MCU never resets the CPU mid-write.
6. **eMMC Hardware Partitions (`boot0` / `boot1` / `rpmb`):**
   - Never write to `mmcblk0boot0` or `mmcblk0rpmb`.
   - Whenever `mmcblk0boot1` is accessed, restore `EXT_CSD[179] PARTITION_ACCESS = 0` before jumping back to Stock Linux `3.0.35`.
7. **FMVSS 111 Backup Camera Priority & Direct Display Rule:**
   - Reverse gear (`GPIO43` / VIP Reverse) takes unconditional priority over kexec and guest apps.
   - Guest apps render directly via DRM/GBM/GLES2 (`imx-drm` + `etnaviv`) with zero double-compositing Wayland server in front of the Vivante GC2000; `mzdd` retains crash-proof DRM-master Reverse failover.

---

## 2. Clean-Room, Licensing & Public-Repo Hygiene

1. **License:** All original code and documentation in `mzd-kit` is licensed under **`GPL-3.0-or-later`** (MIT-licensed third-party portions are explicitly attributed in `NOTICE` and `LICENSES/`). Every `.rs` and `.sh` file in `boot/`, `bsp/`, `mzdd/`, `sdk/`, and `scripts/` must carry `SPDX-License-Identifier: GPL-3.0-or-later` in lines 1–3.
2. **Zero Proprietary Blobs or OEM Branding:**
   - Never commit OEM binaries, kernel modules (`.ko`), firmware updates (`.up`), flash dumps (`.bin`, `.img`), RelFS binaries, or proprietary automaker logos/assets.
3. **Zero Private Environment Leaks:**
   - Never commit private RFC1918 LAN/VPN IP addresses, local lab hostnames, personal home directory paths, hardware MACs/UDIDs/PSKs, or internal session/agent identifiers.
4. **Pure Safe Rust Where Feasible:**
   - `boot/crates/mzd-boot-layout` and `boot/crates/mzd-boot-cli` must remain `#![forbid(unsafe_code)]` with zero external crate dependencies.
5. **Greenfield Dependencies & Protocols Only — Delete Legacy With Prejudice:**
   - `mzd-kit` is a greenfield project — choose modern, minimal, actively maintained dependencies and protocols, and **delete legacy compatibility baggage with prejudice** unless physically mandated by the Mazda Connect Gen-1 hardware/factory bootloader (e.g. Stock BusyBox `1.20` bootstrap hook, GC2000 GLSL ES 1.00, VIP SPI, existing `mmcblk0boot1` vault format).
   - Desktop host tooling (e.g., `mzd-vm`) targets modern native platforms only: **Linux Wayland-only (zero X11 / XWayland deps or backends)**, native macOS (Cocoa), and native Windows (Win32).
   - Layer-1 ARMv7 binaries (`mzd-protocol`, `mzdd-core`, `mzd-hal-mazda-gen1`, `mzdd`, `mzdd-sim`, `mzdctl`) remain strictly `libc`-only with zero `serde`/`serde_json` or framework bloat.

---

## 3. Mandatory Verification Gate

Before committing or opening a PR, all of the following **must** exit `0`:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-safety-invariants.sh --strict
```
