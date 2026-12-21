<p align="center">
  <img src="docs/site/assets/mzd-kit-mark.svg" width="64" height="64" alt="mzd-kit" />
</p>

<h1 align="center">mzd-kit</h1>

<p align="center">
  <strong>Build a personalized, ground-up OS for your Gen-1 Mazda — safely, from your laptop.</strong>
</p>

> [!WARNING]
> **Not ready for public testing:** mzd-kit and Greenlight are still under active development. Please give us a few weeks.

<p align="center">
  <a href="https://aeharding.github.io/mzd-kit/"><strong>Docs &amp; Showcase</strong></a> ·
  <a href="https://crates.io/crates/mzd-protocol"><code>mzd-protocol</code></a> ·
  <a href="https://crates.io/crates/mzd-dmabuf-egl"><code>mzd-dmabuf-egl</code></a>
</p>

<p align="center">
  <a href="https://github.com/aeharding/mzd-kit/actions/workflows/ci.yml"><img src="https://github.com/aeharding/mzd-kit/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg" alt="License: GPL-3.0-or-later" /></a>
</p>

---

## Quickstart (AI Agent Prompt)

Paste into **Claude Code**, **Codex**, or **Antigravity**:

> "Clone `aeharding/mzd-kit` and read `docs/BUILD_AN_OS.md`. Build me a minimalist dark-amber car OS in Rust for my Gen-1 Mazda with a large clock, Commander-knob volume & FM tuner, and automatic backup camera safety. Test it locally in `mzd-vm`, verify it passes `mzd-check`, and pack a Live-USB folder I can copy onto a FAT32 thumb drive."

