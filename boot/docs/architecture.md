# mzd-boot Architecture

## 1. Design Philosophy: Two Clean Modes (Two-Stage Single-Slot `MZB1 v2`)

`mzd-boot` enforces a strict **two-mode** user experience so Mazda Connect Gen-1 owners never juggle fragile boot menus, SD-slot quirks, or raw flash commands:

```text
Mode A: Live-USB Try (Removable FAT32 USB)
  └── Zero internal flash writes (optional reversible mzd-bootstrap hook on /jci/scripts/stage_1.sh only).
      Unplug USB -> instant 100% Stock Mazda Connect.

Mode B: Two-Stage Daily-Driver Install (4-Partition eMMC + Bare-Metal Stage 1)
  ├── /dev/ffx00: tiny ~77 KiB bare-metal Stage 1 U-Boot SPL (MZD1 abi_ver=2) in unused tail
  │     └── Stock 3.0.35 kernel/initrd window preserved 100% untouched; dynamic Ffx00Layout ceiling
  ├── /dev/mmcblk0boot1: dual-sector atomic MZB1 v2 (sectors 1 & 5) + write-once MZF1 factory anchor (2..3/6..7)
  │     └── Zero-write steady-state boots (mzb_w = 0); PARTITION_ACCESS=0 restored on Stock handoff
  ├── /dev/mmcblk0p2 (data_persist, 572.24 MiB): 100% BIT-IDENTICAL UNTOUCHED FOREVER (kernel hard-RO)
  ├── /dev/mmcblk0p1 (resources, RelFS): dynamically shrunk from live usage, SHA-256 verified (kernel hard-RO)
  ├── /dev/mmcblk0p3 (16 MiB ext4, 4 MiB-aligned): Pure-Stock-3.0.35 Stage 2 + car's own factory backups (kernel hard-RO forever)
  └── /dev/mmcblk0p4 (512–1,968 MiB ext4, 4 MiB-aligned): ONLY writable user-area partition (Patch 0010 MAZDA_P4_PARTNO=4)
        ├── /mzd-boot/os/{boot,rootfs,meta.toml}  (Single installed OS; power-cut-safe atomic os.next -> os swap)
        └── /mzd-boot/persist/                    (Shared persistent state: BT/CarPlay/mzd prefs, shader cache)
```

*(Legacy 3-partition Split-TOOB, `mzd_boot_initramfs`, `GLC1`, `boot-state.toml`, and dual A/B `slots/{a,b}` directories are retired.)*

- **Invisible Bundling:** `mzd-boot` is packaged inside a third-party OS's own verified USB installer rather than distributed as a separate prerequisite step.
- **Zero-SPI-NOR-Brick Foundation:** Factory SPI-NOR (`mtd0..mtd8`, `IBS 1.68.10` + `IBC 1.68.17`/`1.68.21`) and `OCOTP` eFuses are **never modified**. Even a catastrophic OS bug or `rm -rf /` can always fall back to kernel-RO `p3` Stage 2 (`Hold Back`) or preserved Stock Mazda Connect.

---

## 2. Target Hardware & Factory Storage Map (i.MX6Q CMU150)

