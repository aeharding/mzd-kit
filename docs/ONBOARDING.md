# 0 → 100% Onboarding, Zero-Brick Safety & 0-Byte-Diff Stock Reversibility

> **Start here if you're coming in cold.** This guide explains in plain English how `mzd-kit` keeps your Gen-1 Mazda Connect head unit unbrickable, the **exact bytes** touched (and never touched) in Live-USB vs. Fast-Boot mode, how to revert to **100% factory Stock with 0 bytes different** even if your third-party OS won't boot, and the step-by-step path from first curiosity to daily driving.

```text
0%  Curiosity & Car Check   ──►  Gen-1 7" dash screen check (2014–2023 models)
25% Laptop Simulator        ──►  Build & test locally in mzd-vm (zero car hardware)
50% Live-USB ("Live CD")    ──►  Boot from FAT32 USB (0 bytes touched on kernel/eMMC)
75% Optional Fast-Boot      ──►  ~3.3 s cold boot via lean mzd-boot (Stock preserved)
100% Back to 100% Stock     ──►  0-byte-diff factory revert (OS-independent, anytime)
```

---

## 1. How "Zero-Brick" Actually Works (Plain English)

Your Mazda's dashboard computer (CMU) does not store everything in one fragile blob. It has **separate physical storage areas** for starting the hardware vs. running Mazda's software:

