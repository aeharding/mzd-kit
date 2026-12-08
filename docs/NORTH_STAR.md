# mzd-kit North Star: Personal Software for Your Car

Your car already has a quad-core ARM Linux computer wired into the screen, amp, backup camera, steering buttons, and Commander knob. **`mzd-kit` hides Mazda Connect Gen-1's messy hardware behind a clean, crash-proof, unbrickable API** — so shipping a custom car app feels as fast and safe as writing a local CLI or web app.

## The Five Personas

| Persona | What They Want | How `mzd-kit` Delivers |
| --- | --- | --- |
| **Everyday Mazda3 Owner** | Fast daily-driver OS (`~1.7 s` kernel / `~3.3 s` cold boot), instant backup camera, zero-tap wireless CarPlay | Zero-serial FAT32 USB install, zero SPI-NOR risk, instant Stock escape, 1-tap bit-exact uninstall |
| **Weekend Hacker / AI Agent** | Ship a personal gauge cluster, OBD widget, or music app in an afternoon — **zero kernel builds** | Local `mzd-vm` simulator -> `mzd-check` -> 2-second `mzd-pack` FAT32 Live-USB -> ~12 s cold boot via `mzd-boot` |
| **Greenlight UI Contributor** | Focus purely on Rust/GLES2 UI, audio HUDs, and CarPlay polish in `aeharding/greenlight` | Pins a prebuilt `mzd-kit-base` release and talks only to `/run/mzd/*` |
| **Non-Mazda Linux CarPlay Hacker** | Clean GPL-3.0 wireless CarPlay receiver for Raspberry Pi or any Linux SBC | Consumes `aeharding/cprxd` standalone with zero Mazda dependencies |
| **Mazda Hardware / Kernel Hacker** | Push mainline Linux 7.3.7, IPU2 60p VDIC, CODA960 VPU, VIP SPI, and Trixie Mesa `etnaviv` | Works cleanly inside `mzd-kit/boot/` and `mzd-kit/bsp/` with automated hardware safety gates |

## Three-Repository Architecture

```text
  aeharding/cprxd        Standalone Linux wireless CarPlay receiver (zero Mazda deps)
         │
         ▼  (consumed as guest sidecar)
  aeharding/mzd-kit      Mazda Connect Gen-1 platform (THIS REPO)
   ├── boot/             Zero-SPI-NOR dual-boot, Fast Live-USB kexec, carrier & flasher
   ├── bsp/              Linux 7.3.7 DTS/patches, CODA960 VPU, 60p Cam & mzd-persist
   ├── mzdd/             Vehicle HAL daemon, crash-proof Reverse failover & mzdd-sim
   └── sdk/              mzd-protocol, mzd-vm, mzd-check, 2-second mzd-pack & hello-cmu
         │
         ▼  (pinned mzd-kit-base-<ver>.tar.zst + /run/mzd/* ABI)
  aeharding/greenlight   Flagship daily-driver infotainment OS (UI only; zero board/kernel dup)
```

## Display & Safety Rule

1. **Direct DRM/GBM/GLES2 (no double-compositing Wayland server on GC2000):** Guest apps render directly to `imx-drm` KMS via GBM/EGL/GLES2 with zero-copy DMABUF overlays for CarPlay video and backup camera (`<1.7 s` boot to glass, locked 60 FPS). An opt-in direct-scanout Wayland shim is deferred to Phase 4 and never sits on the boot or Reverse path.
2. **Crash-proof `mzdd` DRM-master Reverse failover (FMVSS 111):** `mzdd` owns Reverse sense (`GPIO43` / VIP SPI), external watchdog (`DO_WDI` + VIP `0x0030`), input, audio/TAU, and backlight. If any guest crashes, hangs, or fails to yield on Reverse, **`mzdd` unconditionally reclaims DRM master and renders `mzd-cam` directly to LVDS**.

## Stable `/run/mzd/*` Contract

| Interface | Transport | Purpose |
| --- | --- | --- |
| `/run/mzd/hal.sock` | `AF_UNIX` `SOCK_SEQPACKET` (`0x4D01` binary C-ABI + TLV) | Vehicle control RPC: volume/TAU, illumination/backlight, settings, ACC quiesce (zero JSON) |
| `/run/mzd/state.shm` | `mmap` 64 B seqlock (`MZDS`) | Zero-allocation `<50 ns` vehicle state snapshot (Reverse gear, speed, lighting, audio, health) |
| `/run/mzd/input.sock` | `AF_UNIX` `SOCK_SEQPACKET` (16 B binary) | Low-latency Commander knob, rotary detents, steering buttons, and touch input stream |
| `/run/mzd/video.sock` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | Zero-copy CODA960 decoded DMABUF frames (`mzd-vpu`) |
| `/run/mzd/vpu-stream.sock` | `AF_UNIX` `SOCK_STREAM` | Raw H.264 Annex-B stream into `mzd-vpu` |
| `/run/mzd/camera.sock` | `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` | Live 60p ADV7182/IPU2 backup camera DMABUF frames (`mzd-cam`) |
| `/run/mzd/healthy` | Sentinel file | Guest readiness signal (stops early `DO_WDI` kicker & settles A/B slot) |
| `/var/lib/mzd/guest/<id>/` | Directory | Crash-safe state backed by `mzd-persist`; `MZD_DRM_DEVICE` gives the active KMS node |

## Delivery Waves

| Wave | Scope |
| --- | --- |
| **Wave A (Done)** | Repo root, `docs/NORTH_STAR.md`, `boot/` (`mzd-boot-*`, `mzd-carrier`, `mzd-option-a2-ffx00`, `usb-bootstrapper`), unified zero-brick safety gate |
| **Wave B (Done)** | `bsp/` (Linux 7.3.7 DTS/patches, `mzd-vpu`, `mzd-cam` 60p VDIC, `mzd-persist`, base image builder) + `mzdd/` (`mzd-hal-mazda-gen1`, `mzdd`, `mzdd-sim`) |
| **Wave C (Current)** | `sdk/` (`mzd-protocol`, `mzdctl`, `mzd-vm`, `mzd-check`, 2-second `mzd-pack`, `hello-cmu`) + migrate `greenlight` onto pinned `mzd-kit-base` |
| **Phase 4** | Debian Trixie `armhf` lean Mesa `etnaviv` overlay with disk shader cache + opt-in direct-scanout Wayland shim |
