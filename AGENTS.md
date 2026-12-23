> **Building a custom Mazda OS on `mzd-kit`?** Start with [`docs/BUILD_AN_OS.md`](docs/BUILD_AN_OS.md).

# mzd-kit — Engineering & Safety Invariants (`AGENTS.md`)

All contributors and automated tools working in `mzd-kit` **must** obey every rule in this file without exception.

---

## 1. Zero-Brick Hardware Invariants (Non-Negotiable)

1. **SPI-NOR (`mtd0..mtd8`, `ecspi1`, `spidev0.0`) Is Permanently Off-Limits for Writes:**
   - Never open any `/dev/mtd*`, `/dev/mtdblock*`, or `/dev/spidev0*` device for writing (`O_RDWR`, `O_WRONLY`), and never invoke `flash_erase`, `flashcp`, `nandwrite`, or `mtd_debug`.
   - Read-only SHA-256 preflight verification of `mtd0`, `mtd1`, `mtd2`, and `mtd3` is permitted strictly to verify the multi-region bootloader allowlist before touching `/dev/ffx00` or `/dev/mmcblk0`.
2. **OCOTP eFuses Are Permanently Off-Limits:**
   - Never enable or write to `ocotp` / `/sys/bus/nvmem` / eFuse registers.
3. **`mmcblk0p2` (`/tmp/mnt/data_persist`) Is Immutable:**
   - Never move, resize, reformat, or alter the start sector, length, or MBR type of `mmcblk0p2`.
   - When shrinking `mmcblk0p1` (`resources`), `mmcblk0p3` (`ext4`) must be carved strictly from sectors previously owned by `mmcblk0p1`.
4. **Atomic NAND Stage-0 Commit & 100% Factory Revert:**
   - Any modification to `/dev/ffx00` must preserve Stock's kernel/cmdline/initrd sectors intact, verify every written payload sector before flipping Sector 0 last, and retain verified factory Sector 0 + factory MBR backups for bit-exact uninstall.
5. **Renesas VIP Watchdog Keepalive During Flash Operations:**
   - Any PID-1 helper exceeding ~5 seconds must maintain the Renesas VIP MCU SPI heartbeat (`/dev/spidev1.0`, `0x0030`) and `DO_WDI` handling so the MCU never resets the CPU mid-write.
6. **eMMC Hardware Partitions (`boot0` / `boot1` / `rpmb`):**
   - Never write to `mmcblk0boot0` or `mmcblk0rpmb`.
   - Whenever `mmcblk0boot1` is accessed, restore `EXT_CSD[179] PARTITION_ACCESS = 0` before jumping back to Stock Linux `3.0.35`.
7. **FMVSS 111 Backup Camera Default, Zero-Interference Opt-Out & Direct Display Rule:**
   - Reverse gear (`GPIO43` / VIP Reverse) takeover is **on by default, explicit opt-out**: `boot/` kexec defers on Reverse, and the default optional `mzdd` daemon handles Reverse camera takeover automatically (`CAP_REVERSE_RENDER = 0`) for blank/minimal OSes. When a Guest explicitly opts out (`CAP_REVERSE_RENDER = 1`), `mzdd` grants **actual full control with zero interference — even if the Guest crashes or disconnects** (while continuing to publish `REVERSE_ACTIVE`, `EvtReverse`, `0x004b` camera keep-warm, and `camera.sock` frames).
   - Guest apps render directly via DRM/GBM/GLES2 (`imx-drm` + `etnaviv`) with zero double-compositing Wayland server in front of the Vivante GC2000. Power users may disable `mzdd` and drive hardware directly through the clean `libmzd` boundary (`mzd-hal-mazda-gen1` / `mzdd-core`).

---

## 2. Design Principles (Governing Every API Decision)

