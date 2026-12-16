# mzd-kit North Star

**Mission:** Make it possible to build a **personalized, ground-up OS** for your Gen-1 Mazda Connect infotainment system — dual-booted safely alongside Stock with zero brick risk, clean car APIs, and a local laptop simulator so no spare dashboard hardware is needed.

Your Mazda Connect Gen-1 car (2014–2018 Mazda3, 2016–2021 Mazda6/CX-3, 2016–2020 CX-5/CX-9/Mazda2, 2016–2023 MX-5) already has an ARM Linux computer wired into the 7" display, amp, backup camera, steering buttons, and Commander knob. **`mzd-kit` keeps the car unbrickable at the boot/USB boundary while giving you full Linux root freedom everywhere above it** — shipping the optional `mzdd` daemon behind a clean binary `/run/mzd/*` API + local `mzd-vm` simulator (plus a clean `libmzd` boundary over `mzd-hal-mazda-gen1` / `mzdd-core` for power users who disable `mzdd` and drive hardware directly), with direct native 60 fps GPU access in Rust, C, C++, or any language you want.

## The Five Personas

| Persona | What They Want | How `mzd-kit` Delivers |
| --- | --- | --- |
| **Everyday Mazda Owner** | Instant daily-driver OS (`~3.15 s` cold boot), `0 ms` backup camera, zero-tap CarPlay | Zero-serial USB **Try** & Two-Stage `p3`/`p4` **Install** (`MZB1 v2`), **Hold `Back`** standalone Commander-only recovery (`★` default), 4 upfront Storage Guards (`>= 11.0 V`) & 0-byte-diff **Restore Factory** ([`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md), [`docs/ONBOARDING.md`](ONBOARDING.md)) |
| **Custom OS / App Hacker & AI Agent** | Build a gauge cluster, media player, or full OS **without spare dashboard hardware** or kernel builds | Local `mzd-vm` virtual CMU -> `mzd-check` -> ~239 ms `mzd-pack` Live-USB -> `12.45 s` cold test boot |
| **Greenlight UI Contributor** | Focus purely on Rust/GLES2 UI, audio HUDs, and CarPlay UX in `aeharding/greenlight` | Pins a prebuilt `mzd-kit-base` release and talks only to `/run/mzd/*` |
| **Non-Mazda Linux CarPlay Hacker** | Clean GPL-3.0 wireless CarPlay receiver for Raspberry Pi or any Linux head unit | Uses standalone `aeharding/cprxd` (`/run/cprxd/*`) with zero Mazda dependencies |
| **Mazda Hardware / Kernel Hacker** | Push Linux 7.3.7, IPU2 60p VDIC, CODA960 VPU, VIP SPI, and Mesa `etnaviv` | Works cleanly inside `mzd-kit/boot/` and `mzd-kit/bsp/` behind strict zero-brick CI gates |

## Three-Repository Architecture

```text
  aeharding/mzd-kit      Mazda Connect Gen-1 platform (THIS REPO)
   ├── boot/             Two-Stage mzd-boot (Stage 1 MZB1 v2, RO p3 Stage 2, p4 single OS slot, 4 Storage Guards, MZD_RECOVERY/ & Restore Factory)
   ├── bsp/              Linux 7.3.7 DTS/patches, CODA960 VPU, 60p Cam & mzd-persist
   ├── mzdd/             Optional default HAL daemon (mzdd), clean libmzd boundary (mzd-hal-mazda-gen1 / mzdd-core) & mzdd-sim
   └── sdk/              mzd-protocol + mzd.h, mzdctl, mzd-vm, mzd-check, mzd-pack & hello-cmu
         │
         ▼  (pinned mzd-kit-base + pure binary /run/mzd/* ABI)
  aeharding/greenlight   Flagship daily-driver infotainment OS (pure Guest UI; zero board/kernel dup)
         ▲
         │  (optional pinned mzd-pack sidecar layer at /run/cprxd/*)
  aeharding/cprxd        Standalone head-unit-agnostic GPL-3.0 CarPlay receiver (zero Mazda deps)
```

## Design Principles

These seven principles govern every `mzd-kit` API, HAL, and simulator decision:

1. **Absorb Mazda's quirks below the API.** Decoding, debouncing, and filtering hardware noise (like amp boot storms) happen once in `mzdd` so guests see clean, predictable signals.
2. **Report observations; leave policy to the guest.** Expose each normalized source with its validity and freshness instead of picking winners or encoding taste. Hard bounds exist only for integrity/protection/system stability.
3. **Safe by default, overridable on purpose.** An empty OS installed on the car still gets working baseline safety—reverse camera takeover, parked USB OS Try/Install popup, day/night brightness, hardware watchdog keepalive, and clean ACC-OFF power-down. A guest can opt out explicitly (not by omission), and opting out gives actual full control with zero interference from `mzd-kit`—even if the guest app crashes.
4. **Bridge the car; leave Linux alone.** Unbrickable at the boot/USB boundary; full Linux root freedom everywhere above it. `mzd-kit` only defines interfaces for Mazda hardware—there is no Guest sandbox, no `[permissions]` wall, and no capability stripping. Anything Linux already handles well (system clock, DRM, ALSA, kernel tweaks, or full root access) stays plain Linux.
5. **Keep the simulator dumb.** If `mzd-vm` has to replicate Mazda hardware quirks, the contract is leaking. Put car complexity below the boundary and verify it against real-car traces.
6. **Be explicit about what's proven.** Mark every capability by where it has actually been verified—real car, bench, simulator, or unknown—so speculative code doesn't masquerade as supported hardware.
7. **Document footguns, stock behavior, and unfixable bugs.** Record the original intent, what stock Mazda Connect does by default, sharp edges (like a 1975 clock breaking TLS, which is used for AA connections), and any hardware quirks `mzd-kit` cannot work around—so guest authors don't have to rediscover them. *(See [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for flash-wear, thermal/RAM, clock/TLS, and safety-override stewardship.)*

## Display, Safety & Chrome Boundary (Converged v1)

1. **Direct DRM/GBM/GLES2 (zero double-compositing on Vivante GC2000):** Guests render directly to `imx-drm` KMS via GBM/EGL/GLES2 with zero-copy DMABUF overlays for CarPlay video and backup camera (`60.0 fps`, `< 1.7 s` kernel-to-glass).
2. **Pure HAL + Semantic Events (Guests Own Chrome):** `mzdd` stays pure HAL — consuming hardware volume/mute noise below the API and emitting normalized events (`EvtVolumeUi` with `user_initiated` + `event_origin`, `CmdSetNightTrim`) while Guests draw their own Volume HUD, Reverse overlays/guides, and UI without fighting an L1 compositor.
3. **Safe-by-Default Optional `mzdd`, True Zero-Interference Opt-Outs (`CAP_REVERSE_RENDER`, `GUEST_CAP_BOOT_UI`), & `libmzd` Boundary:** `mzdd` is the default, **optional** system daemon owning hardware Reverse (`GPIO43` + VIP SPI), `DO_WDI` + VIP `0x0030` watchdog, audio/TAU, LVDS backlight, and parked USB OS bundle discovery so a blank hello-world OS gets safe defaults out of the box.
   - **Default Guests (`CAP_REVERSE_RENDER = 0`, `GUEST_CAP_BOOT_UI = 0`):** On Reverse, `mzdd` sends `EvtYieldDrmMaster`, waits up to `150 ms` for `CmdDrmYielded` (verifying `SO_PEERCRED`), renders `mzd-cam` directly via `/run/mzd/camera.shm` without killing the Guest, and returns control on Reverse exit. When a verified OS USB stick is plugged in while parked, `mzdd` requests a **non-lethal** `500 ms` cooperative yield (never kills an uncooperative Guest) and shows the Commander-only `<Name> on USB` (`Cancel` / `Try` / `Install`) popup, preempted in `<= 15 ms` by Reverse, motion, `ACC_OFF`, or unplug.
   - **Opt-Out Guests (`CAP_REVERSE_RENDER = 1`, `GUEST_CAP_BOOT_UI = 1`):** Explicit opt-out gives **actual full control with zero interference from `mzd-kit` — even if the Guest crashes or disconnects** (`CAP_REVERSE_RENDER = 1` delivers `REVERSE_ACTIVE`, `EvtReverse`, `0x004b` camera keep-warm, and zero-copy `camera.sock` DMABUFs without claiming DRM master; `GUEST_CAP_BOOT_UI = 1` delivers `EvtUsbBundleReady` `0x0015` metadata without showing a hosted popup).
   - **Direct-Hardware Power Users (`libmzd` boundary):** Power users may disable `mzdd` entirely and drive Mazda hardware directly through the clean, well-defined `libmzd` library boundary (`mzd-hal-mazda-gen1` / `mzdd-core`) — with full Linux root freedom while the boot/USB boundary remains unbrickable.
4. **Daemon-Bound `/run/mzd/` Convention (Not a Sandbox):** When `mzdd` is enabled, Layer-1 daemons bind every `/run/mzd/*` socket (including `camera.sock`, `video.sock`, `camera.shm`, and `mzdd`-owned `/run/mzd/healthy`) by convention so Guests only `connect()` / `mmap()` with zero socket boilerplate and survive restarts without losing CODA960 pre-warm, ADV7182 lock, or `DO_WDI`. There is no Guest sandbox or `[permissions]` wall — users own the Linux machine above the boot/USB boundary. Optional sidecars like `cprxd` live in their own namespace (`/run/cprxd/*`).

## Roadmap

- **v1 Core (`boot/`, `bsp/`, `mzdd/`, `sdk/`):** Live — binary `/run/mzd/*` v1 contract, `mzd-vm` virtual CMU, `mzd-check`, ~239 ms `mzd-pack`, and `greenlight` Guest migration onto pinned `mzd-kit-base`.
- **Multi-Trim Expansion:** Data-driven firmware allowlists & capability discovery across all Gen-1 Mazda models (Mazda6, CX-3, CX-5, CX-9, MX-5, Mazda2, EU/JP trims).
- **Phase 4:** Debian Trixie `armhf` lean Mesa `etnaviv` disk shader cache + opt-in direct-scanout Wayland shim.
