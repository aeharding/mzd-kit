# mzd-boot Architecture

## 1. Design Philosophy: Two Clean Modes

`mzd-boot` enforces a strict **two-mode** user experience so Mazda Connect Gen-1 owners never juggle fragile boot menus, SD-slot quirks, or raw flash commands:

```text
Mode A: Live-CD (Removable FAT32 USB / SD)
  └── Zero internal flash writes (optional reversible mzd-bootstrap hook on /jci/scripts/stage_1.sh only).
      Pull USB -> instant 100% Stock Mazda Connect.

Mode B (Silicon-Proven Today): Fast-Boot Split-TOOB
  ├── /dev/ffx00 Sector 0 + unused tail sectors 8,192..44,680 (Stock 1..=7,788 preserved intact)
  ├── /dev/mmcblk0boot1 (opt-in fast-boot vault & shader cache; PARTITION_ACCESS=0 restored on Stock handoff)
  └── /dev/mmcblk0p1 & /dev/mmcblk0p2: 100% UNTOUCHED (SPI-NOR permanently read-only)

Mode B (Planned Evolution): Internal Dual-Boot A/B Slots (mmcblk0p3)
  ├── Stock Mazda Connect (100% functional, read-only /tmp/mnt/resources intact, mmcblk0p2 bit-identical)
  └── 1 Active Third-Party OS (any Linux kernel + DTB + optional initramfs)
        ├── Slot A  (active / rollback OS image + rootfs)
        ├── Slot B  (atomic OTA update / fallback OS image + rootfs)
        └── Shared persistent state (settings, Wi-Fi/BT/app data, shader cache)
```

- **Invisible Bundling:** `mzd-boot` is packaged inside a third-party OS's own signed USB installer rather than distributed as a separate prerequisite step.
- **Zero-SPI-NOR-Brick Foundation:** Factory SPI-NOR (`mtd0..mtd8`, `IBS 1.68.10` + `IBC 1.68.21`) is **never modified**. Even a catastrophic OS bug can always fall back to Stock Mazda Connect via the atomic Stage-0 NAND header or headless USB escape hatch.

---

## 2. Target Hardware & Factory Storage Map (i.MX6Q CMU150)

| Storage Device | Capacity | Factory Purpose | `mzd-boot` Policy |
| --- | --- | --- | --- |
| SPI-NOR (`mtd0..mtd8`) | `8 MiB` | IBS (`mtd0`), boot-select (`mtd1`), IBC1/IBC2 (`mtd2`/`mtd3`), config, fail-safe (`mtd7`) | **PERMANENTLY READ-ONLY** (SHA-256 preflight allowlist on `mtd0`/`mtd1`/`mtd2`/`mtd3` only) |
| Raw NAND `/dev/ffx00` | `22,908,928 B` (`44,744` sectors) | Stock TOOB table (Sector 0) + Stock `zImage`/`cmdline`/`initrd` (`~3.8 MiB`, ~`7,784–7,786` sectors) + `~18 MiB` unused tail | Atomic Split-TOOB chainloader stage in unused tail; Stock payload sectors preserved intact; Sector 0 flipped last |
| Raw NAND `/dev/ffx01p1` | RelFS | Stock Linux `3.0.35` rootfs (`/jci`, `/sbin/mkfs.relfs`, `/lib/modules/3.0.35/...`) | Read-only reference during PID-1 helper (never modified by `mzd-boot`) |
| eMMC `mmcblk0` (`usdhc3`) | `7,684,096` sectors (`3,934,257,152 B` = `3,752 MiB`, `MMC04G`) | Out-of-order MBR: `mmcblk0p2` (`data_persist`, sectors `16..=1,171,967` = `572.24 MiB`, **FIRST on disk**) + `mmcblk0p1` (`resources`, sectors `1,171,968..=7,684,095` = `3,179.75 MiB`, **AT TAIL**, RelFS mounted RO by Stock) | **Dynamic end-sector shrink of `mmcblk0p1` only**; **`mmcblk0p2` (`16..=1,171,967`) & `mmcblk0p1` start (`1,171,968`) 100% untouched**; **`mmcblk0p3` (`ext4`) carved cleanly at the tail (`new_p1_end+1..=7,684,095`)** |
| eMMC `boot0` / `rpmb` | Hardware areas (`boot0` = `1 MiB`) | Factory reserved | **PERMANENTLY OFF-LIMITS** |

