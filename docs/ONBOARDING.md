# Onboarding, Zero-Brick Safety & 0-Byte-Diff Reversibility

> **Start here if you're coming in cold.** No serial cables, no soldering, and no kernel builds required. This guide explains how `mzd-kit` keeps your Gen-1 Mazda unbrickable in plain English, walks through the **four real-world stories** (Try → Install → Something Broke → Switch or Uninstall), and lists the exact storage footprint so you know which bytes change and which never can.
>
> *Just looking for the day-to-day bootloader controls (`Hold Back`, `★` default OS, first-time install tips, or Option 2A uninstall)? Jump straight to the standalone **[`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)**.*

```text
Story 1 · Try                   ──►  Boot an OS from a regular USB stick (zero internal installs)
Story 2 · Install (~2–3 s)      ──►  Dedicated A/B OS partition (mmcblk0p3); Mazda Connect kept intact
Story 3 · Something Broke?      ──►  Hold Back while booting (or 3× A/B auto-rollback & Recovery)
Story 4 · Switch or Uninstall   ──►  ~55 s A/B OS swap, or 0-byte-diff Uninstall (zero laptop needed)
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
4. **Mazda Connect's voice/media partition (`mmcblk0p1`) & dedicated custom OS partition (`mmcblk0p3`):**
   - **Trying** from USB never touches internal eMMC at all.
   - **First-time Install** safely backs up `mmcblk0p1` to a SHA-256-verified `.tar` archive (`MZD_RECOVERY/`) on your USB/SD drive before changing a single byte on the car, shrinks only the unused slack inside `p1` (leaving generous free space for Mazda updates), and carves a dedicated `mmcblk0p3` partition with symmetric **A/B OS slots** (`512 MiB`–`1,985 MiB` depending on region). During normal driving, `p1`, `p2`, the MBR, and your active `mmcblk0p3` OS slot are all mounted **read-only (`ro`)**.
5. **Mazda Connect's factory system image** *(internal flash partition `/dev/ffx00`, `21.8 MiB`)*:
   - Factory **Mazda Connect** only uses the first `~3.8 MiB` (`sectors 1..=7,788`), leaving `~18 MiB` of unused empty space.
   - **Tiny standalone `mzd-boot` lives alone in that unused tail (`~5.5–6 MiB`)** while factory **Mazda Connect** stays 0 bytes changed and SHA-256 verified before and after every write. Updating `mzd-boot` uses a **3-step Stock-first rule** (flipping Sector 0 back to factory **Mazda Connect** first before writing), and normal OS updates don't touch `/dev/ffx00` at all!

### What This Boundary Means Above the Bootloader
`mzd-kit` locks down the unbrickable hardware boundary at boot — and gives you **full Linux root freedom everywhere above it** (no sandbox, no `[permissions]` wall, no stripped capabilities). Even if a custom OS crashes on startup, disables `mzdd`, or runs `rm -rf /`, Mazda's permanent factory bootloader chip, factory **Mazda Connect**, and your factory car settings remain completely intact.

---

## Story 1: Try an OS from USB (Zero Internal Install)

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
- See [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) for ARMv7 cross-compiling, regional `mmcblk0p3` size budgets, and `mzd-display` (plain Linux DRM/KMS + GBM/EGL/GLES2 works directly; `mzd-display` is a tiny optional helper).

### Boot in Your Car from a Regular FAT32 USB Stick
Zero writes to Mazda's permanent factory bootloader chip, factory **Mazda Connect**, or internal eMMC:

1. **First time only on bone-stock Mazda Connect:** Prepare the tiny reversible USB bootstrapper stick on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir /path/to/FAT32_BOOTSTRAP_USB
   ```
   Plug it into your Mazda while **Mazda Connect** is running, wait for confirmation, and unplug. *(Skip this step if you already have `mzd-boot` installed — plugged-in USB OS sticks are detected automatically when parked!)*
2. **Copy or pack your OS onto a FAT32 USB stick (`< 1 s`, zero kernel compile)** using the matching `mzd-kit-base-<VERSION>.tar.zst` from GitHub Releases (see [`docs/VERSIONING.md`](VERSIONING.md)):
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
   - **On a bone-stock car with the USB bootstrap hook:** Boots straight from the USB stick into RAM in `~12 s` with zero internal OS writes.
   - **If you already have an OS installed:** Plugging in a verified USB OS stick while parked opens a calm Commander-only popup (**`<Name> on USB`** → `Cancel` / **`Try`** / `Install`). Pick **`Try`** to test it live without touching your installed OS. *(Reverse gear, starting to drive, turning off the car, or unplugging the USB stick dismisses the popup in `<= 15 ms`.)*
   - **Want drive logs?** Drop an empty 0-byte `MZD_DRIVE_DIAG` file on the USB stick to save zero-secret logs under `mzd-drive-logs/latest/`.
   - **Done trying?** Unplug the USB stick and restart — you're right back to **Mazda Connect** (or your installed OS).

---

## Story 2: Install for Daily Driving (`~2.0 s` `switch_root` / `~3.0 s` Cold ACC-On)

**Try** from USB is for kicking the tires. **Install** is the real daily-driver setup: tiny standalone **`mzd-boot`** lives in unused boot flash (`/dev/ffx00`), while your OS lives in a dedicated read-only **A/B slot on `mmcblk0p3`** and boots in **`~2.0 seconds` via `switch_root` (`~3.0 s` from cold ACC-on)** — or **`+1–1.5 s` warm-`kexec`** for 3rd-party OSes bringing their own custom kernel — with **no USB stick permanently occupying your console**.

### How to Install (Zero Serial Cables)
1. **Put a verified OS bundle on a FAT32 USB stick** (downloaded from an OS release or packed with `mzd-pack` / `mzd-carrier pack`). Make sure the USB stick (or a writable dash SD card) has at least `3 GB` free for the first-time backup step. In `cmu-boot.toml`, `name` and short `version` (`<= 24` ASCII chars) are both optional (`mzd-boot` formats `<Name> <Version>`, or falls back cleanly to `<unnamed>`).
2. **Plug the USB stick into your Mazda while parked:**
   - **From a running OS (safe default `GUEST_CAP_BOOT_UI = 0`):** A calm monochrome Commander-only popup appears (**`<Name> on USB`** → `Cancel` / `Try` / **`Install`**). Rotate to **`Install`**, press OK, and confirm (`Cancel` is focused by default).
   - **Or from the `mzd-boot` menu:** Hold **`Back`** while the car boots with the USB stick plugged in (or plug it in live inside the menu), choose **`Install <Name>`**, and confirm.
3. **Wait for the calm progress screen to complete:**
   - **First-time Install** creates `mmcblk0p3` alongside Mazda Connect (measured **`~12 min`** for full `878 MiB` NA `p1` on a 2016 Mazda3 `74.00.324A`; EU `~2.4 GiB` `p1` proportionally longer; live `%` and dynamic ETA are shown on screen). While **`Do not turn off the car or remove USB/SD.`** is shown, **keep the engine running — or press the brake pedal / open the driver door every 5 minutes** so Mazda's 25-minute ACC auto-shutoff never trips.
   - **All future updates & OS switches** take only **`~55 seconds`** straight to the inactive A/B slot on `mmcblk0p3` with **zero `p1`/`p2` writes** (plus `~36 s` only when updating `mzd-boot` itself via the 3-step Stock-first overwrite)!
   - Installing or updating a Custom OS automatically sets the **`★` default** to your newly installed OS. Unplug the USB stick when the car restarts and enjoy!

---

## Story 3: Something Crashed or the Screen Went Black — What Do I Do?

You never need a laptop or serial cable to get your dashboard back. Remember **one universal shortcut**:

> ### One Universal Shortcut: **Hold `Back` while booting**
> Hold the Commander **`Back`** button while the car starts up — or trigger Mazda's built-in **10-second `Back + Nav + Mute` hard reset** and hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu (full guide: [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)):

- **`0 ms` overhead on normal boot:** If you aren't holding `Back`, `mzd-boot` never opens the display — your default OS starts immediately.
- **100% ghost-touch immune + day/night brightness:** Strictly **Commander knob only** (`Rotate · OK · ★ Default · Back`), automatically dimmed for night driving. Press the physical **`★` (Favorites)** button (`0x00b6`) on **`Boot <Name>`** or **`Boot Mazda Connect`** to switch which OS boots by default.
- **Automatic 3× A/B rollback & Recovery:** If an updated OS fails to start 3 times in a row, `mzd-boot` automatically rolls back to your last-known-good A/B slot — or, if no healthy slot remains, opens the Recovery screen (**`<Name> couldn't start. Booting Mazda Connect in 12 s.`**) and boots factory **Mazda Connect** hands-free.
- **Unbreakable from inside your custom OS:** Because `mmcblk0p3` mounts **read-only (`ro`)** during driving, `p1`/`p2`/MBR are kernel-locked read-only forever, and standalone `mzd-boot` + preserved factory **Mazda Connect** (`/lib/stock/ffx00-stock.bin`) unpack fresh in RAM on every boot, even a runaway OS that crashes or runs `rm -rf /` cannot break **`Hold Back`** recovery. *(Dropping a 0-byte `boot-stock` file on any FAT32 thumb drive also jumps straight to **Mazda Connect** headlessly.)*
- **Power-cut safety (`MZD_RECOVERY/`):** During first-time Install or Uninstall, `MZD_RECOVERY/p1-backup.tar` + `mbr-factory.bin` + `ffx00-sector0.bin` + `journal.toml` are SHA-256 verified before any car byte changes and are never deleted until `fsck.relfs` + 100% readback SHA-256 succeed. Restarting with the same USB/SD drive resumes cleanly — and an official Mazda `.up` firmware USB remains an ultimate nuclear fallback.

> **Honest boundary note (Design Principle #7):** The `Hold Back` menu, A/B rollback, and `boot-stock` escape belong to standalone `mzd-boot` shipped in `mzd-kit-base` / `mzd-pack` bundles, so every custom OS gets unbreakable recovery automatically. If a kernel hacker manually bypasses `mzd-boot` and flashes a raw custom kernel directly into `/dev/ffx00`, Mazda's permanent factory bootloader chip and factory **Mazda Connect** kernel sectors still remain untouched, though that custom kernel owns its own boot menu or serial recovery.

---

## Story 4: Switch OS, or Sell the Car (0-Byte-Diff Uninstall)

### Switching to a Different OS (or Updating) — `~55 s`
You do **not** need to uninstall first:
1. Put the new OS on a FAT32 USB stick and plug it in while parked (or inside the **`Hold Back`** `mzd-boot` menu).
2. Choose **`Install <NewName>`** → confirm **`Install`** (`Overwrites <OldName>.`).
3. The new OS writes straight into the inactive A/B slot on `mmcblk0p3` in **`~55 seconds`** with **0 `p1`/`p2` writes** (`/dev/ffx00` skipped if `mzd-boot`'s hash already matches, or `~36 s` via the 3-step Stock-first overwrite when updating `mzd-boot`; `★` default updates automatically).

### Selling the Car / Returning to 100% Factory Stock (0 Bytes Different, Zero Laptop Needed)

#### If You Installed an OS (**Option 2A Uninstall**)
1. **Plug in any ordinary FAT32 USB drive OR writable dash SD card (`>= 3 GB` free)** — it leaves all your existing files untouched, requires zero laptop prep, and ignores hardware-locked OEM Mazda Navigation SD cards automatically. *(Older pre-`mmcblk0p3` single-image installs unlock Uninstall immediately with zero USB/SD required.)*
2. **Hold `Back` while booting** (or open your OS's Settings if it provides an Uninstall button).
3. Select **`Uninstall <Name>`** → confirm **`Uninstall`** (`Restores stock Mazda Connect.`, with `Cancel` focused by default).
4. **Keep the engine running — or press the brake pedal / open the driver door every 5 minutes** so Mazda's 25-minute ACC auto-shutoff never trips — while the calm progress screen displays live `%` and dynamic ETA (**`Do not turn off the car or remove USB/SD.`**, measured **`~12 min`** for full `878 MiB` NA `p1`; EU `~2.4 GiB` proportionally longer).
5. **There is no "empty `mzd-boot`" half-state.** In strict power-cut-safe order, `mzd-boot`:
   1. Streams shrunk `p1` to `MZD_RECOVERY/p1-backup.tar` + SHA-256 verifies it (**0 car writes yet**).
   2. Restores factory `/dev/ffx00` Sector 0 **first** (car already boots bone-stock **Mazda Connect** immediately).
   3. Wipes `/dev/ffx00` tail back to exact `0xFE` erased bytes.
   4. Restores the exact `512 B` factory `mmcblk0` MBR, expands & extracts full factory `p1`, and verifies `fsck.relfs` + 100% readback SHA-256.
   5. Scrubs `mmcblk0boot1` back to its exact recorded factory fill (`0x00`/`0xFF`, `PARTITION_ACCESS = 0`) and deletes temporary `MZD_RECOVERY/`.
6. The car restarts straight into **100% bone-stock Mazda Connect — 0 bytes different across every chip and partition.**

#### If You Only Ever Used "Try from USB" (USB Bootstrap Hook Only)
1. Unplug your OS USB stick — **Mazda Connect** already boots natively.
2. To remove the tiny reversible bootstrap hook too (0 bytes different), create an Uninstall USB stick on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh \
     --out-dir /path/to/FAT32_USB --uninstall-mode
   ```
   *(Writes the 0-byte `UNINSTALL_MZD_BOOTSTRAP` trigger; also cleanly removes any legacy bootstrap hooks.)*
3. Plug it into your Mazda while **Mazda Connect** is running. It restores `/jci/scripts/stage_1.sh` byte-for-byte from `.mzd-boot-orig`, deletes the hook and backup files, and leaves **0 bytes different** everywhere.

---

## Technical Reference: Exact Storage Footprint & CI Proof

Every storage chip and partition on a Gen-1 Mazda Connect CMU, compared side by side:

| Car Storage Area *(Technical Ref)* | Size | Try (from USB) | Install (Path A: `mzd-boot` + `mmcblk0p3`) | After Uninstall |
| --- | ---: | --- | --- | --- |
| **Mazda's permanent factory bootloader chip** *(SPI-NOR `mtd0..mtd8`, IBS/IBC)* | `8 MiB` | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Processor factory fuses** *(OCOTP eFuses)* | Silicon | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Factory car settings & pairings** *(`mmcblk0p2` `/tmp/mnt/data_persist`)* | `572 MiB` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO forever)* | Never touched |
| **Factory eMMC hardware boot0 & RPMB** *(`mmcblk0boot0`, `rpmb`)* | `1 MiB+` | **0 bytes changed** | **0 bytes changed** *(permanently off-limits)* | Never touched |
| **Internal eMMC partition table** *(`mmcblk0` MBR)* | `512 B` | **0 bytes changed** | **Reversible `p1` shrink + `p3` entry** *(kernel hard-RO at runtime; exact factory `512 B` MBR saved)* | Byte-exact factory `512 B` MBR restored |
| **Factory Mazda Connect voice/media** *(`mmcblk0p1` `/tmp/mnt/resources`)* | `3,180 MiB` *(factory)* | **0 bytes changed** | **Unused slack reclaimed once; all files 100% SHA-256 verified & kernel hard-RO** *(keeps `+230–371 MiB` free)* | Expanded back to full factory size & SHA-256 verified |
| **Dedicated Custom OS partition** *(`mmcblk0p3`, `ext4`)* | `512–1,985 MiB` *(by region)* | **Not created** | **Symmetric A/B OS slots + `persist/`** *(mounted `ro` during driving; immutable kernel LBA fence)* | Removed completely (`p1` expanded back) |
| **Unused eMMC auxiliary slot** *(`mmcblk0boot1` — untouched by Stock)* | `1–4 MiB` | **0 bytes changed** | **Mirrored `MZF1` factory anchor + settings vault & shader cache** | Scrubbed to exact recorded factory fill (`0x00`/`0xFF`), `PARTITION_ACCESS = 0` |
| **Factory Mazda Connect kernel & initrd** *(NAND `/dev/ffx00` sectors `1..=7,788`)* | `3.99 MiB` | **0 bytes changed** | **0 bytes changed** *(SHA-256 verified before & after)* | Never touched |
| **Boot pointer & empty flash tail** *(NAND `/dev/ffx00` Sector 0 + tail `8,192..44,680`)* | `512 B` + `17.8 MiB` | **0 bytes changed** | **Tiny standalone `mzd-boot` ONLY (`~5.5–6 MiB`) in tail; 3-step Stock-first updates** | Sector 0 restored **first**; tail wiped back to exact `0xFE` fill |
| **Mazda Connect startup script** *(`/dev/ffx01p1` `/jci/scripts/`)* | RelFS | **1 isolated block in `stage_1.sh` + hook + `.mzd-boot-orig` backup** | **0 bytes changed** | Byte-exact `.mzd-boot-orig` restored; hook & backup deleted |

### Automated Offline 0-Byte-Diff Proof (CI)
Both Try-hook and Installed-OS 0-byte-diff uninstall flows (plus Path A `mmcblk0p3` power-cut resume & Option 2A uninstall) are verified on every commit with zero custom OS running by [`scripts/test-stock-revert-0byte.sh`](../scripts/test-stock-revert-0byte.sh) and the `mzd-boot-layout` / `mzd-option-a2-ffx00` test suites:
- **Try-hook fixture:** Installs the hook onto a factory `/jci/scripts/stage_1.sh`, runs `--uninstall-mode` directly from Stock (canonical + legacy hooks), and asserts **0-byte diff** with zero leftover files.
- **Installed-OS & MBR fixtures:** Verifies byte-for-byte identical SHA-256 (`0 bytes different`) across the entire `22,908,928 B` `/dev/ffx00` image and `mmcblk0boot1` (both `0x00` and `0xFF` factory fills), `MZF1` fallback, full Path A `MZD_RECOVERY/` power-cut resume + Option 2A restore, and bit-exact regional NA / 4A / EU MBR reversal via `mzd-boot verify-revert`.

---

## Related Guides

- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md) — Standalone, OS-agnostic user guide for `Hold Back`, `★` default OS, live USB hotplug, Option 2A Uninstall, and `MZD_RECOVERY/` power-cut safety
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Developer quickstart, `mzd-vm` simulator & scripting DSL, regional `mmcblk0p3` budgets, `GUEST_CAP_BOOT_UI` opt-out, optional `mzd-display`, ARMv7 cross-compile, and `mzd-pack` reference
- [`docs/CAPABILITIES.md`](CAPABILITIES.md) — Plain-English capability catalog with honest verification tiers
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, regional `mmcblk0p3` space budgets, `410 ms` ACC-OFF rail drop, `1970` clock/TLS traps, and safety opt-outs
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Lean, strictly OS-agnostic `mzd-boot` bundle, `cmu-boot.toml`, and revert contract
- [`boot/docs/architecture.md`](../boot/docs/architecture.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Low-level hardware invariants (`INV-01`..`INV-08`) and factory bootloader allowlist hashes
- [`AGENTS.md`](../AGENTS.md) — Non-negotiable zero-brick hardware invariants and the 7 Design Principles
