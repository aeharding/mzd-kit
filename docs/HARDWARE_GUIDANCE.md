# Hardware Stewardship & Footguns (`mzd-kit` Cannot Enforce These For You)

`mzd-kit` is **unbrickable at the boot/USB boundary** (zero writes to Mazda's permanent factory bootloader chip, factory fuses, or Stock `mmcblk0p2`) and gives your OS **full Linux root freedom everywhere above it** — no Guest sandbox, no `[permissions]` wall, and no capability stripping. By default, the optional `mzdd` system daemon ships safe baselines (automatic Reverse camera takeover, parked USB OS prompt, day/night brightness curves, hardware watchdog keepalive, and clean ACC-OFF power-down). Everything else—flash wear, RAM and thermal budgets, wall-clock sanity, and any default you opt out of (or direct hardware control if you disable `mzdd` via the `libmzd` boundary)—is intentionally left to **your OS** (see [`docs/NORTH_STAR.md` § Design Principles](NORTH_STAR.md#design-principles)).

This guide documents the real-world physical limits and sharp edges of a Gen-1 Mazda Connect CMU so you don't rediscover them on a dashboard computer that's soldered into your car.

---

## 1. Protect the Soldered Internal eMMC (Use RAM + Removable SD/USB)

**Do not thrash the internal eMMC.** A Gen-1 Mazda Connect CMU has a **soldered, limited-endurance eMMC** that is already years old and cannot be swapped like a Raspberry Pi SD card. Meanwhile, every Gen-1 Mazda gives you cheap, replaceable external storage right in the center console: **one factory SD card slot and two USB ports**.

Keep writes strictly in the right tier:

| Storage Tier | Use It For | Do NOT Put Here |
| --- | --- | --- |
| **`mmcblk0p3` active A/B OS slot** *(mounted **`ro` during driving**)* | Your immutable installed OS rootfs (binaries, fonts, shaders, static assets). Stays `<= 192 MiB` per slot for worldwide compatibility (see Regional Budget below). | Runtime writes — `mmcblk0p3` mounts **`ro`** during driving so sudden key-offs never corrupt an ext4 journal. |
| **`$MZD_GUEST_DIR`** *(backed by `mmcblk0boot1` A/B vault / `p3/persist`, or Live-USB)* | Tiny, infrequent user preferences and settings (theme, radio presets, audio/UI preferences) written **only when the user changes them** via atomic `.tmp → fsync → rename`. | Continuous logs, flight recorders, SQLite WAL churn, caches, media, offline map tiles, or timer-driven periodic writes. |
| **`tmpfs` (RAM — `/tmp`, `/dev/shm`)** | Ephemeral caches, scratch files, short bounded ring buffers, and transient session state (strictly capped inside the 1 GiB RAM budget). | Data that must survive ACC-OFF without an explicit flush. |
| **Removable SD Card or USB Drive** | Any frequent writes or bulk storage: flight recorders, diagnostic logs, SQLite/databases, offline vector map tiles, album art/media caches, and downloaded updates. | Demand-paged binaries or un-flushed write bursts expected to stay powered after ACC-OFF. |

### Regional `mmcblk0p3` Space Budget (Path A Internal OS Partition)

Under Path A, standalone `mzd-boot` lives alone in `/dev/ffx00` while installed OSes live in dedicated symmetric A/B slots on `mmcblk0p3` (`ext4`), carved cleanly out of unused slack inside Mazda Connect's regional `mmcblk0p1` voice/media partition:

| Region | `mmcblk0p3` Total | A/B OS Slots (Each) | `persist/` Quota | Stock `p1` Free Kept |
| --- | ---: | ---: | ---: | ---: |
| **NA** *(North America)* | **`1,985 MiB`** | `800 MiB` (`800 / 800`) | `256 MiB` | `+316 MiB` |
| **4A ADR** *(Australia / RoW)* | **`830 MiB`** | `309 MiB` (`309 / 309`) | `154 MiB` | `+371 MiB` |
| **EU** *(Europe)* | **`512 MiB`** | **`192 MiB`** (`192 / 192`) | `89 MiB` | `+230 MiB` |

- **Target `<= 192 MiB` per OS slot for worldwide compatibility:** European Gen-1 Mazdas ship much larger multi-language voice packs on `p1`, capping each EU A/B slot at **`192 MiB`**. Keeping your installed OS rootfs `<= 192 MiB` guarantees it installs cleanly on NA, 4A ADR, and EU cars alike.
- **`mmcblk0p3` mounts `ro` during driving:** Treat your slot as immutable read-only OS storage; keep logs, offline maps, media caches, and SQLite databases on a removable **SD card or USB drive** (and ephemeral scratch in `tmpfs`).

### Practical Storage Rules
- **Debounce user settings:** When the driver spins the Commander knob across a brightness or EQ slider, coalesce writes—persist once after the value settles, never on every detent.
- **Respect the `~410 ms` ACC-OFF USB/SD power-cut window:** Switched ACC drops power to external USB ports and the SD slot roughly **`410 ms` after `ACC_OFF`** (observed as early as `~130–486 ms` across hardware).
  - When `mzdd` sends `EvtShutdownRequested`, flush `$MZD_GUEST_DIR` and any open removable-media files immediately and reply `CmdPowerdownReady` within **`250 ms`**.
  - Never demand-page executables or shared libraries from USB/SD after ACC-OFF—when the rail drops, demand-paging triggers `SIGBUS`. Keep anything that must run during post-ACC power-hold staged in RAM (`tmpfs`/`initramfs`).
- **Avoid unnecessary metadata writes:** Mount bulk removable storage with `noatime` where applicable, cap log rotation size, and avoid fsync-per-line logging.

---

## 2. Wall-Clock Time & TLS (`1970-01-01` Cold-Boot Trap)

Gen-1 Mazda CMUs frequently cold-boot to **`1970-01-01`** (`CLOCK_REALTIME`) when no GPS fix is available or after a 12 V battery disconnect. Because `mzd-kit` bridges car observations without imposing opinionated wall-clock policy—and your OS runs as full Linux root with no capability stripping—your OS owns `CLOCK_REALTIME` directly, and Linux will let you set any representable date (even 1975).

### What Breaks If the Wall Clock Is Wrong
- **TLS certificate validation fails:** HTTPS APIs, signed OTA fetches, and protocols that rely on TLS (such as Android Auto) reject valid certificates when `CLOCK_REALTIME` is outside the certificate validity window.
- **Token expiry & chronological logs drift:** OAuth/JWT checks and timestamped log filenames behave unpredictably across boots.

### Safe Patterns
- **Use `CLOCK_MONOTONIC` for all runtime logic:** Every animation, debounce, timeout, and watchdog should run on monotonic clocks—never wall-clock time (100% of `mzd-kit` Layer-1 safety timers are strictly monotonic).
- **Guard TLS handshakes:** Check clock plausibility (or sync from GPS, phone time, `/dev/rtc0`, or a saved-time floor) before initiating TLS connections, and surface a clear status rather than looping silently on cert errors.

---

## 3. Enclosed-Dashboard Thermal, CPU & `1 GiB` RAM Discipline

Your OS runs on a **quad-core i.MX6Q Cortex-A9** with a **Vivante GC2000** GLES 2.0 GPU and **`1 GiB` of shared RAM** (shared with kernel CMA allocations for the ADV7182 backup camera and CODA960 H.264 VPU, plus `tmpfs` / initramfs) inside a sealed automotive dashboard that sees hot summer cabin soak temperatures with limited cooling.

- **Never busy-spin:** A tight 100% polling loop turns directly into dashboard heat, thermal throttling, and sluggish input. Block cleanly in `poll()` / `epoll()` over your DRM page-flip FD, `/run/mzd/input.sock`, and `/run/mzd/hal.sock`, and idle when nothing is animating.
- **Stay inside the Vivante GC2000 60 Hz budget:** Optimized single-pass zero-copy DMABUF video runs around `~5 ms` of GPU work (`~11 ms` of headroom inside the `16.67 ms` VSync frame budget), but heavy multi-pass full-screen blended blur or a double-compositing desktop Wayland server quickly strains the 2012-era GC2000. Keep rendering single-pass (`fullscreen_passes <= 1`, `fullscreen_blended_passes == 0`), pre-compile shaders at startup, avoid hot-loop heap allocations, and follow strict GLSL ES 1.00 (zero `fwidth()`, never `smoothstep(hi, lo, x)`, never pass negative bases to `pow()`). *(An opt-in direct-scanout Wayland shim / `IPU1 DP-FG` hardware overlay is feasible Phase 4 work.)*
- **Bound every buffer and cache:** Explicitly cap in-memory caches, texture atlases, `tmpfs` scratch files, and every IPC/file read (`<= 16 KiB` control frames, bounded file reads). An unbounded read or runaway `tmpfs` log can trigger the Linux OOM killer mid-drive and starve CMA video buffers.
- **Reap child processes:** Every `spawn()`ed helper must be waited/reaped so background tasks never accumulate zombies across multi-hour drives.

---

## 4. Owning Explicit Safety Opt-Outs (`CAP_REVERSE_RENDER = 1`, `GUEST_CAP_BOOT_UI = 1`, Brightness & Disabling `mzdd`)

Per **"Safe by default, overridable on purpose"**, a blank OS gets automatic Reverse camera takeover, parked USB OS prompt (`GUEST_CAP_BOOT_UI = 0`), day/night brightness curves, watchdog keepalive, and clean ACC-OFF power-down out of the box (default `mzdd` enabled). When you explicitly opt out or disable `mzdd`, **`mzd-kit` gives you actual full control with zero interference — even if your app crashes** — so **your OS owns the ramifications**:

- **Opting out of Reverse takeover (`CAP_REVERSE_RENDER = 1`):**
  - `mzd-kit` (`mzdd`) steps completely out of the way for Reverse display presentation: it will not claim DRM master, evict your app, or seize the screen back into failover **even if your app crashes or disconnects** (while continuing to deliver `REVERSE_ACTIVE`, `EvtReverse`, `0x004b` camera keep-warm, and `/run/mzd/camera.sock` DMABUFs).
  - **You own 100% of FMVSS 111 compliance and crash recovery:** Preempt every UI, projection, and screen-off state at `0 ms` when `MZD_FLAG_REVERSE_ACTIVE` is set, display real live `/run/mzd/camera.sock` DMABUF frames within the `2.0 s` federal ceiling, clear to black immediately on `no_signal` (never show stale frozen video or demo/synthetic imagery on a real car), never let unrelated inputs overwrite steering-angle guides, and supervise/recover your own Reverse pipeline if your UI crashes.
- **Opting out of the parked USB OS prompt (`GUEST_CAP_BOOT_UI = 1`):**
  - By default (`GUEST_CAP_BOOT_UI = 0`), plugging a verified OS USB stick while parked requests a **non-lethal** cooperative display yield (`500 ms`; never kills an app that ignores it) and hosts the Commander-only `<Name> on USB` (`Cancel` / `Try` / `Install`) popup, preempted in `<= 15 ms` by Reverse, motion, `ACC_OFF`, or USB unplug.
  - Passing `MZD_GUEST_CAP_BOOT_UI` (`1 << 1`) in `CmdGuestReady` opts out with zero DRM interference while continuing to deliver `EvtUsbBundleReady` (`0x0015`) metadata; your OS owns rendering its own Try/Install/Restore Factory UX (invoking `CmdUsbUpdate` `0x0167` / `CmdUninstall` `0x0166`, which remain hardware-interlock guarded by `mzdd` and reboot cleanly into standalone `mzd-boot`'s confirm screen).
- **Disabling `mzdd` completely (direct hardware via `libmzd`):**
  - `mzdd` is an optional default system daemon. Power users can disable `mzdd` and drive Mazda hardware directly through the clean `libmzd` boundary (`mzd-hal-mazda-gen1` / `mzdd-core`) with full Linux root freedom (boot/USB Stock recovery remains unbrickable).
  - **You own every baseline hardware loop:** feeding `DO_WDI` (`400 ms`) + VIP `0x0030` watchdog keepalive (otherwise the Renesas VIP MCU resets the CPU), Reverse camera presentation, LVDS brightness control, and clean ACC-OFF shutdown inside the `410 ms` USB rail drop.
- **Brightness & screen-off overrides:**
  - Never blank the 7″ TN-LVDS backlight to `0` while Reverse is active, and respect off-axis daytime glare / night contrast floors (see [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md)).
- **Universal bootloader recovery stays unbreakable:** **Hold `Back` while booting** (from key-on, or right after Mazda's 10-second `Back + Nav + Mute` hard reset) opens standalone Commander-only `mzd-boot` (`0 ms` overhead on normal boot, 100% ghost-touch immune, physical `★` Favorites default toggle, 3× A/B auto-rollback & Recovery, live USB hotplug, and 0-byte-diff **Restore Factory** with any ordinary `>= 3 GB` USB/SD — even if `mzdd` is disabled or your OS crashed / ran `rm -rf /`). See [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md). Unplugging a Try USB stick or dropping a 0-byte `boot-stock` file on any FAT32 USB stick also boots **Mazda Connect** directly.

---

## 5. Quick Footgun & Hardware-Limit Cheat Sheet

| Trap / Hardware Reality | What Actually Happens on Gen-1 Silicon | What Your OS Should Do |
| --- | --- | --- |
| **`/dev/dri/card0` is NOT the display** | `etnaviv` probes first as `card0` (0 connectors); `imx-drm` claims `card1`. | Always open `$MZD_DRM_DEVICE` (or use `mzd-display`), never hardcode `/dev/dri/card0`. |
| **`53 s` VIP ACC-OFF hard ceiling** | Renesas VIP hard-cuts power `60.0 s` after `0x0041` (`~63.8 s` post-ACC-OFF) with no software override. | Stay within `mzdd`'s `<= 50 s` `CmdPowerHold` ceiling and finish clean shutdown with margin. |
| **`ign_run` ≠ `acc_on` & unemitted signals** | ACC-only driveways and 6MT cars have `acc_on = true` with `ign_run = false`; PRNDL gear and parking brake are not reliably emitted across all Gen-1 trims. | Never lock out ACC-ON driveways or gate safety interlocks on unverified/unemitted signals; check `EvtHello` verified masks. |
| **Amp boot storms & echo bursts** | Mazda's Bose/TAU amp emits `~500 ms` `0x019b` boot bursts and stream-switch volume echoes. | Let `mzdd` filter them—drive volume overlays from `EvtVolumeUi` (never pop up a HUD on non-user hardware syncs). |
| **Unverified vehicle features** | Some Gen-1 trims lack ADD HUD, Bose EQ params, or verified BCM write opcodes. | Render only capabilities reported as `Verified` in `EvtHello` (`verified_eq_mask`, `verified_bcm_mask`, `hud_support`). |

---

## Related Guides

- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md) — Standalone `mzd-boot` user guide (`Hold Back`, `★` default, `Restore Factory`, `MZD_RECOVERY/` power-cut safety)
- [`docs/CAPABILITIES.md`](CAPABILITIES.md) — Plain-English capability catalog with honest verification status and known Gen-1 gaps
- [`docs/NORTH_STAR.md`](NORTH_STAR.md) — Mission, three-repo architecture, and the 7 Design Principles
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Quickstart, simulator loop, and packaging guide
- [`docs/mazda-ux-invariants.md`](mazda-ux-invariants.md) — 7″ TN-LVDS legibility, Commander ergonomics, and audio UX laws
- [`docs/PROTOCOL_V1.md`](PROTOCOL_V1.md) — Exact binary `/run/mzd/*` wire contract
- [`docs/UART5_SDLP_RDS.md`](UART5_SDLP_RDS.md) — Mazda Connect Gen-1 UART5 RS-485 (`SDLP`), VIP `VBS_RADIO`, and IEC 62106 FM RDS/RBDS wire specification
- [`AGENTS.md`](../AGENTS.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Enforced zero-brick hardware invariants
