# Onboarding, Zero-Brick Safety & 0-Byte-Diff Reversibility

> **Start here if you're coming in cold.** No serial cables, no soldering, and no kernel builds required. This guide explains how `mzd-kit` keeps your Gen-1 Mazda unbrickable in plain English, walks through the **four real-world stories** (Try → Install → Something Broke → Switch or Uninstall), and lists the exact storage footprint so you know which bytes change and which never can.

```text
Story 1 · Try                   ──►  Boot an OS from a regular USB stick (zero internal installs)
Story 2 · Install (~2–3 s)      ──►  Real daily-driver boot with no USB stick needed; Mazda Connect kept intact
Story 3 · Something Broke?      ──►  Hold Back while booting (or 3× crash auto-recovery) — unbreakable even on rm -rf /
Story 4 · Switch or Uninstall   ──►  Overwrite directly to switch OS, or Zero-USB Uninstall back to 0-byte-diff factory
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

Your Mazda's dashboard computer does not keep everything in one fragile file. Its storage is split across separate physical chips and protected regions:

1. **Mazda's permanent factory bootloader chip** *(like a PC's motherboard BIOS — technical ref: 8 MiB SPI-NOR `mtd0..mtd8`)*:
   - Starts the hardware every time you turn the key.
   - **`mzd-kit` NEVER writes a single byte here.** The Linux kernel disables the chip's hardware controller and compiles out all write drivers, and automated safety gates block any flash-write tools anywhere in the repo.
2. **One-time processor factory fuses** *(technical ref: i.MX6Q OCOTP eFuses)*:
   - Permanent silicon settings programmed at the factory.
   - **`mzd-kit` NEVER touches them** — the hardware interface is permanently disabled.
3. **Your factory car settings, pairings, and Mazda Connect apps** *(internal eMMC storage)*:
   - Your vehicle configuration, Bluetooth pairings, and factory data (`mmcblk0p2`, `572 MiB`) and Mazda Connect voice/media files (`mmcblk0p1`, `3,180 MiB`) stay **0 bytes changed** and enforced hard-read-only inside the kernel.
4. **Mazda Connect's factory system image** *(internal flash partition `/dev/ffx00`, `21.8 MiB`)*:
   - Factory **Mazda Connect** only uses the first `~3.8 MiB`. The remaining `~18 MiB` is empty factory-erased space.
   - **Trying** from USB never writes here at all. **Installing** places your custom OS strictly in that empty tail space, verifies that every byte of factory **Mazda Connect** is untouched before and after writing, saves a mirrored copy of the `512 B` factory boot pointer, and flips that pointer **last**.

### What This Boundary Means Above the Bootloader
`mzd-kit` locks down the unbrickable hardware boundary at boot — and gives you **full Linux root freedom everywhere above it** (no sandbox, no `[permissions]` wall, no stripped capabilities). Even if a custom OS crashes on startup, disables `mzdd`, or runs `rm -rf /` inside its Linux filesystem, Mazda's permanent factory bootloader chip, factory **Mazda Connect**, and your factory car settings remain completely intact.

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
- See [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) for ARMv7 cross-compiling and `mzd-display` (plain Linux DRM/KMS + GBM/EGL/GLES2 works directly; `mzd-display` is a tiny optional helper).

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

## Story 2: Install for Daily Driving (~2–3 s Normal Boot)

**Try** from USB is for kicking the tires. **Install** is the real daily-driver setup: your OS boots straight from internal flash in **`~2–3 seconds`** (`~1.7 s` kernel / `~3.3 s` cold boot) with **no USB stick permanently occupying your console**, while keeping factory **Mazda Connect** completely preserved underneath.

### How to Install (Zero Serial Cables)
1. **Put a verified OS bundle on a FAT32 USB stick** (either downloaded from an OS release or packed with `mzd-pack` / `mzd-carrier pack`). In `cmu-boot.toml`, `name` and short `version` (`<= 24` ASCII chars) are both optional (`mzd-boot` formats `<Name> <Version>`, or falls back cleanly to `<unnamed>` if omitted).
2. **Plug the USB stick into your Mazda while parked:**
   - **From a running OS (safe default `GUEST_CAP_BOOT_UI = 0`):** A calm monochrome Commander-only popup appears (**`<Name> on USB`** → `Cancel` / `Try` / **`Install`**). Rotate to **`Install`**, press OK, and confirm (`Cancel` is focused by default so you can never tap it by accident).
   - **Or from the `mzd-boot` menu:** Hold **`Back`** while the car boots with the USB stick plugged in (or plug the USB stick in while the menu is already open — live USB hotplug updates the menu immediately), choose **`Install <Name>`**, and confirm.
3. **Wait ~4 seconds while the calm progress screen runs:**
   - The screen shows **`Installing <Name>...`** (`Verifying` → `Installing` → `Restarting`) and **`Do not turn off the car.`** with all buttons locked against accidental bumps.
   - Underneath, the installer verifies Mazda's permanent factory bootloader chip allowlist, saves a mirrored write-once copy of your car's exact `512 B` factory boot pointer (`MZF1`), embeds a read-only copy of factory **Mazda Connect** so Zero-USB Uninstall always works, writes your OS strictly into the empty tail space, SHA-256 verifies every byte, and flips the boot pointer **last**.
   - On completion, the car restarts automatically into your installed OS in ~2–3 seconds. Unplug the USB stick and enjoy!

> **Developer note (manual/offline packaging):** You can also pack an installable bundle explicitly with `--format split-toob` (or `--format both`) via `mzd-pack pack`, and verify bundles offline with `mzd-boot verify-bundle --boot-dir <DIR>`.

---

## Story 3: Something Crashed or the Screen Went Black — What Do I Do?

You never need a laptop, USB stick, or serial cable to get your dashboard back. Remember **one universal shortcut**:

> ### One Universal Shortcut: **Hold `Back` while booting**
> Hold the Commander **`Back`** button while the car starts up — or trigger Mazda's built-in **10-second `Back + Nav + Mute` hard reboot** and hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu:

- **`0 ms` overhead on normal boot:** If you aren't holding `Back`, `mzd-boot` never even opens the display — your daily-driver OS launches at full ~2–3 s speed.
- **100% ghost-touch immune:** Strictly **Commander knob only** (`Rotate · OK · Back`). Touch input does not exist in `mzd-boot`, so even a cracked or phantom-touching Gen-1 touchscreen can never hijack recovery.
- **What you can do right from the menu:**
  - **`Boot <Name>`** — boot your installed OS normally.
  - **`Boot Mazda Connect`** — boot 100% unmodified factory **Mazda Connect** right now.
  - **`Uninstall <Name>`** — remove your custom OS and return the car to 0-byte-diff factory stock (no USB stick needed).
  - **Plug in any USB OS stick live** — **`Try <Name>`** and **`Install <Name>`** appear on screen immediately while `Boot <Name>`, `Boot Mazda Connect`, and `Uninstall <Name>` stay visible.

### Automatic 3× Crash Recovery (Hands-Free)
If a buggy update causes your installed OS to crash **3 times in a row** (within 30 seconds), `mzd-boot` steps in automatically without you touching a single button:
- Shows **`<Name> couldn't start. Booting Mazda Connect in 12 s.`**
- Counts down 12 seconds and boots factory **Mazda Connect** automatically (or turn the Commander knob to pause the countdown and pick **`Boot Mazda Connect`**, **`Retry <Name>`**, or **`Uninstall <Name>`**).

