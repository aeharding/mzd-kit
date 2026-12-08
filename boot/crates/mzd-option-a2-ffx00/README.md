# `option-a2-ffx00` — Isolated Opt-In Fail-Closed Option A2 `/dev/ffx00` Tool (#46)

> **ISOLATION NOTICE (AGENTS.md Zero-Brick Hardware Locks):**
> While built and audited as part of the `mzd-kit` Cargo workspace, this tool is **strictly isolated**
> from default runtime Linux images, DTS/Kconfig locks (`ecspi1`/`gpmi`/`usdhc3`/`ocotp` stay permanently
> disabled in Linux 7), and SD-card packaging scripts. **SPI NOR (`mtd0..8`) and `ocotp` are unconditionally rejected.**

## Purpose

Implements the fail-closed Option A2 dual-slot layout inside Stock Mazda Connect's
22,908,928-byte (`44,744`-sector) `/dev/ffx00` FlashFX kernel partition while leaving
Stock 3.0.35 sectors `1..=7,788` **100% untouched**:

| Sector Range | Count | Role |
|---|---|---|
| `0` | 1 | Atomic 512 B `TOOB` pointer (Stage B only — single `pwrite` after full Stage A verify) |
| `1 ..= 7,788` | 7,788 | Stock 3.0.35 (`zImage` + `cmdline` + `initrd` + 5-sector tail) — **READ-ONLY, NEVER WRITTEN** |
| `7,789 ..= 8,191` | 403 | Factory `0xfe` guard band (4 MiB boundary) |
| `8,192` | 1 | Mandatory Linux 7 `type=2` NUL-terminated cmdline (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug) |
| `8,193 ..= 8,207` | 15 | 16-sector (8 KiB) alignment pad |
| `8,208 ..= 44,679` | <= 36,472 | Linux 7 pure-LZ4 `zImage-dtb` (`<= 17.808 MiB`, 16-sector aligned, embedded initramfs + appended DTB) |
| `44,680 ..= 44,743` | 64 | Mandatory tail headroom (defeats IBC `0x00912af8` `mov r5, #1` bulk-read off-by-one bug across `spp in {1,2,4,8,16}`) |

## Mandatory Safety Gates Before Any Live Device Write

1. Verified off-device factory backup (`ffx00-sector0.bin`, `ffx00-kernel-toob.bin`, `mtd0..8` SHA-256).
2. Live bench RAM emulation pass (`greenlight-boot boot --ibc-emu --ibc-cold-gpio`).
3. Live bench software undo proof (`greenlight-boot kexec-stock` reaching Stock 3.0.35 + `/dev/ffx00` readback).
4. Independent Reviewer audit (`0` P0/P1) and explicit per-flash human sign-off (`--i-have-human-signoff-and-backup --confirm-device-size 22908928`).

## Offline Build & Test (Zero Flash Writes)

```bash
cargo test --offline -p mzd-option-a2-ffx00
cargo clippy --offline -p mzd-option-a2-ffx00 --all-targets -- -D warnings
```