1. **Absorb Mazda's quirks below the API.** Decoding, debouncing, and filtering hardware noise (like amp boot storms) happen once in `mzdd` so guests see clean, predictable signals.
2. **Report observations; leave policy to the guest.** Expose each normalized source with its validity and freshness instead of picking winners or encoding taste. Hard bounds exist only for integrity/protection/system stability.
3. **Safe by default, overridable on purpose.** An empty OS installed on the car still gets working baseline safety—reverse camera takeover, day/night brightness, hardware watchdog keepalive, and clean ACC-OFF power-down. A guest can opt out explicitly (not by omission), and opting out gives actual full control with zero interference from `mzd-kit`—even if the guest app crashes.
4. **Bridge the car; leave Linux alone.** Unbrickable at the boot/USB boundary; full Linux root freedom everywhere above it. `mzd-kit` only defines interfaces for Mazda hardware—there is no Guest sandbox, no `[permissions]` wall, and no capability stripping. Anything Linux already handles well (system clock, DRM, ALSA, kernel tweaks, or full root access) stays plain Linux.
5. **Keep the simulator dumb.** If `mzd-vm` has to replicate Mazda hardware quirks, the contract is leaking. Put car complexity below the boundary and verify it against real-car traces.
6. **Be explicit about what's proven.** Mark every capability by where it has actually been verified—real car, bench, simulator, or unknown—so speculative code doesn't masquerade as supported hardware.
7. **Document footguns, stock behavior, and unfixable bugs.** Record the original intent, what stock Mazda Connect does by default, sharp edges (like a 1975 clock breaking TLS, which is used for AA connections), and any hardware quirks `mzd-kit` cannot work around—so guest authors don't have to rediscover them.

**Operational guardrails:**
- **Unbrickable at the boot/USB boundary; no Guest sandbox above it:** Keep zero-brick flash protection strictly at the boot/USB and kernel boundary (Section 1). Do not add Guest sandboxes, `[permissions]` walls, or Linux capability stripping (`exec-guest` / `CAP_SYS_TIME` drops). Keep `mzdd` optional with a clean `libmzd` boundary (`mzd-hal-mazda-gen1` / `mzdd-core`) for direct-hardware power users.
- **Monotonic clocks only for safety:** All `mzdd` / Layer-1 safety logic (Reverse yield timers, `DO_WDI`, ACC-OFF quiesce, power hold) must depend strictly on `CLOCK_MONOTONIC` — never wall-clock time — so guest-controlled clock values can never affect car safety.
- **Convenience defaults live outside Layer 1:** Optional opinionated policies belong in optional SDK helpers guests can use, copy, or ignore — never baked into `mzdd`. Simulators (`mzd-vm`) must contain no hardware-normalization logic and must pass the `/run/mzd/*` conformance suite.

---

## 3. Clean-Room, Licensing & Public-Repo Hygiene

1. **License:** All original code and documentation in `mzd-kit` is licensed under **`GPL-3.0-or-later`** (MIT-licensed third-party portions are explicitly attributed in `NOTICE` and `LICENSES/`). Every `.rs` and `.sh` file in `boot/`, `bsp/`, `mzdd/`, `sdk/`, and `scripts/` must carry `SPDX-License-Identifier: GPL-3.0-or-later` in lines 1–3.
2. **Zero Proprietary Blobs or OEM Branding:**
   - Never commit OEM binaries, kernel modules (`.ko`), firmware updates (`.up`), flash dumps (`.bin`, `.img`), RelFS binaries, or proprietary automaker logos/assets.
3. **Zero Private Environment Leaks:**
   - Never commit private RFC1918 LAN/VPN IP addresses, local lab hostnames, personal home directory paths, hardware MACs/UDIDs/PSKs, or internal session/agent identifiers.
4. **Pure Safe Rust Where Feasible:**
   - `boot/crates/mzd-boot-layout` and `boot/crates/mzd-boot-cli` must remain `#![forbid(unsafe_code)]` with zero external crate dependencies.
5. **Greenfield Dependencies & Protocols Only — Delete Legacy With Prejudice:**
   - `mzd-kit` is a greenfield project — choose modern, minimal, actively maintained dependencies and protocols, and **delete legacy compatibility baggage with prejudice** unless physically mandated by the Mazda Connect Gen-1 hardware/factory bootloader (e.g. Stock BusyBox `1.20` bootstrap hook, GC2000 GLSL ES 1.00, VIP SPI, existing `mmcblk0boot1` vault format).
   - Desktop host tooling (e.g., `mzd-vm`) targets modern native platforms only: **Linux Wayland-only (zero X11 / XWayland deps or backends)**, native macOS (Cocoa), and native Windows (Win32).
   - Layer-1 ARMv7 binaries (`mzd-protocol`, `mzdd-core`, `mzd-hal-mazda-gen1`, `mzdd`, `mzdd-sim`, `mzdctl`) remain strictly `libc`-only with zero `serde`/`serde_json` or framework bloat.