### 2.1 Verified Live-Hardware `/dev/mmcblk0` Factory MBR Table

Measured directly on Mazda Connect Gen-1 `74.00.324A` (`fdisk -lu /dev/mmcblk0`, 512 B/sector, total `7,684,096` sectors = `3,934,257,152 B`):

| MBR Slot | Device | Start Sector | End Sector | Sector Count | Size | MBR Type | Disk Order |
| --- | --- | ---: | ---: | ---: | ---: | --- | --- |
| 1 | `/dev/mmcblk0p1` (`/tmp/mnt/resources`) | `1,171,968` | `7,684,095` | `6,512,128` | `3,179.75 MiB` | `0x83` | **2nd (tail of disk)** |
| 2 | `/dev/mmcblk0p2` (`/tmp/mnt/data_persist`) | `16` | `1,171,967` | `1,171,952` | `572.24 MiB` | `0x83` | **1st (start of disk)** |
| 3 | *(unused)* | — | — | — | — | `0x00` | — |
| 4 | *(unused)* | — | — | — | — | `0x00` | — |

Stock `3.0.35` rootfs includes `/sbin/mkfs.relfs` (`507,947 B`), `/sbin/fsck.relfs` (`505,089 B`), `/sbin/mkfs.ext4`, `/sbin/e2fsck`, `/sbin/fdisk` (BusyBox), and `/sbin/losetup` (no `sfdisk` or `parted`), so `mzd-boot-layout` directly patches only MBR entries `p1` (`446..462`) and `p3` (`478..494`) while leaving `0..446`, `p2` (`462..478`), `p4` (`494..510`), and `0x55AA` (`510..512`) bit-for-bit untouched.

### 2.2 Verified Loopback `mkfs.relfs` & `fsck.relfs` Calibration

Verified on live Stock `74.00.324A` using an isolated tmpfs loopback device (zero internal eMMC writes):

- **Stock `mmcblk0p1` Master Block (`0x40 'MAST'`):** Datalight Reliance Nitro `v2.7.1 Build 2175BA`, **`512 B`** logical block size (`0x00000200` at offset `0x48`), **`6,512,128`** blocks (`0x00635e00` at offset `0x4c`).
- **Mandatory `DevName`-First CLI Contract:** Passing options before `DevName` fails with status `0x10310002`:
  - Format: `/sbin/mkfs.relfs <DevName> -B:4096 -V:3 -NoConfirm` (`RC=0`; `4096 B` logical block size matching Stock `/` & `/tmp/mnt/data`, `53 KiB` format overhead + `~2.3 MiB` / `0.26%` tail slack across 1,184 files, delivering `3.16x` write & `2.0x` read throughput vs `-B:512`)
  - Verify: `/sbin/fsck.relfs <DevName> -V:3` (`RC=0`; `-Quick` for superficial header probe)
  - Bulk-restore mount options: `MS_NOATIME` + `trans=5020` (`VOLFULL | UMOUNT | SYNC`; NEVER `ignoresync` or `trans=0`!)
- **Empirical Metadata Overhead (`64 MiB` loopback volume, `512 B` logical block):**
  - Fresh formatted volume: `6,656 B` (`13` blocks = `11` system + `2` root dir) out of `67,108,864 B` (`0.01%`).
  - After copying 33 real `/tmp/mnt/resources` files (`13,620,224 B` / `13.0 MiB`, 10 dirs, 3 transaction points): `34,304 B` system overhead + `6,144 B` directories = **`40,448 B` (`0.30%` of payload)**; `fsck.relfs -V:3` returned `RC=0` and read-only remount passed **33/33 MD5 bit-identical verification**.