1. **The Factory Boot Chip (SPI-NOR, `8 MiB` — like a PC's motherboard BIOS):**
   - Holds Mazda's permanent early bootloaders (`IBS 1.68.10` and `IBC 1.68.21`).
   - **`mzd-kit` NEVER writes a single byte here.** The Linux 7 kernel disables the SPI-NOR hardware controller (`&ecspi1`) and compiles out all MTD/SPI-NOR flash drivers (`CONFIG_MTD` off), and CI safety gates reject any flash-write tool (`flash_erase`, `flashcp`, `nandwrite`, `/dev/spidev0*`) anywhere in the repo.
2. **Hardware Security Fuses (OCOTP eFuses):**
   - Permanent one-time factory fuses on the i.MX6Q processor.
   - **`mzd-kit` NEVER touches them.** The hardware node (`&ocotp`) and kernel `CONFIG_NVMEM` drivers are permanently disabled.
3. **Your Factory Car Settings & Stock Apps (Internal eMMC, `3.75 GiB`):**
   - `mmcblk0p2` (`/tmp/mnt/data_persist`, `572 MiB`) holds your factory pairings, vehicle configuration, and licenses — **permanently off-limits and bit-for-bit untouched in every mode**.
   - `mmcblk0p1` (`/tmp/mnt/resources`, `3,180 MiB`) holds Stock Mazda voice packs and Gracenote — **0 bytes touched** in Live-USB and in today's Fast-Boot (`fastboot-emmc-boot1`) mode, enforced hard-read-only inside the kernel (`0010-mmc-block-mazda-boot1-only-rw.patch`).
   - Hardware partitions `mmcblk0boot0` and `mmcblk0rpmb` are permanently off-limits.
4. **The Factory Kernel Partition (Raw NAND `/dev/ffx00`, `21.8 MiB`):**
   - Mazda's Stock Linux `3.0.35` kernel, command line, and initrd only occupy the first `~3.8 MiB` (sectors `1..=7,788`). The remaining `~18 MiB` is empty factory-erased (`0xFE`) tail space.
   - Live-USB never writes to `/dev/ffx00` at all. Fast-Boot stores Linux 7 strictly in the unused tail (`sectors 8,192+`), keeps Stock sectors `1..=7,788` **100% read-only and SHA-256 verified before and after every write**, and updates the `512 B` Sector 0 pointer **last**.

### What This Boundary Means for Your OS
`mzd-kit` enforces hard zero-brick protection **at the boot/USB and kernel boundary** — and gives you **full Linux root freedom everywhere above it** (no Guest sandbox, no `[permissions]` wall, no capability stripping). Even if a third-party OS you install crashes at boot, disables `mzdd`, or runs `rm -rf /` inside its Linux filesystem, your factory boot chip, factory Stock kernel, and factory eMMC data remain completely unharmed.

---

## 2. Exact Stock eMMC & NAND Footprint: Live-USB vs. Fast-Boot

Every single storage chip and partition on a Gen-1 Mazda Connect CMU, compared side by side:

| Physical Storage / Partition | Size | Mode A: Live-USB / Live-SD ("Live CD") | Mode B: Fast-Boot (`mzd-boot` Split-TOOB + `boot1`) | Reverted to 0-Byte Diff? |
| --- | ---: | --- | --- | --- |
| **SPI-NOR (`mtd0..mtd8`)** *(factory IBS/IBC bootloaders)* | `8 MiB` | **0 bytes changed** | **0 bytes changed** | Never touched |
| **OCOTP eFuses** *(CPU silicon fuses)* | Hardware | **0 bytes changed** | **0 bytes changed** | Never touched |
| **eMMC `mmcblk0` MBR** *(sector 0 partition table)* | `512 B` | **0 bytes changed** | **0 bytes changed** *(hard-RO in kernel)* | Never touched |
| **eMMC `mmcblk0p2`** *(`/tmp/mnt/data_persist`, factory settings)* | `572 MiB` | **0 bytes changed** | **0 bytes changed** *(hard-RO in kernel)* | Never touched |
| **eMMC `mmcblk0p1`** *(`/tmp/mnt/resources`, Stock voice/Gracenote)* | `3,180 MiB` | **0 bytes changed** | **0 bytes changed** *(hard-RO in kernel)* | Never touched |
| **eMMC `mmcblk0boot0` & `rpmb`** *(factory hardware areas)* | `1 MiB+` | **0 bytes changed** | **0 bytes changed** *(permanently off-limits)* | Never touched |
| **eMMC `mmcblk0boot1`** *(unused by Stock Mazda)* | `1–4 MiB` | **0 bytes changed** | **Optional settings vault & Mesa shader cache** *(restores `EXT_CSD[179] PARTITION_ACCESS = 0` on Stock handoff)* | Scrubbed back to clean factory zeros |
| **NAND `/dev/ffx00` Sectors `1..=7,788`** *(Stock `3.0.35` kernel/cmdline/initrd)* | `3.99 MiB` | **0 bytes changed** | **0 bytes changed** *(SHA-256 verified before & after every write)* | Never touched |
| **NAND `/dev/ffx00` Sector `0` (`TOOB`) & tail `8,192..44,680`** *(unused `0xFE` tail)* | `512 B` + `17.8 MiB` | **0 bytes changed** | **Split-TOOB Linux 7 kernel + initramfs in unused tail; Sector 0 flipped atomically LAST** *(exact `512 B` factory Sector 0 backed up)* | Sector 0 restored **first**; tail wiped back to exact `0xFE` fill |
| **Stock rootfs `/dev/ffx01p1`** *(`/jci/scripts/`)* | RelFS | **1 isolated block in `/jci/scripts/stage_1.sh` + `/jci/scripts/mzd-bootstrap-hook.sh` + exact `.mzd-boot-orig` backup** | **0 bytes changed** *(if Mode A hook was installed earlier, uninstall cleans it too)* | Restored byte-exact from `.mzd-boot-orig`; hook & backup deleted |

> **Note on future optional `mmcblk0p3` A/B slots:** Today's silicon-proven Fast-Boot profile (`fastboot-emmc-boot1`) touches **zero bytes** on `mmcblk0p1` or `mmcblk0p2`. The optional future `mmcblk0p3` A/B slot architecture documented in [`boot/docs/architecture.md`](../boot/docs/architecture.md) dynamically shrinks only `mmcblk0p1` (leaving `mmcblk0p2` bit-exact) and preserves the exact `512 B` factory MBR for bit-identical reversal via `mzd-boot verify-revert`.

---

## 3. Guaranteed 0-Byte-Diff Revert to 100% Factory Stock (OS-Independent & Zero Bootloader Bloat)

A core requirement of `mzd-kit` is that **going back to 100% bone-stock Mazda Connect (0 bytes different) must NEVER depend on whatever third-party OS is currently loaded** — and **must NOT bloat `mzd-boot`**.

### Why `mzd-boot` Stays Tiny (Zero Bootloader Bloat)
`mzd-boot` is strictly an OS-agnostic bootloader with zero dependency on `mzdd`, `libmzd`, or any UI framework. It does **not** carry interactive uninstall screens or heavy flash-management code. Instead, `mzd-boot` keeps only minimal, auditable **escape primitives**:

1. **Unplug USB** *(Mode A — Live-USB)* → Stock boots immediately.
2. **Drop a 0-byte `boot-stock` file on any FAT32 thumb drive** *(Mode B — Fast-Boot)* → `mzd-boot` warm-`kexec`s straight into the preserved unmodified Stock `3.0.35` image (`/lib/stock/ffx00-stock.bin`, zero flash writes).
3. **Automatic crash-loop rescue** *(Mode B)* → If the loaded OS exits 3 times within 30 s, `mzd-boot` automatically warm-`kexec`s into preserved Stock `3.0.35`.
4. **Live-USB override (`mzd-boot live-usb-boot`)** *(Mode B)* → Any FAT32 Live-USB bundle (including a standalone Recovery/Revert USB) overrides the internal OS at boot.

All actual 0-byte-diff uninstall work runs **outside `mzd-boot` and outside the loaded third-party OS** — directly from Stock `3.0.35` (or the ~4 s Stock `3.0.35` PID-1 flash helper).

---

### Mode A Revert: Live-USB / Live-SD → 0 Bytes Different

Works even if your Live-USB OS is completely broken, won't boot, or was deleted:

1. **Unplug your OS Live-USB stick** and start the car. Stock Mazda Connect boots natively (the tiny hook sees no Live-USB and falls straight through).
2. **Create a FAT32 Uninstall USB stick** on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh \
     --out-dir /path/to/FAT32_USB --uninstall-mode
   ```
   This places the 0-byte `UNINSTALL_MZD_BOOTSTRAP` marker alongside the zero-serial `jci-autoupdate` (`74.00.324A+`) / `tweaks.sh` (pre-`59.00.502`) trigger.
3. **Plug the Uninstall USB stick into the car while Stock is running.**
   - Stock runs `mzd-bootstrap.sh uninstall` directly (zero reliance on any 3rd-party OS).
   - It strips only the isolated `# BEGIN MZD-BOOT BOOTSTRAP` .. `# END MZD-BOOT BOOTSTRAP` block (and cleanly detects/removes legacy `# BEGIN GREENLIGHT BOOTSTRAP` / `# BEGIN GREENLIGHT CARRIER HOOK` blocks if upgrading from an older hook).
   - It verifies `cmp -s` against `/jci/scripts/stage_1.sh.mzd-boot-orig`, restores the exact factory `stage_1.sh` (preserving file mode and timestamps), and deletes `/jci/scripts/mzd-bootstrap-hook.sh` and the `.mzd-boot-orig` backup.
   - **Result:** **0 bytes different** across SPI-NOR, `/dev/ffx00`, `/dev/ffx01p1`, and `mmcblk0`.

---

### Mode B Revert: Fast-Boot (`mzd-boot` Split-TOOB) → 0 Bytes Different

Works even if the loaded third-party OS crashes at PID 1, disabled `mzdd`, has no UI, or ran `rm -rf /`:

#### Step 1 — Escape to Unmodified Stock `3.0.35` (Zero OS Cooperation Needed)
Pick any path (none require the loaded OS UI or `mzdd`):
- **Headless FAT32 USB escape (always works under `mzd-boot`):** Create an empty 0-byte file named `boot-stock` at the root of any FAT32 thumb drive and plug it into the car. `mzd-boot` warm-`kexec`s straight into preserved unmodified Stock `3.0.35` (`/lib/stock/ffx00-stock.bin`).
- **Crash-loop auto-rescue:** If the loaded OS fails to boot 3 times within 30 s, `mzd-boot` automatically falls back to Stock `3.0.35`.
- **When `mzdd` / shell is running:** Hold Commander `Back + Nav` for `5 s`, or run `mzd-boot reboot-stock`.

#### Step 2 — Run the External 0-Byte-Diff Factory Revert
Once in unmodified Stock `3.0.35` (where Mazda's own FlashFX `/dev/ffx00` and `/dev/mmcblk0boot1` drivers are natively active) — **or** directly in `~4 s` via the Stock `3.0.35` PID-1 flash helper (`mzd-carrier kexec-stock --ffx00-image /lib/stock/ffx00-stock.bin --flash-helper-action uninstall --restore-erased-fill`) — run the factory revert with your backed-up `512 B` `factory-sector0.bin`:

```bash
# 1. Restore /dev/ffx00 Sector 0 FIRST (atomic) + wipe tail 8,192..44,680 back to exact 0xFE fill
option-a2-ffx00 revert \
  --target /dev/ffx00 \
  --factory-sector0 /path/to/factory-sector0.bin \
  --restore-erased-fill \
  --i-have-human-signoff-and-backup \
  --confirm-device-size 22908928

# 2. Scrub mmcblk0boot1 cache back to clean factory zeros (and keep PARTITION_ACCESS = 0)
#    (Skip if boot1 was never written; Stock never reads boot1.)
```

What happens in strict atomic order:
1. **Sector 0 is restored FIRST** (SHA-256 verified against `factory-sector0.bin`). Even if the car battery were disconnected one millisecond later, the CMU already boots 100% Stock Mazda Connect.
2. **Stock sectors `1..=7,788` are SHA-256 verified** to prove Mazda's `3.0.35` kernel, command line, and initrd were never modified.
3. **Tail sectors `8,192..44,680` are overwritten with exact FlashFX erased fill (`0xFE`)** (`--restore-erased-fill`) and read-back verified.
4. **`mmcblk0boot1` is zeroed** back to factory clean state and `EXT_CSD[179] PARTITION_ACCESS = 0` is restored.
5. **If Mode A's `stage_1.sh` hook was ever installed previously**, run `mzd-bootstrap.sh uninstall` (via the `--uninstall-mode` USB stick above) to remove it cleanly.

> **Honest boundary note (Design Principle #7):** The zero-serial USB `boot-stock` escape and crash-loop rescue belong to the lean `mzd-boot` pre-OS layer shipped in `mzd-kit-base` / `mzd-pack` Split-TOOB bundles, so any third-party OS running atop `mzd-boot` gets OS-independent recovery automatically. If a kernel hacker manually bypasses `mzd-boot` and flashes a raw custom kernel directly into `/dev/ffx00`, SPI-NOR and Stock sectors `1..=7,788` still remain untouched, but that custom kernel owns its own escape trigger (or recovery via UART2 serial console).

### Automated Offline Proof (0-Byte-Diff CI Verification)
Both Mode A and Mode B 0-byte-diff revert flows are continuously verified offline without booting any third-party OS by [`scripts/test-stock-revert-0byte.sh`](../scripts/test-stock-revert-0byte.sh):
- **Mode A fixture:** Installs the hook onto a factory `/jci/scripts/stage_1.sh` fixture, simulates uninstall directly from Stock (`--uninstall-mode` flow), and asserts `cmp` + SHA-256 **0-byte diff** against the pre-install factory rootfs (plus zero leftover hook/backup files).
- **Mode B fixture:** Installs a full Split-TOOB image onto a synthetic `22,908,928 B` `/dev/ffx00` image + dirty `mmcblk0boot1` fixture, executes `option-a2-ffx00 revert --restore-erased-fill` + `boot1` scrub with zero guest OS running, and asserts **byte-for-byte identical SHA-256** (`0 bytes different`) across the entire `22,908,928 B` `/dev/ffx00` image and `mmcblk0boot1`!

---

## 4. The Complete 0 → 100% Onboarding Journey

### Stage 1 (`0% → 20%`): Confirm Your Car Is Supported
`mzd-kit` supports **Gen-1 Mazda Connect** head units — the upright freestanding **7″ (`800×480`) tablet screen** perched on top of the dash with the center-console Commander knob:
- **Mazda3** (2014–2018 — primary real-car verified platform)
- **Mazda6** (2016–2021) · **CX-3** (2016–2021) · **CX-5** (2016–2020) · **CX-9** (2016–2020)
- **MX-5 Miata** (2016–2023) · **Mazda2 / Scion iA / Toyota Yaris iA** (2016–2020)
- **Not supported:** Gen-2 widescreen `8.8″ / 10.25″` Mazda Connect systems (2019+ Mazda3, CX-30, CX-50, 2021+ CX-5/CX-9, 2024+ MX-5).
- **Stock firmware eras supported with zero serial cables:**
  - `74.00.324A+` (modern bone-stock via MIT-licensed `jci-autoupdate` FAT32 USB trigger)
  - `v55`–`59.00.449` (classic native USB `tweaks.sh` autorun)

### Stage 2 (`20% → 45%`): Build & Test Locally on Your Laptop (`mzd-vm`)
You do **not** need a spare dashboard, serial cables, or Linux kernel compiles to build an OS:

```bash
# 1. Run the starter template inside the native 800x480 graphical simulator
#    (macOS Cocoa, Linux Wayland-only, or Windows — zero X11)
cargo run --release --bin mzd-vm -- run --gui -- cargo run --bin hello-cmu

# 2. Run headless scripted verification + PNG screenshot capture
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'
```

- Browse [`docs/CAPABILITIES.md`](CAPABILITIES.md) to see everything the car exposes in plain English.
- Follow [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) for the copy-paste ARMv7 cross-compile (`rust:1-bullseye`, glibc `<= 2.34`) and `mzd-check elf` / `mzd-check package` ABI gates.
- **Plain Linux graphics (`mzd-display` is optional):** On the car, display output is standard Linux DRM/KMS + GBM/EGL/GLES2 — SDL2, Slint, or raw `libdrm` all work directly. The optional `mzd-display` crate (zero toolkit/scene graph, raw `drm_fd`/`egl_display` escape hatches) simply saves ~400 lines of Mazda `card0`/`card1` DRM + Reverse `drop_master` + `mzd-vm` simulator glue.
- Remember: safe defaults (automatic Reverse backup camera, day/night brightness, `DO_WDI` watchdog, clean ACC-OFF) work out of the box via the optional `mzdd` daemon, while opting out (`CAP_REVERSE_RENDER = 1`) or disabling `mzdd` via `libmzd` gives you full zero-interference control.

### Stage 3 (`45% → 70%`): First In-Car Test with Live-USB ("Live CD")
Zero writes to SPI-NOR, `/dev/ffx00`, or internal eMMC `mmcblk0`:

1. **One-time zero-serial USB bootstrapper** (adds the reversible `stage_1.sh` hook):
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir /path/to/FAT32_BOOTSTRAP_USB
   ```
   Plug the bootstrapper USB stick into your Mazda while Stock is running; wait for confirmation, then unplug. *(Skip this step if you already have a compatible bootstrap hook installed.)*
2. **Pack your OS onto a FAT32 Live-USB stick (`< 1 s`, zero kernel compile)** using the matching `mzd-kit-base-<VERSION>.tar.zst` from GitHub Releases (see [`docs/VERSIONING.md`](VERSIONING.md) for the `mzd-kit-base` ↔ SDK crate compatibility matrix):
   ```bash
   cargo run --release --bin mzd-pack -- lock \
     --base mzd-kit-base-<VERSION>.tar.zst --kit-version <VERSION> \
     --profile fastboot-emmc-boot1 --out mzd-kit.lock

   cargo run --release --bin mzd-pack -- pack \
     --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base-<VERSION>.tar.zst \
     --format live-usb --out /path/to/FAT32_LIVE_USB

   cargo run --release --bin mzd-pack -- verify --dir /path/to/FAT32_LIVE_USB
   cargo run --release --bin mzd-boot -- verify-bundle --boot-dir /path/to/FAT32_LIVE_USB
   ```
3. **Plug into your Mazda and drive:**
   - Boots cleanly in `~12 s` straight from USB into RAM (`tmpfs`), with zero internal kernel/eMMC writes.
   - **Want drive logs?** Drop an empty 0-byte `MZD_DRIVE_DIAG` file on the FAT32 thumb drive to collect zero-secret logs (`mzd-drive-logs/latest/`).
   - **Want Stock back immediately?** Just unplug the thumb drive and restart.

### Stage 4 (`70% → 90%`): Optional Fast-Boot (`mzd-boot`) for Instant Daily Driving
Once you love your OS and want **`~1.7 s` kernel / `~3.3 s` cold boot** with no USB stick permanently plugged into your console:

1. **Run read-only preflight first (zero writes):** Verify your SPI-NOR bootloader allowlist (`mtd0`/`mtd2`/`mtd3`) and save a copy of your `512 B` `factory-sector0.bin` backup onto your laptop/USB before touching `/dev/ffx00`.
2. **Pack a Split-TOOB bundle (`--format split-toob` or `--format both`):**
   ```bash
   cargo run --release --bin mzd-pack -- pack \
     --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base-<VERSION>.tar.zst \
     --format split-toob --out dist/split-toob
   ```
3. **Install atomically** via `option-a2-ffx00 install` (writes unused tail sectors `8,192+`, SHA-256 verifies readback and untouched Stock sectors `1..=7,788`, then flips Sector 0 atomically last).
4. **Keep rapid USB dev iteration:** Even with Fast-Boot installed, plugging in any packed FAT32 Live-USB stick overrides internal boot in `~12 s` so you can test new builds without re-flashing.

### Stage 5 (`90% → 100%`): Return to Stock or Uninstall Anytime
- **Temporary Stock session (keep `mzd-boot` installed):** Unplug USB (Mode A), drop a 0-byte `boot-stock` file on any FAT32 USB stick (Mode B), hold `Back + Nav` for `5 s` (when `mzdd` is active), or run `mzd-boot reboot-stock`.
- **Permanent 0-byte-diff uninstall:** Follow [Section 3](#3-guaranteed-0-byte-diff-revert-to-100-factory-stock-os-independent--zero-bootloader-bloat) above — guaranteed 0 bytes different from factory Stock, completely independent of the loaded OS.

---

## Related Guides

- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Developer quickstart, `mzd-vm` scripting DSL, ARMv7 cross-compile, and `mzd-pack` reference
- [`docs/CAPABILITIES.md`](CAPABILITIES.md) — Plain-English capability catalog with honest verification tiers
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — eMMC wear stewardship (`tmpfs` + SD/USB), `410 ms` ACC-OFF rail drop, `1970` clock/TLS traps, and safety opt-outs
- [`boot/docs/architecture.md`](../boot/docs/architecture.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Low-level `mzd-boot` hardware invariants (`INV-01`..`INV-08`) and SPI-NOR allowlist hashes
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Lean, strictly OS-agnostic `mzd-boot` bundle & escape-hatch contract
- [`AGENTS.md`](../AGENTS.md) — Non-negotiable zero-brick hardware invariants and the 7 Design Principles
