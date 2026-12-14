# `mzd-boot` User Guide (Install, Switch, Recover & Restore Factory)

> **99% of daily drivers only ever see `mzd-boot` as a calm progress screen.** Once installed, your car boots straight into your system in **`~2.0–3.0 s`** with zero bootloader splash or extra taps. This short, system-agnostic guide covers the occasional moment you want to install, update, switch, rescue a crash, or **Restore Factory** back to 100% bone-stock **Mazda Connect**. *(Greenlight or any custom system built on `mzd-kit` can link directly to this page.)*

---

## 1. Clean Bootloader Separation & The One Shortcut

`mzd-boot` **only ever runs standalone at boot** from its own protected boot space (`/dev/ffx00`) — never inside a running system:

- **From a running system (Mazda Connect or a custom system):** Pressing **`Install`** on the 1-screen parked USB popup — or pressing **`Restore Factory`** inside Settings — reboots cleanly (`~2 s`) straight into `mzd-boot`'s confirmation screen. Pressing **`Cancel`** returns straight back to your default system with nothing changed.
- **At any power-on (even if your screen is black or frozen):**

> ### **Hold `Back` while booting**
> Hold the center-console Commander **`Back`** button as the car turns on — or hold **`Back + Nav + Mute`** for 10 seconds to trigger Mazda's built-in hard reset, then hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu:

- **`0 ms` overhead on normal drives:** If you aren't holding `Back`, `mzd-boot` never even opens the display — your default system starts immediately.
- **100% ghost-touch immune:** Strictly **Commander knob only** (`Rotate · OK · Back`). Touchscreen input does not exist in `mzd-boot`, so even a cracked or phantom-touching Gen-1 screen can never mis-click an option.
- **Automatic day/night brightness:** Reads your car's headlights and dashboard dimmer automatically (wakes calmly around ~45%, brightens to ~80% in daylight, and dims softly to ~18–30% at night).
- **Automatic 3× crash-loop safety net:** If an installed system crashes 3 times in a row (within 30 seconds), `mzd-boot` opens the Recovery screen automatically (`"<Name> couldn't start. Booting Mazda Connect in 12 s."`) and boots **Mazda Connect** if you don't touch the knob — or turn the knob to pause and pick **`Boot Mazda Connect`**, **`Retry <Name>`**, or **`Restore Factory`**.

---

## 2. Setting Your Default System (`★` Favorites Button)

Inside the `mzd-boot` menu, you can choose whether the car normally boots your custom system or factory **Mazda Connect**:

1. Rotate the Commander knob to highlight **`Boot <Name>`** or **`Boot Mazda Connect`**.
2. Press the physical **`★` (Favorites)** button on the center console *(footer hint: `Rotate · OK · ★ Default · Back`)*.
3. A crisp **`★`** icon moves onto your chosen system, and it now boots automatically every time you start the car.

- **Automatic default on install/update:** Installing or updating always moves **`★`** default to the newly installed system so your next startup lands right in it.

---

## 3. Try, Install, Update & Switch (Live USB Hotplug)

Plug a verified FAT32 USB drive in while parked inside your running system, or live right inside the `Hold Back` menu:

- **While parked in your running system:** A 1-screen Commander-only popup appears (**`<Name> on USB`** → **`Cancel`** · **`Try`** · **`Install`**; `Cancel` is focused by default). Shifting into Reverse, starting to drive, turning off ACC, or unplugging the USB drive dismisses it in `<= 15 ms`. Choosing **`Install`** reboots cleanly (`~2 s`) straight into `mzd-boot`'s confirmation screen.
- **Inside the `Hold Back` menu:** Plugging in a USB drive adds a **`USB`** section live (**`Try <Name>`** and **`Install <Name>`**) while keeping **`Boot <Name>`**, **`Boot Mazda Connect`**, and **`Restore Factory`** visible.
- **Unified confirmation screen:** Selecting **`Install`** shows **`Install <Name>?`** *(falling back to **`Install?`** if unnamed)* with clean **`Current`** and **`New`** rows (showing inline muted versions), a quiet `mzd-boot` version note **only when `mzd-boot` itself is changing**, and a clean 2-row **`Cancel`** · **`Install`** prompt (`Cancel` focused by default).

> **Tip — Updating or switching?**
> **Never use Restore Factory just to update or switch — just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

### Measured Real-Car Timings (`2016 Mazda3`, `74.00.324A` NA `877 MiB` `p1`)

