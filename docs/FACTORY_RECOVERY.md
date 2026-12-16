# Power-Cut Safety & Factory Recovery Guide

> **Short version:** Even a sudden battery disconnect or ACC power loss during a first-time Install, Update, or Restore Factory **cannot brick your Gen-1 Mazda**. Mazda's permanent factory bootloader chip (`SPI-NOR mtd0..mtd8`), factory processor fuses, factory car settings (`mmcblk0p2`), and factory **Mazda Connect** kernel sectors are never overwritten — and every recovery path below works **without a serial cable or soldering**.

---

## 1. What Happens If Power Cuts Out? (Stage-by-Stage Matrix)

Every multi-minute transition (`Install` and `Restore Factory`) writes a SHA-256-verified backup (`MZD_RECOVERY/p1-backup.tar`), your car's exact `512 B` factory partition table (`MZD_RECOVERY/mbr-factory.bin`), your exact `512 B` factory boot pointer (`MZD_RECOVERY/ffx00-sector0.bin`), and a monotone checkpoint journal (`MZD_RECOVERY/journal.toml`) to your USB/SD drive — and executes a synchronous kernel + block-device cache flush barrier to physical USB/SD flash at every checkpoint **before modifying a single byte on internal eMMC or `/dev/ffx00`**. `MZD_RECOVERY/` is **never deleted** until `fsck.relfs`, SHA-256 readback, and committed filesystem verification all pass.

The table below reflects behavior empirically verified under controlled hard power-cut testing on real Gen-1 Mazda3 (`74.00.324A` NA) hardware:

| When Power Drops | What Changed on the Car | What Happens on Next Boot | How to Recover |
| --- | --- | --- | --- |
| **Stage 0 / 1 — Pre-Write Backup** (`0%`–`~30%`, streaming `p1` to USB/SD) | **0 bytes written** to internal storage. `/dev/ffx00`, MBR, `p1`, and `p2` are 100% unmodified bone-stock. | Boots straight into normal bone-stock **Mazda Connect**. | Plug the **same USB drive** in while parked → select **`Resume`** *(or delete `MZD_RECOVERY/` to cancel cleanly with 0 changes)*. |
| **Stage 2 / 3 — Post-Split Partitioning, `p1` Restore, or `p3`/`p4` Write** (`~30%`–`~95%`) | `mmcblk0p1` (voice/media/Gracenote) was shrunk or expanded and may be partially restored. **Factory `/dev/ffx00` Sector 0 still points to unmodified Mazda Connect**, factory `p2` settings are untouched, and `MZD_RECOVERY/` still holds the full verified backup. | Boots into factory **Mazda Connect** *(voice/Gracenote resources may be incomplete until resumed)*. | Plug the **same USB drive** in while parked → the prompt auto-detects `MZD_RECOVERY/journal.toml` and opens **`Resume`** directly into the standalone Stage 2 recovery helper to finish restoring & verifying `p1`. |
| **Stage 4 — 3-Step `mzd-boot` Stage 1 Flash** (`~95%`–`100%`) | `mzd-boot` flips Sector 0 to factory **Mazda Connect** *first* on upgrades, writes & `BLKFLSBUF`-verifies tiny `~77 KiB` Stage 1 (`1.85–2.06 s`) into unused `/dev/ffx00` tail sectors, and flips Sector 0 *last* (`~1 ms` FlashFX CoW commit). | Before the final flip: boots unmodified factory **Mazda Connect**. After the final flip: boots verified Stage 1 directly into `p4:/mzd-boot/os/` (under 3-strike trial protection). | If back in **Mazda Connect**, plug the same USB drive in and press **`Resume`** to finish the final step. |
| **Single-Slot Update / OS Switch** (`~10–25 s` atomic `os.next → os` swap) | New OS is staged in `p4:/mzd-boot/os.next/` while live `p4:/mzd-boot/os/` stays untouched, then swapped via 2 atomic renames (`os → os.prev`, `os.next → os`); `p1`, `p2`, `p3`, and `/dev/ffx00` are untouched. | Before swap: boots previous working OS untouched. Mid-swap: `recover_interrupted_os_swap()` promotes complete `os.next` forward or restores intact `os.prev`. If the new OS fails 3 trial boots, Stage 1 drops automatically to Stage 2 Recovery (12 s auto-boot to **Mazda Connect**). | Plug the USB drive in while parked and select **`Install`** again. |
| **Daily Driving (Hard Battery Disconnect Mid-Session)** | Your installed OS rootfs (`p4:/mzd-boot/os/rootfs`) is mounted strictly **read-only (`ro`)**, `p1`/`p2`/`p3`/MBR are kernel-locked read-only forever (Patch `0010`), steady-state boots perform **0 `boot1` writes (`mzb_w = 0`)**, and Mesa `24.0.9` shader caches run in RW `/tmp` tmpfs (**0 eMMC shader writes on Boot #2+**). Only `p4:/mzd-boot/persist/` (Bluetooth/CarPlay pairings, Wi-Fi key, audio/display prefs) writes to journaling `ext4` (`commit=1` + atomic fsync/rename). | `ext4` replays its journal cleanly on the next boot. `/` cannot corrupt, and verified pairings & settings survive intact. | Nothing needed — just drive normally. |

---

## 2. Recovery Path A — Automatic `MZD_RECOVERY/` USB Resume (First Choice)

Use this path whenever a first-time **Install** or **Restore Factory** was interrupted by an ignition shutoff, ACC timeout, or battery disconnect and you still have the **same USB drive (or SD card)** that was plugged in:

1. **Keep the car parked with healthy power:** Start the engine (recommended) or ensure ACC is on with calibrated battery voltage **`>= 11.0 V`** (`MIN_SAFE_BATTERY_MV`). Keep the shifter out of Reverse.
2. **Plug the same USB drive (or SD card) back in:**
   - **If the car booted into Mazda Connect:** Wait `~10–25 s` for the on-screen prompt. It automatically detects `MZD_RECOVERY/journal.toml` and offers **`Resume`**.
   - **If `mzd-boot` is already installed:** **Hold `Back` while booting** (or let `mzd-boot` detect `MZD_RECOVERY/` automatically) and confirm **`Resume`**.
3. **Select `Resume` and wait for completion:**
   - Already-verified staging files on the USB drive are verified by size + SHA-256 and **reused in place** without unnecessary overwrites on a dirty FAT32 drive.
   - The standalone Stage 2 progress screen picks up from the last verified checkpoint in `MZD_RECOVERY/journal.toml`, completes the `p1` restore + `fsck.relfs` + SHA-256 readback check, cleans up `MZD_RECOVERY/`, and shows **`Install Complete`** or **`Factory Restored`**.
4. **Unplug the USB drive first (hard removal gate) and press Commander `OK` (`Restart`):**
   - `Restart` stays safely disabled with an amber prompt until the USB/SD drive is physically removed, then snaps to white + focused **`Restart`** (`OK · Select`) to reboot cleanly.

> [!TIP]
> **If the USB drive's FAT32 filesystem was marked dirty by a hard power cut and fails to mount writable:**
> Plug the USB drive into any macOS, Windows, or Linux computer and run standard filesystem repair (**Disk Utility → First Aid**, `chkdsk /f`, or `fsck.vfat -a`). **Do NOT format the drive or delete the `MZD_RECOVERY/` folder!** Safely eject it, plug it back into the car, and run **`Resume`** above.

---

## 3. Recovery Path B — Hold `Back` → `mzd-boot` → `Restore Factory`

Use this path if `mzd-boot` is installed and you want to rescue a crashing/black-screen custom system, boot **Mazda Connect**, or return the car to **100% bone-stock (0 bytes different)** without a laptop:

1. **Open standalone `mzd-boot`:**
   - **Hold the center-console Commander `Back` button** as the car turns on.
   - If the screen is currently frozen or stuck black, first hold **`Back + Nav + Mute`** together for **10 seconds** to trigger Mazda's hardware reset, then immediately **hold `Back`** as the screen restarts.
   - *(Automatic safety net: if an installed system fails to start 3 times in a row within 30 seconds, `mzd-boot` opens its Recovery screen automatically and falls back to **Mazda Connect** after 12 seconds.)*
2. **Quickly boot Mazda Connect (no USB required):**
   - Rotate the Commander knob to **`Boot Mazda Connect`** and press **`OK`**.
   - *(Optional: press the physical **`★` (Favorites)** button on **`Boot Mazda Connect`** to make factory Mazda Connect your permanent default.)*
   - *(Emergency USB escape hatch: dropping an empty 0-byte file named `boot-stock` in the root of any FAT32 USB stick also forces a direct boot into **Mazda Connect** on startup.)*
3. **Or return to 100% bone-stock (`Restore Factory`, 0 bytes different):**
   - Plug in any ordinary FAT32 USB drive (or writable dash SD card) with **`>= 3 GB` free**. *(Your existing files are never erased; factory Mazda Navigation SD cards are hardware read-only and are ignored automatically.)*
   - Select **`Restore Factory`** → confirm **`Restore Factory`**.
   - Keep the engine running (or press the brake pedal / open the driver door every 5 minutes) until **`Factory Restored`** appears (`~5–6 min` / measured `5m 39s` on NA `877 MiB` `p1`; proportionally `~15–18 min` on EU `~2.4 GiB` `p1`).
   - Remove the USB/SD drive (unlocking **`Restart`**) and press **`OK`** to reboot straight into 100% bone-stock **Mazda Connect**.

> **Reminder:** Never use **Restore Factory** just to update or switch custom systems — plug in the new USB drive and choose **`Install`** instead (`~10–25 s` atomic single-slot swap with 0 Mazda `p1` writes). See [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md).

---

## 4. Recovery Path C — Official Stock Mazda Connect `.up` Firmware Recovery (Ultimate Fallback)

You will **only** ever need this path if power was cut **after** `mmcblk0p1` was modified during an Install or Restore **and** the USB/SD drive holding `MZD_RECOVERY/p1-backup.tar` was physically lost, destroyed, or formatted before running Path A (`Resume`).

### Why Official `.up` Recovery Always Works
Because `mzd-kit` **never overwrites**:
- Mazda's permanent factory bootloader chip (`SPI-NOR mtd0..mtd8`),
- Factory **Mazda Connect** kernel/initrd sectors (`/dev/ffx00` protected Stock `TOOB` window, `1..=7,788` on `74.00.324A`), or
- Factory car configuration & licenses (`mmcblk0p2`),

your head unit can still boot factory **Mazda Connect** and run Mazda's built-in official firmware updater to cleanly rebuild `mmcblk0p1` and `/dev/ffx00`.

### Step-by-Step Official `.up` Reinstall

> [!CAUTION]
> **Match your vehicle's exact region (`NA`, `EU`, `4A`, or `JP`)!** Never install an `.up` firmware package from a different region. Follow Mazda's official Technical Service Bulletin (TSB) procedure for your firmware release and verify file checksums before inserting the USB drive.

1. **Obtain the official Mazda Connect `.up` firmware package** for your exact region from your Mazda dealer or official service distribution:
   - **Firmware `70.00.335C+` and `74.x` (e.g., `74.00.324A`):** single official `*_update.up` package.
   - **Older `v55`–`70.00.100A` firmware:** paired official `*_failsafe.up` and `*_reinstall.up` packages.
2. **Prepare a clean FAT32 USB drive:**
   - Use a reliable `<= 32 GB` USB flash drive formatted **FAT32 (MBR)**.
   - Copy the official `.up` file(s) directly into the **root directory** of the USB drive (no subfolders, no other `.up` files).
   - Unplug all other USB devices and remove the Mazda Navigation SD card from the dash slot.
3. **Boot into factory Mazda Connect:**
   - Turn the car to **ACC** (or start the engine in Park). Keep battery power stable throughout — if using ACC without the engine running, **press the brake pedal (or clutch) every 15 minutes** so Mazda's ~25-minute ACC auto-shutoff never triggers during the update.
   - If `mzd-boot` is currently installed, **hold `Back` while booting** and select **`Boot Mazda Connect`** first.
4. **Plug the `.up` USB drive into a center-console USB port** and wait `~10–15 s` for Mazda Connect to mount it.
5. **Open Mazda's Diagnostic Test Screen:**
   - Press and hold **`Music + Favorites + Mute`** simultaneously for **2–5 seconds** until the on-screen diagnostic keypad opens.
   - *(On older firmware builds where standard Settings update is accessible, you can alternatively use **Settings → System → About → Firmware Update** if available.)*
6. **Launch the official firmware reinstall:**
   - Enter test code **`99`** and tap **`Enter`**.
   - Tap **`Search`** to detect the `.up` file(s) on your USB drive.
   - Select the package and confirm:
     - **Single-file `70.00.335C+` / `74.x` (`*_update.up`):** Run the update package once (~35–45 minutes; the CMU reboots automatically during installation — **do not turn off the car or unplug the USB drive**).
     - **Two-file `v55`–`70.00.100A`:** Install **`*_failsafe.up`** first, then repeat steps 5–6 to install **`*_reinstall.up`**.
7. **Complete and restart:**
   - Wait until Mazda's updater explicitly displays **Update Successful**.
   - Turn the ignition completely **OFF**, unplug the USB drive, wait ~30 seconds for full shutdown, and restart into 100% factory **Mazda Connect**.

---

## 5. Diagnostic Files on Your USB Drive

If an install or recovery stopped with an error screen and you want to inspect why on a computer, look for these plain-text files on the USB drive (they contain zero passwords, keys, or personal data):

- **`mzd-bootstrap-install.log`** — Timestamped log from Mazda Connect's USB prompt and staging steps.
- **`MZD_RECOVERY/journal.toml`** — Current checkpoint state (`operation`, `stage`, `p1_tar_sha256`, `p1_tree_sha256`). **Never edit or delete this folder manually while a recovery is pending!**
- **`mzd-drive-logs/latest/`** *(created only when an empty `MZD_DRIVE_DIAG` file is present on the USB drive)* — Kernel `dmesg`, `mzd-boot`, and `mzdd` boot diagnostics.

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md) — Brick-risk engineering, atomic 3-step `/dev/ffx00` cutover, kernel `0010` + Stage 1 U-Boot write fences, honest verified hardware matrix & empirical DPS-150 power-cut testing receipts
- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md) — Day-to-day `mzd-boot` controls (`Hold Back`, `★` default, live USB hotplug, `~10–25 s` atomic OS swaps, and `Restore Factory`)
- [`docs/ONBOARDING.md`](ONBOARDING.md) — Plain-English zero-brick overview, supported Gen-1 Mazda models, and full storage map
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md) — Protecting the soldered eMMC, regional `mmcblk0p4` space limits, and power-rail safety
- [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md) — Engineering safety invariants and automated zero-brick verification gates