### Why Even `rm -rf /` + Wiping `boot1` Cannot Break Recovery
Because your custom OS runs from a RAM-resident image unpacked fresh on every boot:
- Running `rm -rf /` inside a broken custom OS only deletes files in temporary RAM — the next reboot unpacks a **brand-new, pristine `mzd-boot` and preserved factory Mazda Connect image** (`/lib/stock/ffx00-stock.bin`).
- Even if a rogue root process also wipes the internal settings area (`mmcblk0boot1`, erasing the mirrored `MZF1` factory boot-pointer backup), Zero-USB Uninstall automatically falls back read-only to the factory boot pointer embedded inside `/lib/stock/ffx00-stock.bin[0..512]` and still restores 100% factory **Mazda Connect** cleanly!
- **Headless extra safety net:** Dropping an empty 0-byte file named `boot-stock` onto any FAT32 thumb drive and plugging it in at startup also jumps straight into factory **Mazda Connect** with zero knob input.

> **Honest boundary note (Design Principle #7):** The `Hold Back` menu, 3× crash recovery, and `boot-stock` escape belong to the lean `mzd-boot` layer shipped in `mzd-kit-base` / `mzd-pack` bundles, so every custom OS gets unbreakable recovery automatically. If a kernel hacker manually bypasses `mzd-boot` and flashes a raw custom kernel directly, Mazda's permanent factory bootloader chip and factory **Mazda Connect** kernel sectors still remain untouched, though that custom kernel owns its own boot menu or serial recovery.

---

## Story 4: Switch OS, or Sell the Car (Zero-USB, 0-Byte-Diff Uninstall)

### Switching to a Different OS (or Updating)
You do **not** need to uninstall first:
1. Put the new OS on a FAT32 USB stick and plug it in while parked (or while in the **`Hold Back`** `mzd-boot` menu).
2. Choose **`Install <NewName>`** → confirm **`Install`** (`Overwrites <OldName>.`).
3. Your car's original write-once factory anchor (`MZF1`) is verified and preserved across every OS switch, and the new OS installs cleanly in ~4 seconds.

### Selling the Car / Returning to 100% Factory Stock (0 Bytes Different)

#### If You Installed an OS (**Zero-USB Uninstall — No Laptop, No USB, No Serial Cable**)
1. **Hold `Back` while booting** (or open your OS's Settings if it provides an Uninstall button).
2. Select **`Uninstall <Name>`** → confirm **`Uninstall`** (`Restores stock Mazda Connect.`, with `Cancel` focused by default).
3. Watch the calm ~4-second progress screen (**`Uninstalling <Name>...`** · **`Do not turn off the car.`** · `Verifying` → `Uninstalling` → `Restarting`).
4. **There is no "empty `mzd-boot`" half-state.** In strict power-cut-safe order, the uninstaller:
   1. Restores the exact `512 B` factory boot pointer **first** (even if the battery were disconnected a millisecond later, the car already boots 100% factory **Mazda Connect**).
   2. SHA-256 verifies that every byte of factory **Mazda Connect** was never modified.
   3. Refills the unused tail space back to exact factory-erased bytes (`0xFE`).
   4. Scrubs the auxiliary settings area (`mmcblk0boot1`) back to its exact recorded original factory fill byte (`0x00` or `0xFF`) and locks it read-only (`PARTITION_ACCESS = 0`).
5. The car restarts straight into **100% bone-stock Mazda Connect — 0 bytes different across every chip in the car.**

#### If You Only Ever Used "Try from USB" (USB Bootstrap Hook Only)
1. Unplug your OS USB stick — **Mazda Connect** already boots natively.
2. To remove the tiny reversible bootstrap hook too (0 bytes different), create an Uninstall USB stick on your laptop:
   ```bash
   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh \
     --out-dir /path/to/FAT32_USB --uninstall-mode
   ```
   *(Writes the 0-byte `UNINSTALL_MZD_BOOTSTRAP` trigger; also cleanly removes any legacy bootstrap hooks.)*
3. Plug it into your Mazda while **Mazda Connect** is running. It restores `/jci/scripts/stage_1.sh` byte-for-byte from its saved `.mzd-boot-orig` backup, deletes the hook and backup files, and leaves **0 bytes different** everywhere. *(If you previously used both Try and Install, running both uninstall steps removes everything cleanly.)*

---

## Technical Reference: Exact Storage Footprint & CI Proof

Every storage chip and partition on a Gen-1 Mazda Connect CMU, compared side by side:

| Car Storage Area *(Technical Ref)* | Size | Try (from USB) | Install (~2–3 s Daily Driver) | After Uninstall |
| --- | ---: | --- | --- | --- |
| **Mazda's permanent factory bootloader chip** *(SPI-NOR `mtd0..mtd8`, IBS/IBC)* | `8 MiB` | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Processor factory fuses** *(OCOTP eFuses)* | Silicon | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Internal eMMC partition table** *(`mmcblk0` MBR)* | `512 B` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO)* | Never touched |
| **Factory car settings & pairings** *(`mmcblk0p2` `/tmp/mnt/data_persist`)* | `572 MiB` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO)* | Never touched |
| **Factory Mazda Connect voice/media** *(`mmcblk0p1` `/tmp/mnt/resources`)* | `3,180 MiB` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO)* | Never touched |
| **Factory eMMC hardware boot0 & RPMB** *(`mmcblk0boot0`, `rpmb`)* | `1 MiB+` | **0 bytes changed** | **0 bytes changed** *(permanently off-limits)* | Never touched |
| **Unused eMMC auxiliary slot** *(`mmcblk0boot1` — untouched by Stock)* | `1–4 MiB` | **0 bytes changed** | **Mirrored `MZF1` factory anchor + settings vault & shader cache** | Scrubbed back to exact recorded factory fill (`0x00`/`0xFF`), `PARTITION_ACCESS = 0` |
| **Factory Mazda Connect kernel & initrd** *(NAND `/dev/ffx00` sectors `1..=7,788`)* | `3.99 MiB` | **0 bytes changed** | **0 bytes changed** *(SHA-256 verified before & after)* | Never touched |
| **Boot pointer & empty flash tail** *(NAND `/dev/ffx00` Sector 0 + tail `8,192..44,680`)* | `512 B` + `17.8 MiB` | **0 bytes changed** | **Installed OS in empty tail; Sector 0 flipped atomically LAST** | Sector 0 restored **first**; tail wiped back to exact `0xFE` fill |
| **Mazda Connect startup script** *(`/dev/ffx01p1` `/jci/scripts/`)* | RelFS | **1 isolated block in `stage_1.sh` + hook + `.mzd-boot-orig` backup** | **0 bytes changed** | Byte-exact `.mzd-boot-orig` restored; hook & backup deleted |

