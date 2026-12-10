# mzd-kit North Star

**Mission:** Make it possible to build a **personalized, ground-up OS** for your Gen-1 Mazda Connect infotainment system — dual-booted safely alongside Stock with zero brick risk, clean car APIs, and a local laptop simulator so no spare dashboard hardware is needed.

Your Mazda Connect Gen-1 car (2014–2018 Mazda3, 2016–2021 Mazda6/CX-3, 2016–2020 CX-5/CX-9/Mazda2, 2016–2023 MX-5) already has an ARM Linux computer wired into the 7" display, amp, backup camera, steering buttons, and Commander knob. **`mzd-kit` handles the Mazda hardware behind a clean binary `/run/mzd/*` API + local `mzd-vm` simulator** — giving you direct native 60 fps GPU access in Rust, C, C++, or any language you want, with no webviews, framework lock-in, or compositor tax between your code and the glass.

## The Five Personas

| Persona | What They Want | How `mzd-kit` Delivers |
| --- | --- | --- |
| **Everyday Mazda Owner** | Instant daily-driver OS (`~1.7 s` kernel / `~3.3 s` cold boot), `0 ms` backup camera, zero-tap CarPlay | Zero-serial FAT32 USB install, zero SPI-NOR risk, instant Stock escape, 1-tap bit-exact uninstall |
| **Custom OS / App Hacker & AI Agent** | Build a gauge cluster, media player, or full OS **without spare dashboard hardware** or kernel builds | Local `mzd-vm` virtual CMU -> `mzd-check` -> ~239 ms `mzd-pack` Live-USB -> `12.45 s` cold test boot |
| **Greenlight UI Contributor** | Focus purely on Rust/GLES2 UI, audio HUDs, and CarPlay UX in `aeharding/greenlight` | Pins a prebuilt `mzd-kit-base` release and talks only to `/run/mzd/*` |
| **Non-Mazda Linux CarPlay Hacker** | Clean GPL-3.0 wireless CarPlay receiver for Raspberry Pi or any Linux head unit | Uses standalone `aeharding/cprxd` (`/run/cprxd/*`) with zero Mazda dependencies |
| **Mazda Hardware / Kernel Hacker** | Push Linux 7.3.7, IPU2 60p VDIC, CODA960 VPU, VIP SPI, and Mesa `etnaviv` | Works cleanly inside `mzd-kit/boot/` and `mzd-kit/bsp/` behind strict zero-brick CI gates |

## Three-Repository Architecture

```text
  aeharding/mzd-kit      Mazda Connect Gen-1 platform (THIS REPO)
   ├── boot/             Zero-SPI-NOR dual-boot, Fast Live-USB kexec, carrier & flasher
   ├── bsp/              Linux 7.3.7 DTS/patches, CODA960 VPU, 60p Cam & mzd-persist
   ├── mzdd/             Vehicle HAL daemon, crash-proof Reverse failover & mzdd-sim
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
3. **Safe by default, overridable on purpose.** An empty OS installed on the car still gets working baseline safety—reverse camera takeover, clean power-down, and backlight floors. A guest can opt out explicitly, not by omission.
4. **Bridge the car; leave Linux alone.** `mzd-kit` only defines interfaces for Mazda hardware. Anything Linux already handles well (system clock, DRM, ALSA) stays plain Linux behind standard capability grants.
5. **Keep the simulator dumb.** If `mzd-vm` has to replicate Mazda hardware quirks, the contract is leaking. Put car complexity below the boundary and verify it against real-car traces.
6. **Be explicit about what's proven.** Mark every capability by where it has actually been verified—real car, bench, simulator, or unknown—so speculative code doesn't masquerade as supported hardware.
7. **Document footguns, stock behavior, and unfixable bugs.** Record the original intent, what stock Mazda Connect does by default, sharp edges (like a 1975 clock breaking TLS, which is used for AA connections), and any hardware quirks `mzd-kit` cannot work around—so guest authors don't have to rediscover them. *(See [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) for flash-wear, thermal/RAM, clock/TLS, and safety-override stewardship.)*

## Display, Safety & Chrome Boundary (Converged v1)

1. **Direct DRM/GBM/GLES2 (zero double-compositing on Vivante GC2000):** Guests render directly to `imx-drm` KMS via GBM/EGL/GLES2 with zero-copy DMABUF overlays for CarPlay video and backup camera (`60.0 fps`, `< 1.7 s` kernel-to-glass).
2. **Pure HAL + Semantic Events (Guests Own Chrome):** `mzdd` stays pure HAL — consuming hardware volume/mute noise below the API and emitting normalized events (`EvtVolumeUi` with `user_initiated` + `event_origin`, `CmdSetNightTrim`) while Guests draw their own Volume HUD, Reverse overlays/guides, and UI without fighting an L1 compositor.
3. **FMVSS 111 Safe-by-Default DRM Failover (`CAP_REVERSE_RENDER`, on by default, explicit opt-in):** `mzdd` owns hardware Reverse (`GPIO43` + VIP SPI), `DO_WDI` + VIP `0x0030` watchdog, audio/TAU, and backlight, providing baseline Reverse camera takeover by default unless a Guest explicitly opts in to Reverse rendering.
   - **Default Guests (`CAP_REVERSE_RENDER = 0`):** On Reverse, `mzdd` sends `EvtYieldDrmMaster`, waits up to `150 ms` for `CmdDrmYielded` (verifying `SO_PEERCRED`), renders `mzd-cam` directly via `/run/mzd/camera.shm` without killing the Guest, and returns control on Reverse exit.
   - **Opt-In Reverse-Rendering Guests (`CAP_REVERSE_RENDER = 1`):** Guest renders zero-copy `camera.sock` DMABUFs directly (e.g. with steering trajectory guides) and is **trusted while connected** (zero live watchdog/SIGKILL policing); if the Guest crashes or disconnects during Reverse, `mzdd` immediately claims DRM master and takes over as safe baseline.
4. **Layer-1-Only `/run/mzd/` (`0750`):** Layer 1 binds every `/run/mzd/*` socket (including `camera.sock`, `video.sock`, `camera.shm`, and `mzdd`-owned `/run/mzd/healthy`); Guests only `connect()` and never need write access to `/run/mzd/`. Optional sidecars like `cprxd` live strictly in their own namespace (`/run/cprxd/*`).

## Roadmap

- **v1 Core (`boot/`, `bsp/`, `mzdd/`, `sdk/`):** Live — binary `/run/mzd/*` v1 contract, `mzd-vm` virtual CMU, `mzd-check`, ~239 ms `mzd-pack`, and `greenlight` Guest migration onto pinned `mzd-kit-base`.
- **Multi-Trim Expansion:** Data-driven firmware allowlists & capability discovery across all Gen-1 Mazda models (Mazda6, CX-3, CX-5, CX-9, MX-5, Mazda2, EU/JP trims).
- **Phase 4:** Debian Trixie `armhf` lean Mesa `etnaviv` disk shader cache + opt-in direct-scanout Wayland shim.