- **Conservative Shrink Policy:** `mzd-boot-layout` retains `+5%` overhead + `16 MiB` fixed metadata + `32 MiB` safety margin (>16× measured RelFS overhead) to absorb copy-on-write transaction peaks across all regions.

---

## 3. Multi-Region Bootloader Verification (Read-Only Allowlist)

Cross-regional analysis of factory `.up` firmware archives verified that Mazda Connect Gen-1 shares identical SPI-NOR bootloaders across regions:

| Partition | Size | Verified SHA-256 (0xFF-padded to MTD size) | Regions Verified |
| --- | --- | --- | --- |
| `mtd0` (`bootstrap`, IBS `1.68.10`) | `65,536 B` | `0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e` | NA `74.00.324A`, 4A ADR `74.00.333A` *(EU `74.00.324A` compressed entry byte-length matches identically)* |
| `mtd2` (`ibc1`, IBC `1.68.21`) | `131,072 B` | `ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc` | NA `74.00.324A`, 4A ADR `74.00.333A` *(EU `74.00.324A` compressed entry byte-length matches identically)* |
| `mtd3` (`ibc2`, IBC `1.68.21`) | `131,072 B` | `ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc` | NA `74.00.324A`, 4A ADR `74.00.333A` *(EU `74.00.324A` compressed entry byte-length matches identically)* |

`mtd7` (`fail-safe`) differs across regions and is intentionally excluded from the bootloader allowlist.

---

## 4. Dynamic `mmcblk0p1` RelFS Shrink & `mmcblk0p3` Carve-Out

### 4.1 Why Dynamic Sizing Is Mandatory

Factory `mmcblk0p1` (`/tmp/mnt/resources`) holds Nuance voice recognition/TTS packs and Gracenote metadata. Regional sizes vary by nearly **3×**:

| Region | Measured Payload Size | Notes | Available `mmcblk0p3` Budget (from `3,180 MiB` `p1`) |
| --- | --- | --- | --- |
| **NA** (`74.00.324A`) | `~878 MiB` | 3 NATP languages (`en_US`, `es_MX`, `fr_CA`) + Gracenote | **`~2.0 GiB`** |
| **4A ADR** (`74.00.333A`) | `1,978.6 MiB` (`714` files) | 12 NATP languages (`1,367.1 MiB`) + Gracenote (`609.4 MiB`) | **`~1.0 GiB`** |
| **EU** (`74.00.324A`) | `~2,437 MiB` est. (`901` payload files, `2,118.6 MiB` gzipped) | Full European NATP pack + Gracenote | **`~550–650 MiB`** |

A hardcoded `2.0 GiB` carve-out would fail on 4A ADR and overflow EU by ~1 GiB. Instead, `mzd-boot-layout` calculates the shrunk `mmcblk0p1` size dynamically from the vehicle's live `/tmp/mnt/resources` byte count:

```text
required_p1_bytes   = ceil(used_bytes * relfs_overhead_num / relfs_overhead_den)
                      + fixed_relfs_metadata_bytes
                      + safety_margin_bytes
required_p1_sectors = ceil(required_p1_bytes / 512)
p3_start_sector     = align_up(p1_start_sector + required_p1_sectors, align_sectors)
p3_end_sector       = align_down(original_p1_end_sector, align_sectors)
new_p1_sectors      = p3_start_sector - p1_start_sector
p3_sectors          = p3_end_sector - p3_start_sector
```

### 4.2 Strict `mmcblk0p2` Immutability & Tail Carve-Out

On live Mazda Connect Gen-1 hardware, `mmcblk0p2` occupies sectors `16..=1,171,967` (**first on disk**) while `mmcblk0p1` occupies sectors `1,171,968..=7,684,095` (**at the tail of the disk**):

