# mzd-kit

**Build a personalized, ground-up OS for your Mazda.**

`mzd-kit` turns your Gen-1 Mazda Connect screen, Commander knob, steering buttons, speakers, and backup camera into a clean Linux platform — dual-booted alongside Stock with zero brick risk, and testable right on your laptop before you ever plug into your car. Write in Rust, C, C++, or any language you want with direct native 60 fps GPU access — no webviews, no framework lock-in, and nothing sitting between your code and the glass.

## Why mzd-kit?

- **Ground-up freedom, nothing in your way:** Your code owns the screen directly with native 60 fps GPU rendering in Rust, C, C++, or whatever language you prefer — zero webviews, zero UI framework lock-in, and zero compositor tax.
- **Keep your factory Mazda OS (zero brick risk):** Dual-boots alongside Stock without touching factory flash or resizing stock storage. Unplug the USB stick — or hold `Back + Nav` for 5 seconds — to return to factory Mazda Connect anytime.
- **Develop on your laptop, boot from USB:** Test knob turns, steering buttons, Reverse gear, and night dimming right on your Mac or Linux laptop with `mzd-vm` — no spare dashboard hardware or soldering needed. When it's ready, pack your app onto a regular USB stick in under a second.
- **Clean car APIs without hardware reverse-engineering:** `mzd-kit` handles Mazda's proprietary buses, Bose and standard amps, display dimming curves, and hardware watchdog — exposing clean knob, button, touch, volume, and backup camera APIs to your app.
- **Your backup camera always works:** Even if your app freezes or crashes mid-drive, `mzd-kit` takes over the screen the instant you shift into Reverse.

## Will It Work in My Car?

`mzd-kit` targets **Gen-1 Mazda Connect** head units (the 7" dash screen with the center-console Commander knob — *not* Gen-2 wide-screen 8.8"/10.25" models like the 2019+ Mazda3, CX-30, CX-50, 2021+ CX-5/CX-9, or 2024+ MX-5):

| Model | Model Years | Status |
| --- | --- | --- |
| **Mazda3** | 2014–2018 | **Verified on real hardware** *(2016 Mazda3 NA)* |
| **Mazda6** | 2016–2021 | Same Gen-1 head unit *(trim/firmware PRs welcome)* |
| **CX-3** | 2016–2021 | Same Gen-1 head unit |
| **CX-5** | 2016–2020 | Same Gen-1 head unit |
| **CX-9** | 2016–2020 | Same Gen-1 head unit |
| **MX-5 Miata** | 2016–2023 | Same Gen-1 head unit |
| **Mazda2 / Scion iA / Toyota Yaris iA** | 2016–2020 | Same Gen-1 head unit |

## What Can You Build?

- **A full daily-driver OS:** See **[Greenlight OS](https://github.com/aeharding/greenlight)** — a 60 fps pure-Rust infotainment OS with wireless CarPlay ([`cprxd`](https://github.com/aeharding/cprxd)), offline maps, and USB FLAC playback built on `mzd-kit`.
- **A custom track or OBD gauge cluster:** Live telemetry, lap timers, or engine diagnostics driven by the Commander knob.
- **A calm, distraction-free dash:** Minimalist night-friendly clock, audio, or music player with zero clutter.

## How It Works (5-Minute Quickstart)

### Start with an AI Agent *(Claude Code, Codex, Antigravity)*

> "Clone `aeharding/mzd-kit` and read `docs/BUILD_AN_OS.md`. Build me a minimalist dark-amber car OS in Rust for my Gen-1 Mazda with a large clock, Commander-knob volume & FM tuner, and automatic backup camera safety. Test it locally in `mzd-vm`, verify it passes `mzd-check`, and pack a Live-USB folder I can copy onto a FAT32 thumb drive."

### Or Run Manually from the CLI

1. **Test on your laptop (`mzd-vm`):** Boot a local virtual Mazda head unit with simulated Reverse gear, knob turns, volume, night dimming, and power cuts:
   ```bash
   cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
     'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'
   ```
2. **Pack onto a regular FAT32 USB stick (`mzd-pack`):** Bundle your app with a prebuilt `mzd-kit-base` image in under a second (zero kernel build):
   ```bash
   cargo run --release --bin mzd-pack -- pack \
     --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base.tar.zst --out dist/live-usb
   ```
3. **Plug into your Mazda & drive** — boots cleanly alongside Stock; unplug anytime to go back to 100% factory Mazda Connect.

## Two Ways to Run in Your Car

- **Live-USB ("Live CD") — zero install:** Boot your OS straight from a regular FAT32 USB stick without modifying anything inside the head unit. Unplug the USB stick anytime to go right back to Stock — ideal for trying things out or rapid iteration.
- **Dual-Boot with `mzd-boot` — instant daily driver:** One-time zero-brick install alongside Stock (zero SPI-NOR writes, factory Stock OS untouched) for an instant ~3 s cold boot with no USB stick required. Still supports ~12 s Live-USB overrides for testing new builds, `Back + Nav` Stock escape, and 1-tap bit-exact uninstall anytime.

## How the 3 Repos Fit Together

- **[`aeharding/mzd-kit`](https://github.com/aeharding/mzd-kit)** *(this repo)* — The Mazda Gen-1 platform (`boot/`, `bsp/`, `mzdd/`, `sdk/`): dual-boot, Linux BSP, hardware daemon, local virtual CMU (`mzd-vm`), and USB packer (`mzd-pack`).
- **[`aeharding/greenlight`](https://github.com/aeharding/greenlight)** — Flagship daily-driver infotainment OS built on `mzd-kit`.
- **[`aeharding/cprxd`](https://github.com/aeharding/cprxd)** — Standalone, head-unit-agnostic GPL-3.0 wireless CarPlay receiver (zero Mazda dependencies; optional sidecar layer for `mzd-kit` or any Linux car project).

## Developer & API Reference

- **[Build a Custom OS (`BUILD_AN_OS.md`)](docs/BUILD_AN_OS.md)** — Single entry point for humans & AI agents (starter template, capability map, `mzd-vm` → `mzd-check` → `mzd-pack` loop).
- **[Runtime Protocol & Binary C-ABI (`PROTOCOL_V1.md`)](docs/PROTOCOL_V1.md)** — Full `/run/mzd/*` sockets, `mzd.h` C11/C++17 header, `mzd-protocol` Rust crate, and `mzdctl` CLI.
- **[Mazda UX Invariants](docs/mazda-ux-invariants.md)** — Hardware-verified rules for Bose/TAU audio, Commander knob ergonomics, 7" sunlight legibility, and FMVSS 111 Reverse safety.
- **[North Star & Architecture](docs/NORTH_STAR.md)** · **[Safety & Zero-Brick Guarantees](boot/docs/safety-invariants.md)** · **Run safety gate:** `./scripts/check-safety-invariants.sh --strict` · **License:** [`GPL-3.0-or-later`](LICENSE) ([`NOTICE`](NOTICE)).
