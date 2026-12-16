# `mzd-boot` User Guide (Install, Switch, Recover & Restore Factory)

> **99% of daily drivers only ever see `mzd-boot` as a calm progress screen.** Once installed, your car boots straight into your system in **`~3.15 s`** (live-proven cold boot with zero `boot1` writes and Mesa `24.0.9` tmpfs shader cache!) with zero bootloader splash or extra taps. This short, system-agnostic guide covers the occasional moment you want to install, update, switch, rescue a crash, or **Restore Factory** back to 100% bone-stock **Mazda Connect**. *(Greenlight or any custom system built on `mzd-kit` can link directly to this page.)*

---

## 1. Clean Bootloader Separation & The One Shortcut

`mzd-boot` **only ever runs standalone at boot** from its own protected boot space (`/dev/ffx00`) — never inside a running system:

- **From a running system (Mazda Connect or a custom system):** Pressing **`Install`** on the 1-screen parked USB popup — or pressing **`Boot Options…`** / **`Restore Factory`** inside Settings — reboots cleanly (`~2 s`) straight into Stage 2 `mzd-boot`'s confirmation screen. Pressing **`Exit`** / **`Cancel`** blanks the screen and triggers an instant hardware **`WDOG1`** reset straight back to your default system with nothing changed.
- **At any power-on (even if your screen is black or frozen):**

> ### **Hold `Back` while booting**
> Hold the center-console Commander **`Back`** button as the car turns on — or hold **`Back + Nav + Mute`** for 10 seconds to trigger Mazda's built-in hard reset, then hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu:

- **`0 ms` overhead on normal drives:** If you aren't holding `Back`, `mzd-boot` never even opens the display — your default system starts immediately.
- **100% ghost-touch immune:** Strictly **Commander knob only** (`Rotate · OK · Back`). Touchscreen input does not exist in `mzd-boot`, so even a cracked or phantom-touching Gen-1 screen can never mis-click an option.
- **Automatic day/night brightness:** Reads your car's headlights and dashboard dimmer automatically (wakes calmly around ~45%, brightens to ~80% in daylight, and dims softly to ~18–30% at night).
- **Automatic 3-strike trial & crash-loop safety net (`MZB1 v2`):** Every newly installed or updated system runs under active 3-strike protection (`trial_pending = 1`). Once healthy, daily boots run with **0 `boot1` writes (`mzb_w = 0`)**. If a newly installed system fails to start 3 times in a row, Stage 1 opens Stage 2 Recovery automatically (`"<Name> couldn't start. Booting Mazda Connect in 12 s."`) and boots preserved **Mazda Connect** if you don't touch the knob — or turn the knob to pause and pick **`Boot Mazda Connect`**, **`Retry <Name>`**, or **`Restore Factory`**.
- **Upfront 4 Storage-Gracefulness Guards (`>= 11.0 V`):** Before touching USB or internal storage, Stage 2 runs strictly read-only checks on `mmcblk0boot1`, `/dev/ffx00`, the eMMC partition table (`classify_cmu_storage()`), `p1` headroom, and calibrated battery voltage (`>= 11.0 V`). Any unrecognized storage layout displays a calm refusal screen (`Code: CMU-*`) with instant **`[ Exit ]`** and **0 bytes changed**.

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
- **Unified minimalist confirmation screen:** Selecting **`Install`** shows the OS title (e.g., **`Greenlight  2.0.0`**, falling back cleanly to **`Install`** if unnamed), a single muted **`Current → New`** line on upgrades, and **`Exit`/`Cancel`** · **`Install`** (`Exit`/`Cancel` focused by default). During a full first-time install, OS authors may optionally supply up to 8 short printable-ASCII rotating tips via `boot/install-tips.txt` (omitted on quick updates and Restore Factory).
- **Hard USB/SD removal gate on completion:** When **`Install Complete`** or **`Factory Restored`** appears, **`Restart`** stays safely disabled with an amber prompt until the USB/SD drive is physically unplugged — then snaps to white + focused **`Restart`** (`OK · Select`) to reboot cleanly.

> **Tip — Updating or switching?**
> **Never use Restore Factory just to update or switch — just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

### Measured Real-Car Timings (`2016 Mazda3`, `74.00.324A` NA `877 MiB` `p1`)

