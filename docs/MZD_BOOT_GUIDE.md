# `mzd-boot` User Guide (Install, Switch OS, Recover & Uninstall)

> **99% of daily drivers only ever see `mzd-boot` as a calm progress screen.** Once your OS is installed, your car boots straight into it in `~2.0 s` (`~3.0 s` cold ACC-on) with zero bootloader splash or extra taps. This short, OS-agnostic guide is for the occasional moment you want to install, update, switch operating systems, rescue a crash, or uninstall back to 100% factory **Mazda Connect**. *(Any custom OS built on `mzd-kit` — including Greenlight — can link directly to this page.)*

---

## 1. The One Shortcut to Remember

> ### **Hold `Back` while booting**
> Hold the center-console Commander **`Back`** button as the car turns on — or hold **`Back + Nav + Mute`** for 10 seconds to trigger Mazda's built-in hard reset, then hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu:

- **`0 ms` overhead on normal drives:** If you aren't holding `Back`, `mzd-boot` never even opens the display — your default OS starts immediately.
- **100% ghost-touch immune:** Strictly **Commander knob only** (`Rotate · OK · Back`). Touchscreen input does not exist in `mzd-boot`, so even a cracked or phantom-touching Gen-1 screen can never mis-click an option.
- **Automatic day/night brightness:** Reads your car's headlights and dashboard dimmer automatically (wakes calmly around ~45%, brightens to ~80% in daylight, and dims softly to ~18–30% at night).
- **Automatic 3× crash-loop safety net:** If an installed OS crashes 3 times in a row (within 30 seconds), `mzd-boot` opens the Recovery screen automatically (`"<Name> couldn't start. Booting Mazda Connect in 12 s."`) and boots **Mazda Connect** if you don't touch the knob — or turn the knob to pause and pick **`Boot Mazda Connect`**, **`Retry <Name>`**, or **`Uninstall <Name>`**.

---

## 2. Setting Your Default OS (`★` Favorites Button)

Inside the `mzd-boot` menu, you can choose whether the car normally boots your custom OS or factory **Mazda Connect**:

1. Rotate the Commander knob to highlight **`Boot <Name>`** or **`Boot Mazda Connect`**.
2. Press the physical **`★` (Favorites)** button on the center console *(footer hint: `Rotate · OK · ★ Default · Back`)*.
3. A crisp **`★`** icon moves onto your chosen OS, and that OS now boots automatically every time you start the car.

- **Automatic default on install/update:** Installing a new OS or updating an existing one always sets **`★`** default to the newly installed OS so your next startup lands right in it.

---

## 3. Try, Install, Update & Switch OS (Live USB Hotplug)

You can plug or unplug a verified FAT32 USB OS stick at any time — either **while parked inside your running OS**, or **live right inside the `mzd-boot` menu**:

- **While parked in your running OS:** Plugging in a USB OS stick pops up a calm Commander-only card (**`<Name> on USB`** → **`Cancel`** / **`Try`** / **`Install`**; `Cancel` is focused by default). Shifting into Reverse, starting to drive, turning off ACC, or unplugging the USB stick dismisses the popup in `<= 15 ms`.
- **Inside the `Hold Back` menu:** Plugging in a USB OS stick adds a **`USB`** section live (**`Try <Name>`** and **`Install <Name>`**) while keeping **`Boot <Name>`**, **`Boot Mazda Connect`**, and **`Uninstall <Name>`** visible.

### What Happens During First-Time Install vs. Later Updates/Switches