### How `mzd-boot` Stays Tiny & OS-Agnostic
`mzd-boot` carries zero dependency on `mzdd`, `libmzd`, Wayland, or any specific custom OS. On a normal boot it adds `0 ms` of overhead, and its minimalist Commander-only menu uses a pure-safe zero-dependency renderer. The actual atomic flash writes and 0-byte-diff uninstall run outside your custom OS in the dedicated ~4 s Stock `3.0.35` PID-1 flash helper (`option-a2-ffx00 revert --restore-erased-fill --scrub-boot1`).

### Automated Offline 0-Byte-Diff Proof (CI)
Both Try-hook and Installed-OS 0-byte-diff uninstall flows are verified on every commit with zero custom OS running by [`scripts/test-stock-revert-0byte.sh`](../scripts/test-stock-revert-0byte.sh):
- **Try-hook fixture:** Installs the hook onto a factory `/jci/scripts/stage_1.sh`, runs the `--uninstall-mode` flow directly from Stock (testing both canonical and legacy hooks), and asserts **0-byte diff** with zero leftover files.
- **Installed-OS fixture:** Installs a full Split-TOOB image onto a synthetic `22,908,928 B` `/dev/ffx00` image + `mmcblk0boot1` fixture, executes `option-a2-ffx00 revert --restore-erased-fill` + `boot1` scrub without booting any third-party OS, and asserts **byte-for-byte identical SHA-256 (`0 bytes different`)** across the entire `22,908,928 B` image and `mmcblk0boot1` (alongside `mzd-option-a2-ffx00` unit proofs covering `--scrub-boot1` for both `0x00` and `0xFF` factory fills and `MZF1` fallback, plus regional NA/4A/EU MBR checks via `mzd-boot verify-revert`).

---

## Related Guides

- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Developer quickstart, `mzd-vm` simulator & scripting DSL, `GUEST_CAP_BOOT_UI` USB popup opt-out, optional `mzd-display`, ARMv7 cross-compile, and `mzd-pack` reference
- [`docs/CAPABILITIES.md`](CAPABILITIES.md) — Plain-English capability catalog with honest verification tiers
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC (`tmpfs` + SD/USB), `410 ms` ACC-OFF rail drop, `1970` clock/TLS traps, and safety opt-outs
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Lean, strictly OS-agnostic `mzd-boot` bundle, `cmu-boot.toml`, and revert contract
- [`boot/docs/architecture.md`](../boot/docs/architecture.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Low-level hardware invariants (`INV-01`..`INV-08`) and factory bootloader allowlist hashes
- [`AGENTS.md`](../AGENTS.md) — Non-negotiable zero-brick hardware invariants and the 7 Design Principles
