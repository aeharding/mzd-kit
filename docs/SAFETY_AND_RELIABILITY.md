# Safety & Reliability Engineering

> **Short version:** `mzd-kit` is engineered so that **a power loss at any millisecond, a buggy custom OS, or a failed update cannot brick your Gen-1 Mazda Connect head unit**. Mazda's permanent factory bootloader chip (`SPI-NOR mtd0..mtd8`), processor fuses (`OCOTP`), factory Linux rootfs (`/dev/ffx01`), factory car settings (`mmcblk0p2`), and factory **Mazda Connect** kernel sectors (`/dev/ffx00` Stock `TOOB` window) are never overwritten — enforced simultaneously at compile time, in the Linux kernel block layer, in bare-metal Stage 1 firmware, and in CI.

Looking for step-by-step recovery instructions right now? Jump straight to **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)** or the everyday **[`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)**.

---

## Table of Contents

1. [Brick-Risk Engineering & Atomic 3-Step FlashFX Pro Sector-0 Cutover](#1-brick-risk-engineering--atomic-3-step-flashfx-pro-sector-0-cutover)
2. [Defense-in-Depth Write Fences (Compile-Time, Kernel & Runtime)](#2-defense-in-depth-write-fences-compile-time-kernel--runtime)
3. [Unseen-Hardware Risk Mitigations, 4 Storage Guards & Verified Hardware Matrix](#3-unseen-hardware-risk-mitigations-4-storage-guards--verified-hardware-matrix)
4. [Empirical Bench Power-Cut Fault-Injection Testing Receipts](#4-empirical-bench-power-cut-fault-injection-testing-receipts)
5. [Related Guides](#5-related-guides)

---

## 1. Brick-Risk Engineering & Atomic 3-Step FlashFX Pro Sector-0 Cutover

### 1.1 What `mzd-boot` Never Touches

A true "brick" on an embedded i.MX6Q head unit happens when early boot firmware, hardware security fuses, or factory recovery partitions are corrupted. `mzd-kit` eliminates that entire failure class by construction:

| Hardware Region | Technical Location | Factory Role | `mzd-kit` Policy |
| --- | --- | --- | --- |
| **Permanent factory bootloader chip** | SPI-NOR `mtd0..mtd8` (`IBS 1.68.10` / `IBC 1.68.21`, 8 MiB) | Cold-boot ROM → hardware bring-up → FlashFX kernel loader | **0 bytes written, forever.** Disabled in Linux DTS/Kconfig and Stage 1 U-Boot; read strictly `O_RDONLY` for preflight allowlist check only. |
| **Processor one-time fuses** | i.MX6Q `OCOTP` eFuses / HAB | Boot mode, silicon ID, secure-boot fuses | **0 bytes written, forever.** `CONFIG_NVMEM=n`, `CONFIG_MXC_OCOTP=n`, `CONFIG_FSL_CAAM=n`, `&ocotp` disabled in DTS. |
| **Factory Mazda Connect rootfs** | NAND `/dev/ffx01` (`RelFS`) | Stock Linux `3.0.35` `/jci` OS & recovery updater | **Never formatted or wiped.** Untouched during Two-Stage Install, OS Update/Swap, and Restore Factory. |
| **Factory Mazda Connect kernel & initrd** | NAND `/dev/ffx00` Stock `TOOB` window (`1..=7,788` on `74.00.324A`, `3.99 MiB`) | Factory `3.0.35` `zImage`, `initrd`, and `cmdline` | **0 bytes written, forever.** Dynamically derived from each car's live `TOOB` and SHA-256 verified before and after every `/dev/ffx00` operation. |
| **Factory car settings & licenses** | eMMC `mmcblk0p2` (`/tmp/mnt/data_persist`, `572.24 MiB`, sectors `16..=1,171,967`) | Bluetooth pairings, radio presets, VIN/license data | **0 bytes written, forever.** Raw 16-byte MBR entry stays bit-identical; kernel hard-RO (`-EROFS`). |
| **Protected eMMC boot/security areas** | `mmcblk0boot0`, `mmcblk0rpmb` | Factory boot area & replay-protected memory block | **0 bytes written, forever.** `boot0` kernel-locked RO; `rpmb` omitted from block-device allocation. |

### 1.2 How the 3-Step Atomic `/dev/ffx00` Cutover Works

Mazda's SPI-NOR bootloader (`IBC 1.68.21`) reads a single 512-byte `TOOB` table at **Sector 0** of NAND partition `/dev/ffx00` (probed dynamically via `BLKGETSIZE64` → `/sys/block` → `SEEK_END`; `22,908,928 B` = `44,744` sectors on `74.00.324A`) to locate the kernel and command line. On a factory unit, Stock occupies the low sectors (`1..=7,788` on `74.00.324A`), while the upper tail (`8,192..=44,743`, `~17.8 MiB`) sits completely empty (`0xFE` FlashFX erased fill).

Two-Stage `mzd-boot` flashes a tiny **`~77 KiB`** (hard-capped at `<= 96 KiB`) bare-metal Stage 1 U-Boot SPL (`mzd-stage1.bin`, `STAGE1_SEMVER = 2.0.0`, `STAGE1_ABI_VERSION = 2`) into that unused tail in **`1.85–2.06 s`** — **`19.2×` faster** than retired legacy `~6.3 MiB` (`35.55 s`) full-Linux NAND flashes! Every flash (`boot/crates/mzd-option-a2-ffx00/src/lib.rs::install_stage1_toob`) executes an unbreakable 3-step sequence (preceded by a Stock-first Step 0 on upgrades):

1. **Pre-Flight Safety Interlocks (0 bytes written):**
   - Rejects any forbidden device path (`mtd*`, `ocotp`, `nvmem`, `mmcblk*`, `spidev*`, symlinks) and dynamically computes `Ffx00Layout::from_factory_toob()` from the live `/dev/ffx00` size and factory `TOOB` (rejecting shifted `type=0 >= 512`, aligning `cmdline_sector` to 512 sectors past Stock, placing Stage 1 at `+16`, and enforcing `>= 64` tail sectors of IBC `0x00912af8` read-bug headroom — preserving bit-exact `74.00.324A` parity `7,784 → 7,789 → 8,192 → 8,208; 44,744 → 44,680`).
   - Validates `MZD1` header (`abi_ver >= 2`) + payload CRC-32 + SHA-256 and runs an instruction-exact simulator of `IBC 1.68.21`'s FlashFX reader (`0x009129fc..0x00912bec`, including the `0x00912af8` bulk-loop off-by-one bug across `spp ∈ {1, 2, 4, 8, 16}`).
   - Verifies clean `0xFE` tail on fresh installs, hashes the dynamic protected Stock window (`1..stock_protected_end_excl`), and writes/verifies the immutable mirrored `MZF1` factory Sector-0 anchor on `mmcblk0boot1` (`0x00400` and `0x00C00`) before touching `/dev/ffx00`.
   - On upgrades from an existing `mzd-boot` install (**Layer 6 Stage 0**): flips Sector 0 back to the car's verified factory Stock `TOOB` *first*, flushes with `fsync` + `ioctl(BLKFLSBUF)`, and SHA-256 verifies Sector 0 so the car is guaranteed bootable into Stock Mazda Connect before any tail byte is modified.
2. **Step 1 — Tail Payload Write (`Stage A`, Sector 0 still points to valid Stock `zImage`):**
   - Writes the 1-sector NUL-terminated `type=2` command line at `cmdline_sector` (`8,192` on `74.00.324A`, defeating `IBC 1.68.21`'s `strlen(NULL)` defect) and the `~77 KiB` Stage 1 `MZD1` binary at `payload_start_sector..N` (`8,208..N`).
   - Protected Stock sectors and live Sector 0 are **untouched** throughout this step.
3. **Step 2 — Full Physical NAND Readback Verification (`fsync` + `ioctl(BLKFLSBUF)`):**
   - Calls `fsync` (`sync_all()`) followed by Linux `ioctl(BLKFLSBUF)` to drop the block-device page cache completely, forcing all verification reads directly from physical NAND through FlashFX Pro rather than RAM cache.
   - Re-hashes the command-line sector, every byte of Stage 1 `[payload_start..N]`, AND the entire protected Stock window. Any mismatch **aborts immediately before touching Sector 0** — leaving Stock Mazda Connect 100% intact.
4. **Step 3 — Single Atomic 512 B FlashFX Pro Sector-0 Flip (`Stage B`):**
   - Writes the new 512-byte 2-entry `TOOB` table to Sector 0 — executed by FlashFX Pro's copy-on-write FTL as a single atomic logical sector commit — followed immediately by `fsync` + `ioctl(BLKFLSBUF)` + Sector-0 SHA-256 readback + final protected-Stock re-hash.

> **On Restore Factory, the order is strictly mirrored (`revert_to_factory_from_bytes`):**
> Sector 0 is flipped back to the verified 512-byte factory Stock `TOOB` **first** and verified via `BLKFLSBUF` readback (making the car immediately bootable into bone-stock Mazda Connect). Only *after* Sector 0 is verified restored are tail sectors refilled with `0xFE` and `mmcblk0boot1` scrubbed back to its exact recorded factory fill byte (`0x00`/`0xFF`).

### 1.3 Millisecond-by-Millisecond Power-Loss Timeline

```mermaid
flowchart LR
    A["Pre-Write Guards & Backup<br/>4 Storage Guards + MZD_RECOVERY/<br/>+ sync(2) + fsync(blkdev)<br/>(0 car bytes changed)"]
    B["eMMC Repartition<br/>p1 shrink + p3 16 MiB RO<br/>+ p4:/mzd-boot/os/ + fsck.relfs<br/>(Sector 0 = Stock)"]
    C["Stage A: Tail Write<br/>ffx00 [8192, 8208..N]<br/>~77 KiB (1.85 s)<br/>(Sector 0 = Stock)"]
    D["Physical Readback<br/>fsync + BLKFLSBUF<br/>SHA-256 [tail & Stock]<br/>(Sector 0 = Stock)"]
    E["Stage B: Sector 0 Flip<br/>Single 512 B FlashFX<br/>CoW atomic commit"]
    F["Verified Installed<br/>Stage 1 -> p4:/mzd-boot/os/<br/>MZD_RECOVERY/ deleted"]

    A --> B --> C --> D --> E --> F
```

```text
Operation & Exact Power-Cut Window         Internal State on Cut            Next Power-On Outcome & Recovery
------------------------------------------------------------------------------------------------------------------------
FIRST-TIME INSTALL (NA 5m 44s measured; EU ~15-18 min)
  [Preflight]  4 Storage Guards + >= 11.0V 0 bytes written to car           Unsupported storage / low battery refused calmly
               (read-only classification)                                   with stable CMU-* code & [ Exit ] (instant WDOG1).
  [0% .. ~30%] Backup p1 -> USB            0 bytes written to car           Boots 100% bone-stock Mazda Connect.
               + sync(2)+fsync(blkdev)                                      Re-plug USB -> Resume (or delete MZD_RECOVERY/).
  [~30% .. ~95%] Patch MBR, format/restore Sector 0 still points to Stock;  Boots factory Mazda Connect. Re-plug same USB ->
               p1, verify fsck.relfs,      p2 untouched; MZD_RECOVERY/      prompt auto-detects journal.toml -> Resume finishes
               populate p3 (16 MiB) & p4   intact & synced on USB           p1/p3/p4 cleanly (no serial cable).
  [~95% .. ~99%] Stage A tail write        Sector 0 still points to Stock;  Boots factory Mazda Connect. Re-plug same USB ->
               (~77 KiB, 1.85-2.06 s) +    p1/p3/p4 already verified        Resume finishes final ~2 s Stage 1 flip.
               BLKFLSBUF SHA-256 readback
  [99.9%]      Stage B 512 B Sector 0 flip FlashFX Pro CoW atomic sector:   Pre-commit -> boots Stock (Resume finishes).
               (~1 ms logical commit)      either old Stock or new Stage 1  Post-commit -> Stage 1 -> p4:/mzd-boot/os/ (3-strike trial).

STAGE 1 BOOTLOADER UPDATE (1.85-2.06 s when SHA-256 differs; 0 writes when identical)
  [Stage 0]    Flip Sector 0 -> Stock      Sector 0 = Stock (verified)      Boots factory Mazda Connect.
  [Stage A]    Overwrite tail + BLKFLSBUF  Sector 0 still = Stock           Boots factory Mazda Connect; re-run update.
  [Stage B]    Flip Sector 0 -> New S1     Atomic CoW commit                Pre-commit -> Stock; Post-commit -> New Stage 1.

SINGLE-SLOT OS UPDATE OR OS SWITCH (~10-25 s; 0 writes to p1, p2, p3, or /dev/ffx00)
  [0% .. 99%]  Stage into p4:/mzd-boot/    Live p4:/mzd-boot/os/ & MZB1 v2  Boots previous working OS normally; stale os.next
               os.next/ + SHA-256 verify   completely untouched             is cleaned automatically on next Stage 2 entry.
  [99.9%]      2-rename atomic swap        os -> os.prev, os.next -> os +   recover_interrupted_os_swap() promotes complete
               (os -> os.prev, os.next->os) fsync(mzd-boot)                 os.next forward OR restores intact os.prev cleanly.
  [100%]       MZB1 v2 arm trial_pending=1 Dual-sector 1<->5 CRC-32 + seq;  New OS runs 3-strike trial; failing 3x drops straight
               (boot1 opposite sector)     previous sector stays intact     to Stage 2 Recovery (12 s auto-boot to Stock).

RESTORE FACTORY (NA 5m 39s measured; 0-byte-diff bone-stock)
  [Phase 1]    Backup shrunk p1 -> USB     0 bytes changed on car           Boots normally; re-plug USB to retry or cancel.
  [Phase 2]    Restore Sector 0 -> Stock   Car already boots bone-stock!    Boots factory Mazda Connect. Re-plug same USB ->
               FIRST, refill tail 0xFE                                      Resume finishes MBR/p1 expand & boot1 scrub.
  [Phase 3]    Restore 512 B factory MBR,  Sector 0 = Stock; verified       Boots factory Mazda Connect. Re-plug same USB ->
               expand/verify p1, scrub     MZD_RECOVERY/ still on USB       Resume finishes p1 restore + fsck.relfs -> 0-byte diff.
               boot1 -> delete MZD_RECOVERY
```

For full recovery steps — including the ultimate fallback via an official Mazda `.up` firmware package if a USB stick were ever physically lost — see **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)**.

---

## 2. Defense-in-Depth Write Fences (Compile-Time, Kernel & Runtime)

Even though custom OSes enjoy **full Linux `root` freedom** above the hardware boundary (no artificial container or capability wall — see [`docs/NORTH_STAR.md`](NORTH_STAR.md)), a misbehaving root process running inside a custom OS **still cannot overwrite Mazda's factory storage or `mzd-boot`'s rescue environment**. Four independent layers enforce this boundary:

### 2.1 Layer 1 — Linux `7.3.7` Kernel Patch `0010` (`mazda,boot1-only-rw` Hard-RO Fence)

In [`bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch`](../bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch), when the Device Tree marks `&usdhc3` with `mazda,boot1-only-rw`, the kernel enforces a compile-time `MAZDA_P4_PARTNO = 4` **un-bypassable block-layer write fence** at probe time and on every single I/O request (all legacy 3-partition `p3` RW fallbacks were purged in `0826c53`):

| Device / Operation | 4-Partition Two-Stage Layout (`p1`+`p2`+`p3`+`p4`) | Enforcement Point |
| --- | --- | --- |
| `mmcblk0` whole-disk MBR (part 0, LBA 0) | **Hard-RO (`-EROFS`)** | `partno != 4` rejected in `mmc_blk_mq_issue_rq` & `mmc_blk_rw_rq_prep` |
| `mmcblk0p1` (Stock `relfs` `/tmp/mnt/resources`) | **Hard-RO (`-EROFS`)** | `BD_READ_ONLY` + immutable `[mazda_rw_start, mazda_rw_end)` LBA fence |
| `mmcblk0p2` (Stock `data_persist`) | **Hard-RO (`-EROFS`)** | `BD_READ_ONLY` + immutable LBA fence |
| `mmcblk0p3` (`16 MiB` Stage 2 + `/mzd-boot/factory/` car backups) | **Hard-RO (`-EROFS`) forever** | Unconditionally locked RO (`MAZDA_P4_PARTNO = 4`); fails closed RO if `p4` is absent or invalid |
| `mmcblk0p4` (Custom OS `os/` + `persist/`) | **Writable (ONLY user-area RW partition)** | Probe validates non-overlap, `>= 256 MiB`, and snapshots immutable boot-time LBA bounds (`os/rootfs` stays mounted RO at runtime; Mesa `24.0.9` shader cache stages RO → `/tmp` tmpfs for `0` steady-state eMMC writes) |
| `mmcblk0boot1` (`>= 512 KiB` boot-control & factory anchor) | **Writable (`MZB1 v2` / `MZF1`)** | Verified `EXT_CSD_PART_CONFIG_ACC_BOOT0 + 1`; `PARTITION_ACCESS = 0` unconditionally restored on shutdown |
| `mmcblk0boot0`, `mmcblk0rpmb`, `mmcblk0p5+` | **Hard-RO / Unallocated** | `boot0` locked RO; `rpmb` skipped during disk allocation |
| `BLKROSET(0)`, `MMC_IOC_CMD`, `MMC_IOC_MULTI_CMD`, `power_ro_lock` | **Blocked (`-EROFS` / `-EPERM`)** | Prevents `root` from clearing `BD_READ_ONLY` or issuing raw eMMC `CMD24`/`CMD25`/`CMD38` bypass ioctls |
| SPI-NOR (`&ecspi1`), eFuses (`&ocotp`), raw NAND | **Physically absent from kernel** | Disabled in DTS + `CONFIG_MTD=n`, `CONFIG_NVMEM=n` (verified by CI Gates `[2/20]`, `[8/20]`, and `[9/20]`) |

Patch `0010` also issues a warm-`kexec` `CMD0 GO_IDLE_STATE` reset in `drivers/mmc/core/mmc.c` and restores `PARTITION_ACCESS = 0` in `mmc_blk_shutdown` so warm transitions back into Stock Linux `3.0.35` always re-enumerate the internal eMMC cleanly.

### 2.2 Layer 2 — Stage 1 U-Boot SPL (`~77 KiB`) Compile-Time, Build-Time & Runtime Locks

Stage 1 (`boot/stage1/`, pinned mainline U-Boot `v2025.01`, `STAGE1_SEMVER = 2.0.0`, `STAGE1_ABI_VERSION = 2`, position-independent ARM32 `zImage` with 512-byte `stage1_stub.S` preamble, `MZD1` CRC-32 header, and compile-time `ARCH_DMA_MINALIGN` cacheline invariants `beab5e6`) cannot write to SPI-NOR, NAND, eFuses, or any user eMMC partition even if a bug existed in its own code:

- **Compile-time `.config` Zero-Brick locks (`mazda_cmu_stage1_defconfig`):**
  `CONFIG_NAND=n`, `CONFIG_SPI=n`, `CONFIG_DM_SPI=n`, `CONFIG_SPI_FLASH=n`, `CONFIG_MTD=n`, `CONFIG_MXC_OCOTP=n`, `CONFIG_FSL_CAAM=n`, `CONFIG_EXT4_WRITE=n`, `CONFIG_MMC_HW_PARTITIONING=n`, `CONFIG_MMC_IO_VOLTAGE=n`, `CONFIG_MMC_UHS_SUPPORT=n`, `CONFIG_MMC_HS200_SUPPORT=n`, `CONFIG_MMC_HS400_SUPPORT=n`, `CONFIG_USB=n`, `CONFIG_VIDEO=n`, `CONFIG_NET=n`, `CONFIG_CMDLINE=n`, `CONFIG_EFI_LOADER=n`.
- **Automated 4-gate build audit (`bsp/scripts/build-stage1-uboot.sh`):**
  1. **`.config` audit:** Fails the build if any forbidden option is `=y` or any required lock (`CONFIG_POSITION_INDEPENDENT`, `CONFIG_NO_NET`, `CONFIG_SILENT_CONSOLE`) is missing.
  2. **ELF `nm` forbidden-symbol gate + C11 `MZB1 v2` truth-table parity:** Runs `arm-linux-gnueabihf-nm` against the linked `u-boot` ELF and rejects any symbol matching `(^|_)(gpmi|nand|spi_flash|mtd|ocotp|fuse|ext4fs_write|usb|eth|fec|arp|mmc_erase|mmc_hwpart|mmc_boot_wp)` (after self-testing the regex against 10 synthetic dangerous symbols!), plus compiles and runs `boot/stage1/tests/mzb1_v2_test.c` verifying all 21 `_Static_assert`s, golden IEEE CRC-32 (`0xDCDC286A`), and the full 12-case single-slot state-machine truth table matching Rust `mzd-boot-layout::mzb1` 1:1.
  3. **PIC relocation audit:** `readelf -r` asserts `R_ARM_RELATIVE` relocations only (load-address independent).
  4. **Size ceiling, `MZD1` CRC-32 & dual-address QEMU smoke:** Enforces `<= 96 KiB` (`98,304 B`) and optionally boots `mzd-stage1.bin` in QEMU `sabrelite` at both `0x10008000` and `0x12000000`.
- **Double-fenced runtime eMMC write barrier:**
  - *Fence A (`board/mazda/cmu_gen1/cmu_gen1.c::mzb1_write_sector`):* Verifies `MZB1 v2` magic/CRC-32, permits ONLY `hwpart == 2` (`mmcblk0boot1`) and ONLY logical sector `1` or `5`, verifies byte-for-byte readback, and unconditionally restores `hwpart 0` (`USER`).
  - *Fence B (`boot/stage1/patches/0003-mmc-write-fence-boot1-mzb1-only.patch` in `drivers/mmc/mmc_write.c`):* Compiles out `mmc_berase` completely (always returns `0` blocks erased) and rejects **every** `mmc_bwrite()` call unless `block_dev->hwpart == 2 && blkcnt == 1 && (start == 1 || start == 5)`.

### 2.3 Layer 3 — Single-Slot `MZB1 v2`, Zero-Write Steady-State Boots & Escape Hatches

All mutable boot-control state lives exclusively in **`MZB1 v2`** (`boot/stage1/board/mazda/cmu_gen1/mzb1.h` ↔ `boot/crates/mzd-boot-layout/src/mzb1.rs`, `schema_ver = 2`, `STAGE1_ABI_VERSION = 2`) — `boot-state.toml`, `GLC1`, and dual A/B slot directories are completely retired (`0826c53`, `48049d1`, `14fbdea`). `MZB1 v2` is a 512-byte packed struct protected by a trailing IEEE 802.3 CRC-32 (`0xDCDC286A` golden vector) and strictly monotonic 64-bit `seq`, ping-ponged across **two disjoint sectors on `mmcblk0boot1`**: sector `1` (`0x0200`) and sector `5` (`0x0A00`) — strictly non-overlapping with mirrored `MZF1` factory anchors (`2..3`/`6..7`). Every update writes the *opposite* sector, so a power cut mid-write leaves the previous CRC-valid sector completely intact.

At every cold boot, Stage 1 evaluates hardware and `MZB1 v2` in strict fail-safe priority order:

1. **Hardware escape hatch — `Hold Back` while booting** (polled directly from VIP SPI `0x00B3`/`0x009B`, **0 eMMC writes**): Boots straight into kernel-RO `mmcblk0p3` Stage 2 Rescue Menu. Even if a custom OS is completely broken or `p4` was wiped with `rm -rf /`, holding **`Back`** (or triggering Mazda's 10 s `Back + Nav + Mute` hardware reset and holding **`Back`**) always opens the Commander-only Stage 2 menu.
2. **Fail-closed legacy `MZB1 v1` routing:** If neither sector `1` nor `5` holds a valid `v2` block, but a CRC-valid legacy `schema_ver == 1` block is present, Stage 1 performs **0 `boot1` writes**, logs `[MZD1_WARN] legacy MZB1 schema_ver=1`, and routes straight to Stage 2 on `p3` for seamless in-place `v1 → v2` migration (never dropping into blank-`MZB1` RAM-bench mode).
3. **ABI safety floor (`min_stage1_abi > 2`):** Hands off straight to Stage 2 (`MZB1_RC_ABI_TOO_OLD`).
4. **In-OS menu entry (`Boot Options…` / `CmdEnterBootMenu` `0x0169`):** When `next_action == BootMenu`, clears the one-shot intent atomically and boots Stage 2.
5. **Explicit Stock boot (`next_action == BootStock` or `default_os == Stock`):** Boots the vehicle's own Stock `3.0.35` kernel and initrd directly from kernel-RO `p3:/mzd-boot/factory/`.
6. **Custom OS single slot (`p4:/mzd-boot/os/{boot,rootfs,meta.toml}`, `mzd_boot.target=os`):**
   - **Zero-write steady-state boots (`mzb_w = 0`, `trial_pending == 0`, `boot_attempts == 0`):** Once an installed OS confirms healthy via `/run/mzd/healthy` → `mzd-boot mzb1 settle`, everyday boots execute with **zero `mmcblk0boot1` writes** (`attempt=0/<max>`), eliminating `~644 ms` cold / `~161 ms` warm `MMC04G` SLC write latency and everyday `boot1` wear!
   - **3-strike trial fallback (`trial_pending == 1` or `InstallComplete`):** Every freshly installed or updated OS boots under active 3-strike protection (`boot_attempts = 1..=3`). If it fails to confirm healthy **3 times** (`max_attempts = 3`), Stage 1 drops automatically into Stage 2 Recovery (`MZB1_RC_STRIKE_EXHAUSTED`, `mzd_boot.stage1_rc=2`), which auto-boots preserved **Mazda Connect** after 12 seconds unless you rotate the Commander knob to intervene.
   - If Stage 2 itself ever fails to load, Stage 1 falls back directly to Stock `3.0.35`.

### 2.4 Layer 4 — Automated 20-Check CI Safety Gate

Every commit and release is audited by [`scripts/check-safety-invariants.sh --strict`](../scripts/check-safety-invariants.sh) across both SD-only and internal-eMMC profiles (`20/20` checks), blocking any PR that introduces MTD/SPI-NOR/OCOTP write primitives, disables kernel `0010` RO fences, leaks private data or proprietary blobs, breaks BusyBox `1.20` POSIX compatibility in Stock hooks, or regresses Reverse camera / VIP watchdog invariants.

---

## 3. Unseen-Hardware Risk Mitigations, 4 Storage Guards & Verified Hardware Matrix

We are strictly transparent about what has been verified on live silicon versus what still awaits community hardware validation.

### 3.1 Honest Verified Hardware Matrix

| Hardware / Firmware Dimension | Bench- & Car-Proven Today | Untested / Community-Validation Targets |
| --- | --- | --- |
| **Vehicle & Model Year** | **2016 Mazda3 (NA)** — live bench CMU + real-car drives | `2014–2018` other Mazda3 trims; `Mazda6 (2016–2021)`, `CX-3 (2016–2021)`, `CX-5 (2016–2020)`, `CX-9 (2016–2020)`, `MX-5 Miata (2016–2023)`, `Mazda2 / Scion iA (2016–2020)` |
| **CMU Board Revision & SoC** | **`HW11`** board, Freescale/NXP **i.MX6Q** (fused dual-core, `cpu0`/`cpu1`) | Earlier Gen-1 board revisions (**`HW09`**, **`HW10`**) and late-run Gen-1 revisions |
| **Internal eMMC Silicon** | **Toshiba `MMC04G`** 4 GB eMMC (`7,684,096` sectors = `3,752 MiB`, `21.58–28.2 MiB/s` DDR52 in Stage 1) | Non-Toshiba 4 GB eMMC parts (e.g., Micron / Samsung / SK Hynix variants if fitted across model years) |
| **SPI-NOR Bootloader (`mtd0..3`)** | **`IBS 1.68.10`** (`mtd0`) + **`IBC 1.68.21`** (`mtd2`/`mtd3`) — live-verified on NA `74.00.324A` *(and SHA-256 bit-identical inside 4A ADR `74.00.333A` `.up` packages)* | Older or alternate SPI-NOR bootloader builds (preflight allowlist **fails closed** rather than guessing!) |
| **Stock Firmware Branch & Region** | **NA `74.00.324A`** (`~877–878 MiB` `mmcblk0p1` RelFS) | **EU** (`~2,437 MiB` `p1`), **4A ADR** (`~1,978.6 MiB` `p1`), **JP** trims; older **`70.00.xxx`** (`70.00.100A`, `70.00.335C`) and `v55–v59` branches |
| **Display & GMSL Bridge** | **`MAX9259` + `MAX9264`** 7″ `800×480` LVDS + `GPIO148` (`LVDS Powerdown`) hardware reset | Alternate panel/touch-controller revisions across `HW09`/`HW10` or MX-5/CX-9 trims |
| **Not Supported (Different Hardware)** | — | **Gen-2 widescreen Mazda Connect** (`8.8″`/`10.25″`: `2019+` Mazda3, CX-30, CX-50, `2021+` CX-5/CX-9, `2024+` MX-5) |

### 3.2 The 4 Storage-Gracefulness Guards (`0b8e0fc`) & Additional Unseen-Car Mitigations

Rather than hoping unseen firmware trims or hardware revisions look like a North American `2016 Mazda3`, `mzd-kit` runs **four fail-closed storage-gracefulness guards** strictly *before* mounting USB writable or modifying a single internal byte, layered on top of zero-write Try Mode, native Stock `3.0.35` Stage 2, and cryptographic USB verification:

1. **Guard #1 — Upfront `mmcblk0boot1` Clean-Canvas Check (`verify_boot1_clean_canvas`):**
   Inspects `/dev/mmcblk0boot1` strictly read-only *before* mounting USB RW or creating `MZD_RECOVERY/journal.toml`. Refuses installation fail-closed if `boot1` is undersized (`< 512 KiB`, `CMU-B1-02`) or contains unrecognized non-blank data (`CMU-B1-01`).
2. **Guard #2 — Dynamic `/dev/ffx00` Stock Ceiling (`Ffx00Layout::from_factory_toob` + `BLKGETSIZE64`):**
   Never hardcodes Stock `74.00.324A` sector offsets. Probes live `/dev/ffx00` capacity (`BLKGETSIZE64` → `/sys/block` → `SEEK_END`) and parses the car's own Sector-0 `TOOB` (rejecting shifted `type=0 >= 512`) to dynamically compute the protected Stock ceiling, 512-sector-aligned `cmdline_sector`, `+16` Stage 1 start, and mandatory `64`-sector IBC `0x00912af8` tail headroom (preserving bit-exact `74.00.324A` geometry while adapting safely to unseen Stock kernel sizes).
3. **Guard #3 — Upfront Read-Only Storage Classifier (`classify_cmu_storage`) & Calm Refusal Screen:**
   Pure `#![forbid(unsafe_code)]` `mzd-boot-layout::classifier::classify_cmu_storage()` runs strictly read-only on Stage 2 entry *before* any `p3`/`p4` mount or boot-control write. Any unrecognized, GPT, third-party, or retired legacy layout (`CMU-MBR-01..07`, `CMU-GPT-01`, `CMU-B1-01..03`, `CMU-FFX-01..04`, `CMU-LAY-01`, `CMU-LEG-01`) renders a calm **`UnsupportedStorage`** refusal screen with its stable `CMU-*` diagnostic code and `[ Exit ]` (instant hardware `WDOG1` reset back to Stock with **0 bytes modified**).
4. **Guard #4 — Upfront RO `p1` Shrink Validation + Single-Sourced `11.0 V` Battery Floor (`MIN_SAFE_BATTERY_MV`):**
   Validates RO `mmcblk0p1` health and dynamic shrink math *before* touching USB or internal storage, and enforces a single-sourced **`11.0 V`** battery floor (`MIN_SAFE_BATTERY_MV = 11_000` across `mzd-protocol`, `sdk/include/mzd.h::MZD_MIN_SAFE_BATTERY_MV`, and Layer-0 `mzd-boot-layout`) via calibrated Renesas VIP ATOD before Stage 2 Install, Update, and Restore Factory.
5. **Zero-Write Live-USB Try Mode & `O_RDONLY` SPI-NOR Bootloader Allowlist:**
   Owners can verify display, Commander knob, audio, and backup camera directly from a FAT32 USB stick (**0 bytes** written internally). On install, preflight reads `mtd0`/`mtd2`/`mtd3` strictly `O_RDONLY` and refuses unrecognized bootloader hashes fail-closed.
6. **Dynamic `p1` RelFS Shrink Sizing (Never Hardcodes NA Sizes):**
   `mzd-boot-layout::two_stage_mbr::plan_two_stage_install()` measures the actual live bytes used in `/tmp/mnt/resources` (`used_p1_bytes`) on *that specific car* and computes a `4 MiB`-aligned 4-partition layout (`p2` untouched; `p1` retains `+5%` RelFS overhead + `16 MiB` metadata + `32 MiB` hard floor / up to `256 MiB` Stock update cushion; `p3 = 16 MiB` RO Stage 2; `p4 >= 512 MiB` sized so live `os/` + atomic staging `os.next/` + `persist/` always fit simultaneously).

   | Regional Firmware Profile | Measured Stock `p1` Used | Shrunk `p1` (Kept Free) | `p2` (`data_persist`) | `p3` (Stage 2 RO) | `p4` (Single-Slot `os/` + `os.next/` Staging + `persist/`) |
   | --- | --- | --- | --- | --- | --- |
   | **NA** (`74.00.324A`, bench-verified) | `~878 MiB` | `1,195 MiB` (`+317 MiB` free) | `572 MiB` *(untouched)* | `16 MiB` *(hard-RO)* | `1,968 MiB` (up to `792 MiB` OS + atomic `os.next/` headroom + `256 MiB` persist) |
   | **4A ADR** (`74.00.333A`, layout-verified) | `~1,979 MiB` | `2,351 MiB` (`+373 MiB` free) | `572 MiB` *(untouched)* | `16 MiB` *(hard-RO)* | `812 MiB` (up to `302 MiB` OS + atomic `os.next/` headroom + `151 MiB` persist) |
   | **EU** (`74.00.324A`, layout-verified) | `~2,437 MiB` | `2,651 MiB` (`+214 MiB` free) | `572 MiB` *(untouched)* | `16 MiB` *(hard-RO)* | `512 MiB` (up to **`192 MiB`** OS + atomic `os.next/` headroom + `89 MiB` persist) |

   *(OS authors targeting worldwide Gen-1 compatibility should keep their installed OS `<= 192 MiB` so both live `os/` and atomic-update staging `os.next/` fit cleanly on EU units as well as NA/4A.)*

7. **Car-Specific Stock Backups, Pure-Stock-`3.0.35` Stage 2 & `verify-consumer-stick.sh`:**
   - Extracts each car's *own* Stock `3.0.35` `stock-zimage`, `stock-initrd`, `stock-cmdline`, `mbr-factory.bin`, and `ffx00-sector0.bin` into both synced USB `MZD_RECOVERY/` and kernel-RO `mmcblk0p3:/mzd-boot/factory/` (plus mirrored write-once `MZF1` anchors in `mmcblk0boot1`).
   - Runs Stage 2 install, rescue, and Restore Factory on the car's **own native Stock `3.0.35` kernel & OEM drivers** (with RCU-safe `umount2` kicker `957537f`), eliminating Linux-7 eMMC/NAND/RelFS driver mismatch risk on unseen cars.
   - `scripts/verify-consumer-stick.sh` runs a read-only 7-stage cryptographic gate enforcing `cmu-boot.toml` + `SHA256SUMS`, `MZD1 abi_ver >= 2`, rejection of retired `mzd_boot_initramfs`, zero bench/telnet cmdline tokens in BOTH TOML and raw DTB, stripped static ARMv7 LE ELF ABI (`0 PT_INTERP`, `0 DT_NEEDED`, `0 __atomic_*_8`), Kenatia `.up` trigger integrity, `cprxd` BlueZ-DBus readiness, and `mzd-pack verify` + `mzd-boot verify-bundle`.

---

## 4. Empirical Bench Power-Cut Fault-Injection Testing Receipts

Every power-cut claim in this repository is backed by controlled hardware fault-injection testing on a real Gen-1 Mazda3 (`HW11`, `74.00.324A` NA, Toshiba `MMC04G`) powered by a programmable **DPS-150** bench supply executing **instantaneous hard `0.000 W` B+ cuts** mid-operation — not graceful shutdowns, and not simulation alone.

### 4.1 Real Bugs Caught & Fixed by Bench Fault Injection Before Release

| Real Bug Caught on Hardware | How Fault Injection / Live Silicon Exposed It | Permanent Engineering Fix (Commit) |
| --- | --- | --- |
| **Linux `3.0.35` VFAT 30-second dirty-journal window** | Cutting DPS-150 to `0.000 W` right after `write_mbr_and_verify()` proved that on Stock Linux `3.0.35` `vfat`, `fsync(dir_fd)` does *not* flush renamed FAT32 directory entries, FAT allocation chains, or the USB SCSI write cache (`vm.dirty_expire_centisecs = 30 s`). eMMC committed the new MBR while `MZD_RECOVERY/journal.toml` on USB silently reverted to an earlier checkpoint. | Mandatory `PathAOps::sync_scratch_media()` executing POSIX `sync(2)` + `fsync(blkdev_fd)` (`blkdev_issue_flush` / USB SCSI `SYNCHRONIZE CACHE`) across all 15 Install/Uninstall checkpoints strictly before every eMMC/NAND transition, plus idempotent MBR resume (`440e3ae`). |
| **Warm-Stock `MAX9259` LVDS HDCP confetti snow** | Live Stock `74.00.324A` → Stage 2 warm handoff revealed that Stock `3.0.35` exports GPIO148 (`MAX9259 PWDNB`) as `/sys/class/gpio/LVDS Powerdown/` (with a space) rather than `gpio148`, leaving MAX9259 latched in Stock's HDCP cipher. | Single-sourced post-export alias resolution (`LVDS Powerdown`, `DO_LVDS_PWRDWN`, `gpio148`), hardware `PWDNB` LOW→HIGH reset while dark, `100 ms` GMSL settle (`29788ad`, `2f4dd96`), plus pre-kexec MAX9259 (`0x80`) / MAX9264 (`0x90`) HDCP-off disarm with RAII `SIGSTOP`/`SIGCONT lvds_service` pause (`17c31ca`) — proven **0 ms HDCP snow** across **14/14** real-LCD captures. |
| **Stage 1 DMA alignment, VIP watchdog & Stock `3.0.35` RCU `umount2`** | Live Two-Stage bring-up caught cacheline-unaligned DMA clobbering Stage 2 initrd, Renesas VIP `~20 s` resets during large USB SHA-256 verification, `devtmpfs`-less Stage 2 USB nodes, and Stock `3.0.35` `CONFIG_NO_HZ` `umount2` RCU stalls. | Compile-time `ARCH_DMA_MINALIGN` ext4 DMA invariants (`47e407d`, `beab5e6`), compile-time `KeepaliveWorkerToken` VIP guard (`a998297`, `17c31ca`), consolidated `SYS_mknodat` block-node materialization (`703afd2`, `17c31ca`), and RCU-safe `umount2` kicker (`957537f`). |
| **Mesa `24.0.9` RO shader cache & `MMC04G` cold `boot1` write latency** | Silicon sub-profiling showed Mesa `24.0.9` opens `mesa_shader_cache/index` `O_RDWR` inside `eglInitialize()` (hitting `-EROFS` during early RO `p4` boot) and a single 512 B `boot1` write costs `~644 ms` on cold 12 V boot. | Zero-write steady-state `MZB1` boots (`mzb_w = 0`, `b51c298`, `48049d1`) + zero-fork RO `p4` → RW `/tmp/mesa-shader-cache` tmpfs staging (`f379433`, `c6e9484`), achieving a **`3.15 s`** cold boot with **0 eMMC shader writes on Boot #2+**. |

### 4.2 Controlled Bench Fault-Injection & Verification Campaigns

| Campaign / Scenario | Fault / Test Applied (Real `HW11` `74.00.324A` NA) | Verified Silicon Outcome |
| --- | --- | --- |
| **Wave 8B — Zero-Write Steady-State & Mesa `24.0.9` Tmpfs Shader Cache (`f379433`–`c6e9484`)** | Cold 12 V IBC → Stage 1 (`mzb_w = 0`) → RO `p4` → zero-fork `/tmp/mesa-shader-cache` staging → first painted Guest frame | **`3.15 s`** live-proven cold boot with **`mzb_w = 0`** (zero `boot1` writes) and **0 eMMC shader writes on Boot #2+** (`p4` remains `-EBUSY`-free for ACC-OFF RO quiesce). |
| **Wave 6 Phase 1 — Direct Stage 2 First-Time Install (`17c31ca` + `beab5e6`)** | Zero-manual cold-boot Stock auto-popup (`T+48.72 s`) → direct 1-hop Pure-Stock-`3.0.35` Stage 2 (`zero_linux7_hop=true`) installing `877 MiB` NA `p1` + `16 MiB` RO `p3` + `p4` + `77.11 KiB` Stage 1 | **`343.70 s` (`5m 43.7s`) total**, **0 ms HDCP snow** (14/14 LCD photos razor-sharp); Stage 1 `/dev/ffx00` atomic cutover took **`1.85 s`** (**`19.2×` faster** than retired `35.55 s` legacy Linux flashes). |
| **Wave 6 Phase 2 — Cold Boot, `0010` RO Fence, `p4` Cut & Dual-Boot Stock** | Real IBC (`1.091 s`) → Stage 1 → Custom OS; live `root` negative-write probes against MBR, `p1`, `p2`, `p3`; hard DPS-150 `0.000 W` cut `16 s` into live session; `Boot Options…` → `★` Favorites → Dual-Boot Stock | **4/4** `0010` RO writes rejected (`rc=1`, `MBR_PRE == MBR_POST`); `p4` `16 s` hard-cut persistence **PASS** (BT/CarPlay/prefs/vol survived); `Boot Options…` → Stage 2 in `+2.35 s`; Stage 1 → Dual-Boot Stock in **`691.64 ms`** (`21.58 MiB/s` DDR52 `p3`, `1,184/1,184` `relfs` files intact). |
| **Wave 6 Phase 3 — Brutal 7.0 s Post-MBR Power Cut (`#35`) → Attempt #1 Resume → 0-Byte Revert** | Instantaneous DPS-150 hard **`0.000 W` × `16.0 s`** cut at `+134.62 s` — **`7.0 s` into `Restoring Mazda resources`** right after MBR patch (deep inside Stock `3.0.35` `vfat`'s 30 s dirty window), followed by USB Resume and full Restore Factory | Post-cut USB `MZD_RECOVERY/journal.toml` (`633 B`, `stage="install_mbr_patched"`), `p1-backup.tar` (`920,536,064 B`, `1,184` files), `mbr-factory.bin`, & `ffx00-sector0.bin` **100% intact** (`440e3ae` sync barrier). Stock auto-popup (`T+59.4 s`, `mode=resume`) → direct Stage 2 (`+7.10 s`, **0 ms snow**) → **Attempt #1 Resume PASS in `230.50 s` (`3m 50.5s`)** (`stage1_ffx00_flash_s = 2.06 s`). Final Restore Factory completed in **`338.71 s` (`5m 38.7s`)** → **`BONE_STOCK_FLASH_EXACT_MATCH=3/3`** (`MBR`, `/dev/ffx00` Sector 0, `boot1`; `parts=[p1, p2]`, `MZD_RECOVERY` removed). |
| **Wave 4 / 5b Earlier Fault-Injection Campaigns (`#35`)** | Controlled DPS-150 `0.000 W` cuts across backup, post-MBR split, and restore stages | Caught & permanently fixed the `3.0.35` VFAT 30 s flush gap (`440e3ae`); verified 14/14 cryptographic 0-byte-diff Restore Factory (`5m 48s` NA). |

---

## 5. Related Guides

- **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)** — Stage-by-stage power-cut matrix and step-by-step recovery procedures (`MZD_RECOVERY/` USB Resume, `Hold Back` → `Restore Factory`, and official Mazda `.up` firmware recovery)
- **[`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)** — Day-to-day `mzd-boot` user guide (`Hold Back`, `★` Favorites default, live USB hotplug, `~10–25 s` atomic OS swaps, and `Restore Factory`)
- **[`docs/ONBOARDING.md`](ONBOARDING.md)** — Plain-English 0 → 100% journey (Try from USB, Install, Recover, Restore Factory)
- **[`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md)** — Formal fail-closed `INV-01`..`INV-08` specification for bootloader contributors
- **[`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md)** — Protecting the soldered eMMC during daily driving, `410 ms` ACC-OFF rail drop, Mesa `24.0.9` tmpfs shader cache, and regional `mmcblk0p4` space budgets