| Action | Measured Real-Car Time | What Happens Underneath |
| --- | --- | --- |
| **Cold boot** (`switch_root`) | **`~2.0–3.0 s`** | Boots straight into your installed read-only A/B slot (`+1–1.5 s` via warm `kexec` if bringing a custom kernel). |
| **Try from USB** | `~12 s` boot | Boots straight from USB into RAM — **0 bytes written** to internal storage. Unplug USB and restart to return to normal. |
| **First-time Install** *(creates `mmcblk0p3` once)* | **NA (`877 MiB` `p1`): `~6–7 min`** *(measured `6m 56s`, single FAT32 USB stick)*<br>**EU (`~2.4 GiB` `p1`): `~15–18 min`** *(proportionally longer; live `%` + smooth ETA on screen)* | Streams Mazda Connect's voice/media files (`p1`) to your USB drive, shrinks only the unused slack inside `p1` to create dedicated A/B slots (`mmcblk0p3`), restores & verifies `p1` via `fsck.relfs` + SHA-256, installs into Slot A, and installs standalone `mzd-boot`. **Factory car settings (`p2`) and Mazda's permanent factory bootloader chip are never touched.** |
| **Update or Switch** *(already installed)* | **`~10–25 s`** *(plus `~36 s` only when updating `mzd-boot` itself)* | Writes straight into the inactive A/B slot on `mmcblk0p3`, verifies SHA-256, and flips the active slot atomically — **0 Mazda `p1` / NAND writes**. If the new build ever fails to start 3 times, `mzd-boot` rolls back automatically to your previous working slot. |
| **Restore Factory** *(back to 100% bone-stock)* | **NA (`877 MiB` `p1`): `~5–6 min`** *(measured `5m 48s`, 14/14 cryptographic 0-byte-diff verified)*<br>**EU (`~2.4 GiB` `p1`): proportionally longer** | Backs up shrunk `p1` to a `>= 3 GB` USB drive or writable dash SD card, restores the exact factory boot pointer & `512 B` factory partition table, expands & verifies full `p1`, and scrubs `boot1` → **0 bytes different** from factory. |

> **Friendly reminder during multi-minute steps (first-time Install & Restore Factory):**
> Both NA (`~6–7 min` / `~5–6 min`) and EU (`~15–18 min`) fit comfortably inside Mazda's ~25-minute ACC auto-shutoff — still, while **`Do not turn off the car or remove USB/SD.`** is shown, **keep the engine running, or press the brake pedal / open the driver door every 5 minutes** so ACC power never drops midway. *(Even if power ever does cut out, see [Section 5](#5-why-a-power-cut-still-cant-brick-your-car-mzd_recovery) — your car stays completely safe and resumable.)*

---

## 4. Restore Factory (100% Bone-Stock, Zero Laptop Needed)

> **Never use Restore Factory just to update or switch — just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

Use **Restore Factory** only when selling the car or returning completely to 100% bone-stock **Mazda Connect** (**0 bytes different** across every chip and partition — no laptop, special software, or serial cable needed):

1. **Plug in any ordinary FAT32 USB drive (or writable dash SD card) with at least `3 GB` free.**
   - **Your existing files stay untouched:** `mzd-boot` only creates a temporary `MZD_RECOVERY/` folder during the restore and removes it automatically once finished.
   - *(Note: Factory Mazda Navigation SD cards are hardware-locked read-only and are ignored automatically — use any regular FAT32 USB drive or writable SD card. Older single-image installs without `mmcblk0p3` unlock `Restore Factory` immediately with zero USB/SD required.)*
