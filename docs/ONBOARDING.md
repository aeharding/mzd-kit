# Onboarding, Zero-Brick Safety & 0-Byte-Diff Reversibility

> **Start here if you're coming in cold.** No serial cables, no soldering, and no kernel builds required. This guide explains how `mzd-kit` keeps your Gen-1 Mazda unbrickable in plain English, walks through the **four real-world stories** (Try → Install → Something Broke → Switch or Restore Factory), and lists the exact storage footprint so you know which bytes change and which never can.
>
> *Just looking for the day-to-day bootloader controls (`Hold Back`, `★` default, first-time install tips, or `Restore Factory`)? Jump straight to the standalone **[`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)**.*

```text
Story 1 · Try                       ──►  Boot from a regular USB stick (zero internal installs)
Story 2 · Install (~3.15 s boot)    ──►  Two-Stage p3 (RO Stage 2) + p4 single OS slot; Stock kept intact
Story 3 · Something Broke?          ──►  Hold Back while booting (or 3-strike trial -> Stage 2 / Stock)
Story 4 · Switch or Restore Factory ──►  ~10–25 s atomic OS swap, or 0-byte-diff Restore Factory (zero laptop)
```

---

## First: Does My Car Work?

`mzd-kit` works on **Gen-1 Mazda Connect** head units — the upright freestanding **7″ (`800×480`) screen** sitting on top of the dash with the center-console Commander knob:

- **Mazda3** (2014–2018 — primary real-car verified platform)
- **Mazda6** (2016–2021) · **CX-3** (2016–2021) · **CX-5** (2016–2020) · **CX-9** (2016–2020)
- **MX-5 Miata** (2016–2023) · **Mazda2 / Scion iA / Toyota Yaris iA** (2016–2020)
- **Not supported:** Newer Gen-2 widescreen `8.8″ / 10.25″` systems (2019+ Mazda3, CX-30, CX-50, 2021+ CX-5/CX-9, 2024+ MX-5).
- **Zero-serial factory firmware support:** Modern bone-stock `74.00.324A+` (via zero-serial USB autoupdate) and classic `v55`–`59.00.449` (native USB autorun).

---

## Why Your Car Can't Be Bricked (Plain English)

Your Mazda's dashboard computer does not keep everything in one fragile file. Its storage is split across separate physical chips and kernel-locked regions:

1. **Mazda's permanent factory bootloader chip** *(like a PC's motherboard BIOS — technical ref: 8 MiB SPI-NOR `mtd0..mtd8`)*:
   - Starts the hardware every time you turn the key.
   - **`mzd-kit` NEVER writes a single byte here.** The Linux kernel disables the chip's hardware controller and compiles out all write drivers, and automated safety gates block any flash-write tools anywhere in the repo.
2. **One-time processor factory fuses** *(technical ref: i.MX6Q OCOTP eFuses)*:
   - Permanent silicon settings programmed at the factory.
   - **`mzd-kit` NEVER touches them** — the hardware interface is permanently disabled.
3. **Your factory car settings & pairings** *(internal eMMC `mmcblk0p2`, `572 MiB`)*:
   - Holds your vehicle configuration, Bluetooth pairings, and licenses.
   - **0 bytes changed forever** — enforced kernel-read-only in every mode, alongside whole-disk `mmcblk0` MBR, `mmcblk0boot0`, and `mmcblk0rpmb`.
4. **Mazda Connect's voice/media partition (`mmcblk0p1`) & Two-Stage partitions (`p3` RO Stage 2 + `p4` OS):**
   - **Trying** from USB never touches internal eMMC at all.
   - **First-time Install** runs 4 upfront read-only Storage Guards (`>= 11.0 V`), backs up `mmcblk0p1` to a SHA-256-verified `.tar` archive (`MZD_RECOVERY/`) flushed synchronously to your USB/SD drive before changing a single byte on the car, shrinks only the unused slack inside `p1` (leaving generous free space for Mazda updates), and carves two `4 MiB`-aligned partitions: a fixed **`16 MiB` kernel-RO `mmcblk0p3`** (Pure-Stock-`3.0.35` Stage 2 rescue + your car's own Stock backups) and **`mmcblk0p4`** (`512–1,968 MiB` depending on region) holding your single installed OS (`p4:/mzd-boot/os/`) + atomic-update staging headroom + `persist/`. During normal driving, `p1`, `p2`, `p3`, the MBR, and `p4:/mzd-boot/os/rootfs` are all **read-only (`ro`)**.
5. **Mazda Connect's factory system image** *(internal flash partition `/dev/ffx00`, dynamically probed; `21.8 MiB` on `74.00.324A`)*:
   - Factory **Mazda Connect** only uses the low sectors (`1..=7,788`, `3.99 MiB` on `74.00.324A`), leaving `~17.8 MiB` of unused empty space.
   - **Tiny bare-metal Stage 1 `mzd-boot` (`~77 KiB`) lives alone in that unused tail** (`1.85–2.06 s` flash!) and only ever runs standalone at boot — never inside a running OS — while factory **Mazda Connect** stays 0 bytes changed and SHA-256 verified before and after every write. Updating Stage 1 uses a **3-step Stock-first rule** (flipping Sector 0 back to factory **Mazda Connect** first before writing), and normal OS updates don't touch `/dev/ffx00` or `p1` at all!

### What This Boundary Means Above the Bootloader
`mzd-kit` locks down the unbrickable hardware boundary at boot — and gives you **full Linux root freedom everywhere above it** (no sandbox, no `[permissions]` wall, no stripped capabilities). Even if a custom OS crashes on startup, disables `mzdd`, or runs `rm -rf /`, Mazda's permanent factory bootloader chip, factory **Mazda Connect**, and your factory car settings remain completely intact.

---

## Story 1: Try from USB (Zero Internal Install)

Want to test an OS on your laptop first, or try it in your car without installing anything internally?

### Optional Step 0 — Test on Your Laptop (`mzd-vm`)
If you're building or customizing an OS, you never need spare dashboard hardware or Linux kernel builds:

```bash
# Run the starter OS inside the native 800x480 graphical simulator
# (macOS Cocoa, Linux Wayland-only, or Windows — zero X11)
cargo run --release --bin mzd-vm -- run --gui -- cargo run --bin hello-cmu

# Run headless automated checks + live interlock verification
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'
```

- Browse [`docs/CAPABILITIES.md`](CAPABILITIES.md) for everything the car exposes in plain English.
- See [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) for ARMv7 cross-compiling, regional `mmcblk0p4` size budgets, optional `boot/install-tips.txt`, and `mzd-display` (plain Linux DRM/KMS + GBM/EGL/GLES2 works directly; `mzd-display` is a tiny optional helper).

### Boot in Your Car from a Regular FAT32 USB Stick
Zero writes to Mazda's permanent factory bootloader chip, factory **Mazda Connect**, or internal eMMC:

1. **First time only on bone-stock Mazda Connect:** Prepare the tiny reversible USB bootstrapper stick on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir /path/to/FAT32_BOOTSTRAP_USB
   ```
   Plug it into your Mazda while **Mazda Connect** is running, wait for confirmation, and unplug. *(Skip this step if you already have `mzd-boot` installed — plugged-in USB drives are detected automatically when parked!)*
2. **Copy or pack onto a FAT32 USB stick (`< 1 s`, zero kernel compile)** using the matching `mzd-kit-base-<VERSION>.tar.zst` from GitHub Releases (see [`docs/VERSIONING.md`](VERSIONING.md)):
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
   - **On a bone-stock car with the USB bootstrap hook:** Boots straight from the USB stick into RAM in `~12 s` with zero internal writes.
   - **If you already have a system installed:** Plugging in a verified USB drive while parked opens a calm 1-screen Commander-only popup (**`<Name> on USB`** → `Cancel` · **`Try`** · `Install`). Pick **`Try`** to test live without touching your installed slot. *(Reverse gear, starting to drive, turning off the car, or unplugging the USB drive dismisses the popup in `<= 15 ms`.)*
   - **Want drive logs?** Drop an empty 0-byte `MZD_DRIVE_DIAG` file on the USB stick to save zero-secret logs under `mzd-drive-logs/latest/`.
   - **Done trying?** Unplug the USB stick and restart — you're right back to **Mazda Connect** (or your installed system).

---

## Story 2: Install for Daily Driving (`~3.15 s` Live-Proven Cold Boot)

**Try** from USB is for kicking the tires. **Install** is the real daily-driver setup: tiny bare-metal Stage 1 **`mzd-boot`** (`~77 KiB`, `MZB1 v2`) lives alone in unused boot flash (`/dev/ffx00`), Stage 2 rescue + Stock backups live on kernel-RO `16 MiB` `mmcblk0p3`, and your system lives in `p4:/mzd-boot/os/` — cold-booting in **`~3.15 seconds`** (live-proven with zero `boot1` writes `mzb_w = 0` and Mesa `24.0.9` tmpfs shader cache) with **no USB stick permanently occupying your console**.

### How to Install (Zero Serial Cables)
1. **Put a verified bundle on a single FAT32 USB stick** (downloaded from a release or packed with `mzd-pack`). Make sure the USB stick (or a writable dash SD card) has at least `3 GB` free for the first-time temporary backup. In `cmu-boot.toml`, `name` and short `version` (`<= 24` ASCII chars) are both optional (`mzd-boot` formats `<Name> <Version>`, or falls back cleanly to `<unnamed>`).
2. **Plug the USB stick into your Mazda while parked (`>= 11.0 V`):**
   - **From Mazda Connect or a running custom system (safe default `GUEST_CAP_BOOT_UI = 0`):** A calm 1-screen popup appears (**`<Name> on USB`** → `Cancel` · `Try` · **`Install`**). Choosing **`Install`** reboots cleanly straight into standalone Stage 2 `mzd-boot`'s confirmation screen (OS title + optional muted `Current → New` line + **`Exit`/`Cancel`** · **`Install`**; pressing **`Exit`** triggers an instant `WDOG1` reset straight back to your default system).
   - **Or directly from the `Hold Back` `mzd-boot` menu:** Plug the USB stick in live, choose **`Install <Name>`**, and confirm **`Install`**.
3. **Wait for the calm progress screen to complete:**
   - **First-time Install** runs all 4 upfront read-only Storage Guards (`>= 11.0 V`) and creates `p3` + `p4` once alongside Mazda Connect: measured **`5m 44s`** (`343.70 s`) on NA `877 MiB` `p1` with a single FAT32 USB stick (EU `~2.4 GiB` proportionally **`~15–18 min`**, comfortably inside Mazda's ~25-min ACC shutoff; live `%`, smooth ETA, and optional OS-sourced `boot/install-tips.txt` shown on screen). Still, while **`Do not turn off the car or remove USB/SD.`** is shown, **keep the engine running — or press the brake pedal / open the driver door every 5 minutes** so ACC shutoff never trips.
   - **All future updates & switches** take only **`~10–25 seconds`** via power-cut-safe atomic `os.next → os` swap on `mmcblk0p4` with **0 Mazda `p1` / NAND writes** (plus only **`~2 s`** when updating Stage 1 itself via the 3-step Stock-first overwrite)!
   - Installing or updating automatically sets the **`★` default** to your newly installed system. When **`Install Complete`** appears, **unplug the USB stick first** (which unlocks **`Restart`**) and press **`OK`** to boot straight into your new system!

---

## Story 3: Something Crashed or the Screen Went Black — What Do I Do?

You never need a laptop or serial cable to get your dashboard back. Remember **one universal shortcut**:

> ### One Universal Shortcut: **Hold `Back` while booting**
> Hold the Commander **`Back`** button while the car starts up — or trigger Mazda's built-in **10-second `Back + Nav + Mute` hard reset** and hold **`Back`** as the screen restarts.

That opens standalone, minimalist monochrome **`mzd-boot`** (full guide: [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)):

- **`0 ms` overhead on normal boot:** If you aren't holding `Back`, `mzd-boot` never opens the display — your default system starts immediately.
- **100% ghost-touch immune + day/night brightness:** Strictly **Commander knob only** (`Rotate · OK · ★ Default · Back`), automatically dimmed for night driving. Press the physical **`★` (Favorites)** button (`0x00a9`) on **`Boot <Name>`** or **`Boot Mazda Connect`** to switch which system boots by default.
- **Automatic 3-strike trial & Recovery (`MZB1 v2`):** Every newly installed or updated build boots under active 3-strike trial protection (`trial_pending = 1`). If it fails to confirm healthy 3 times, Stage 1 automatically opens Stage 2 Recovery (**`<Name> couldn't start. Booting Mazda Connect in 12 s.`**) with **`Boot Mazda Connect`**, **`Retry <Name>`**, and **`Restore Factory`**.
- **Unbreakable from inside your custom system:** Because `mzd-boot` only ever runs standalone at boot, `p4:/mzd-boot/os/rootfs` mounts **read-only (`ro`)** during driving, and `p1`/`p2`/`p3`/MBR are unconditionally kernel-locked read-only forever (Patch `0010`), even a runaway system that crashes or runs `rm -rf /` cannot break **`Hold Back`** recovery off `p3`. *(Dropping a 0-byte `boot-stock` file on any FAT32 thumb drive also jumps straight to **Mazda Connect** headlessly.)*
- **Power-cut safety (`MZD_RECOVERY/`):** During first-time Install or **Restore Factory**, `MZD_RECOVERY/p1-backup.tar` + `mbr-factory.bin` + `ffx00-sector0.bin` + `journal.toml` are SHA-256 verified and flushed synchronously (`sync(2)+fsync(blkdev)`) before any car byte changes and are never deleted until `fsck.relfs` + committed verification succeed. Restarting with the same USB/SD drive resumes cleanly — and an official Mazda `.up` firmware USB remains an ultimate nuclear fallback.

> **Honest boundary note (Design Principle #7):** The `Hold Back` menu, 3-strike trial fallback, and `boot-stock` escape belong to standalone `mzd-boot` shipped in `mzd-kit-base` / `mzd-pack` bundles, so every custom OS gets unbreakable recovery automatically. If a kernel hacker manually bypasses `mzd-boot` and flashes a raw custom kernel directly into `/dev/ffx00`, Mazda's permanent factory bootloader chip and factory **Mazda Connect** kernel sectors still remain untouched, though that custom kernel owns its own boot menu or serial recovery.

---

## Story 4: Switch, or Sell the Car (0-Byte-Diff Restore Factory)

> **Never use Restore Factory just to update or switch — just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

### Updating or Switching — `~10–25 s`
You do **not** need to run **Restore Factory** first:
1. Put the new release on a FAT32 USB stick and plug it in while parked (choosing **`Install`** on the 1-screen popup reboots cleanly in `~2 s` straight to `mzd-boot`'s confirm screen) or live inside the **`Hold Back`** `mzd-boot` menu.
2. Confirm **`Install`** on the confirmation screen (showing **`Current → New`**, **`Cancel`** focused by default).
3. It stages cleanly into `p4:/mzd-boot/os.next/`, SHA-256 verifies, performs a power-cut-safe 2-rename atomic swap (`os → os.prev`, `os.next → os`) in **`~10–25 seconds`** with **0 Mazda `p1` / NAND writes** (`/dev/ffx00` skipped whenever Stage 1's hash already matches, or `~2 s` via the 3-step Stock-first overwrite when updating Stage 1; `★` default updates automatically), then requires unplugging USB before **`Restart`**.

### Selling the Car / Returning to 100% Bone-Stock (**Restore Factory**, Zero Laptop Needed)

#### If You Installed a System
1. **Plug in any ordinary FAT32 USB drive (or writable dash SD card) with `>= 3 GB` free** — it leaves all your existing files untouched, requires zero laptop prep, and ignores hardware-locked OEM Mazda Navigation SD cards automatically.
2. **Hold `Back` while booting** — or choose **`Boot Options…`** / **`Restore Factory`** from Settings (which reboots cleanly in `~2 s` straight to Stage 2 `mzd-boot`; pressing **`Exit`** / **`Cancel`** returns straight back to your default system via instant `WDOG1` reset).
3. Select **`Restore Factory`** → on **`Restore Factory?`** (`Removes <Name> <Ver> and mzd-boot.`, **`Cancel`** focused by default), wait for **`USB drive ready for temporary backup.`** *(or **`SD card ready for temporary backup.`**)* and confirm **`Restore Factory`** (requires `>= 11.0 V`).
4. **Keep the engine running — or press the brake pedal / open the driver door every 5 minutes** while **`Restoring Factory`** displays live `%` and smooth ETA (**`Do not turn off the car or remove USB/SD.`**, measured **`5m 39s`** / `338.71 s` on NA `877 MiB` `p1`; EU `~2.4 GiB` proportionally longer).
5. **There is no "empty `mzd-boot`" half-state.** In strict power-cut-safe order, `mzd-boot`:
   1. Streams shrunk `p1` to `MZD_RECOVERY/p1-backup.tar` + SHA-256 verifies + syncs physical USB/SD (**0 car writes yet**).
   2. Restores factory `/dev/ffx00` Sector 0 **first** (car already boots bone-stock **Mazda Connect** immediately).
   3. Wipes `/dev/ffx00` tail back to exact `0xFE` erased bytes.
   4. Restores the exact `512 B` factory `mmcblk0` MBR (`p3`/`p4` removed), expands & extracts full factory `p1`, and verifies `fsck.relfs` + SHA-256 + committed metadata.
   5. Scrubs `mmcblk0boot1` back to its exact recorded factory fill (`0x00`/`0xFF`, `PARTITION_ACCESS = 0`) and deletes temporary `MZD_RECOVERY/`.
6. Unplug the USB/SD drive (unlocking **`Restart`**) and press **`OK`** — the car restarts straight into **100% bone-stock Mazda Connect (`BONE_STOCK_FLASH_EXACT_MATCH=3/3`, 0 bytes different across every chip and partition).**

#### If You Only Ever Used "Try from USB" (USB Bootstrap Hook Only)
1. Unplug your USB stick — **Mazda Connect** already boots natively.
2. To remove the tiny reversible bootstrap hook too (0 bytes different), create an uninstall USB stick on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh \
     --out-dir /path/to/FAT32_USB --uninstall-mode
   ```
   *(Writes the 0-byte `UNINSTALL_MZD_BOOTSTRAP` trigger; also cleanly removes any legacy bootstrap hooks.)*
3. Plug it into your Mazda while **Mazda Connect** is running. It restores `/jci/scripts/stage_1.sh` byte-for-byte from `.mzd-boot-orig`, deletes the hook and backup files, and leaves **0 bytes different** everywhere.

---

## Technical Reference: Exact Storage Footprint & CI Proof

Every storage chip and partition on a Gen-1 Mazda Connect CMU, compared side by side:

| Car Storage Area *(Technical Ref)* | Size | Try (from USB) | Install (Two-Stage `mzd-boot` + `p3`/`p4`) | After Restore Factory |
| --- | ---: | --- | --- | --- |
| **Mazda's permanent factory bootloader chip** *(SPI-NOR `mtd0..mtd8`, IBS/IBC)* | `8 MiB` | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Processor factory fuses** *(OCOTP eFuses)* | Silicon | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Factory car settings & pairings** *(`mmcblk0p2` `/tmp/mnt/data_persist`)* | `572 MiB` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO forever)* | Never touched |
| **Factory eMMC hardware boot0 & RPMB** *(`mmcblk0boot0`, `rpmb`)* | `1 MiB+` | **0 bytes changed** | **0 bytes changed** *(permanently off-limits)* | Never touched |
| **Internal eMMC partition table** *(`mmcblk0` MBR)* | `512 B` | **0 bytes changed** | **Reversible `p1` shrink + `p3`/`p4` entries** *(kernel hard-RO at runtime; exact factory `512 B` MBR saved)* | Byte-exact factory `512 B` MBR restored |
| **Factory Mazda Connect voice/media** *(`mmcblk0p1` `/tmp/mnt/resources`)* | `3,180 MiB` *(factory)* | **0 bytes changed** | **Unused slack reclaimed once; all files SHA-256 verified & kernel hard-RO** *(keeps `+214–373 MiB` free)* | Expanded back to full factory size & verified |
| **Stage 2 rescue & factory store** *(`mmcblk0p3`, `ext4`)* | `16 MiB` *(fixed)* | **Not created** | **Pure-Stock-`3.0.35` Stage 2 + car's own Stock backups** *(unconditionally kernel-locked RO forever)* | Removed completely (`p1` expanded back) |
| **Dedicated Custom OS partition** *(`mmcblk0p4`, `ext4`)* | `512–1,968 MiB` *(by region)* | **Not created** | **Single OS slot (`os/`) + atomic `os.next/` headroom + `persist/`** *(rootfs mounted `ro`; Patch `0010` LBA fence)* | Removed completely (`p1` expanded back) |
| **Unused eMMC auxiliary slot** *(`mmcblk0boot1` — untouched by Stock)* | `1–4 MiB` | **0 bytes changed** | **Atomic `MZB1 v2` (`mzb_w = 0` steady-state) + mirrored `MZF1` factory anchor** | Scrubbed to exact recorded factory fill (`0x00`/`0xFF`), `PARTITION_ACCESS = 0` |
| **Factory Mazda Connect kernel & initrd** *(NAND `/dev/ffx00` Stock `TOOB` window)* | `3.99 MiB` | **0 bytes changed** | **0 bytes changed** *(dynamically probed & SHA-256 verified before & after)* | Never touched |
| **Boot pointer & empty flash tail** *(NAND `/dev/ffx00` Sector 0 + dynamic tail)* | `512 B` + `~17.8 MiB` | **0 bytes changed** | **Tiny `~77 KiB` Stage 1 `mzd-boot` ONLY (`1.85–2.06 s` flash; 3-step Stock-first updates)** | Sector 0 restored **first**; tail wiped back to exact `0xFE` fill |
| **Mazda Connect startup script** *(`/dev/ffx01p1` `/jci/scripts/`)* | RelFS | **1 isolated block in `stage_1.sh` + hook + `.mzd-boot-orig` backup** | **0 bytes changed** | Byte-exact `.mzd-boot-orig` restored; hook & backup deleted |

### Automated Offline & Real-Silicon 0-Byte-Diff Proof
Both Try-hook removal and Two-Stage `Restore Factory` (including `MZD_RECOVERY/` power-cut resume) are verified on every commit with zero custom OS running by [`scripts/test-stock-revert-0byte.sh`](../scripts/test-stock-revert-0byte.sh) and the `mzd-boot-layout` / `mzd-option-a2-ffx00` test suites, and confirmed on real **2016 Mazda3 (`74.00.324A` NA `877 MiB` `p1`)** silicon (`5m 44s` first-time install, `3m 51s` Attempt #1 post-MBR hard `0.000 W` power-cut Resume, `5m 39s` **Restore Factory** with `BONE_STOCK_FLASH_EXACT_MATCH=3/3` zero-byte-diff proof). See [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md).

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — Deep engineering reference: atomic cutover, 4 Storage Guards, Patch `0010` / Stage 1 locks, verified hardware matrix & DPS-150 bench proofs
- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md) — Standalone, system-agnostic user guide for `Hold Back`, `★` default, live USB hotplug, `Restore Factory`, and `MZD_RECOVERY/` power-cut safety
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Developer quickstart, `mzd-vm` simulator & scripting DSL, regional `mmcblk0p4` budgets, optional `boot/install-tips.txt`, `GUEST_CAP_BOOT_UI` opt-out, optional `mzd-display`, ARMv7 cross-compile, and `mzd-pack` reference
- [`docs/CAPABILITIES.md`](CAPABILITIES.md) — Plain-English capability catalog with honest verification tiers
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, Mesa `24.0.9` tmpfs shader cache, regional `mmcblk0p4` space budgets, `410 ms` ACC-OFF rail drop, `1970` clock/TLS traps, and safety opt-outs
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Lean, strictly OS-agnostic `mzd-boot` bundle, `cmu-boot.toml`, and revert contract
- [`boot/docs/architecture.md`](../boot/docs/architecture.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Low-level hardware invariants (`INV-01`..`INV-08`) and factory bootloader allowlist hashes
- [`AGENTS.md`](../AGENTS.md) — Non-negotiable zero-brick hardware invariants and the 7 Design Principles
