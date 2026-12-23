# Build a Custom Mazda Connect Gen-1 OS on `mzd-kit`

Single entry point for humans and AI coding agents building a personalized, ground-up OS for **Gen-1 Mazda Connect** head units (`800×480 @ 60 Hz` 7″ LVDS, Vivante GC2000 GLES2) — dual-booted alongside Stock with zero brick risk, and testable locally on macOS or Linux without spare dashboard hardware.

---

## 1. Read These Core References First

1. **Onboarding, Zero-Brick Safety & `mzd-boot` Guide:** [`docs/ONBOARDING.md`](ONBOARDING.md), [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md), and [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — plain-English explanation of zero-brick safety, the 4 real-world stories (**Try** from USB → **Install** `~3.15 s` Two-Stage `p3` RO + `p4` single OS slot → **Hold `Back`** / 3-strike trial → `~10–25 s` atomic OS swap or 0-byte-diff **Restore Factory**), and exact car storage footprint.
2. **Plain-English Capability Catalog:** [`docs/CAPABILITIES.md`](CAPABILITIES.md) — what your OS and your Mazda can actually exchange (display, knobs, Bose EQ, radio, camera, telemetry, power, CarPlay), with honest verification tiers and known Gen-1 gaps.
3. **Exact Wire Contract & Compiler-Synced Rust SDK Reference:** [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md), [`docs/RUST_SDK.md`](RUST_SDK.md) (every public `mzd-protocol`, `mzd-display`, and `mzd-dmabuf-egl` type/method mechanically synced from source + cookbook), and [`sdk/include/mzd.h`](../sdk/include/mzd.h) — zero-JSON binary `/run/mzd/*` C-ABI served by the default optional `mzdd` daemon (no Guest sandbox — full Linux root freedom above the unbrickable boot/USB boundary; power users can also disable `mzdd` and drive hardware directly via the `libmzd` boundary over `mzd-hal-mazda-gen1` / `mzdd-core`).
4. **Hardware Stewardship & Footguns:** [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — protecting the soldered internal eMMC (use `tmpfs` + removable SD/USB!), the `410 ms` ACC-OFF rail drop, `1970-01-01` cold-boot clock / TLS traps, thermal / `1 GiB` RAM discipline, and owning explicit safety opt-outs.
5. **Non-Negotiable UX Laws:** [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Commander spatial grammar, Bose/TAU mute-latch, zero unsolicited Volume HUD popups, ISO 15008 `>= 22 px` sunlight legibility, GC2000 `60 fps` single-pass budget, and FMVSS 111 Reverse safety.
6. **Working Starter Templates:**
   - **Pure 2D CPU + C11:** [`sdk/templates/hello-cmu/`](../sdk/templates/hello-cmu/) — concise `src/main.rs` runtime loop + `src/ui.rs` 3-page showcase UI (`Display::open()`, `CooperativeDrmYield`, `StateShmReader`, `InputClient`, `HalClient`) and C11 (`c/hello_cmu.c`).
   - **60 fps GLES2 + Zero-Copy DMABUF:** [`sdk/templates/hello-gles2/`](../sdk/templates/hello-gles2/) — minimal cross-platform (`macOS CGL` + `GC2000 GLES2`) `GlDisplay::open()` starter with `#ifdef GL_ES` shaders, `CooperativeDrmYield`, and `#[cfg(target_os = "linux")]` `/run/mzd/video.sock` `mzd-dmabuf-egl` binding.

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
| **Vehicle Settings, Telemetry, Eco & Maintenance** | [`PROTOCOL_V1 §6.7`](PROTOCOL_V1.md#67-vehicle-settings-schema-and-maintenance-reminders) (`VehicleSettingKey` `0..=31` + `HalHello::is_setting_live()`), [`§6.12`](PROTOCOL_V1.md#612-extended-energy-economy--maintenance-telemetry-0x001e-0x0021-0x0142), [`§6.13`](PROTOCOL_V1.md#613-extended-keyless-body-lighting--safetyadas-telemetry-0x00190x001b), & [`§6.14`](PROTOCOL_V1.md#614-extended-vehicle-capabilities-parking-sensors--dynamics-0x0018-0x001c-0x001d) (opt-in `GUEST_CAP_EXTENDED_TELEMETRY`: `EvtVehicleCapabilities`, `EvtKeylessAndDriver`, `EvtBodyLightingWipers`, `EvtSafetyAndAdas`, `EvtParkingSensors`, `EvtVehicleDynamics`, `EvtEnergyEconomy`, `EvtMaintenance`, `EvtVehicleClock`, plus `MaintenanceAction` typed constructors), and plain atomic files (`tmp -> fsync -> rename`) in `$MZD_GUEST_DIR` (`/var/lib/mzd/guest/<id>/`) | Render only BCM settings where `HalHello::is_setting_live()` is `true` (`Verified` + `live_tx`). Use `MaintenanceAction` typed constructors (`clear_scheduled_maint()`=`0` vs `set_scheduled_maint_due()`=`1` vs `reset_avg_fuel()`=`1`, `set_scheduled_period_days()` never emits invalid `31`). On `EvtShutdownRequested` (`0x0008`), flush `$MZD_GUEST_DIR` and send `CmdPowerdownReady` (`0x0162`) within **`250 ms`** (`410 ms` ACC-OFF power cut). |
| **Time Sources & System Clock** | [`PROTOCOL_V1 §6.8`](PROTOCOL_V1.md#68-time-sources--plain-linux-system-clock) (`EvtTimeObservation` `0x0014` per-source UTC/monotonic observations, opt-in `EvtVehicleClock` `0x0025` continuous `GlobalRealTime` decisecond counter, + optional `mzd_protocol::time_helper::{TimePolicyTracker, GlobalRealTimeAnchor}`) | Your OS runs with full Linux root freedom (no `[permissions]` wall or capability stripping) and can call `clock_settime(CLOCK_REALTIME)` / `/dev/rtc0` directly. Keep all safety/UI timers on `CLOCK_MONOTONIC`; persist a `GlobalRealTimeAnchor` in `$MZD_GUEST_DIR` to survive `1970-01-01` cold boots with no RTC/GNSS/phone. |
| **Optional Wireless CarPlay (`cprxd`)** | [`PROTOCOL_V1 §8.1`](PROTOCOL_V1.md#81-mzd-kit--cprxd-integration-seam) & [`aeharding/cprxd/docs/IPC_V1.md`](https://github.com/aeharding/cprxd/blob/main/docs/IPC_V1.md): declare `[[layers]]` (`id = "cprxd"`) in `mzd-guest.toml`, connect `/run/cprxd/{control,hid}.sock`, and bind zero-copy `/run/mzd/video.sock` textures with [`mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md) (see [`hello-gles2`](../sdk/templates/hello-gles2/)) | `cprxd` stays quarantined outside `/run/mzd/`. Forward `radio_priority` via `CmdSetRadioCoex` (`0x0157`) so `mzdd` stays sole writer of `wl12xx/bt_coex_state`. |

---

## 3. Cross-Compiling for ARMv7 & Running Locally in `mzd-vm`

Target hardware is **32-bit ARMv7-A hard-float** (`i.MX6Q` Cortex-A9 / VFPv3-D16 / NEON) running **glibc `<= 2.34`**.

- **Prerequisites:**
  - **Rust toolchain:** Guest SDK crates (`mzd-protocol`, `mzd-display`, `mzd-dmabuf-egl`) target **MSRV 1.75**; the host CLI tools (`mzd-vm`, `mzd-check`, `mzd-pack`) require **Rust >= 1.88** on your dev machine.
  - **`zstd` CLI on your host** (invoked by `mzd-pack` when unpacking `mzd-kit-base-*.tar.zst` and compressing overlays): `brew install zstd` (macOS) or `sudo apt install zstd` (Debian/Ubuntu).
  - **Docker** (on macOS or Linux distros newer than Debian 11) for zero-QEMU `rust:1-bullseye` ARMv7 cross-compilation (Debian 11 ships glibc `2.31 <= 2.34`; Ubuntu 22.04+ / Debian 12+ ship glibc `2.35+`, which fails `mzd-check elf --max-glibc 2.34`).

### 3.1 Install Host Tools & Wire a Standalone Guest `Cargo.toml`

Install the three host CLI tools straight from crates.io (zero repo clone required):

```bash
# Install the three host CLI tools from crates.io:
# (Pass --no-default-features to mzd-vm for fast headless CI/SSH builds with zero GUI deps!)
cargo install mzd-vm mzd-check mzd-pack
```

Example standalone `my-car-os/Cargo.toml` (pick `mzd-display` `default-features = false` for pure 2D CPU rendering, or keep default `gl` + Linux-gated `mzd-dmabuf-egl` for 60 fps GLES2):

```toml
[package]
name = "my-car-os"
version = "0.1.0"
edition = "2021"

[dependencies]
libc = "0.2"
mzd-protocol = "0.4"
mzd-display = "0.4" # add default-features = false for pure 2D

[target.'cfg(target_os = "linux")'.dependencies]
mzd-dmabuf-egl = "0.4" # optional: zero-copy video.sock / camera.sock
```

> **Tip (testing unreleased `mzd-kit` changes or working inside a checkout):** Clone `mzd-kit` beside your Guest repo, install via `for c in mzd-vm mzd-check mzd-pack; do cargo install --path "mzd-kit/sdk/crates/$c"; done` (or `cargo run --release --bin mzd-vm --`), and swap the crates.io versions above for `path = "../mzd-kit/sdk/crates/..."`. For exact Rust API signatures and cookbook patterns (`CooperativeDrmYield`, `TimePolicyTracker`, `#ifdef GL_ES`, `EnergyEconomyEvent` / `MaintenanceEvent` helpers), see [`docs/RUST_SDK.md`](RUST_SDK.md).

### 3.2 Cross-Compile, Verify with `mzd-check`, and Simulate in `mzd-vm`

```bash
# 1. Cross-compile your Guest for ARMv7 hard-float (glibc 2.31 <= 2.34 — copy-pasteable on macOS & modern Linux)
#    (If using local `path = "../mzd-kit/..."` deps, mount `-v "$PWD/..:/work" -w "/work/$(basename "$PWD")"` instead.)
docker run --rm -v "$PWD:/work" -w /work \
  -e DEBIAN_FRONTEND=noninteractive \
  -e CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc \
  rust:1-bullseye sh -ec '
    apt-get -o Acquire::Retries=5 -o Acquire::http::Timeout=30 update -qq &&
    apt-get -o Acquire::Retries=5 -o Acquire::http::Timeout=30 install -y -qq --no-install-recommends \
      gcc-arm-linux-gnueabihf libc6-dev-armhf-cross >/dev/null &&
    rustup target add armv7-unknown-linux-gnueabihf &&
    cargo build --release --target armv7-unknown-linux-gnueabihf
  '

# 2. Enforce static ABI, GLSL ES 1.00, manifest & package conformance (all 5 mzd-check subcommands):
mzd-check elf target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34
mzd-check glsl src/main.rs                                   # optional: check inline/file GLSL ES 1.00 for GC2000
mzd-check manifest mzd-guest.toml                            # validate manifest schema alone
mzd-check package mzd-guest.toml --lock mzd-kit.lock \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34

# 3. Run & test locally on macOS or Linux inside mzd-vm (boots built-in PROTOCOL_V1 sim + sets $MZD_RUN_DIR & $MZD_SIM_DISPLAY_SHM)
mzd-vm run -- /bin/sh -c 'mzd-check live --test-sim-interlocks'

# 4. Launch the native graphical 800x480 simulator (Cocoa / Linux Wayland-only / Win32 — zero X11!)
#    Click/drag on the 800x480 canvas for touch, scroll Commander/Volume knobs, toggle Reverse/Night/ACC, press S for PNG!
#    Pass `--bose off` to start in Standard non-Bose amp trim (default is `--bose on`).
#    Pass `--data-dir <DIR>` to persist `$MZD_GUEST_DIR` across runs (otherwise defaults to `<run-dir>/guest-data`).
mzd-vm run --gui -- cargo run --bin <your-guest>
mzd-vm run --gui --data-dir ./tmp-guest-data -- cargo run --bin <your-guest>

# 5. Headless AI / CI visual verification (zero display server required — works on macOS, Linux CI & SSH)
#    Use `wait-ready` in the script to synchronize on CmdGuestReady, and `--exit-after-script` so mzd-vm
#    captures `--screenshot-on-end` BEFORE stopping the Guest (use in-script `screenshot <PNG>` for mid-run frames!).
#    On exit 0, headless `--script --exit-after-script` prints a single machine-parseable stdout summary:
#      MZD_VM_OK: ready_ms=<ms_or_none> script_steps=<n> screenshots=<n>
mzd-vm run --script my-scenario.txt --exit-after-script --screenshot-on-end out.png \
  -- cargo run --bin <your-guest>
# Or snapshot any running simulator session on demand (renders simulated Reverse camera test card during DRM failover!):
mzd-vm screenshot --run-dir "$MZD_RUN_DIR" --out frame.png

# 6. Optional local Wireless CarPlay testing alongside mzd-vm (zero Rust builds of cprxd required):
#    Download prebuilt `cprxd-sim-macos-arm64` or `cprxd-sim-linux-x86_64` from
#    https://github.com/aeharding/cprxd/releases/latest (v0.4.1+) and launch it in its own
#    quarantined `--run-dir` (separate from `$MZD_RUN_DIR`), then point your Guest's CarPlay
#    IPC client at `/tmp/cprxd-sim/{control,hid}.sock` (optionally pass `--vpu-sock <path>`
#    if testing a custom H.264 video sink; `mzd-vm` does not host `vpu-stream.sock`):
./cprxd-sim-macos-arm64 --sim --run-dir /tmp/cprxd-sim --sim-auto-attach
```

#### `mzd-check elf` Enforced Rules

<!-- generated:mzd-check-elf-rules:start -->
| Rule | Enforced Requirement | Common Pitfall |
| --- | --- | --- |
| **ELF class & endianness** | `ELFCLASS32` + `ELFDATA2LSB` + `EM_ARM` (`40`), ARM `EABI5` (`0x05000000`), hard-float `EF_ARM_ABI_FLOAT_HARD` (`0x00000400`). | Passing a host x86_64/aarch64 binary or `arm-linux-gnueabi` soft-float binary instead of `armv7-unknown-linux-gnueabihf`. |
| **ARM EABI attributes** | `Tag_CPU_arch >= 10` (ARMv7), `Tag_CPU_name` ARMv7-A / Cortex-A9, `Tag_FP_arch` in `3..=8` (VFPv3/VFPv3-D16), `Tag_ABI_VFP_args == 1`. | Compiling with ARMv6/softfp flags or incompatible FPU targets instead of `armv7-unknown-linux-gnueabihf`. |
| **GLIBC symbol ceiling** | All `SHT_GNU_VERNEED` `GLIBC_*` entries must be `<= GLIBC_2.34` (default; overridable via `--max-glibc`). | Building on Debian Bookworm/Ubuntu 24.04 (`GLIBC_2.38+`) instead of `rust:1-bullseye` (GLIBC 2.31), or calling `f32::hypot` / `f64::hypot` on newer glibc (`hypotf@GLIBC_2.35`). |
| **Zero 64-bit `libatomic`** | Zero `DT_NEEDED` `libatomic.so*` and zero undefined `__atomic_*_8` symbols in `.dynsym`/`.symtab`. | Using `AtomicU64` / `AtomicI64` directly on 32-bit ARMv7 (use `AtomicU32` or a 32-bit seqlock instead). |
| **Zero X11 / XCB linkage** | Zero `DT_NEEDED` matching `libX11*`, `libxcb*`, `libXext*`, `libXcursor*`, `libXi*`, `libXrandr*`, `libXfixes*`, `libXrender*`, `libXau*`, `libXdmcp*`, `libXinerama*`, `libXxf86vm*`, `libXcomposite*`, or `libXdamage*`. | Pulling a desktop GUI toolkit (`winit`, `sdl2`, `egui` default features) without disabling X11 backends; render via `mzd-display` DRM/GBM/GLES2 instead. |
| **Banned raw hardware paths** | Layer-2 Guests must not embed raw `/dev/spidev*`, `/dev/mtd*`, `/dev/mmcblk*`, `/dev/ffx00`, `/dev/mem`, or hardcoded `/dev/dri/card0` literals (`--layer1` still forbids SPI-NOR bus 0 and `/dev/dri/card0`). | Hardcoding `/dev/dri/card0` (on i.MX6Q `etnaviv` probes `card0` and `imx-drm` binds `card1` — always use `mzd-display` or `$MZD_DRM_DEVICE`) or touching raw car buses instead of `/run/mzd/*`. |
<!-- generated:mzd-check-elf-rules:end -->

#### `mzd-vm --script` Scenario DSL Reference

Blank lines and `#` comments are ignored. Every command below is generated directly from `mzd_vm::inject::SCRIPT_COMMANDS` and drift-checked by `cargo xtask docs --check`:

<!-- generated:mzd-vm-script-dsl:start -->
| Command | Syntax | Summary |
| --- | --- | --- |
| `wait-ready` | `wait-ready [timeout_ms]` | Wait for Guest CmdGuestReady / healthy (default 10000 ms) |
| `reverse` | `reverse <on\|off> [gpio\|vip\|sim\|both]` | Toggle FMVSS 111 Reverse signal & trigger DRM failover |
| `acc` | `acc <on\|off> [off\|acc\|run\|on\|start]` | Set ACC power rail and ignition state (ACC off triggers EvtShutdownRequested) |
| `door-wake` | `door-wake` | Emit Door-Open Stealth Pre-Wake (EvtDoorUnlockWake) |
| `battery` | `battery <millivolts>` | Inject 12 V automotive battery voltage (0..=20000 mV) |
| `vehicle` | `vehicle <kph> <steer_deg> <park\|reverse\|neutral\|drive\|low> [brake_on\|brake_off]` | Inject vehicle speed, steering angle, gear, and parking brake |
| `powertrain` | `powertrain [--rpm N] [--speed KPH] [--pedal N] [--coolant C] [--baro KPA] [--odo KM] [--ambient C] [--batt-mv MV] [--fuel N] [--torque N] [--epas N] [--reset]` | Merge (or --reset) EvtPowertrain fields (RPM, PCM speed, temps, odometer) |
| `night` | `night <on\|off> [dimmer_0_100]` | Set CAN illumination night mode and dimmer level (0..=100) |
| `dial` | `dial <commander\|volume> <delta>` | Rotate Commander or Volume dial by signed detent delta |
| `button` | `button <key> [down\|up\|tap]` | Press/release/tap a CarKey (nav\|home\|music\|back\|fav\|select\|up\|down\|left\|right\|swc-vol-up\|swc-vol-down\|swc-mute\|swc-next\|swc-prev\|swc-voice\|swc-answer\|swc-hangup) |
| `touch` | `touch <down\|move\|up\|cancel> <x> <y> [slot]` | Inject 800x480 touchscreen event (slot 0..=3) |
| `bose` | `bose <on\|off>` | Switch Bose vs Standard amp profile (re-broadcasts HalHello + EvtAudio) |
| `camera` | `camera <unknown\|no-signal\|locked> [ntsc\|pal]` | Set backup camera decoder lock state & video standard |
| `tuner` | `tuner <fm\|am> <freq_khz> [station]` | Inject FM/AM tuner frequency and optional RDS PS station name |
| `time` | `time <gnss\|rtc\|vehicle-bus\|sim> <utc_ms\|invalid> [utc_off_min] [dst_min] [unc_ms]` | Inject a normalized EvtTimeObservation sample |
| `vehicle-clock` | `vehicle-clock [--grt-ds N] [--ig-timer N] [--power-mode N] [--mono-ms N] [--reset]` | Merge (or --reset) BCM GlobalRealTime / IG-on timer EvtVehicleClock (0x0025) fields |
| `eco` | `eco [--bars 0..6] [--regen-bar 0..10] [--cap-to-elec on\|off] [--avg-fuel RAW] [--dist-unit km\|mi\|1\|2] [--fuel-unit l100km\|kml\|1\|2] [--soc 0..100] [--regen-ctl 0..2] [--regen-w W] [--load-w W] [--regen-type N] [--fuel-type N] [--ctl-start\|--dir-rly\|--forced-term\|--rstrt-swtch\|--capa-dchrg on\|off] [--out-u N] [--over-u N] [--reset]` | Merge (or --reset) i-ELOOP / Fuel Economy / DC-DC EvtEnergyEconomy fields |
| `maintenance` | `maintenance [--oil-life 0..100\|sna] [--oil-warn on\|off] [--oil-active on\|off] [--oil-reset-echo on\|off] [--oil-level N] [--oil-level-warn on\|off] [--wrench on\|off] [--fuel-type N] [--ols-variant N] [--reset]` | Merge (or --reset) oil-life & wrench EvtMaintenance fields |
| `keyless` | `keyless [--driver 0..5\|unknown] [--tx-no N] [--door-lock N] [--key-green\|--key-batt-low\|--key-not-found on\|off] [--reset]` | Merge per VIP source group (0x0105 / 0x0176; or --reset) EvtKeylessAndDriver fields — pass co-grouped flags in one command |
| `body` | `body [--door-drv\|--door-psngr\|--door-rl\|--door-rr\|--turn-left\|--turn-right\|--hazard\|--high-beam\|--front-fog\|--rear-fog\|--park-lamps\|--brake-lamp\|--rear-wiper on\|off] [--headlight-mode N] [--front-wiper N] [--washer-fluid N] [--brake-fluid N] [--oil-press-warn N] [--reset]` | Merge per VIP source group (0x0122 doors / 0x0101 lights+wipers / 0x0120 stop+hazard / 0x0162 FBCM; or --reset) EvtBodyLightingWipers fields — pass co-grouped flags in one command |
| `safety` | `safety [--belt-drv\|--belt-psngr\|--airbag-warn\|--bsm-off\|--rcta-off\|--tpms-buzz on\|off] [--bsm-left N] [--bsm-right N] [--bsm-status N] [--rcta-status N] [--tpms-lamp N] [--tpms-disp N] [--reset]` | Merge per VIP source group (0x010D RCM / 0x0110 BSM+RCTA / 0x0120 TPMS; or --reset) EvtSafetyAndAdas fields — pass co-grouped flags in one command |
| `capabilities` | `capabilities [--bose\|--bsm\|--ieloop\|--bisg\|--hud-active\|--psm\|--mrcc\|--fsc-lka\|--auto-light-off\|--carplay-oem\|--aa-oem\|--top-view\|--rear-wide\|--driver-id-ui\|--lhd on\|off] [--hud-type N] [--tire-mm N] [--brand N] [--vehicle-type N] [--body-style N] [--fuel-cap N] [--gearbox N] [--dest N] [--drive N] [--reset]` | Merge per GCC/HEC block (0x0123 / 0x0134 / 0x0101; or --reset) EvtVehicleCapabilities (0x0018) fields |
| `parking` | `parking [--active\|--error\|--disp-req on\|off] [--sys-var N] [--zones FL,FC,FR,RL,RC,RR] [--cam-view N] [--view-sys N] [--reset]` | Merge per source group (0x0114 sonar / 0x0102 view; or --reset) EvtParkingSensors (0x001C) fields |
| `dynamics` | `dynamics [--yaw DEG_S] [--long-accel M_S2] [--lat-accel M_S2] [--brake-kpa KPA] [--reset]` | Merge calibrated IMU/brake EvtVehicleDynamics (0x001D) sensors (or --reset) |
| `hud-status` | `hud-status [--equipped on\|off] [--active on\|off] [--type none\|mono\|color\|j78\|0..3] [--owner none\|native\|carplay\|guest\|0..2] [--tsr-mode N] [--tsr-status N] [--reset]` | Merge (or --reset) Active Driving Display & TSR EvtHudStatus (0x0020) fields |
| `warnings` | `warnings [--mil\|--glowplug\|--battery\|--fuel-cap\|--oil-pressure\|--fuel-filter\|--oil-dtr\|--dpf\|--sediment\|--oil-level\|--etc\|--after-run-cool\|--global-config\|--oil-psol\|--brake-sw\|--bms\|--regen-brk\|--coolant-high\|--freeze\|--low-fuel\|--tpms\|--awd\|--epb-red\|--epb-fault\|--bonnet\|--evp\|--runflat\|--oil-level-pt\|--over-rev on\|off] [--coolant-raw N] [--tpms-raw N] [--epb-raw N] [--clear] [--reset]` | Merge per VIP source (0x0157 / 0x0106 / 0x0143 / 0x0102 / 0x0158; or --clear / --reset) EvtVehicleWarnings (0x0022) telltales |
| `bt-ssp` | `bt-ssp <clear \| <address> <passkey> [name...]>` | Emit EvtBtSspRequest pairing prompt or clear with EvtBtSspCleared |
| `bt-device` | `bt-device <clear \| <address> <name...> [connected\|connecting\|paired]>` | Replace simulated Bluetooth paired-device list (supports multi-word/quoted names) and emit EvtBluetooth |
| `usb-bundle` | `usb-bundle <insert [name] [--version V] [--dir PATH] [--sha256 HEX] [--no-install] \| remove>` | Simulate inserting or removing a verified USB OS bundle |
| `screenshot` | `screenshot <FILE.png>` | Capture current 800x480 framebuffer (display.shm / camera.shm) to PNG |
| `sleep` | `sleep <ms>` | Pause script execution for <ms> milliseconds |
<!-- generated:mzd-vm-script-dsl:end -->

```text
# Example my-scenario.txt (run with: mzd-vm run --script my-scenario.txt --exit-after-script -- <guest>)
wait-ready 15000
tuner fm 97500 KEXP
powertrain --rpm 2400 --speed 64.5 --coolant 88 --fuel 72
eco --bars 5 --regen-w 1250 --avg-fuel 680 --ctl-start on --over-u 31
maintenance --oil-life 80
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
- **`GlDisplay::open()`** (direct 60 fps OpenGL ES 2.0 / offscreen CGL & Linux surfaceless EGL): exposes `width()` / `height()`, configurable `GlConfig { depth_bits, stencil_bits }`, raw escape hatches (`drm_fd()`, `egl_display()`, `gbm_device()`, `get_proc_address()` for zero-copy `mzd-dmabuf-egl`), non-blocking VSync page-flip primitives (`begin_flip()` / `poll_flip()`), `swap_buffers()`, and `drop_master()` / `reclaim_master()`. See [`sdk/templates/hello-gles2/`](../sdk/templates/hello-gles2/) for a complete starter.
- **`CooperativeDrmYield`** (implemented for both `Display` and `GlDisplay` via `DrmMasterControl`): zero-alloc state machine handling `EvtYieldDrmMaster -> drop_master() -> CmdDrmYielded -> CmdClaimDrmMaster -> reclaim_master()` in ~10 lines (see [`docs/RUST_SDK.md §1.3`](RUST_SDK.md#13-cooperative-fmvss-111-reverse--bootprompt-drm-handover-10-lines)).

**Low-level simulator display framebuffer (`$MZD_SIM_DISPLAY_SHM`):** Inside `mzd-vm`, Guests also receive `$MZD_SIM_DISPLAY_SHM` pointing to a language-agnostic `800×480` 2-slot ping-pong shared-memory framebuffer (`DisplayShmHeader` / `struct mzd_display_shm_hdr`, supporting `XRGB8888` and `RGBA8888` — see [`PROTOCOL_V1 §7.4`](PROTOCOL_V1.md#74-simulator-only-display-shared-memory-mzd_sim_display_shm)). Non-Rust Guests (C11 `mzd_display_shm_present()`, C++, Zig) can write directly to it — see [`hello-cmu`](../sdk/templates/hello-cmu/) for working Rust and C11 examples. `$MZD_SIM_DISPLAY_SHM` is **never** created on real car hardware (`$MZD_DRM_DEVICE` is used there).

---

## 4. Packaging Loop (Live-USB & Dual-Boot)

Zero Linux kernel compiles required — download the latest prebuilt `mzd-kit-base-*.tar.zst` from [GitHub Releases](https://github.com/aeharding/mzd-kit/releases/latest) (and optional `cprxd-layer-*.tar.zst` from [`aeharding/cprxd` Releases](https://github.com/aeharding/cprxd/releases/latest)) and pack in under a second.

> **Versioning note ([`docs/VERSIONING.md`](VERSIONING.md)):** `mzd-kit.lock`'s `kit_version` always tracks the **`mzd-kit-base` GitHub Release** (currently `0.4.2`), independently of the crates.io `mzd-protocol` crate version (`0.4.x`). `mzd-kit-base-0.4.2.tar.zst` bundles Two-Stage Stage 1 (`mzd-stage1.bin`), `stage2-overlay`, and `slot-initramfs` so a single `mzd-pack pack --format live-usb` bundle automatically carries both USB **Try** and on-car **Two-Stage Install** without manual `--stage1-bin` / `--stage2-overlay` / `--slot-initramfs` overrides. Check [`docs/VERSIONING.md`](VERSIONING.md) for the exact `mzd-kit-base` ↔ SDK crate compatibility matrix (`mzd-pack` and `mzd-check` warn automatically on incompatible or drifted pairings).

```bash
# 1. (First time or when updating base/sidecars) Pin mzd-kit-base & optional layers in mzd-kit.lock
#    Use --profile fastboot-emmc-boot1 (default, matches GitHub Release tarballs for Live-USB & Two-Stage Install)
#    or --profile sd-only (for custom SD-only base builds).
#    If mzd-guest.toml declares `[[layers]]` (e.g. `cprxd`), pass `--layer <id>=<PATH>` to BOTH `lock` and `pack`!
mzd-pack lock \
  --base mzd-kit-base-0.4.2.tar.zst --kit-version 0.4.2 --profile fastboot-emmc-boot1 \
  --out mzd-kit.lock
# Example with Wireless CarPlay sidecar layer (cprxd v0.4.1+):
# mzd-pack lock --base mzd-kit-base-0.4.2.tar.zst --kit-version 0.4.2 \
#   --layer cprxd=cprxd-layer-0.4.1.tar.zst --out mzd-kit.lock

# 2. Pack your ARMv7 Guest binary onto a FAT32 Live-USB / Two-Stage Install folder (< 1 s; requires host `zstd`)
#    Omit --binary if `[guest] binary = "..."` is already set in mzd-guest.toml.
#    Add `--layer cprxd=cprxd-layer-0.4.1.tar.zst` when `mzd-guest.toml` declares `[[layers]] id = "cprxd"`.
mzd-pack pack \
  --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base-0.4.2.tar.zst \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> \
  --format live-usb --out dist/live-usb

# 3. Verify the packed output before copying to your FAT32 thumb drive
mzd-pack verify --dir dist/live-usb
```

### `mzd-guest.toml` Schema Reference

Generated directly from `mzd_pack::manifest::GUEST_TOML_SCHEMA` and drift-checked by `cargo xtask docs --check`:

<!-- generated:mzd-guest-toml-schema:start -->
| Section | Key | Type | Required | Description |
| --- | --- | --- | --- | --- |
| `[guest]` | `schema` | `u32` | No | Manifest schema version (`1`); required unless `[runtime] protocol_version = 1` is set. |
| `[guest]` | `id` | `string` | Yes | Unique slug (`[a-z0-9][a-z0-9_-]*`, 1..=42 chars, non-FAT32-reserved); scopes persistent vault & asset directory. |
| `[guest]` | `name` | `string` | Yes | Human-readable OS display name (1..=80 chars, shown in USB install/boot UI). |
| `[guest]` | `version` | `string` | No | Optional Guest release version string (1..=32 non-whitespace ASCII chars). |
| `[guest]` | `license` | `string` | No | Optional SPDX license identifier (1..=64 printable chars). |
| `[guest]` | `board` | `string` | No | Target board ID: `mazda-gen1` (default) or `mazda-gen1-imx6q`. |
| `[guest]` | `entrypoint` | `path` | Yes | Target executable path inside the Guest image (e.g. `/usr/bin/my-os`). |
| `[guest]` | `binary` | `rel-path` | No | Host-relative path to the compiled ARMv7 ELF binary (e.g. `target/armv7-unknown-linux-gnueabihf/release/my-os`). |
| `[guest]` | `rootfs` | `rel-path` | No | Optional host-relative directory tree overlaid onto the Guest rootfs (alternative to single binary). |
| `[guest]` | `args` | `string[]` | No | Optional command-line arguments passed verbatim to `entrypoint` on boot. |
| `[guest]` | `assets` | `rel-path[]` | No | Optional host-relative asset files/directories staged under `/usr/share/mzd/guest/<id>/`. |
| `[guest]` | `install_tips` | `string[]` | No | Up to 8 printable-ASCII tips (<= 72 B each) rotated in the first-time USB installer footer. |
| `[guest]` | `cmdline_extra` | `string` | No | Optional allowlisted extra kernel cmdline tokens (validated fail-closed by `mzd-pack`). |
| `[runtime]` | `protocol_version` | `u32` | No | Wire protocol major version (`1`); satisfies schema check if `[guest] schema` is omitted. |
| `[runtime]` | `healthy_timeout_ms` | `u32` | No | Watchdog startup deadline (`100..=60000` ms) before Layer 1 assumes Guest failed to start. |
| `[runtime]` | `quiesce_budget_ms` | `u32` | No | ACC-OFF clean-shutdown window (`1..=410` ms, bounded by Mazda VIP power-cut ceiling). |
| `[runtime]` | `mzdd` | `bool` | No | Launch Layer-1 `mzdd` supervisor at boot (`true` default; `false` disables `mzdd` for direct hardware OSes). |
| `[display]` | `width` | `u16` | No | Declared panel width (`1..=4096`; Mazda Gen-1 native `800`). |
| `[display]` | `height` | `u16` | No | Declared panel height (`1..=4096`; Mazda Gen-1 native `480`). |
| `[display]` | `refresh_hz` | `u16` | No | Declared panel refresh rate (`1..=120`; Mazda Gen-1 native `60`). |
| `[display]` | `drm_required` | `bool` | No | Whether the Guest renders via DRM/KMS (`true` for GUI Guests, `false` for headless services). |
| `[storage]` | `quota_mib` | `u32` | No | Requested persistent storage quota (`1..=512` MiB) under `$MZD_GUEST_DIR`. |
| `[[layers]]` | `id` | `string` | Yes | Sidecar layer identifier (e.g. `cprxd`); must be pinned in `mzd-kit.lock` unless `optional = true`. |
| `[[layers]]` | `path` | `rel-path` | No | Optional host-relative path to the layer `.tar.zst` archive (overridden by `--layer <id>=<PATH>`). |
| `[[layers]]` | `optional` | `bool` | No | If `true`, packing succeeds when the layer is absent from `mzd-kit.lock` (default `false`). |
<!-- generated:mzd-guest-toml-schema:end -->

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

---

## 7. Submitting a Verified OS Capture to the Showcase

The [live showcase](https://aeharding.github.io/mzd-kit/) displays only **real `800×480` captures** (either physical Vivante GC2000 GPU captures or untouched headless `mzd-vm` renders — zero concept mockups). To submit a new verified capture via PR:

1. **Capture an untouched `800×480` frame** directly from `mzd-vm` (or on-car hardware) and encode it cleanly to lossless WebP:
   ```bash
   mzd-vm run --script scenario.txt --exit-after-script --screenshot-on-end capture.png -- ./target/release/<your-os>
   cwebp -lossless -z 9 capture.png -o docs/site/assets/os-<slug>.webp
   ```
2. **Attach passing verification receipts** in the PR description (`mzd-check elf`, `mzd-check glsl` for GLES2 guests, `mzd-check manifest`, `mzd-check package`, `mzd-check live --test-sim-interlocks`, and `mzd-pack verify` if packed).
3. **Include the verbatim prompt & tool/model** (for AI-assisted clean-room runs) alongside a `docs/site/index.html` card entry, and confirm `./scripts/check-docs-site.sh` passes with zero personal paths, VINs, or secrets.