- `p2` (`16..=1,171,967`) and its raw 16-byte MBR entry (`sector0[462..478]`) remain **100% bit-for-bit untouched**.
- `p1`'s start sector (`1,171,968`) remains fixed; only `p1`'s end sector shrinks downward to `p3_start - 1`.
- `mmcblk0p3` (`ext4`, `0x83`) is carved cleanly at the tail of the eMMC (`p3_start..=7,684,095`), aligned to `2048`-sector (`1 MiB`) erase-block boundaries with zero wasted tail sectors (`7,684,096 = 3,752 × 2048`).
- `mzd-boot-layout` also supports `p1 < p2` MBR orderings identically so every layout invariant holds regardless of disk geometry.

### 4.3 `mmcblk0p3` (`ext4`) A/B Slot Layout

Inside the single `ext4` partition `mmcblk0p3`, `mzd-boot` structures three directories/volumes with deterministic per-region quotas:

```text
/mzd-boot/
├── boot-state.toml          # Active slot (a|b), pending slot, remaining_attempts, rollback state
├── factory/
│   ├── mbr-factory.bin      # Exact 512 B pre-install MBR backup + SHA-256
│   └── ffx00-sector0.bin    # Exact 512 B pre-install NAND Sector 0 backup + SHA-256
├── slots/
│   ├── a/                   # Slot A OS bundle (kernel, dtb, initramfs, rootfs image, manifest, sig)
│   └── b/                   # Slot B OS bundle (atomic OTA staging / rollback target)
└── persist/                 # Shared OS persistent state (settings, pairings, shader cache)
```

Slot sizing scales dynamically from `p3_usable_mib`:
- **Minimum viable `p3`:** fails closed if reclaimed `p3` is below `min_p3_mib` (default `512 MiB`).
- **A/B symmetry:** Slot A and Slot B receive equal reserved quotas (`slot_mib`) so any OS that fits in Slot A is guaranteed to accept an atomic A/B OTA update into Slot B, with dedicated `persist_mib` + `ext4` metadata reserve (`~6%` + fixed overhead).

---

## 5. Safe Install, Update & 100% Factory Revert Flow

1. **Preflight (Read-Only):** Verify `mtd0`/`mtd1`/`mtd2`/`mtd3` allowlist hashes, verify factory MBR layout (`p1`, `p2`, empty `p3`/`p4`), measure live `/tmp/mnt/resources` size, compute `InstallPlan`, and fail closed on any invariant violation.
2. **Backup & Stage (Zero Destructive Writes Yet):** Copy exact 512 B factory MBR, factory `ffx00` Sector 0, and full `/tmp/mnt/resources` payload + per-file SHA-256 manifest to removable USB staging media (or verified temp store) and read-back verify every byte.
3. **PID-1 Execution (With Renesas VIP SPI Keepalive):**
   - Start VIP SPI heartbeat thread (`/dev/spidev1.0`, `0x0030`) via Stock's read-only `spidev.ko` before any write.
   - Update MBR (`p1` shrunk, `p2` bit-identical, `p3` added as Linux `0x83`).
   - Format shrunk `mmcblk0p1` with Stock `/sbin/mkfs.relfs /dev/mmcblk0p1 -B:4096 -V:3 -NoConfirm`, mount with `noatime,trans=5020` (never `ignoresync`/`trans=0`), stream-restore all `/tmp/mnt/resources` files with in-flight `.tar` SHA-256 verification, `sync` + `umount`, run full `/sbin/fsck.relfs /dev/mmcblk0p1 -V:3`, remount `ro,noatime`, and verify exact committed file count & byte totals.
   - Format `mmcblk0p3` as `ext4`, write `/mzd-boot/factory/*`, populate Slot A, and verify readback.
   - Stage Split-TOOB chainloader into unused `/dev/ffx00` tail sectors, verify readback, and atomically commit Sector 0 **last**.
4. **100% Factory Revert (Uninstall):**
   - Atomically restore factory `ffx00` Sector 0 first (unit immediately boots 100% bone-stock even if power is lost during cleanup!).
   - Restore original 512 B factory MBR (`p1` expanded back to original sectors, `p3` removed, `p2` untouched), reformat `mmcblk0p1` with Stock `/sbin/mkfs.relfs`, restore verified `/tmp/mnt/resources` files, and wipe unused `ffx00` tail sectors back to erased fill (`0xfe`).