*Supported Gen-1 Mazda models (2014–2023), **Try** from USB vs. `~3.15 s` Two-Stage `p3`/`p4` daily-driver **Install**, [`mzd-boot` User Guide](docs/MZD_BOOT_GUIDE.md), and manual CLI commands live on **[aeharding.github.io/mzd-kit](https://aeharding.github.io/mzd-kit/)**.*

## Documentation

| Guide | What's Inside |
| --- | --- |
| **[Live Docs & Showcase](https://aeharding.github.io/mzd-kit/)** | Interactive overview, supported cars, Car OS showcase, human capability catalog, and browsable API reference |
| **[`docs/ONBOARDING.md`](docs/ONBOARDING.md)** | **Start here (4 Human Stories):** plain-English zero-brick guide, **Try** from USB vs. `~3.15 s` Two-Stage `p3`/`p4` **Install**, **Hold `Back`** recovery, and 0-byte-diff **Restore Factory** |
| **[`docs/MZD_BOOT_GUIDE.md`](docs/MZD_BOOT_GUIDE.md)** | Standalone system-agnostic `mzd-boot` guide (`Hold Back`, `★` default, live USB hotplug, `~10–25 s` atomic OS swaps, `Restore Factory` & `MZD_RECOVERY/` power-cut safety) |
| **[`docs/FACTORY_RECOVERY.md`](docs/FACTORY_RECOVERY.md)** | Power-cut impact matrix & complete 3-path recovery guide (`MZD_RECOVERY/` USB Resume, `Hold Back` → `Restore Factory`, and official Mazda `.up` firmware recovery) |
| **[`docs/SAFETY_AND_RELIABILITY.md`](docs/SAFETY_AND_RELIABILITY.md)** | Brick-risk engineering, atomic 3-step `/dev/ffx00` cutover (`1.85 s` Stage 1), `MZB1 v2`, kernel `0010` + 4 Storage Guards (`>= 11.0 V`), honest hardware matrix & DPS-150 bench power-cut receipts |
| **[`docs/CAPABILITIES.md`](docs/CAPABILITIES.md)** | Plain-English capability catalog — what your OS and your Mazda can exchange, with honest verification status and known gaps |
| **[`docs/BUILD_AN_OS.md`](docs/BUILD_AN_OS.md)** | Single entry point for humans & AI agents (2D & GLES2 starter templates, capability map, `mzd-vm` → `mzd-check` → `mzd-pack`) |
| **[`docs/RUST_SDK.md`](docs/RUST_SDK.md)** | Compiler-synced Rust SDK API reference & cookbook (`mzd-protocol`, `mzd-display`, `mzd-dmabuf-egl`) |
| **[`docs/PROTOCOL_V1.md`](docs/PROTOCOL_V1.md)** | Exact zero-JSON binary `/run/mzd/*` C-ABI (`sdk/include/mzd.h` & `mzd-protocol`) |
| **[`docs/VIP_SPI_MAP.md`](docs/VIP_SPI_MAP.md)** | Complete Renesas VIP SPI wire reference (`0x0002..=0x0245`, `310` cataloged MsgIDs) across powertrain, IMU, i-ELOOP, settings, HUD, audio/radio & diagnostics |
| **[`docs/BOARD_BUS_MAP.md`](docs/BOARD_BUS_MAP.md)** | Complete physical bus & GPIO map: Display MCU UART1, GNSS UART3 (Teseo II vs WCP u-blox `NEO-M8L`), TAU RS-485 UART5, Audio SSI/I2C & USB FlexConnect |
| **[`docs/VERSIONING.md`](docs/VERSIONING.md)** | Compatibility policy & matrix across `PROTOCOL_V1`, SDK crates, `mzd-kit-base`, and `mzd-kit.lock` |
| **[`docs/HARDWARE_GUIDANCE.md`](docs/HARDWARE_GUIDANCE.md)** | Soldered eMMC stewardship (`tmpfs` + SD/USB), `410 ms` ACC-OFF rail drop, `1970` clock/TLS, thermal/RAM & opt-out footguns |
| **[`docs/mazda-ux-invariants.md`](docs/mazda-ux-invariants.md)** | Hardware-verified Commander, Bose/TAU mute-latch, 7″ legibility, GC2000 & FMVSS 111 rules |
| **[`docs/NORTH_STAR.md`](docs/NORTH_STAR.md)** | Vision, five personas, 7 Design Principles, display/safety boundary, and roadmap |

## The 3-Repo Family

| Repository | Role |
| --- | --- |
| **[`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit)** *(this repo)* | Reusable Mazda Connect Gen-1 platform (`boot/`, `bsp/`, `mzdd/`, `sdk/` — `mzd-vm`, `mzd-pack`) |
| **[`aeharding/greenlight`](https://github.com/aeharding/greenlight)** | Flagship daily-driver infotainment OS built as a Guest on `mzd-kit` |
| **[`aeharding/cprxd`](https://github.com/aeharding/cprxd)** | Standalone, head-unit-agnostic GPL-3.0 Wireless CarPlay receiver (optional sidecar layer) |

## Safety & License

- **Unbrickable at the boot/USB boundary; full Linux root freedom above it:** Zero writes to Mazda's permanent factory bootloader chip, factory fuses, or Stock car settings (`mmcblk0p2`); Two-Stage `mzd-boot` (`~77 KiB` Stage 1 `MZB1 v2` with `mzb_w = 0` steady-state boots + kernel-RO `16 MiB` `p3` Stage 2 + `p4:/mzd-boot/os/` single slot with atomic `os.next → os` updates, `~3.15 s` cold boot with Mesa `24.0.9` tmpfs shader cache), 4 upfront read-only Storage Guards (`>= 11.0 V` SSOT), universal **Hold `Back` while booting** Commander-only recovery (`★` default, `MZD_RECOVERY/` power-cut safety), and 0-byte-diff **Restore Factory** (`5m 39s` NA, `BONE_STOCK_FLASH_EXACT_MATCH=3/3`) back to 100% bone-stock **Mazda Connect** ([`docs/SAFETY_AND_RELIABILITY.md`](docs/SAFETY_AND_RELIABILITY.md), [`docs/MZD_BOOT_GUIDE.md`](docs/MZD_BOOT_GUIDE.md), [`docs/FACTORY_RECOVERY.md`](docs/FACTORY_RECOVERY.md), [`docs/ONBOARDING.md`](docs/ONBOARDING.md)); safe-by-default optional `mzdd` (automatic Reverse camera, parked USB popup, day/night brightness, watchdog, clean ACC-OFF) with true zero-interference opt-outs and a clean `libmzd` (`mzd-hal-mazda-gen1` / `mzdd-core`) direct-hardware boundary. Contributors must follow [`AGENTS.md`](AGENTS.md) and [`boot/docs/safety-invariants.md`](boot/docs/safety-invariants.md).
- **License:** **GNU GPL-3.0-or-later** ([`LICENSE`](LICENSE), [`NOTICE`](NOTICE)).