| Action | Measured Real-Car Time *(2016 Mazda3 `74.00.324A`)* | What Happens Underneath |
| --- | --- | --- |
| **Try from USB** | `~12 s` boot | Boots straight from USB into RAM — **0 bytes written** to your car's internal OS storage. Unplug USB and restart to return to normal. |
| **First-time Install** *(creates internal OS space)* | **NA (`878 MiB` `p1`): `~12 min`**<br>**EU (`~2.4 GiB` `p1`): proportionally longer**<br>*(varies by USB/SD speed; live `%` + dynamic ETA shown on screen)* | Safely backs up Mazda Connect's voice/media files (`p1`) to your USB/SD drive, shrinks only the unused slack inside `p1` to carve a dedicated internal OS partition (`mmcblk0p3`) with A/B slots, restores and verifies `p1` 100% bit-for-bit, installs your OS into Slot A, and installs tiny standalone `mzd-boot`. **Your factory car settings (`p2`) and Mazda's permanent factory bootloader chip are never touched.** |
| **Updating or Switching OS** *(already installed)* | **`~55 s`** *(plus `~36 s` only if updating `mzd-boot` itself)* | Writes the new OS straight into the inactive A/B slot on `mmcblk0p3` (`Overwrites <CurrentName>.`), SHA-256 verifies it, and flips the active slot atomically. **Zero `p1`/`p2` writes** — and if the new OS ever fails to start 3 times, `mzd-boot` automatically rolls back to your previous working slot! |
| **Option 2A Uninstall** *(back to 100% factory)* | **NA (`878 MiB` `p1`): `~12 min`**<br>**EU (`~2.4 GiB` `p1`): proportionally longer** | Backs up shrunk `p1` to any ordinary `>= 3 GB` USB/SD, restores factory boot pointer & exact `512 B` factory partition table, expands & SHA-256 verifies full `p1`, and scrubs `boot1` → **0 bytes different** from factory. |

> **Important reminder during first-time Install or Uninstall (multi-minute steps):**
> While the screen shows **`Do not turn off the car or remove USB/SD.`**, **keep the engine running — or press the brake pedal / open the driver door every 5 minutes** so Mazda's automatic 25-minute ACC accessory shutoff never trips midway. *(Even if power ever does cut out, see [Section 5](#5-why-a-power-cut-still-cant-brick-your-car-mzd_recovery) — your car stays completely safe and resumable.)*

---

## 4. Uninstall Back to 100% Factory Mazda Connect (Zero Laptop Needed)

Selling your car or want everything back to the exact factory state (**0 bytes different** across every chip and partition)? You do **not** need a laptop, special software, or serial cable:

1. **Plug in any ordinary FAT32 USB drive OR writable dash SD card with at least `3 GB` free.**
   - **Your existing files stay untouched:** `mzd-boot` only creates a temporary `MZD_RECOVERY/` folder during the restore and deletes it automatically once finished.
   - *(Note: Factory Mazda Navigation SD cards are hardware-locked read-only and are automatically ignored — use any regular writable SD card or FAT32 USB thumb drive. If your car uses an older pre-partition single-image install without `mmcblk0p3`, Uninstall works immediately with zero USB/SD required.)*