2. **Open `mzd-boot`:** **Hold `Back` while booting** — or choose **`Restore Factory`** from Settings (which reboots cleanly in `~2 s` straight to `mzd-boot`'s confirmation screen; pressing **`Cancel`** returns straight back to your default system).
3. Select **`Restore Factory`** to open **`Restore Factory?`** (`Removes <Name> <Ver> and mzd-boot.`, with **`Cancel`** focused by default):
   - If no `>= 3 GB` drive is plugged in yet, the screen calmly shows: **`Plug in a USB drive (3 GB free) for temporary backup.`**
   - The moment a drive is plugged in, it updates live to **`USB drive ready for temporary backup.`** *(or **`SD card ready for temporary backup.`**)* and unlocks **`Restore Factory`**.
4. Confirm **`Restore Factory`** and keep the engine running (or press the brake / open the driver door every 5 minutes) while **`Restoring Factory`** shows real `%` and smooth ETA (**`Do not turn off the car or remove USB/SD.`**, measured **`5m 48s`** on NA `877 MiB` `p1`).
5. **What happens automatically in strict safe order:**
   1. Streams shrunk `p1` to `MZD_RECOVERY/p1-backup.tar` and SHA-256 verifies it (**0 car writes yet**).
   2. Restores the exact factory boot pointer **first** (so the car already boots bone-stock **Mazda Connect** immediately).
   3. Clears unused flash tail space back to exact factory-erased bytes (`0xFE`).
   4. Restores the exact `512 B` factory partition table (`mmcblk0` MBR) and expands + restores full factory `p1`, verified with `fsck.relfs` and SHA-256 + committed metadata checks.
   5. Scrubs the auxiliary settings slot (`mmcblk0boot1`) back to its exact recorded factory fill byte (`0x00` or `0xFF`) and removes the temporary `MZD_RECOVERY/` folder.
6. The car restarts straight into **100% bone-stock Mazda Connect** — no leftover "empty bootloader" half-state, **14/14 cryptographic 0-byte-diff verified**. *(If you previously installed the one-time Try-from-USB bootstrap hook on stock Mazda Connect, plug in a `--uninstall-mode` USB stick to remove that hook too.)*

---

## 5. Why a Power Cut Still Can't Brick Your Car (`MZD_RECOVERY/`)

Every millisecond of first-time Install, A/B Swap, and Restore Factory is designed to survive a sudden battery disconnect or ACC shutoff:

1. **Zero car writes until backup is 100% verified:** Before modifying a single byte on internal storage, `mzd-boot` streams Mazda Connect's voice/media partition (`p1`) into a single FAT32-safe archive (`MZD_RECOVERY/p1-backup.tar`) alongside your car's exact `512 B` factory partition table (`mbr-factory.bin`), exact `512 B` factory boot pointer (`ffx00-sector0.bin`), and a monotone checkpoint file (`journal.toml`), then verifies their SHA-256 checksums on the USB/SD drive.
2. **Never deletes the safety net early:** `MZD_RECOVERY/` is **never deleted** until `fsck.relfs`, pipelined SHA-256 verification, and committed filesystem verification all pass. If power drops mid-copy, turn the car back on with the same USB/SD drive inserted — `mzd-boot` detects `MZD_RECOVERY/journal.toml` and resumes cleanly from the last verified checkpoint.
3. **3-step Stock-first `mzd-boot` update rule:** When an update includes a different `mzd-boot`:
   - If your car already has the exact same `mzd-boot` SHA-256, internal boot flash (`/dev/ffx00`) is **skipped completely** (zero flash wear).
   - Otherwise, `mzd-boot` **(1)** flips Sector 0 back to factory **Mazda Connect** first (~1 ms), **(2)** writes and SHA-256 verifies the new `mzd-boot` into unused tail space, and **(3)** flips Sector 0 to the new `mzd-boot` last (~1 ms) — **`~36 s` total** on real hardware. Even a power cut mid-flash lands straight in unmodified factory **Mazda Connect**!
4. **Unbreakable even from a broken custom system:** During daily driving, your installed partition (`mmcblk0p3`) is mounted **read-only (`ro`)**, and Mazda's factory settings (`p2`), voice/media (`p1`), and partition table (MBR) are kernel-locked read-only forever. Even if a buggy system crashes or runs `rm -rf /`, holding **`Back`** while booting still opens standalone `mzd-boot` cleanly.
5. **Ultimate nuclear fallback:** Because **Mazda's permanent factory bootloader chip** *(tech ref: SPI-NOR `mtd0..mtd8`)* and factory **Mazda Connect** kernel sectors are never overwritten, even if every removable drive were lost mid-transition, an official Mazda `.up` firmware update USB stick still restores factory **Mazda Connect** completely. See the step-by-step **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)** guide for the full stage-by-stage power-cut matrix and all three recovery paths (`MZD_RECOVERY/` Resume, `Hold Back` → `Restore Factory`, and official `.up` recovery).

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — Deep engineering reference: atomic 3-step `/dev/ffx00` cutover (`1.85 s` Stage 1), Linux `7.3.7` `0010` + Stage 1 write fences, honest verified hardware matrix & DPS-150 bench power-cut receipts
- [`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md) — Stage-by-stage power-cut safety matrix, `MZD_RECOVERY/` USB Resume, `Hold Back` recovery, and official Mazda `.up` firmware recovery
- [`docs/ONBOARDING.md`](ONBOARDING.md) — The 4 real-world stories, supported Gen-1 Mazda models, and complete storage footprint table
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Building & packing your own custom OS, regional `mmcblk0p3` space budgets, and `GUEST_CAP_BOOT_UI` opt-out
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, regional `mmcblk0p3` limits, and hardware stewardship
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Technical `cmu-boot.toml` and `os-bundle.toml` schema contract