---

## 4. Mandatory Verification Gate

Before committing or opening a PR, all of the following **must** exit `0`:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-safety-invariants.sh --strict
```

---

## 5. Zero-Footgun Build & Live-Silicon RC Rule

1. **Fail Loudly — Never Silently Swallow Errors (`fail loud compile time >>>> fail loud runtime >>>> swallowing`):**
   - Prefer **compile-time** enforcement first (`compile_error!`, `#[must_use]`, type-system invariants, `_Static_assert`, mandatory feature/config guards), **loud runtime failure** second (non-OK `CmdAck`, clear UI error notice, non-zero exit + explicit diagnostic log line), and **silent swallowing NEVER**.
   - **Mandatory P1 Review Checklist:**
     - **Honest `CmdAck`:** Never return `AckStatus::Ok` when the requested command cannot execute or failed to dispatch (`RebootStock`, `Uninstall`, `UsbUpdate`, BT, audio, vehicle settings, maintenance).
     - **Loud Hardware Bus Errors:** Never use silent `return;` or `let _ = ...` on fallible hardware bus opens/ioctls/termios (`spidev`, `ttymxc`, `i2c`, BlueZ D-Bus, ALSA, DRM, GPIO) or lifecycle spawns — fail closed or emit bounded structured diagnostics.
     - **No Silent Shell Daemons:** Never hide detached daemon crash output behind `>/dev/null 2>&1 &` or silent-degrade build defaults. Every user-triggered command, hardware probe, and build/pack gate must either succeed or emit a visible error.
2. **No Ad-Hoc `cargo build` for Release / Bench `cprxd`:**
   - **Never** build release or bench `cprxd` binaries with raw ad-hoc `cargo build --release` commands (which silently omit `--features bluez-dbus` and strip Wireless CarPlay EIR / BlueZ profile registration).
   - **Always** use the canonical reproducible build script (`cprxd/scripts/build-armhf-repro.sh`).
3. **Mandatory Pre-Flight Consumer Stick Verification:**
   - **Always** run `./scripts/verify-consumer-stick.sh <USB_DIR>` and require exit `0` before declaring any USB stick or release image consumer-ready (verifies `cmu-boot.toml` + `SHA256SUMS`, zero `mzd.bench=1` / telnet flags in both manifest and raw DTB, stripped static ARMv7 musl `mzd-carrier` / `option-a2-ffx00`, Kenatia bootstrapper trigger integrity, Split-TOOB `17.808 MiB` IBC cap, and `cprxd` `libdbus-1.so.3` + `ec884348-cd41-40a2-9727-575d50bf1fd3` + `bluez_profiles_ready` presence).
4. **Mandatory Zero-Manual-Command Live-Silicon RC Assertions:**
   - Before calling any Release Candidate ready on real Mazda Connect Gen-1 hardware, every assertion below must pass **with zero manual SSH/serial intervention**:
     - **Cold-boot auto-popup:** Stock `74.00.324A` cold-boot automatically presents the native OEM 3-button USB prompt (`Try` / `Install` / `Cancel`).
     - **MFi hardware auth:** `MFI_READY` reached on boot and `--self-test-mfi` exits `PASS`.
     - **BlueZ-DBus Wireless CarPlay:** `BOOT_STAGE stage=bluez_profiles_ready`, Bluetooth adapter advertises `UUID: ec884348-cd41-40a2-9727-575d50bf1fd3` with matching `Alias`, and live `Discoverable` / `Pairable` toggling succeeds.
     - **Clean LVDS UART:** `0` ongoing `imx-uart` RX overrun/framing floods during steady-state driving & touch.
     - **Clean Live-USB exit:** `Exit Try Mode` executes a real CMU reboot back into Stock Mazda Connect.
     - **HDCP-clean warm kexec:** `3/3` consecutive warm-kexec boots into standalone `mzd-boot` render cleanly with zero RGB HDCP snow.