| Action | Measured Real-Car Time | What Happens Underneath |
| --- | --- | --- |
| **Cold boot** *(steady-state `mzb_w = 0`)* | **`~3.15 s`** *(live-proven with Mesa `24.0.9` tmpfs shader cache)* | Bare-metal Stage 1 (`~77 KiB`) boots `p4:/mzd-boot/os/` directly (`mzd_boot.target=os`) with **0 `boot1` writes** and **0 eMMC shader writes on Boot #2+**. |
| **Try from USB** | `~12 s` boot | Boots straight from USB into RAM — **0 bytes written** to internal storage. Unplug USB and restart to return to normal. |
| **First-time Install** *(creates `p3` RO + `p4` once)* | **NA (`877 MiB` `p1`): `5m 44s`** *(measured `343.70 s`, single FAT32 USB stick)*<br>**EU (`~2.4 GiB` `p1`): `~15–18 min`** *(proportionally longer; live `%` + smooth ETA on screen)* | Runs the 4 upfront read-only Storage Guards (`>= 11.0 V`), streams `p1` to `MZD_RECOVERY/` on USB (`sync(2)+fsync(blkdev)`), shrinks only unused `p1` slack to carve kernel-RO `16 MiB` Stage 2 (`p3`) + `p4:/mzd-boot/os/`, verifies `p1` via `fsck.relfs` + SHA-256, and flashes `~77 KiB` Stage 1 in **`1.85 s`**. **Factory car settings (`p2`) and Mazda's permanent factory bootloader chip are never touched.** |
| **Update or Switch** *(already installed)* | **`~10–25 s`** *(plus **`~2 s`** only when updating Stage 1 itself)* | Stages cleanly into `p4:/mzd-boot/os.next/`, SHA-256 verifies, performs a power-cut-safe 2-rename atomic swap (`os → os.prev`, `os.next → os`), and arms 3-strike trial in `MZB1 v2` — **0 Mazda `p1` / NAND writes**. |
| **Restore Factory** *(back to 100% bone-stock)* | **NA (`877 MiB` `p1`): `5m 39s`** *(measured `338.71 s`, `BONE_STOCK_FLASH_EXACT_MATCH=3/3`)*<br>**EU (`~2.4 GiB` `p1`): proportionally longer** | Backs up shrunk `p1` to a `>= 3 GB` USB drive or writable dash SD card, restores the exact factory boot pointer **first** & `512 B` factory partition table, expands & verifies full `p1`, and scrubs `boot1` → **0 bytes different** from factory. |

> **Friendly reminder during multi-minute steps (first-time Install & Restore Factory):**
> Both NA (`~6–7 min` / `~5–6 min`) and EU (`~15–18 min`) fit comfortably inside Mazda's ~25-minute ACC auto-shutoff — still, while **`Do not turn off the car or remove USB/SD.`** is shown, **keep the engine running, or press the brake pedal / open the driver door every 5 minutes** so ACC power never drops midway. *(Even if power ever does cut out, see [Section 5](#5-why-a-power-cut-still-cant-brick-your-car-mzd_recovery) — your car stays completely safe and resumable.)*

---

## 4. Restore Factory (100% Bone-Stock, Zero Laptop Needed)

> **Never use Restore Factory just to update or switch — just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

Use **Restore Factory** only when selling the car or returning completely to 100% bone-stock **Mazda Connect** (**0 bytes different** across every chip and partition — no laptop, special software, or serial cable needed):

1. **Plug in any ordinary FAT32 USB drive (or writable dash SD card) with at least `3 GB` free.**
   - **Your existing files stay untouched:** `mzd-boot` only creates a temporary `MZD_RECOVERY/` folder during the restore and removes it automatically once finished.
   - *(Note: Factory Mazda Navigation SD cards are hardware-locked read-only and are ignored automatically — use any regular FAT32 USB drive or writable SD card.)*
2. **Open `mzd-boot`:** **Hold `Back` while booting** — or choose **`Boot Options…`** / **`Restore Factory`** from Settings (which reboots cleanly in `~2 s` straight to Stage 2 `mzd-boot`; pressing **`Exit`** / **`Cancel`** performs an instant `WDOG1` reset straight back to your default system).
3. Select **`Restore Factory`** to open **`Restore Factory?`** (`Removes <Name> <Ver> and mzd-boot.`, with **`Cancel`** focused by default):
   - If no `>= 3 GB` drive is plugged in yet, the screen calmly shows: **`Plug in a USB drive (3 GB free) for temporary backup.`**
   - The moment a drive is plugged in, it updates live to **`USB drive ready for temporary backup.`** *(or **`SD card ready for temporary backup.`**)* and unlocks **`Restore Factory`**.
4. Confirm **`Restore Factory`** and keep the engine running (or press the brake / open the driver door every 5 minutes) while **`Restoring Factory`** shows real `%` and smooth ETA (**`Do not turn off the car or remove USB/SD.`**, measured **`5m 39s`** / `338.71 s` on NA `877 MiB` `p1`).
5. **What happens automatically in strict safe order:**
   1. Streams shrunk `p1` to `MZD_RECOVERY/p1-backup.tar` and SHA-256 verifies it (**0 car writes yet**).
   2. Restores the exact factory boot pointer **first** (so the car already boots bone-stock **Mazda Connect** immediately).
   3. Clears unused flash tail space back to exact factory-erased bytes (`0xFE`).
   4. Restores the exact `512 B` factory partition table (`mmcblk0` MBR) and expands + restores full factory `p1`, verified with `fsck.relfs` and SHA-256 + committed metadata checks.
   5. Scrubs the auxiliary settings slot (`mmcblk0boot1`) back to its exact recorded factory fill byte (`0x00` or `0xFF`) and removes the temporary `MZD_RECOVERY/` folder.
