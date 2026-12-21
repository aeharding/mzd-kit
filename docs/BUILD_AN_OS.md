# Build a Custom Mazda Connect Gen-1 OS on `mzd-kit`

Single entry point for humans and AI coding agents building a personalized, ground-up OS for **Gen-1 Mazda Connect** head units (`800×480 @ 60 Hz` 7″ LVDS, Vivante GC2000 GLES2) — dual-booted alongside Stock with zero brick risk, and testable locally on macOS or Linux without spare dashboard hardware.

---

## 1. Read These Core References First

1. **Onboarding, Zero-Brick Safety & `mzd-boot` Guide:** [`docs/ONBOARDING.md`](ONBOARDING.md), [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md), and [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — plain-English explanation of zero-brick safety, the 4 real-world stories (**Try** from USB → **Install** `~3.15 s` Two-Stage `p3` RO + `p4` single OS slot → **Hold `Back`** / 3-strike trial → `~10–25 s` atomic OS swap or 0-byte-diff **Restore Factory**), and exact car storage footprint.
2. **Plain-English Capability Catalog:** [`docs/CAPABILITIES.md`](CAPABILITIES.md) — what your OS and your Mazda can actually exchange (display, knobs, Bose EQ, radio, camera, telemetry, power, CarPlay), with honest verification tiers and known Gen-1 gaps.
3. **Exact Wire Contract:** [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) and [`sdk/include/mzd.h`](../sdk/include/mzd.h) — zero-JSON binary `/run/mzd/*` C-ABI served by the default optional `mzdd` daemon (no Guest sandbox — full Linux root freedom above the unbrickable boot/USB boundary; power users can also disable `mzdd` and drive hardware directly via the `libmzd` boundary over `mzd-hal-mazda-gen1` / `mzdd-core`).
4. **Hardware Stewardship & Footguns:** [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — protecting the soldered internal eMMC (use `tmpfs` + removable SD/USB!), the `410 ms` ACC-OFF rail drop, `1970-01-01` cold-boot clock / TLS traps, thermal / `1 GiB` RAM discipline, and owning explicit safety opt-outs.
5. **Non-Negotiable UX Laws:** [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Commander spatial grammar, Bose/TAU mute-latch, zero unsolicited Volume HUD popups, ISO 15008 `>= 22 px` sunlight legibility, GC2000 `60 fps` single-pass budget, and FMVSS 111 Reverse safety.
6. **Working Starter Template:** [`sdk/templates/hello-cmu/`](../sdk/templates/hello-cmu/) — minimal working Guest in Rust (`src/main.rs`) or C11 (`c/hello_cmu.c`) plus `mzd-guest.toml`.

---

## 2. Core Car Capability Map (Zero Guessing)

> Full domain-by-domain table with honest verification status and known gaps: [`docs/CAPABILITIES.md`](CAPABILITIES.md).

| Capability | How Your Guest Uses It | Key Contract / Safety Rule |
| --- | --- | --- |
| **Display & 60 fps GPU** | Use [`mzd-display`](../sdk/crates/mzd-display/README.md) (`Display::open()` for pure 2D CPU framebuffers; `GlDisplay::open()` for 60 fps GLES 2.0 + non-blocking VSync `begin_flip()`/`poll_flip()`), or open `$MZD_DRM_DEVICE` directly (`800×480 @ 60 Hz`) in any language | Auto-detects `$MZD_SIM_DISPLAY_SHM` in `mzd-vm` vs `$MZD_DRM_DEVICE` on real hardware (never hardcode `/dev/dri/card0`). Send `CmdGuestReady(caps)` (`0x0161`) after Frame 0 so `mzdd` writes `/run/mzd/healthy`. |
| **Input & State (`< 50 ns`)** | `mmap(RO)` `/run/mzd/state.shm` (`MZDS` seqlock) + connect to `/run/mzd/input.sock` (16 B binary) | Layer 1 consumes hardware volume/mute controls (`RotaryId::Volume`, `SwcVol*`, `SwcMute`) below the API and never emits them on `input.sock` — read volume/mute from `state.shm` + `EvtVolumeUi`. |
| **Backup Camera (FMVSS 111)** | **Default (`CAP_REVERSE_RENDER = 0`):** Zero camera code needed — on Gear-R, `mzdd` sends `EvtYieldDrmMaster` (`0x0012`); drop DRM master and reply `CmdDrmYielded` (`0x0117`) within `150 ms` so `mzdd` renders `/run/mzd/camera.shm` directly and hands control back on exit. | **Opt-out (`CAP_REVERSE_RENDER = 1`):** Render `/run/mzd/camera.sock` `RG16` DMABUFs via [`mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md) ([`PROTOCOL_V1 §7`](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock)). Opting out gives **actual full control with zero interference from `mzd-kit` — even if your app crashes**. |
| **Parked USB Prompt & Restore Factory** | **Default (`GUEST_CAP_BOOT_UI = 0`):** Zero update UI code needed — inserting a verified USB stick while parked (`speed == 0`, `ACC_ON`, non-Reverse) sends a **non-lethal** `EvtYieldDrmMaster(BootPrompt, 500 ms)` (never kills Guests that ignore it) and shows the 1-screen Commander-only `<Name> on USB` (`Cancel` · `Try` · `Install`) popup, preempted in `<= 15 ms` by Reverse, motion, `ACC_OFF`, or unplug. Choosing **`Install`** (or **`Restore Factory`** in Settings) reboots cleanly (`~2 s`) into standalone `mzd-boot`'s confirm screen (`Cancel` returns straight back to your default system). | **Opt-out (`GUEST_CAP_BOOT_UI = 1`):** Pass `MZD_GUEST_CAP_BOOT_UI` (`1 << 1`) in `CmdGuestReady` to receive verified `EvtUsbBundleReady` (`0x0015`) metadata (`name`, `version`, `can_install`) with zero DRM interference, and invoke `CmdUsbUpdate` (`0x0167`) / `CmdUninstall` (`0x0166`) directly ([`PROTOCOL_V1 §6.9`](PROTOCOL_V1.md#69-usb-os-bundle-prompt--boot-ui)). |
| **FM/AM Radio & Bose Audio** | [`PROTOCOL_V1 §6.5`](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) (kHz units, NA/EU/JP bounds, seek, Guest presets) & [`§6.6`](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) (volume `0..=63`, canonical EQ bounds, `CmdSetNightTrim` `-5..=+5`) | Music-only Mute never breaks an active Nav/Call latch. `EvtVolumeUi` (`0x0011`) sets `user_initiated == 1` for genuine user input vs `0` for silent amp boot bursts/echoes. Gate EQ controls via `HalHello::is_eq_live()` (or `verified_eq_mask` + `audio_eq`). |
| **Vehicle Settings, Eco & Maintenance** | [`PROTOCOL_V1 §6.7`](PROTOCOL_V1.md#67-vehicle-settings-schema-and-maintenance-reminders) (`VehicleSettingKey` `0..=31` + `HalHello::is_setting_live()`), [`§6.12`](PROTOCOL_V1.md#612-extended-energy-economy--maintenance-telemetry-0x001e-0x0021-0x0142) (opt-in `GUEST_CAP_EXTENDED_TELEMETRY`, `EnergyEconomyEvent` safe helpers `fuel_unit`/`cluster_avg_fuel_us_mpg_x10`/`cap_charge_bars`/`is_regen_active`, and `MaintenanceAction` typed constructors), plus plain atomic files (`tmp -> fsync -> rename`) in `$MZD_GUEST_DIR` (`/var/lib/mzd/guest/<id>/`) | Render only BCM settings where `HalHello::is_setting_live()` is `true` (`Verified` + `live_tx`). Use `MaintenanceAction` typed constructors (`clear_scheduled_maint()`=`0` vs `set_scheduled_maint_due()`=`1` vs `reset_avg_fuel()`=`1`, `set_scheduled_period_days()` never emits invalid `31`). On `EvtShutdownRequested` (`0x0008`), flush `$MZD_GUEST_DIR` and send `CmdPowerdownReady` (`0x0162`) within **`250 ms`** (`410 ms` ACC-OFF power cut). |
| **Time Sources & System Clock** | [`PROTOCOL_V1 §6.8`](PROTOCOL_V1.md#68-time-sources--plain-linux-system-clock) (`EvtTimeObservation` `0x0014` per-source UTC/monotonic observations + optional `mzd_protocol::time_helper` tracker) | Your OS runs with full Linux root freedom (no `[permissions]` wall or capability stripping) and can call `clock_settime(CLOCK_REALTIME)` / `/dev/rtc0` directly. Keep all safety/UI timers on `CLOCK_MONOTONIC`; watch `1970-01-01` TLS cert traps. |
| **Optional Wireless CarPlay (`cprxd`)** | [`PROTOCOL_V1 §8.1`](PROTOCOL_V1.md#81-wireless-carplay-sidecar-wire-recipe): declare `[[layers]]` (`id = "cprxd"`) in `mzd-guest.toml`, connect `/run/cprxd/{control,hid}.sock`, and bind zero-copy `/run/mzd/video.sock` textures with [`mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md) | `cprxd` stays quarantined outside `/run/mzd/`. Forward `radio_priority` via `CmdSetRadioCoex` (`0x0157`) so `mzdd` stays sole writer of `wl12xx/bt_coex_state`. |

---

## 3. Cross-Compiling for ARMv7 & Running Locally in `mzd-vm`

Target hardware is **32-bit ARMv7-A hard-float** (`i.MX6Q` Cortex-A9 / VFPv3-D16 / NEON) running **glibc `<= 2.34`**.

- **Why `rust:1-bullseye`?** macOS has no native `arm-linux-gnueabihf-gcc`, and Ubuntu 22.04+ / Debian 12+ ship glibc `2.35+` (which fails `mzd-check elf --max-glibc 2.34`). The official `rust:1-bullseye` image ships **Debian 11 (glibc 2.31)** and runs natively on both Apple Silicon (`aarch64`) and Linux (`x86_64`) with zero QEMU emulation.
- **Standalone Guest repos:** Install the three host tools once from crates.io (or from a local `mzd-kit` checkout):
  ```bash
  # From crates.io (pass --no-default-features to mzd-vm for headless CI/SSH with zero GUI deps)
  cargo install mzd-vm mzd-check mzd-pack
  # Or from a local mzd-kit checkout:
  for tool in mzd-vm mzd-check mzd-pack; do cargo install --path "sdk/crates/$tool"; done
  ```

```bash
# 1. Cross-compile your Guest for ARMv7 hard-float (glibc 2.31 <= 2.34 — copy-pasteable on macOS & modern Linux)
docker run --rm -v "$PWD:/work" -w /work \
  -e DEBIAN_FRONTEND=noninteractive \
  -e CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc \
  rust:1-bullseye sh -ec '
    apt-get update -qq &&
    apt-get install -y -qq --no-install-recommends gcc-arm-linux-gnueabihf libc6-dev-armhf-cross >/dev/null &&
    rustup target add armv7-unknown-linux-gnueabihf &&
    cargo build --release --target armv7-unknown-linux-gnueabihf
  '

# 2. Enforce dynamic ELF ABI (ARMv7-A hard-float, max GLIBC <= 2.34, zero libatomic, zero banned paths)
#    Pass --binary <PATH> OR set `[guest] binary = "target/armv7-unknown-linux-gnueabihf/release/<your-guest>"` in mzd-guest.toml
cargo run --release --bin mzd-check -- elf \
  target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34
cargo run --release --bin mzd-check -- package mzd-guest.toml \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34

# 3. Run & test locally on macOS or Linux inside mzd-vm (boots built-in PROTOCOL_V1 sim + sets $MZD_RUN_DIR & $MZD_SIM_DISPLAY_SHM)
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'

# 4. Launch the native graphical 800x480 simulator (Cocoa / Linux Wayland-only / Win32 — zero X11!)
#    Click/drag on the 800x480 canvas for touch, scroll Commander/Volume knobs, toggle Reverse/Night/ACC, press S for PNG!
cargo run --release --bin mzd-vm -- run --gui -- cargo run --bin hello-cmu

# 5. Headless AI / CI visual verification (zero display server required — works on macOS, Linux CI & SSH)
#    Use `wait-ready` in the script to synchronize on CmdGuestReady, and `--exit-after-script` so mzd-vm
#    captures `--screenshot-on-end` BEFORE stopping the Guest (use in-script `screenshot <PNG>` for mid-run frames!).
cargo run --release --bin mzd-vm -- run \
  --script my-scenario.txt --exit-after-script --screenshot-on-end out.png \
  -- cargo run --bin <your-guest>
# Or snapshot any running simulator session on demand (renders simulated Reverse camera test card during DRM failover!):
cargo run --release --bin mzd-vm -- screenshot --run-dir "$MZD_RUN_DIR" --out frame.png
```

**`mzd-vm --script` Scenario DSL Cheat-Sheet** (blank lines and `#` comments ignored):
- `wait-ready [timeout_ms]` — wait for Guest `CmdGuestReady` / `healthy` (default `10000` ms; prevents `cargo run` startup races)
- `dial <commander|volume> <delta>` · `button <nav|home|music|back|fav|select|up|down|left|right|mute|vol-up|vol-down> [down|up|tap]` · `touch <down|move|up|cancel> <x> <y> [slot]`
- `reverse <on|off> [gpio|vip|sim]` · `camera <unknown|no-signal|locked> [ntsc|pal]` · `night <on|off> [dimmer]`
- `tuner <fm|am> <freq_khz> [station]` · `vehicle <kph> <steer_deg> <park|reverse|neutral|drive|low> [brake_on|brake_off]` · `bose <on|off>` · `battery <mv>` · `acc <on|off> [off|acc|run|start]` · `door-wake` · `time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [off_min] [dst_min] [unc_ms]`
- `sleep <ms>` · `screenshot <FILE.png>` (captures the live `800×480` framebuffer at that exact step; combine with `--exit-after-script` to avoid hanging headless runs)

```text
# Example my-scenario.txt (run with: mzd-vm run --script my-scenario.txt --exit-after-script -- <guest>)
wait-ready 15000
tuner fm 97500 KEXP
dial volume 3
sleep 100
screenshot day-home.png
reverse on
sleep 100
screenshot reverse-failover.png
reverse off
```

> **Tip (faster repeat Docker builds):** Add `-v mzd-cargo-reg:/usr/local/cargo/registry -v mzd-cargo-git:/usr/local/cargo/git` to the `docker run` command above to cache downloaded crates across builds. On a Linux host that already has a glibc `<= 2.34` `arm-linux-gnueabihf-gcc`, you can run `CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc cargo build --release --target armv7-unknown-linux-gnueabihf` natively.

**How `mzd-check package` and `mzd-pack pack` locate your compiled Guest binary (explicit precedence):**
1. CLI `--binary <PATH>` (highest precedence; accepts any relative or out-of-tree path).
2. `[guest] binary = "target/armv7-unknown-linux-gnueabihf/release/<your-guest>"` in `mzd-guest.toml` (recommended for Cargo projects — zero manual copy/staging needed).
3. `<dir of mzd-guest.toml>/<rootfs>/<entrypoint>` when `[guest] rootfs` is set.
4. `<dir of mzd-guest.toml>/<entrypoint basename>` (flat pre-staged fallback).

If the binary is missing, both tools fail closed, list every exact path tried, and print the fix options.

> **Why `mzd-display`? (Optional — regular Linux DRM/KMS works too!)**
> On the car, display output is **plain Linux DRM/KMS + GBM/EGL/GLES2** — SDL2, Slint, raw `libdrm`, or any Linux graphics stack works directly with zero lock-in. [`mzd-display`](../sdk/crates/mzd-display/README.md) is just a **razor-thin optional convenience crate** (zero UI toolkit or scene graph, with raw `drm_fd()` / `egl_display()` / `gbm_device()` escape hatches) that saves ~400 lines of Mazda `card0`/`card1` DRM discovery, Reverse `drop_master()`/`reclaim_master()`, and `mzd-vm` laptop-simulator glue so one renderer runs identically on both your laptop and the car with zero X11 and zero build-time Mesa links:

- **`Display::open()`** (pure 2D CPU framebuffer, zero EGL/Mesa deps — disable the `gl` feature with `default-features = false`): `present_xrgb8888` / `present_rgba8888` plus `drop_master()` / `reclaim_master()` for `EvtYieldDrmMaster`.
- **`GlDisplay::open()`** (direct 60 fps OpenGL ES 2.0 / offscreen CGL & Linux surfaceless EGL): exposes `width()` / `height()`, configurable `GlConfig { depth_bits, stencil_bits }`, raw escape hatches (`drm_fd()`, `egl_display()`, `gbm_device()`, `get_proc_address()` for zero-copy `mzd-dmabuf-egl`), non-blocking VSync page-flip primitives (`begin_flip()` / `poll_flip()`), `swap_buffers()`, and `drop_master()` / `reclaim_master()`.

**Low-level simulator display framebuffer (`$MZD_SIM_DISPLAY_SHM`):** Inside `mzd-vm`, Guests also receive `$MZD_SIM_DISPLAY_SHM` pointing to a language-agnostic `800×480` 2-slot ping-pong shared-memory framebuffer (`DisplayShmHeader` / `struct mzd_display_shm_hdr`, supporting `XRGB8888` and `RGBA8888` — see [`PROTOCOL_V1 §7.4`](PROTOCOL_V1.md#74-simulator-only-display-shared-memory-mzd_sim_display_shm)). Non-Rust Guests (C11 `mzd_display_shm_present()`, C++, Zig) can write directly to it — see [`hello-cmu`](../sdk/templates/hello-cmu/) for working Rust and C11 examples. `$MZD_SIM_DISPLAY_SHM` is **never** created on real car hardware (`$MZD_DRM_DEVICE` is used there).

---

## 4. Packaging Loop (Live-USB & Dual-Boot)

Zero Linux kernel compiles required — download the latest prebuilt `mzd-kit-base-*.tar.zst` from [GitHub Releases](https://github.com/aeharding/mzd-kit/releases/latest) (and optional `cprxd-layer-*.tar.zst` from [`aeharding/cprxd` Releases](https://github.com/aeharding/cprxd/releases/latest)) and pack in under a second.

> **Versioning note ([`docs/VERSIONING.md`](VERSIONING.md)):** `mzd-kit.lock`'s `kit_version` tracks the **`mzd-kit-base` GitHub Release** (e.g. `0.2.0`), **not** the crates.io `mzd-protocol` crate version (`0.4.x`). Check [`docs/VERSIONING.md`](VERSIONING.md) for the exact `mzd-kit-base` ↔ SDK crate compatibility matrix (`mzd-pack` and `mzd-check` warn automatically on incompatible or drifted pairings).

```bash
# 1. (First time or when updating base/sidecars) Pin mzd-kit-base & optional layers in mzd-kit.lock
#    Use --profile fastboot-emmc-boot1 (default, matches GitHub Release tarballs for Live-USB & Two-Stage Install)
#    or --profile sd-only (for custom SD-only base builds).
cargo run --release --bin mzd-pack -- lock \
  --base mzd-kit-base-0.2.0.tar.zst --kit-version 0.2.0 --profile fastboot-emmc-boot1 --out mzd-kit.lock

# 2. Pack your ARMv7 Guest binary onto a FAT32 Live-USB / Two-Stage Install folder (< 1 s)
#    Omit --binary if `[guest] binary = "..."` is already set in mzd-guest.toml.
#    Optional: add `install_tips = [...]` (<= 8 lines x 72 ASCII chars) under [guest] in mzd-guest.toml
#    to emit `boot/install-tips.txt` shown strictly during full first-time installs.
cargo run --release --bin mzd-pack -- pack \
  --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base-0.2.0.tar.zst \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> \
  --format live-usb --out dist/live-usb

# 3. Verify the packed output before copying to your FAT32 thumb drive
cargo run --release --bin mzd-pack -- verify --dir dist/live-usb
```

- **Try from USB:** Copy `dist/live-usb/` onto a FAT32 thumb drive and plug into your Mazda — 0 bytes changed on Mazda's permanent factory bootloader chip, factory **Mazda Connect**, or internal eMMC; unplug anytime to return to **Mazda Connect** (see [`docs/ONBOARDING.md`](ONBOARDING.md) for the one-time reversible bootstrap hook and `--uninstall-mode` 0-byte-diff removal).
- **Install (`~3.15 s` Two-Stage daily driver):** Tiny bare-metal Stage 1 `mzd-boot` (`~77 KiB`, `MZB1 v2`, `mzb_w = 0` steady-state) lives alone in unused `/dev/ffx00` tail flash, kernel-RO Stage 2 + your car's Stock backups live in `16 MiB` `mmcblk0p3`, and your single installed OS lives in `p4:/mzd-boot/os/` (mounted `ro` at runtime with Mesa `24.0.9` tmpfs shader cache — **`0` eMMC shader writes on Boot #2+**). First-time install passes all 4 upfront read-only Storage Guards (`>= 11.0 V`) and creates `p3`/`p4` once (measured **`5m 44s`** / `343.70 s` on NA `877 MiB` `p1`; EU `~15–18 min`); subsequent updates take **`~10–25 s`** via atomic `os.next → os` swap with `0` Mazda `p1` / NAND writes, 3-strike trial fallback to Stage 2 / Stock, **Hold `Back`** Commander-only recovery, physical `★` default toggle, hard USB-removal gate on `ActionComplete`, and 0-byte-diff **Restore Factory** (`5m 39s` NA, `BONE_STOCK_FLASH_EXACT_MATCH=3/3`) using any ordinary `>= 3 GB` USB/SD ([`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md), [`docs/ONBOARDING.md`](ONBOARDING.md#story-4-switch-or-sell-the-car-0-byte-diff-restore-factory)).

### Regional `mmcblk0p4` Space Budget (Design for `<= 192 MiB`)

Installed OSes share the internal `3.75 GiB` eMMC with regional Mazda Connect voice packs (`p1`), untouched factory car settings (`p2`), and `16 MiB` kernel-RO Stage 2 (`p3`). Size your OS rootfs for worldwide compatibility so both live `os/` and atomic-update staging `os.next/` fit cleanly on EU units:

| Region | `mmcblk0p3` (Stage 2 RO) | `mmcblk0p4` Total | Max OS Size *(keeps `os/` + `os.next/` headroom)* | `persist/` Quota | Stock `p1` Free Kept |
| --- | ---: | ---: | ---: | ---: | ---: |
| **NA** *(North America)* | `16 MiB` | `1,968 MiB` | `792 MiB` | `256 MiB` | `+317 MiB` |
| **4A ADR** *(Australia / RoW)* | `16 MiB` | `812 MiB` | `302 MiB` | `151 MiB` | `+373 MiB` |
| **EU** *(Europe)* | `16 MiB` | `512 MiB` | **`192 MiB`** | `89 MiB` | `+214 MiB` |

- **Stay `<= 192 MiB`** so your OS installs and atomically updates cleanly on EU, 4A ADR, and NA cars alike.
- **Keep logs, offline maps, media caches, and databases on a removable SD card or USB drive** — `p4:/mzd-boot/os/rootfs` mounts **`ro` during driving** and `p1`/`p2`/`p3` are kernel-locked RO forever (see [`docs/HARDWARE_GUIDANCE.md §1`](HARDWARE_GUIDANCE.md#1-protect-the-soldered-internal-emmc-use-ram--removable-sdusb)).

---

## 5. Flight Recorder & Debugging on Real Hardware

Drop an empty `MZD_DRIVE_DIAG` file on your FAT32 Live-USB / `CMUBOOT` thumb drive to arm the zero-secret USB Flight Recorder (`drive-diag.sh`):

- **Automatic Guest stdout/stderr:** Your Guest's stdout/stderr is supervised and saved as `logs/mzd-guest.log` (alongside `mzdd.log`, `cprxd.log`, `v4l2_cam.log`, `vpu-daemon.log`, and `dmesg.txt`).
- **Custom structured Guest logs:** Write `.log`, `.jsonl`, or `.txt` files into `$MZD_GUEST_LOG_DIR` (`/tmp/mzd-guest-logs`, up to 16 regular non-symlink files, 4 MiB each) — `drive-diag.sh` sweeps them into `logs/guest/`.
- **Hardware / Reverse / VIP trace:** `mzdd`'s 64 KiB flight recorder is dumped via `mzdctl diag` into `logs/mzdd-flight-recorder.txt` on every flush (startup, Reverse edge, crash, periodic, and shutdown).
- **Pull-USB-and-debug:** Unplug the thumb drive after any drive and hand `mzd-drive-logs/latest/` (or `mzd-drive-logs/boot-<NNN>/`) straight to an AI coding agent — zero SSH or serial cable required.

---

## 6. Non-Negotiable Safety & Hardware Stewardship

- **Unbrickable at the boot/USB boundary; full Linux root freedom above it:** Mazda's permanent factory bootloader chip (technical ref: SPI-NOR `mtd*`, `ecspi1`), OCOTP eFuses, and factory car settings (`mmcblk0p2`) stay permanently off-limits at the boot/kernel boundary (see [`AGENTS.md`](../AGENTS.md) and [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md)). Everywhere above that boundary, you own the Linux machine — full root, no Guest sandbox, optional `mzdd`, and a clean `libmzd` boundary (`mzd-hal-mazda-gen1` / `mzdd-core`) if you disable `mzdd` to drive hardware directly.
- **Don't thrash the soldered internal eMMC:** Keep `$MZD_GUEST_DIR` strictly for tiny, infrequent settings; put ephemeral scratch/caches in `tmpfs` (RAM) and frequent writes or bulk data (logs, flight recorders, SQLite, maps, media caches) on a removable **SD card or USB drive** — see [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for all hardware footguns `mzd-kit` leaves to your OS.
- **Always pass the safety gate** before shipping or merging changes: `./scripts/check-safety-invariants.sh --strict`.
- **Own any safety opt-out you enable:** With default `mzdd`, a blank OS gets automatic Reverse camera takeover, parked USB OS popup (`GUEST_CAP_BOOT_UI = 0`), day/night brightness, watchdog keepalive, and clean ACC-OFF shutdown out of the box (and `mzd-boot` provides universal **Hold `Back` while booting** recovery + 3× crash auto-recovery below the OS). If you opt out (`CAP_REVERSE_RENDER = 1`, `GUEST_CAP_BOOT_UI = 1`) or disable `mzdd`, `mzd-kit` gets completely out of your way — even if your app crashes — so your OS owns Reverse presentation, watchdogs, and crash recovery (see [`docs/HARDWARE_GUIDANCE.md §4`](HARDWARE_GUIDANCE.md#4-owning-explicit-safety-opt-outs-cap_reverse_render--1-guest_cap_boot_ui--1-brightness--disabling-mzdd)).
