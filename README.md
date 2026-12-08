# mzd-kit

**Personal Software for Your Car** — normalizes Mazda Connect Gen-1's messy hardware (SPI watchdogs, FlashFX TOOB boot, Renesas VIP bus, CODA960 VPU, IPU2 camera) into a clean, crash-proof, unbrickable developer platform.

Build, test, and run custom dashboard apps without compiling a Linux kernel or risking a bricked head unit. See [`docs/NORTH_STAR.md`](docs/NORTH_STAR.md) for the product vision and 3-repo architecture (`cprxd` / `mzd-kit` / `greenlight`).

## 3-Command Quick Start

```bash
# 1. Run all Rust tests + strict zero-brick safety gate
./scripts/check-safety-invariants.sh --strict

# 2. Run offline FAT32 USB bootstrapper regression suites
./boot/usb-bootstrapper/tests/test-greenlight-bootstrap.sh

# 3. Cross-compile static ARMv7 mzd-boot for Mazda Connect Gen-1
cargo build --release --target armv7-unknown-linux-musleabihf --bin mzd-boot
```

## Repository Layout

| Directory | Status | What It Owns |
| --- | --- | --- |
| `boot/` | **Live (Wave A)** | Zero-SPI-NOR dual-boot & Fast Live-USB kexec (`mzd-boot-*`), Stock 3.0.35 carrier (`mzd-carrier`), atomic `/dev/ffx00` Split-TOOB tool (`mzd-option-a2-ffx00`), and zero-serial FAT32 `usb-bootstrapper/` |
| `bsp/` | **Live (Wave B)** | Mainline Linux 7.3.7 i.MX6Q DTS/patches, `mzd-vpu` (CODA960), `mzd-cam` (60p VDIC), `mzd-persist`, and reproducible `mzd-kit-base` image builder |
| `mzdd/` | Wave B | Vehicle HAL daemon (`mzdd`), Mazda Gen-1 VIP SPI / GPIO / TAU backend, crash-proof DRM-master Reverse failover, and desktop simulator (`mzdd-sim`) |
| `sdk/` | Wave C | Versioned wire contract (`mzd-protocol`), local virtual CMU (`mzd-vm`), ABI/GLSL checker (`mzd-check`), 2-second Live-USB bundler (`mzd-pack`), and `hello-cmu` starter |

## Clean Vehicle API (`/run/mzd/*`)

Apps talk to the car through versioned zero-JSON binary local sockets — never raw SPI, GPIO, or V4L2 registers:

| Interface | Transport | Purpose |
| --- | --- | --- |
| `/run/mzd/hal.sock` | `AF_UNIX` `SOCK_SEQPACKET` (`0x4D01` binary C-ABI + TLV) | Vehicle control RPC: volume/TAU, illumination/backlight, settings, power quiesce, boot settle |
| `/run/mzd/state.shm` | `mmap` 64 B seqlock (`MZDS`) | Zero-allocation `<50 ns` vehicle state snapshot (Reverse gear, speed, lighting, audio, health) |
| `/run/mzd/input.sock` | `AF_UNIX` `SOCK_SEQPACKET` (16 B binary) | Low-latency Commander knob, rotary detents, steering buttons, and touch input stream |
| `/run/mzd/video.sock` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | Zero-copy CODA960 decoded H.264 DMABUF frames (`mzd-vpu`) |
| `/run/mzd/vpu-stream.sock` | `AF_UNIX` `SOCK_STREAM` | Raw H.264 Annex-B input to `mzd-vpu` |
| `/run/mzd/camera.sock` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | Live 60p ADV7182/IPU2 backup camera DMABUF frames (`mzd-cam`) |
| `/run/mzd/healthy` | Sentinel file | Guest readiness signal (hands off early watchdog & settles A/B slot) |
| `/var/lib/mzd/guest/<id>/` | Directory | Crash-safe app state backed by `mzd-persist` (`MZD_DRM_DEVICE` exposes the KMS node) |

## Zero-Brick Guarantees

- **Zero SPI-NOR writes (permanent):** `mtd0..mtd8`, `ecspi1`, and OCOTP eFuses stay strictly read-only.
- **Stock `mmcblk0p2` untouched:** Factory `/tmp/mnt/data_persist` is never resized, moved, or formatted.
- **Instant Stock escape & bit-exact uninstall:** Drop a 0-byte `boot-stock` file on any FAT32 USB stick, hold Commander Back, or run `mzd-boot reboot-stock`.
- **FMVSS 111 Reverse interlock:** Hardware Reverse unconditionally preempts kexec and reclaims DRM master if any guest app crashes or stalls.

## License

**GNU General Public License v3.0 or later** (`GPL-3.0-or-later`). See [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