6. Unplug the USB/SD drive (unlocking **`Restart`**) and press **`OK`** — the car restarts straight into **100% bone-stock Mazda Connect**, no leftover "empty bootloader" half-state, **`BONE_STOCK_FLASH_EXACT_MATCH=3/3`** verified across every chip and partition. *(If you previously installed the one-time Try-from-USB bootstrap hook on stock Mazda Connect, plug in a `--uninstall-mode` USB stick to remove that hook too.)*

---

## 5. Why a Power Cut Still Can't Brick Your Car (`MZD_RECOVERY/`)

Every millisecond of first-time Install, atomic single-slot OS Update/Switch, and Restore Factory is designed to survive a sudden battery disconnect or ACC shutoff:

1. **Zero car writes until backup is 100% verified & flushed:** Before modifying a single byte on internal storage, `mzd-boot` passes all 4 read-only Storage Guards (`>= 11.0 V`), streams Mazda Connect's voice/media partition (`p1`) into a single FAT32-safe archive (`MZD_RECOVERY/p1-backup.tar`) alongside your car's exact `512 B` factory partition table (`mbr-factory.bin`), exact `512 B` factory boot pointer (`ffx00-sector0.bin`), and a monotone checkpoint file (`journal.toml`), verifies their SHA-256 checksums, and flushes physical USB/SD flash synchronously via `sync(2) + fsync(blkdev)`.
2. **Never deletes the safety net early:** `MZD_RECOVERY/` is **never deleted** until `fsck.relfs`, pipelined SHA-256 verification, and committed filesystem verification all pass. If power drops mid-copy, turn the car back on with the same USB/SD drive inserted — `mzd-boot` detects `MZD_RECOVERY/journal.toml` and resumes cleanly from the last verified checkpoint.
3. **3-step Stock-first Stage 1 update rule (`1.85–2.06 s`):** When an update includes a different Stage 1 `mzd-stage1.bin`:
   - If your car already has the exact same Stage 1 SHA-256, internal boot flash (`/dev/ffx00`) is **skipped completely** (zero flash wear).
   - Otherwise, `mzd-boot` **(1)** flips Sector 0 back to factory **Mazda Connect** first (~1 ms), **(2)** writes and `BLKFLSBUF`-verifies the `~77 KiB` Stage 1 binary into unused tail space, and **(3)** flips Sector 0 to the new Stage 1 last (~1 ms) — **`1.85–2.06 s` total** on real hardware. Even a power cut mid-flash lands straight in unmodified factory **Mazda Connect**!
4. **Unbreakable even from a broken custom system:** During daily driving, your installed rootfs (`p4:/mzd-boot/os/rootfs`) is mounted **read-only (`ro`)**, and Mazda's factory settings (`p2`), voice/media (`p1`), Stage 2 rescue (`p3`), and partition table (MBR) are unconditionally kernel-locked read-only forever (Patch `0010`). Even if a buggy system crashes or runs `rm -rf /`, holding **`Back`** while booting still opens standalone Stage 2 `mzd-boot` off `p3` cleanly.
5. **Ultimate nuclear fallback:** Because **Mazda's permanent factory bootloader chip** *(tech ref: SPI-NOR `mtd0..mtd8`)* and factory **Mazda Connect** kernel sectors are never overwritten, even if every removable drive were lost mid-transition, an official Mazda `.up` firmware update USB stick still restores factory **Mazda Connect** completely. See the step-by-step **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)** guide for the full stage-by-stage power-cut matrix and all three recovery paths (`MZD_RECOVERY/` Resume, `Hold Back` → `Restore Factory`, and official `.up` recovery).

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — Deep engineering reference: atomic 3-step `/dev/ffx00` cutover (`1.85 s` Stage 1), Linux `7.3.7` `0010` + Stage 1 write fences, honest verified hardware matrix & DPS-150 bench power-cut receipts
- [`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md) — Stage-by-stage power-cut safety matrix, `MZD_RECOVERY/` USB Resume, `Hold Back` recovery, and official Mazda `.up` firmware recovery
- [`docs/ONBOARDING.md`](ONBOARDING.md) — The 4 real-world stories, supported Gen-1 Mazda models, and complete storage footprint table
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) — Building & packing your own custom OS, regional `mmcblk0p4` space budgets, optional `boot/install-tips.txt`, and `GUEST_CAP_BOOT_UI` opt-out
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, Mesa `24.0.9` tmpfs shader cache, regional `mmcblk0p4` limits, and hardware stewardship
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md) — Technical `cmu-boot.toml` and `os-bundle.toml` schema contract
