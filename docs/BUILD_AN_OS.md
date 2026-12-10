# Build a Custom Mazda Connect Gen-1 OS on `mzd-kit`

Single entry point for humans and AI coding agents building a personalized, ground-up OS for **Gen-1 Mazda Connect** head units (`800×480 @ 60 Hz` 7″ LVDS, Vivante GC2000 GLES2) — dual-booted alongside Stock with zero brick risk, and testable locally on macOS or Linux without spare dashboard hardware.

---

## 1. Read These 4 Core References First

1. **Exact Wire Contract:** [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) and [`sdk/include/mzd.h`](../sdk/include/mzd.h) — zero-JSON binary `/run/mzd/*` C-ABI (`0750`, Layer 1 binds every socket; Guests only `connect()` / `mmap(RO)`).
2. **Hardware Stewardship & Footguns:** [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — protecting the soldered internal eMMC (use `tmpfs` + removable SD/USB!), the `410 ms` ACC-OFF rail drop, `1970-01-01` cold-boot clock / TLS traps, thermal / `1 GiB` RAM discipline, and owning explicit safety opt-outs.
3. **Non-Negotiable UX Laws:** [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — Commander spatial grammar, Bose/TAU mute-latch, zero unsolicited Volume HUD popups, ISO 15008 `>= 22 px` sunlight legibility, GC2000 `60 fps` single-pass budget, and FMVSS 111 Reverse safety.
4. **Working Starter Template:** [`sdk/templates/hello-cmu/`](../sdk/templates/hello-cmu/) — minimal working Guest in Rust (`src/main.rs`) or C11 (`c/hello_cmu.c`) plus `mzd-guest.toml`.

---

## 2. Core Car Capability Map (Zero Guessing)

| Capability | How Your Guest Uses It | Key Contract / Safety Rule |
| --- | --- | --- |
| **Display & 60 fps GPU** | Use [`mzd-display`](../sdk/crates/mzd-display/README.md) (`Display::open()` for pure 2D CPU framebuffers; `GlDisplay::open()` for 60 fps GLES 2.0 + non-blocking VSync `begin_flip()`/`poll_flip()`), or open `$MZD_DRM_DEVICE` directly (`800×480 @ 60 Hz`) in any language | Auto-detects `$MZD_SIM_DISPLAY_SHM` in `mzd-vm` vs `$MZD_DRM_DEVICE` on real hardware (never hardcode `/dev/dri/card0`). Send `CmdGuestReady(caps)` (`0x0161`) after Frame 0 so `mzdd` writes `/run/mzd/healthy`. |
| **Input & State (`< 50 ns`)** | `mmap(RO)` `/run/mzd/state.shm` (`MZDS` seqlock) + connect to `/run/mzd/input.sock` (16 B binary) | Skip events carrying `MZD_INPUT_FLAG_L1_CONSUMED` (`1 << 5`) so you never double-step hardware volume. |
| **Backup Camera (FMVSS 111)** | **Default (`CAP_REVERSE_RENDER = 0`):** Zero camera code needed — on Gear-R, `mzdd` sends `EvtYieldDrmMaster` (`0x0012`); drop DRM master and reply `CmdDrmYielded` (`0x0117`) within `150 ms` so `mzdd` renders `/run/mzd/camera.shm` directly. | **Opt-in (`CAP_REVERSE_RENDER = 1`):** Render `/run/mzd/camera.sock` `RG16` DMABUFs via [`mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md) ([`PROTOCOL_V1 §7`](PROTOCOL_V1.md#7-zero-copy-media-endpoints-camerasock-camerashm-videosock-vpu-streamsock)) and ack `CmdReversePresented` (`0x0118`) within `250 ms` (`1,500 ms` post-claim grace) or `mzdd` reclaims DRM master. |
| **FM/AM Radio & Bose Audio** | [`PROTOCOL_V1 §6.5`](PROTOCOL_V1.md#65-fmam-radio-units-band-bounds-and-commands) (kHz units, NA/EU/JP bounds, seek, Guest presets) & [`§6.6`](PROTOCOL_V1.md#66-audio-bose-eq-evtvolumeui-and-night-trim-ranges) (volume `0..=63`/`0..=100`, EQ bounds, `CmdSetNightTrim` `-5..=+5`) | Music-only Mute never breaks an active Nav/Call latch. Show a Volume HUD **only** when `EvtVolumeUi` (`0x0011`) sets `show_overlay == 1`. Check `EvtHello.verified_eq_mask`. |
| **Vehicle Settings & Maintenance** | [`PROTOCOL_V1 §6.7`](PROTOCOL_V1.md#67-vehicle-settings-schema-and-maintenance-reminders) (`VehicleSettingKey` `0..=10` schema + `EvtHello.verified_bcm_mask`), plus plain atomic files (`tmp -> fsync -> rename`) in `$MZD_GUEST_DIR` (`/var/lib/mzd/guest/<id>/`) for prefs & maintenance reminders | Render only BCM settings advertised in `EvtHello.verified_bcm_mask` (`Verified`). On `EvtShutdownRequested` (`0x0008`), flush `$MZD_GUEST_DIR` and send `CmdPowerdownReady` (`0x0162`) within **`250 ms`** (`410 ms` ACC-OFF power cut). |
| **Optional Wireless CarPlay (`cprxd`)** | [`PROTOCOL_V1 §8.1`](PROTOCOL_V1.md#81-wireless-carplay-sidecar-wire-recipe): declare `[[layers]]` (`id = "cprxd"`) in `mzd-guest.toml`, connect `/run/cprxd/{control,hid}.sock`, and bind zero-copy `/run/mzd/video.sock` textures with [`mzd-dmabuf-egl`](../sdk/crates/mzd-dmabuf-egl/README.md) | `cprxd` stays quarantined outside `/run/mzd/`. Forward `radio_priority` via `CmdSetRadioCoex` (`0x0157`) so `mzdd` stays sole writer of `wl12xx/bt_coex_state`. |

---

## 3. Cross-Compiling for ARMv7 & Running Locally in `mzd-vm`

Target hardware is **32-bit ARMv7-A hard-float** (`i.MX6Q` Cortex-A9 / VFPv3-D16 / NEON) running glibc `<= 2.34`:

```bash
# 1. Cross-compile your Guest for ARMv7 hard-float (Linux cross-toolchain or Docker armhf image)
cargo build --release --target armv7-unknown-linux-gnueabihf

# 2. Enforce dynamic ELF ABI (ARMv7-A hard-float, max GLIBC <= 2.34, zero libatomic, zero banned paths)
cargo run --release --bin mzd-check -- elf \
  target/armv7-unknown-linux-gnueabihf/release/<your-guest> --max-glibc 2.34
cargo run --release --bin mzd-check -- package mzd-guest.toml --max-glibc 2.34

# 3. Run & test locally on macOS or Linux inside mzd-vm (boots built-in PROTOCOL_V1 sim + sets $MZD_RUN_DIR & $MZD_SIM_DISPLAY_SHM)
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'

# 4. Launch the native graphical 800x480 simulator (Cocoa / Linux Wayland-only / Win32 — zero X11!)
#    Click/drag on the 800x480 canvas for touch, scroll Commander/Volume knobs, toggle Reverse/Night/ACC, press S for PNG!
cargo run --release --bin mzd-vm -- run --gui -- cargo run --bin hello-cmu

# 5. Headless AI / CI visual verification (zero display server required — works on macOS, Linux CI & SSH)
cargo run --release --bin mzd-vm -- run \
  --script my-scenario.txt --screenshot-on-end out.png -- cargo run --bin <your-guest>
# Or snapshot any running simulator session on demand (renders simulated Reverse camera test card during DRM failover!):
cargo run --release --bin mzd-vm -- screenshot --run-dir "$MZD_RUN_DIR" --out frame.png
```

**Zero-opinion unified display surface (`mzd-display`):** For Rust Guests, prefer [`mzd-display`](../sdk/crates/mzd-display/README.md) so you write **one** renderer that runs identically on both your laptop (`mzd-vm`) and physical Mazda3 7″ LVDS glass (`$MZD_DRM_DEVICE`) with zero X11 and zero build-time Mesa links:
- **`Display::open()`** (pure 2D CPU framebuffer, zero EGL/Mesa deps — disable the `gl` feature with `default-features = false`): `present_xrgb8888` / `present_rgba8888` plus `drop_master()` / `reclaim_master()` for `EvtYieldDrmMaster`.
- **`GlDisplay::open()`** (direct 60 fps OpenGL ES 2.0 / offscreen CGL & Linux surfaceless EGL): exposes `width()` / `height()`, configurable `GlConfig { depth_bits, stencil_bits }`, raw escape hatches (`drm_fd()`, `egl_display()`, `gbm_device()`, `get_proc_address()` for zero-copy `mzd-dmabuf-egl`), non-blocking VSync page-flip primitives (`begin_flip()` / `poll_flip()`), `swap_buffers()`, and `drop_master()` / `reclaim_master()`.

**Low-level simulator display framebuffer (`$MZD_SIM_DISPLAY_SHM`):** Inside `mzd-vm`, Guests also receive `$MZD_SIM_DISPLAY_SHM` pointing to a language-agnostic `800×480` 2-slot ping-pong shared-memory framebuffer (`DisplayShmHeader` / `struct mzd_display_shm_hdr`, supporting `XRGB8888` and `RGBA8888` — see [`PROTOCOL_V1 §7.4`](PROTOCOL_V1.md#74-simulator-only-display-shared-memory-mzd_sim_display_shm)). Non-Rust Guests (C11 `mzd_display_shm_present()`, C++, Zig) can write directly to it — see [`hello-cmu`](../sdk/templates/hello-cmu/) for working Rust and C11 examples. `$MZD_SIM_DISPLAY_SHM` is **never** created on real car hardware (`$MZD_DRM_DEVICE` is used there).

---

## 4. Packaging Loop (Live-USB & Dual-Boot)

Zero Linux kernel compiles required — download the latest prebuilt `mzd-kit-base-*.tar.zst` from [GitHub Releases](https://github.com/aeharding/mzd-kit/releases/latest) (and optional `cprxd-layer-*.tar.zst` from [`aeharding/cprxd` Releases](https://github.com/aeharding/cprxd/releases/latest)) and pack in under a second:

```bash
# 1. (First time or when updating base/sidecars) Pin mzd-kit-base & optional layers in mzd-kit.lock
cargo run --release --bin mzd-pack -- lock \
  --base mzd-kit-base.tar.zst --kit-version 0.2.0 --out mzd-kit.lock

# 2. Pack your ARMv7 Guest binary onto a FAT32 Live-USB folder (< 1 s) — or --format split-toob|both for mzd-boot
cargo run --release --bin mzd-pack -- pack \
  --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base.tar.zst \
  --format live-usb --out dist/live-usb

# 3. Verify the packed output before copying to your FAT32 thumb drive
cargo run --release --bin mzd-pack -- verify --dir dist/live-usb
```

- **Live-USB ("Live CD"):** Copy `dist/live-usb/` onto a FAT32 thumb drive and plug into your Mazda — zero internal writes; unplug anytime to return to Stock.
- **Dual-Boot (`mzd-boot`):** Pack with `--format split-toob` (or `both`) for instant ~3 s cold boots alongside Stock, while keeping ~12 s Live-USB overrides and 1-tap bit-exact uninstall.

---

## 5. Flight Recorder & Debugging on Real Hardware

Drop an empty `MZD_DRIVE_DIAG` file on your FAT32 Live-USB / `CMUBOOT` thumb drive to arm the zero-secret USB Flight Recorder (`drive-diag.sh`):

- **Automatic Guest stdout/stderr:** Your Guest's stdout/stderr is supervised and saved as `logs/mzd-guest.log` (alongside `mzdd.log`, `cprxd.log`, `v4l2_cam.log`, `vpu-daemon.log`, and `dmesg.txt`).
- **Custom structured Guest logs:** Write `.log`, `.jsonl`, or `.txt` files into `$MZD_GUEST_LOG_DIR` (`/tmp/mzd-guest-logs`, up to 16 regular non-symlink files, 4 MiB each) — `drive-diag.sh` sweeps them into `logs/guest/`.
- **Hardware / Reverse / VIP trace:** `mzdd`'s 64 KiB flight recorder is dumped via `mzdctl diag` into `logs/mzdd-flight-recorder.txt` on every flush (startup, Reverse edge, crash, periodic, and shutdown).
- **Pull-USB-and-debug:** Unplug the thumb drive after any drive and hand `mzd-drive-logs/latest/` (or `mzd-drive-logs/boot-<NNN>/`) straight to an AI coding agent — zero SSH or serial cable required.

---

## 6. Non-Negotiable Safety & Hardware Stewardship

- **Never touch internal flash directly:** SPI-NOR (`mtd*`, `ecspi1`), OCOTP eFuses, and Stock `mmcblk0p2` are permanently off-limits (see [`AGENTS.md`](../AGENTS.md) and [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md)).
- **Don't thrash the soldered internal eMMC:** Keep `$MZD_GUEST_DIR` strictly for tiny, infrequent settings; put ephemeral scratch/caches in `tmpfs` (RAM) and frequent writes or bulk data (logs, flight recorders, SQLite, maps, media caches) on a removable **SD card or USB drive** — see [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for all hardware footguns `mzd-kit` leaves to your OS.
- **Always pass the safety gate** before shipping or merging changes: `./scripts/check-safety-invariants.sh --strict`.
- **Keep emergency Stock escape intact:** Never fight `mzdd`'s hardware `Back + Nav` (`5 s`) escape chord or Reverse camera takeover.