2. **Open `mzd-boot`:** **Hold `Back` while booting** (or choose Uninstall from your OS's Settings if available).
3. Select **`Uninstall <Name>`** → confirm **`Uninstall`** (`Restores stock Mazda Connect.`, with `Cancel` focused by default).
   - If no `>= 3 GB` writable USB/SD drive is plugged in yet, the confirmation screen calmly prompts: **`Plug in a USB drive or SD card (3 GB free) to continue.`** The moment you plug one in, **`Uninstall`** unlocks live.
4. Keep the engine running — or press the brake pedal / open the driver door every 5 minutes so Mazda's 25-minute ACC auto-shutoff never trips — while the calm progress screen displays real `%` and dynamic ETA (**`Do not turn off the car or remove USB/SD.`**, measured `~12 min` on NA `878 MiB` `p1`; EU `~2.4 GiB` proportionally longer).
5. **What happens automatically in strict safe order:**
   1. Backs up Mazda Connect's voice/media partition (`p1`) to `MZD_RECOVERY/` and SHA-256 verifies it (**0 car writes yet**).
   2. Restores the exact factory boot pointer **first** (so the car already boots bone-stock **Mazda Connect** immediately).
   3. Clears unused flash tail space back to exact factory-erased bytes (`0xFE`).
   4. Restores the exact `512 B` factory partition table (`mmcblk0` MBR) and expands + restores `p1` back to full factory size, verified with `fsck.relfs` and 100% SHA-256 readback.
   5. Scrubs the auxiliary settings slot (`mmcblk0boot1`) back to its exact recorded factory fill byte (`0x00` or `0xFF`) and removes the temporary `MZD_RECOVERY/` folder.
6. The car restarts straight into **100% factory Mazda Connect** — no leftover "empty bootloader" half-state, **0 bytes different** from factory. *(If you previously installed the one-time Try-from-USB bootstrap hook on stock Mazda Connect, plug in a `--uninstall-mode` USB stick to remove that hook too.)*

---

## 5. Why a Power Cut Still Can't Brick Your Car (`MZD_RECOVERY/`)

Every millisecond of first-time Install, OS Update, and Uninstall is designed to survive a sudden battery disconnect or ACC shutoff:

1. **Zero car writes until backup is 100% verified:** Before modifying a single byte on internal storage, `mzd-boot` streams Mazda Connect's voice/media partition (`p1`) into a single FAT32-safe archive (`MZD_RECOVERY/p1-backup.tar`) alongside your car's exact `512 B` factory partition table (`mbr-factory.bin`), exact `512 B` factory boot pointer (`ffx00-sector0.bin`), and a monotone checkpoint file (`journal.toml`), then verifies their SHA-256 checksums on the USB/SD drive.
2. **Never deletes the safety net early:** `MZD_RECOVERY/` is **never deleted** until `fsck.relfs` **and** a 100% byte-for-byte readback SHA-256 check of the restored partition succeed. If power drops mid-copy, turn the car back on with the same USB/SD card inserted — `mzd-boot` detects `MZD_RECOVERY/journal.toml` and resumes cleanly from the last verified checkpoint.
3. **3-step Stock-first `mzd-boot` update rule:** When an OS bundle updates `mzd-boot` itself:
   - If your car already has the exact same `mzd-boot` SHA-256, internal boot flash (`/dev/ffx00`) is **skipped completely** (zero flash wear).
   - Otherwise, `mzd-boot` **(1)** flips Sector 0 back to factory **Mazda Connect** first (~1 ms), **(2)** writes and SHA-256 verifies the new `mzd-boot` into unused tail space, and **(3)** flips Sector 0 to the new `mzd-boot` last (~1 ms) — **`~36 s` total** on real hardware. Even a power cut mid-flash lands straight in unmodified factory **Mazda Connect**!
4. **Unbreakable even from a broken custom OS:** During daily driving, your custom OS partition (`mmcblk0p3`) is mounted **read-only (`ro`)**, and Mazda's factory settings (`p2`), voice/media (`p1`), and partition table (MBR) are kernel-locked read-only forever. Even if a buggy OS crashes or runs `rm -rf /`, holding **`Back`** while booting still opens `mzd-boot` cleanly.
5. **Ultimate nuclear fallback:** Because **Mazda's permanent factory bootloader chip** *(tech ref: SPI-NOR `mtd0..mtd8`)* and factory **Mazda Connect** kernel sectors are never overwritten, even if every removable drive were lost mid-transition, an official Mazda `.up` firmware update USB stick still restores factory **Mazda Connect** completely.

---

## Related Guides

- [`docs/ONBOARDING.md`](ONBOARDING.md) — The 4 real-world stories, supported Gen-1 Mazda models, and complete storage footprint table
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Building & packing your own custom OS, regional `mmcblk0p3` space budgets, and `GUEST_CAP_BOOT_UI` opt-out
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, regional `mmcblk0p3` limits, and hardware stewardship
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Technical `cmu-boot.toml` and `os-bundle.toml` schema contract