| Storage Device | Capacity | Factory Purpose | `mzd-boot` Policy |
| --- | --- | --- | --- |
| SPI-NOR (`mtd0..mtd8`) | `8 MiB` | IBS (`mtd0`), boot-select (`mtd1`), IBC1/IBC2 (`mtd2`/`mtd3`), config, fail-safe (`mtd7`) | **PERMANENTLY READ-ONLY** (SHA-256 preflight allowlist on `mtd0`/`mtd2`/`mtd3` only) |
| Raw NAND `/dev/ffx00` | Dynamically probed via `BLKGETSIZE64` (`22,908,928 B` = `44,744` sectors on `74.00.324A`) | Stock `TOOB` table (Sector 0) + Stock `zImage`/`cmdline`/`initrd` (`1..=7,788`, `3.99 MiB`) + `~17.8 MiB` unused tail | Tiny `~77 KiB` bare-metal Stage 1 SPL (`MZD1 abi_ver=2`, `1.85–2.06 s` flash) in dynamic unused tail; Stock payload sectors preserved intact; `BLKFLSBUF` SHA-256 readback before atomic Sector-0 flip |
| Raw NAND `/dev/ffx01p1` | RelFS | Stock Linux `3.0.35` rootfs (`/jci`, `/sbin/mkfs.relfs`, `/lib/modules/3.0.35/...`) | Read-only reference during Stage 2 (never formatted or wiped by `mzd-boot`) |
| eMMC `mmcblk0` (`usdhc3`) | `7,684,096` sectors (`3,934,257,152 B` = `3,752 MiB`, `MMC04G`) | Out-of-order MBR: `mmcblk0p2` (`data_persist`, sectors `16..=1,171,967` = `572.24 MiB`, **FIRST on disk**) + `mmcblk0p1` (`resources`, sectors `1,171,968..=7,684,095` = `3,179.75 MiB`, **AT TAIL**, RelFS mounted RO by Stock) | **Dynamic end-sector shrink of `mmcblk0p1` only**; **`mmcblk0p2` (`16..=1,171,967`) & `mmcblk0p1` start (`1,171,968`) 100% untouched**; **`p3` (`16 MiB` RO Stage 2) + `p4` (`512–1,968 MiB` RW OS sandbox) carved cleanly at the tail (`4 MiB`-aligned)** |
| eMMC `boot1` (`hwpart 2`) | `1–4 MiB` (`>= 512 KiB`) | Unused by Stock (clean `0x00`/`0xFF` canvas verified upfront by Guard #1) | Atomic dual-sector **`MZB1 v2`** (`sectors 1 & 5`) + write-once mirrored **`MZF1`** factory Sector-0 anchor (`sectors 2..3 & 6..7`); scrubbed back to exact recorded factory fill on Restore Factory (`PARTITION_ACCESS=0`) |
| eMMC `boot0` / `rpmb` | Hardware areas (`boot0` = `1 MiB`) | Factory reserved | **PERMANENTLY OFF-LIMITS** |

### 2.1 Verified Live-Hardware `/dev/mmcblk0` Factory MBR Table

Measured directly on Mazda Connect Gen-1 `74.00.324A` (`fdisk -lu /dev/mmcblk0`, 512 B/sector, total `7,684,096` sectors = `3,934,257,152 B`):

| MBR Slot | Device | Start Sector | End Sector | Sector Count | Size | MBR Type | Disk Order |
| --- | --- | ---: | ---: | ---: | ---: | --- | --- |
| 1 | `/dev/mmcblk0p1` (`/tmp/mnt/resources`) | `1,171,968` | `7,684,095` | `6,512,128` | `3,179.75 MiB` | `0x83` | **2nd (tail of disk)** |
| 2 | `/dev/mmcblk0p2` (`/tmp/mnt/data_persist`) | `16` | `1,171,967` | `1,171,952` | `572.24 MiB` | `0x83` | **1st (start of disk)** |
| 3 | *(unused)* | — | — | — | — | `0x00` | — |
| 4 | *(unused)* | — | — | — | — | `0x00` | — |

Stock `3.0.35` rootfs includes `/sbin/mkfs.relfs` (`507,947 B`), `/sbin/fsck.relfs` (`505,089 B`), `/sbin/mkfs.ext4`, `/sbin/e2fsck`, `/sbin/fdisk` (BusyBox), and `/sbin/losetup` (no `sfdisk` or `parted`), so `mzd-boot-layout::two_stage_mbr` directly patches only MBR entries `p1` (`446..462`), `p3` (`478..494`), and `p4` (`494..510`) while leaving `0..446`, raw 16-byte `p2` (`462..478`), and `0x55AA` (`510..512`) bit-for-bit untouched.

### 2.2 Verified Loopback `mkfs.relfs` & `fsck.relfs` Calibration

Verified on live Stock `74.00.324A` using an isolated tmpfs loopback device (zero internal eMMC writes):

- **Stock `mmcblk0p1` Master Block (`0x40 'MAST'`):** Datalight Reliance Nitro `v2.7.1 Build 2175BA`, **`512 B`** logical block size (`0x00000200` at offset `0x48`), **`6,512,128`** blocks (`0x00635e00` at offset `0x4c`).
- **Mandatory `DevName`-First CLI Contract:** Passing options before `DevName` fails with status `0x10310002`:
  - Format: `/sbin/mkfs.relfs <DevName> -B:4096 -V:3 -NoConfirm` (`RC=0`; `4096 B` logical block size matching Stock `/` & `/tmp/mnt/data`, `53 KiB` format overhead + `~2.3 MiB` / `0.26%` tail slack across 1,184 files, delivering `3.16×` write & `2.0×` read throughput vs `-B:512`)
  - Verify: `/sbin/fsck.relfs <DevName> -V:3` (`RC=0`; `-Quick` for superficial header probe)
  - Bulk-restore mount options: `MS_NOATIME` + `trans=5020` (`VOLFULL | UMOUNT | SYNC`; NEVER `ignoresync` or `trans=0`!)
- **Conservative Shrink Policy (`ShrinkPolicy::default()`):** Retains `+5%` overhead + `16 MiB` fixed metadata + `32 MiB` hard safety floor (and up to `256 MiB` Stock update cushion when space permits), clamping gracefully only to preserve `16 MiB` `p3` and `p4 >= 512 MiB`.

---

## 3. Multi-Region Bootloader Verification & The 4 Storage Guards

Cross-regional analysis of factory `.up` firmware archives verified that Mazda Connect Gen-1 shares identical SPI-NOR bootloaders across regions:

| Partition | Size | Verified SHA-256 (0xFF-padded to MTD size) | Regions Verified |
| --- | --- | --- | --- |
| `mtd0` (`bootstrap`, IBS `1.68.10`) | `65,536 B` | `0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e` | NA `74.00.324A`, 4A ADR `74.00.333A`, EU `74.00.324A`, EU `70.00.367A` |
| `mtd2` (`ibc1`, IBC `1.68.21`) | `131,072 B` | `ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc` | NA `74.00.324A`, 4A ADR `74.00.333A`, EU `74.00.324A` |
| `mtd3` (`ibc2`, IBC `1.68.21`) | `131,072 B` | `ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc` | NA `74.00.324A`, 4A ADR `74.00.333A`, EU `74.00.324A` |
| `mtd2` (`ibc1`, IBC `1.68.17`) | `131,072 B` | `9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22` | EU `70.00.367A` *(disassembly-verified identical FlashFX reader, TOOB parser, ATAGS & `0x10008000` Linux jump to IBC `1.68.21`)* |
| `mtd3` (`ibc2`, IBC `1.68.17`) | `131,072 B` | `9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22` | EU `70.00.367A` |

`mtd7` (`fail-safe`) differs across regions and is intentionally excluded from the bootloader allowlist.

On top of the SPI-NOR allowlist, Wave 9A (`0b8e0fc`) enforces **4 Storage-Gracefulness Guards** strictly read-only *before* mounting USB writable or mutating internal storage:

1. **Guard #1 (`verify_boot1_clean_canvas`):** Refuses unknown non-blank `boot1` (`CMU-B1-01`) or undersized `< 512 KiB` `boot1` (`CMU-B1-02`).
2. **Guard #2 (`Ffx00Layout::from_factory_toob` + `BLKGETSIZE64`):** Dynamically derives Stock's protected ceiling, 512-sector-aligned `cmdline_sector`, `+16` payload start, and `64`-sector IBC headroom from live `/dev/ffx00` size & parsed `TOOB` (rejecting shifted `type=0 >= 512`).
3. **Guard #3 (`classify_cmu_storage`):** Pure `#![forbid(unsafe_code)]` upfront classifier running before any `p3`/`p4` mount or boot-control write; renders a calm `UnsupportedStorage` refusal screen with stable `CMU-*` code and instant `WDOG1` `[ Exit ]`.
4. **Guard #4 (Upfront RO `p1` check + `11.0 V` SSOT):** Validates RO `p1` health + shrink plan upfront and enforces calibrated VIP ATOD `>= 11.0 V` (`MIN_SAFE_BATTERY_MV = 11_000`) before Stage 2 Install, Update, or Restore Factory.

---

## 4. Dynamic `mmcblk0p1` RelFS Shrink & 4-Partition (`p3` RO + `p4` OS) Layout

### 4.1 Why Dynamic Sizing Is Mandatory

Factory `mmcblk0p1` (`/tmp/mnt/resources`) holds Nuance voice recognition/TTS packs and Gracenote metadata. Regional sizes vary by nearly **3×**:

| Region | Measured `p1` Used | Shrunk `p1` (Free Kept) | `p2` (`data_persist`) | `p3` (Stage 2 RO) | `p4` Total (Single OS + `os.next/` Staging + `persist/`) |
| --- | ---: | ---: | ---: | ---: | --- |
| **NA** (`74.00.324A`) | `~878 MiB` | `1,195 MiB` (`+317 MiB`) | `572 MiB` *(0 B)* | `16 MiB` *(RO)* | **`1,968 MiB`** (up to `792 MiB` OS + staging + `256 MiB` persist) |
| **4A ADR** (`74.00.333A`) | `1,978.6 MiB` | `2,351 MiB` (`+373 MiB`) | `572 MiB` *(0 B)* | `16 MiB` *(RO)* | **`812 MiB`** (up to `302 MiB` OS + staging + `151 MiB` persist) |
| **EU** (`74.00.324A`) | `~2,437 MiB` | `2,651 MiB` (`+214 MiB`) | `572 MiB` *(0 B)* | `16 MiB` *(RO)* | **`512 MiB`** (up to **`192 MiB`** OS + staging + `89 MiB` persist) |

`mzd-boot-layout::two_stage_mbr::plan_two_stage_install()` aligns `p3` (`16 MiB` = `32,768` sectors) and `p4` to `4 MiB` (`8,192`-sector) boundaries strictly inside the tail reclaimed from `p1`, leaving `p2` (`16..=1,171,967`) and `p1`'s start sector (`1,171,968`) bit-for-bit untouched.

### 4.2 `mmcblk0p3` (Kernel-RO Stage 2) & `mmcblk0p4` (Single-Slot OS) Directory Layout

```text
mmcblk0p3 (16 MiB ext4, unconditionally kernel-locked RO under Linux 7 Patch 0010):
/mzd-boot/factory/
├── stock-zimage             # Car's own Stock 3.0.35 kernel extracted from /dev/ffx00
├── stock-initrd             # Car's own Stock 3.0.35 initrd extracted from /dev/ffx00
├── stock-cmdline            # Car's own Stock 3.0.35 ATAG cmdline
├── stage2-overlay.cpio      # Pure-Stock-3.0.35 Stage 2 interactive menu & recovery overlay
├── mbr-factory.bin          # Exact 512 B pre-install MBR backup
└── ffx00-sector0.bin        # Exact 512 B pre-install NAND Sector 0 backup

mmcblk0p4 (512–1,968 MiB ext4, ONLY writable user-area partition under Patch 0010):
/mzd-boot/
├── os/
│   ├── boot/                # zImage, board.dtb, initramfs.cpio.{zst,gz}, optional cmdline
│   ├── rootfs/              # Installed OS rootfs (mounted RO + switch_root by slot-init)
│   └── meta.toml            # Immutable OS identity (schema=1, id, name, version, rootfs_tar_sha256)
└── persist/                 # Persistent OS data (bluetooth, carplay, mzd, shaders, init)
```

- **Power-cut-safe atomic single-slot update (`os.next → os`):** Updates stage cleanly into `p4:/mzd-boot/os.next/`, SHA-256 verify every file while `os/` remains untouched, then execute `rename(os → os.prev)` + `rename(os.next → os)` + `fsync(mzd-boot)` + delete `os.prev`. On any interrupted cut, `recover_interrupted_os_swap()` reconciles deterministically on Stage 2 startup (promoting complete `os.next` forward or restoring intact `os.prev`).
- **Sole boot-control authority (`MZB1 v2` on `boot1`):** All mutable boot state (`trial_pending`, `default_os`, `boot_attempts`, `next_action`, `last_stage1_rc`) lives in dual-sector `MZB1 v2` (`sectors 1 & 5`, CRC-32 `0xDCDC286A`, `mzb_w = 0` steady-state zero-write boots). See [`boot/stage1/README.md`](../stage1/README.md).

---

## 5. Safe Install, Update & 100% Factory Revert Flow

1. **Read-Only Preflight (4 Storage Guards):** Run `classify_cmu_storage()`, verify `boot1` clean canvas, verify SPI-NOR allowlist, compute dynamic `Ffx00Layout` and `TwoStageInstallPlan`, and confirm VIP ATOD `>= 11.0 V`. Refuse calmly with `CMU-*` code + instant `WDOG1` `[ Exit ]` if anything is unsafe (**0 bytes written**).
2. **Backup & Sync (Zero Car Writes Yet):** Stream `p1` to `MZD_RECOVERY/p1-backup.tar` alongside `mbr-factory.bin`, `ffx00-sector0.bin`, and `journal.toml`, verify SHA-256, and flush physical USB/SD flash via `sync(2) + fsync(blkdev)` (`440e3ae`).
3. **Pure-Stock-`3.0.35` Stage 2 Execution (With Compile-Time-Guarded VIP SPI Keepalive):**
   - Write 4-partition MBR (`p1` shrunk, `p2` bit-identical, `p3` `16 MiB` + `p4` remainder).
   - Format shrunk `p1` with Stock `/sbin/mkfs.relfs /dev/mmcblk0p1 -B:4096 -V:3 -NoConfirm`, mount `noatime,trans=5020`, restore + SHA-256 verify all `p1` files, run `/sbin/fsck.relfs /dev/mmcblk0p1 -V:3`, and verify committed metadata.
   - Format `p3` and `p4` as `ext4`, populate `p3:/mzd-boot/factory/*`, populate `p4:/mzd-boot/os/{boot,rootfs,meta.toml}`, and commit `MZB1 v2` (`InstallComplete` → `trial_pending = 1`) + write-once `MZF1` on `boot1`.
   - Flash `~77 KiB` Stage 1 (`MZD1 abi_ver=2`) into `/dev/ffx00` tail (`1.85–2.06 s`), run `fsync` + `ioctl(BLKFLSBUF)` SHA-256 readback, and flip Sector 0 **last**.
   - Require physical USB/SD removal on `ActionComplete` before enabling `Restart`.
4. **100% Bone-Stock Restore Factory (0-Byte Diff):**
   - Back up shrunk `p1` to `>= 3 GB` USB/SD + `sync(2) + fsync(blkdev)`.
   - Restore factory `/dev/ffx00` Sector 0 **first** (unit immediately boots bone-stock even if power drops later!), then refill tail back to `0xFE`.
   - Restore exact 512 B factory MBR (`p1` expanded, `p3`/`p4` removed, `p2` untouched), reformat & restore full `p1` with Stock `mkfs.relfs`/`fsck.relfs`, scrub `boot1` back to exact recorded factory fill (`PARTITION_ACCESS=0`), and delete `MZD_RECOVERY/`.
