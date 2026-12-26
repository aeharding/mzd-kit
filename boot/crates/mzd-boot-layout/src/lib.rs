// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust dynamic eMMC layout planner and invariant verifier for `mzd-boot`.
//!
//! Responsibilities:
//! - Validate factory Mazda Connect Gen-1 `mmcblk0` MBR geometry (`p1` RelFS `resources`,
//!   `p2` `data_persist`, empty `p3`/`p4`).
//! - Dynamically calculate a conservative, sector-aligned shrink of read-only `mmcblk0p1`
//!   from live regional `/tmp/mnt/resources` usage (NA / 4A ADR / EU) while keeping
//!   `mmcblk0p2` bit-for-bit untouched in place.
//! - Carve native `ext4` `mmcblk0p3` strictly inside sectors reclaimed from `mmcblk0p1`
//!   and compute symmetric A/B OS slot + persistent state quotas.
//! - Verify 100% bit-exact factory MBR revert invariants.
//! - Expose the verified read-only multi-region SPI-NOR bootloader SHA-256 allowlist
//!   (never performs any block-device or MTD I/O).

#![forbid(unsafe_code)]

pub mod classifier;
pub mod mzb1;
pub mod mzb1_io;
pub mod mzd1;
pub mod os_meta;
pub mod recovery;
pub mod two_stage_mbr;

use std::fmt;

/// Standard MBR logical sector size in bytes.
pub const SECTOR_SIZE: u64 = 512;

/// One MiB in bytes.
pub const MIB: u64 = 1024 * 1024;

/// Sectors per MiB (`2048` 512-byte sectors).
pub const SECTORS_PER_MIB: u64 = MIB / SECTOR_SIZE;

/// Default partition alignment boundary (`2048` sectors = `1 MiB`).
pub const DEFAULT_ALIGN_SECTORS: u64 = SECTORS_PER_MIB;

/// Standard MBR partition type for Linux `ext4` (`mmcblk0p3`).
pub const MBR_TYPE_LINUX: u8 = 0x83;

/// Minimum safe 12 V automotive battery rail (`11.0 V` = `11_000 mV`) required before any
/// flash-writing install, update, or factory-restore operation (mirrors
/// `mzd-protocol::MIN_SAFE_BATTERY_MV`, `sdk/include/mzd.h::MZD_MIN_SAFE_BATTERY_MV`, and
/// `mzd-oem-prompt.sh` `11000000 uV` while keeping Layer-0 `boot/` strictly zero-dep).
pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;

/// Supported Stage 1 `slot_initramfs` archive formats (single-source across `mzd-pack`,
/// `mzd-boot-kexec`, and `mzd-option-a2-ffx00` so magic bytes and canonical filenames
/// never drift across pack, verify, and install).
///
/// Note: Linux `CONFIG_RD_LZ4` strictly requires legacy LZ4 framing (`lz4 -l`, magic
/// `02 21 4c 18`), never standard LZ4 frames (`04 22 4d 18`), and Stage 1 does not
/// support `.cpio.xz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotInitramfsFormat {
    /// Linux legacy LZ4 framing (`lz4 -l`, magic `02 21 4c 18`).
    Lz4Legacy,
    /// Zstandard frame (magic `28 b5 2f fd`).
    Zstd,
    /// Gzip stream (magic `1f 8b`).
    Gzip,
    /// Uncompressed SVR4 newc / crc CPIO (`070701` / `070702`).
    NewcCpio,
}

impl SlotInitramfsFormat {
    /// All canonical `p4:/mzd-boot/os/boot/` initrd filenames (including legacy `initrd.cpio.gz`)
    /// so Stage 2 removes any stale older-format file before writing the active format.
    pub const ALL_OS_BOOT_FILENAMES: &'static [&'static str] = &[
        "initramfs.cpio.lz4",
        "initramfs.cpio.zst",
        "initramfs.cpio.gz",
        "initrd.cpio.gz",
        "initrd.cpio",
    ];

    /// Classify a `slot_initramfs` (or `stage2-overlay`) payload strictly by magic bytes.
    pub fn classify_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= 4 && bytes[..4] == [0x02, 0x21, 0x4c, 0x18] {
            Some(Self::Lz4Legacy)
        } else if bytes.len() >= 4 && bytes[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
            Some(Self::Zstd)
        } else if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
            Some(Self::Gzip)
        } else if bytes.len() >= 6 && (&bytes[..6] == b"070701" || &bytes[..6] == b"070702") {
            Some(Self::NewcCpio)
        } else {
            None
        }
    }

    /// Whether Stock Linux `3.0.35` (`stage2-overlay`) can unpack this format natively
    /// (gzip or uncompressed SVR4 newc CPIO only; Stock `3.0.35` lacks `CONFIG_RD_ZSTD`/`LZ4`).
    pub const fn is_stock_3_0_35_compatible(self) -> bool {
        matches!(self, Self::Gzip | Self::NewcCpio)
    }

    /// Canonical filename emitted on a consumer USB installer stick by `mzd-pack`.
    pub const fn usb_stick_filename(self) -> &'static str {
        match self {
            Self::Lz4Legacy => "slot-initramfs.cpio.lz4",
            Self::Zstd => "slot-initramfs.cpio.zst",
            Self::Gzip => "slot-initramfs.cpio.gz",
            Self::NewcCpio => "slot-initramfs.cpio",
        }
    }

    /// Canonical filename inside `p4:/mzd-boot/os/boot/` probed by Stage 1 (`cmu_gen1.c`).
    pub const fn os_boot_filename(self) -> &'static str {
        match self {
            Self::Lz4Legacy => "initramfs.cpio.lz4",
            Self::Zstd => "initramfs.cpio.zst",
            Self::Gzip => "initramfs.cpio.gz",
            Self::NewcCpio => "initrd.cpio",
        }
    }
}

/// Verified live-hardware `MMC04G` eMMC total capacity (`7,684,096` sectors = `3,934,257,152 B` = `3,752 MiB`).
pub const HARDWARE_EMMC_TOTAL_SECTORS: u64 = 7_684_096;

/// Verified live-hardware factory `mmcblk0p2` (`/tmp/mnt/data_persist`) — FIRST on disk (`16..=1,171,967`).
pub const HARDWARE_FACTORY_P2_START_SECTOR: u64 = 16;
pub const HARDWARE_FACTORY_P2_SECTORS: u64 = 1_171_952;

/// Verified live-hardware factory `mmcblk0p1` (`/tmp/mnt/resources`, RelFS) — AT TAIL of disk (`1,171,968..=7,684,095`).
pub const HARDWARE_FACTORY_P1_START_SECTOR: u64 = 1_171_968;
pub const HARDWARE_FACTORY_P1_SECTORS: u64 = 6_512_128;

/// MBR partition table byte offsets inside the 512-byte sector 0.
pub const MBR_TABLE_OFFSET: usize = 446;
pub const MBR_ENTRY_SIZE: usize = 16;
pub const MBR_SIG_OFFSET: usize = 510;
pub const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];

/// Verified read-only SHA-256 of 64 KiB `0xFF`-padded `mtd0` (`bootstrap`, IBS `1.68.10`).
/// Verified bit-identical across NA `74.00.324A`, 4A ADR `74.00.333A`, EU `74.00.324A`, and EU `70.00.367A`.
pub const ALLOWLIST_MTD0_IBS_1_68_10_SHA256: &str =
    "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e";

/// Verified read-only SHA-256 of 128 KiB `0xFF`-padded `mtd2`/`mtd3` (`ibc1`/`ibc2`, IBC `1.68.21`).
/// Verified bit-identical across NA `74.00.324A`, 4A ADR `74.00.333A`, and EU `74.00.324A`.
pub const ALLOWLIST_MTD2_IBC_1_68_21_SHA256: &str =
    "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc";

/// Verified read-only SHA-256 of 128 KiB `0xFF`-padded `mtd2`/`mtd3` (`ibc1`/`ibc2`, IBC `1.68.17`).
/// Verified from Stock EU `70.00.367A` (instruction-identical FlashFX reader, TOOB parser, ATAGS
/// builder, and `0x10008000` Linux jump to IBC `1.68.21`).
pub const ALLOWLIST_MTD2_IBC_1_68_17_SHA256: &str =
    "9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22";

/// SPI-NOR partition identifier used solely for read-only preflight allowlist checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootloaderPartition {
    Mtd0Bootstrap,
    Mtd2Ibc1,
    Mtd3Ibc2,
}

/// Check whether a read-only SPI-NOR SHA-256 digest matches the verified multi-region allowlist.
pub fn is_allowlisted_bootloader_sha256(part: BootloaderPartition, sha256_hex: &str) -> bool {
    match part {
        BootloaderPartition::Mtd0Bootstrap => {
            sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD0_IBS_1_68_10_SHA256)
        }
        BootloaderPartition::Mtd2Ibc1 | BootloaderPartition::Mtd3Ibc2 => {
            sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD2_IBC_1_68_21_SHA256)
                || sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD2_IBC_1_68_17_SHA256)
        }
    }
}

/// Regional firmware reference profiles measured from factory units and `.up` packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionProfile {
    /// North America (`74.00.324A`, ~`878 MiB` `/tmp/mnt/resources`).
    Na,
    /// 4A / ADR (`74.00.333A`, `1,978.6 MiB` uncompressed `/tmp/mnt/resources`).
    Adr4a,
    /// Europe (`74.00.324A`, `~2,437 MiB` estimated uncompressed `/tmp/mnt/resources`).
    Eu,
}

impl RegionProfile {
    /// Parse a CLI region identifier (`na`, `4a`, `adr`, `eu`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "na" => Some(Self::Na),
            "4a" | "adr" | "4a-adr" => Some(Self::Adr4a),
            "eu" => Some(Self::Eu),
            _ => None,
        }
    }

    /// Canonical short name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Na => "na",
            Self::Adr4a => "4a",
            Self::Eu => "eu",
        }
    }

    /// Typical uncompressed `/tmp/mnt/resources` usage in bytes for this region.
    pub fn typical_resources_used_bytes(self) -> u64 {
        match self {
            Self::Na => 878 * MIB,
            Self::Adr4a => 2_074_701_158, // Exact 4A ADR 74.00.333A uncompressed sum (~1,978.59 MiB)
            Self::Eu => 2437 * MIB,
        }
    }
}

/// Physical eMMC user-area disk geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskGeometry {
    pub sector_size: u64,
    pub total_sectors: u64,
}

impl DiskGeometry {
    /// Verified live-hardware `MMC04G` geometry (`7,684,096` sectors = `3,934,257,152 B` at 512 B/sector).
    pub const fn hardware_mmc04g() -> Self {
        Self {
            sector_size: SECTOR_SIZE,
            total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        }
    }

    /// Total capacity in bytes, checked for overflow.
    pub fn total_bytes(&self) -> Result<u64, LayoutError> {
        self.total_sectors
            .checked_mul(self.sector_size)
            .ok_or(LayoutError::ArithmeticOverflow("disk total_bytes"))
    }
}

/// Single primary MBR partition entry (1..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbrPartition {
    pub index: u8,
    pub start_sector: u64,
    pub sector_count: u64,
    pub partition_type: u8,
    pub bootable: bool,
}

impl MbrPartition {
    /// Exclusive end sector (`start_sector + sector_count`).
    pub fn end_sector(&self) -> Result<u64, LayoutError> {
        self.start_sector
            .checked_add(self.sector_count)
            .ok_or(LayoutError::ArithmeticOverflow("partition end_sector"))
    }

    /// Size in bytes (assuming 512-byte sectors).
    pub fn size_bytes(&self, sector_size: u64) -> Result<u64, LayoutError> {
        self.sector_count
            .checked_mul(sector_size)
            .ok_or(LayoutError::ArithmeticOverflow("partition size_bytes"))
    }

    /// Size in whole MiB (floor).
    pub fn size_mib(&self, sector_size: u64) -> Result<u64, LayoutError> {
        Ok(self.size_bytes(sector_size)? / MIB)
    }

    /// Whether two partitions overlap on disk.
    pub fn overlaps(&self, other: &Self) -> Result<bool, LayoutError> {
        let a_end = self.end_sector()?;
        let b_end = other.end_sector()?;
        Ok(self.start_sector < b_end && other.start_sector < a_end)
    }
}

/// Pre-install factory MBR layout of `mmcblk0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactoryMbrLayout {
    pub disk: DiskGeometry,
    pub p1: MbrPartition,
    pub p2: MbrPartition,
    pub p3: Option<MbrPartition>,
    pub p4: Option<MbrPartition>,
}

impl FactoryMbrLayout {
    /// Verified live-hardware `MMC04G` factory MBR layout:
    /// - `p2` (`/tmp/mnt/data_persist`): sectors `16..=1,171,967` (`1,171,952` sectors = `572.24 MiB`, FIRST on disk)
    /// - `p1` (`/tmp/mnt/resources`):    sectors `1,171,968..=7,684,095` (`6,512,128` sectors = `3,179.75 MiB`, AT TAIL)
    pub const fn hardware_factory() -> Self {
        Self {
            disk: DiskGeometry::hardware_mmc04g(),
            p1: MbrPartition {
                index: 1,
                start_sector: HARDWARE_FACTORY_P1_START_SECTOR,
                sector_count: HARDWARE_FACTORY_P1_SECTORS,
                partition_type: MBR_TYPE_LINUX,
                bootable: false,
            },
            p2: MbrPartition {
                index: 2,
                start_sector: HARDWARE_FACTORY_P2_START_SECTOR,
                sector_count: HARDWARE_FACTORY_P2_SECTORS,
                partition_type: MBR_TYPE_LINUX,
                bootable: false,
            },
            p3: None,
            p4: None,
        }
    }

    /// Fail-closed validation of the factory MBR before planning any mutation.
    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.disk.sector_size != SECTOR_SIZE {
            return Err(LayoutError::UnsupportedSectorSize(self.disk.sector_size));
        }
        if self.disk.total_sectors <= DEFAULT_ALIGN_SECTORS {
            return Err(LayoutError::InvalidFactoryLayout(
                "disk total_sectors too small",
            ));
        }
        if self.p3.is_some() || self.p4.is_some() {
            return Err(LayoutError::NonFactoryPartitionsPresent);
        }
        if self.p1.index != 1 || self.p2.index != 2 {
            return Err(LayoutError::InvalidFactoryLayout(
                "expected partition indices p1=1 and p2=2",
            ));
        }
        if self.p1.partition_type != MBR_TYPE_LINUX || self.p2.partition_type != MBR_TYPE_LINUX {
            return Err(LayoutError::InvalidFactoryLayout(
                "factory p1 and p2 must have Linux MBR partition type 0x83",
            ));
        }
        validate_part_bounds(&self.p1, self.disk.total_sectors)?;
        validate_part_bounds(&self.p2, self.disk.total_sectors)?;
        if self.p1.overlaps(&self.p2)? {
            return Err(LayoutError::OverlappingPartitions("factory p1 and p2"));
        }
        Ok(())
    }
}

/// Verified Stock Reliance Nitro logical block size for freshly formatted `mmcblk0p1` (`4096 B`,
/// matching Stock `74.00.324A` `/` and `/tmp/mnt/data`). Live-silicon benchmarks show `mkfs.relfs
/// -B:4096` delivers `3.16x` write and `2.0x` read throughput vs `-B:512` with only `53 KiB`
/// format overhead and `~2.3 MiB` (`0.26%`) tail slack across 1,184 `/tmp/mnt/resources` files.
pub const RELFS_LOGICAL_BLOCK_SIZE: u64 = 4096;

/// Safe Reliance Nitro bulk-restore mount option string (`trans=5020` = `VOLFULL | UMOUNT | SYNC`).
///
/// Disables ONLY the 5 s periodic timed flush thread during bulk tar restore while strictly
/// preserving `RelDriverVolumeTransact()` on `sync()` and `umount()`.
///
/// **HARD SAFETY INVARIANT:** NEVER pass `ignoresync` or `trans=0` — live silicon verification
/// proved `ignoresync` skips `RelDriverVolumeTransact()` on `umount` and silently drops all data.
pub const RELFS_BULK_RESTORE_MOUNT_OPTS: &str = "trans=5020";

/// Validate Reliance Nitro (`relfs`) mount options fail-closed before invoking `mount(2)`.
///
/// Rejects `ignoresync`, `trans=0` (in decimal/octal/hex), whitespace/control chars, and any
/// `trans=<mask>` that clears the `UMOUNT` (`0x0020`) or `SYNC` (`0x1000`) commit bits.
pub fn validate_relfs_mount_opts(opts: &str) -> Result<(), LayoutError> {
    if opts
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(LayoutError::InvariantViolation(
            "relfs mount options contain forbidden whitespace or control bytes",
        ));
    }
    for tok in opts.split(',').filter(|t| !t.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        if lower.contains("ignoresync") {
            return Err(LayoutError::InvariantViolation(
                "forbidden relfs mount option `ignoresync` (skips umount transaction commit)",
            ));
        }
        if let Some(raw_val) = lower.strip_prefix("trans=") {
            let hex_val = raw_val.strip_prefix("0x").unwrap_or(raw_val);
            if hex_val.is_empty() || !hex_val.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(LayoutError::InvariantViolation(
                    "malformed relfs `trans=` mount option",
                ));
            }
            let mask = u32::from_str_radix(hex_val, 16).map_err(|_| {
                LayoutError::InvariantViolation("overflowing relfs `trans=` mount option")
            })?;
            if mask == 0 || (mask & 0x1020) != 0x1020 {
                return Err(LayoutError::InvariantViolation(
                    "forbidden relfs `trans=` mask (must never be 0 and must keep UMOUNT|SYNC bits 0x1020)",
                ));
            }
        }
    }
    Ok(())
}

/// Stock Reliance Nitro formatter binary path on Mazda Connect Gen-1 rootfs.
pub const MKFS_RELFS_BIN: &str = "/sbin/mkfs.relfs";

/// Stock Reliance Nitro integrity checker binary path on Mazda Connect Gen-1 rootfs.
pub const FSCK_RELFS_BIN: &str = "/sbin/fsck.relfs";

/// Validate a target device path for `mkfs.relfs` / `fsck.relfs`.
///
/// Strictly permits ONLY `/dev/mmcblk0p1` (the read-only Stock resources partition)
/// or loopback test devices (`/dev/loop[0-9]+`, `/tmp/loop[0-9]+`). Fails closed on
/// `/dev/mmcblk0p2`, whole-disk `/dev/mmcblk0`, MTD/SPI-NOR, or any other path.
pub fn validate_relfs_target_device(dev: &str) -> Result<(), LayoutError> {
    if dev == "/dev/mmcblk0p1" {
        return Ok(());
    }
    for prefix in ["/dev/loop", "/tmp/loop"] {
        if let Some(suffix) = dev.strip_prefix(prefix) {
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(());
            }
        }
    }
    Err(LayoutError::InvariantViolation(
        "refusing mkfs.relfs/fsck.relfs target outside /dev/mmcblk0p1 or loopback device",
    ))
}

/// Construct verified Stock `/sbin/mkfs.relfs` arguments (`DevName` MUST precede options;
/// passing flags before `DevName` fails with Reliance status `0x10310002`).
pub fn build_mkfs_relfs_args(dev: &str) -> Result<Vec<String>, LayoutError> {
    validate_relfs_target_device(dev)?;
    Ok(vec![
        dev.to_string(),
        format!("-B:{RELFS_LOGICAL_BLOCK_SIZE}"),
        "-V:3".to_string(),
        "-NoConfirm".to_string(),
    ])
}

/// Construct verified Stock `/sbin/fsck.relfs` arguments (`DevName` MUST precede options).
pub fn build_fsck_relfs_args(dev: &str, quick: bool) -> Result<Vec<String>, LayoutError> {
    validate_relfs_target_device(dev)?;
    let mut args = vec![dev.to_string(), "-V:3".to_string()];
    if quick {
        args.push("-Quick".to_string());
    }
    Ok(args)
}

/// Conservative policy governing RelFS shrink headroom and `mmcblk0p3` A/B slot budgets.
///
/// Calibrated against live-hardware Reliance Nitro v2.7.1 Build 2175BA measurements
/// (`4096 B` logical block size matching Stock `/` & `/tmp/mnt/data`: `53 KiB` format overhead +
/// `~2.3 MiB` / `0.26%` tail slack across 1,184 `/tmp/mnt/resources` files totaling `878 MiB`).
/// Default `+5%` multiplier + `16 MiB` fixed metadata + `32 MiB` hard safety floor retains >10x
/// headroom over measured RelFS overhead for transaction-point peaks, while the `256 MiB` target
/// update cushion gives Stock `mmcblk0p1` generous room for OEM updates when space allows
/// (gracefully clamping down toward the `32 MiB` floor only when needed so `mmcblk0p3` stays
/// `>= min_p3_mib`, with zero artificial upper cap on `mmcblk0p3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShrinkPolicy {
    /// RelFS overhead multiplier numerator (e.g. `105` for `+5%`).
    pub relfs_overhead_num: u64,
    /// RelFS overhead multiplier denominator (e.g. `100`).
    pub relfs_overhead_den: u64,
    /// Fixed RelFS superblock/transaction metadata reserve in MiB.
    pub relfs_fixed_metadata_mib: u64,
    /// Minimum hard safety margin above RelFS overhead in MiB (floor).
    pub relfs_safety_margin_mib: u64,
    /// Target Stock update cushion above `used * overhead + fixed_metadata` in MiB when space
    /// allows, gracefully clamped down toward `relfs_safety_margin_mib` only if needed so
    /// `mmcblk0p3` remains `>= min_p3_mib`.
    pub relfs_target_cushion_mib: u64,
    /// Alignment granularity in sectors (`2048` = `1 MiB`).
    pub align_sectors: u64,
    /// Minimum acceptable `mmcblk0p3` total size in MiB (fail closed below this).
    pub min_p3_mib: u64,
    /// Estimated `ext4` filesystem metadata overhead percentage (e.g. `6` for `6%`).
    pub ext4_overhead_pct: u64,
    /// Fixed `ext4` journal / factory-backup reserve in MiB.
    pub ext4_fixed_reserve_mib: u64,
    /// Target percentage of usable `mmcblk0p3` space allocated to shared persistent state.
    pub persist_target_pct: u64,
    /// Minimum shared persistent state quota in MiB.
    pub min_persist_mib: u64,
    /// Maximum shared persistent state quota in MiB.
    pub max_persist_mib: u64,
    /// Minimum per-slot OS quota (for each of Slot A and Slot B) in MiB.
    pub min_slot_mib: u64,
}

impl Default for ShrinkPolicy {
    fn default() -> Self {
        Self {
            relfs_overhead_num: 105,
            relfs_overhead_den: 100,
            relfs_fixed_metadata_mib: 16,
            relfs_safety_margin_mib: 32,
            relfs_target_cushion_mib: 256,
            align_sectors: DEFAULT_ALIGN_SECTORS,
            min_p3_mib: 512,
            ext4_overhead_pct: 6,
            ext4_fixed_reserve_mib: 8,
            persist_target_pct: 20,
            min_persist_mib: 64,
            max_persist_mib: 256,
            min_slot_mib: 192,
        }
    }
}

impl ShrinkPolicy {
    /// Validate policy invariants fail-closed.
    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.relfs_overhead_den == 0 || self.relfs_overhead_num < self.relfs_overhead_den {
            return Err(LayoutError::InvalidPolicy(
                "relfs overhead ratio must be >= 1.0 with non-zero denominator",
            ));
        }
        if self.relfs_safety_margin_mib < 16 {
            return Err(LayoutError::InvalidPolicy(
                "relfs_safety_margin_mib must be at least 16 MiB",
            ));
        }
        if self.relfs_target_cushion_mib < self.relfs_safety_margin_mib {
            return Err(LayoutError::InvalidPolicy(
                "relfs_target_cushion_mib must be >= relfs_safety_margin_mib",
            ));
        }
        if self.align_sectors == 0 {
            return Err(LayoutError::InvalidPolicy("align_sectors must be non-zero"));
        }
        if self.ext4_overhead_pct >= 50 {
            return Err(LayoutError::InvalidPolicy(
                "ext4_overhead_pct must be < 50%",
            ));
        }
        if self.persist_target_pct == 0 || self.persist_target_pct >= 80 {
            return Err(LayoutError::InvalidPolicy(
                "persist_target_pct must be in 1..80",
            ));
        }
        if self.min_persist_mib == 0 || self.min_persist_mib > self.max_persist_mib {
            return Err(LayoutError::InvalidPolicy(
                "min_persist_mib must be in 1..=max_persist_mib",
            ));
        }
        if self.min_slot_mib == 0 {
            return Err(LayoutError::InvalidPolicy("min_slot_mib must be non-zero"));
        }
        Ok(())
    }
}

/// Deterministic A/B slot + shared persistent state budget inside `mmcblk0p3` (`ext4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotBudget {
    pub p3_total_mib: u64,
    pub ext4_overhead_mib: u64,
    pub usable_mib: u64,
    pub slot_a_mib: u64,
    pub slot_b_mib: u64,
    pub persist_mib: u64,
    pub unallocated_slack_mib: u64,
}

/// Fail-closed layout planning or invariant verification error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    UnsupportedSectorSize(u64),
    InvalidFactoryLayout(&'static str),
    NonFactoryPartitionsPresent,
    OverlappingPartitions(&'static str),
    InvalidPolicy(&'static str),
    InvalidUsedBytes(&'static str),
    ArithmeticOverflow(&'static str),
    InsufficientSpace {
        required_p1_mib: u64,
        available_p1_mib: u64,
        reclaimed_p3_mib: u64,
        min_p3_mib: u64,
    },
    InsufficientSlotBudget {
        p3_mib: u64,
        usable_mib: u64,
        min_required_mib: u64,
    },
    InvariantViolation(&'static str),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSectorSize(sz) => {
                write!(f, "unsupported logical sector size {sz} (expected 512)")
            }
            Self::InvalidFactoryLayout(msg) => write!(f, "invalid factory MBR layout: {msg}"),
            Self::NonFactoryPartitionsPresent => write!(
                f,
                "refusing install: p3 or p4 is already populated on mmcblk0"
            ),
            Self::OverlappingPartitions(msg) => write!(f, "overlapping partitions: {msg}"),
            Self::InvalidPolicy(msg) => write!(f, "invalid shrink policy: {msg}"),
            Self::InvalidUsedBytes(msg) => write!(f, "invalid mmcblk0p1 used_bytes: {msg}"),
            Self::ArithmeticOverflow(ctx) => write!(f, "checked arithmetic overflow in {ctx}"),
            Self::InsufficientSpace {
                required_p1_mib,
                available_p1_mib,
                reclaimed_p3_mib,
                min_p3_mib,
            } => write!(
                f,
                "insufficient eMMC slack: required p1={required_p1_mib} MiB of {available_p1_mib} MiB leaves p3={reclaimed_p3_mib} MiB (< minimum {min_p3_mib} MiB)"
            ),
            Self::InsufficientSlotBudget {
                p3_mib,
                usable_mib,
                min_required_mib,
            } => write!(
                f,
                "insufficient p3 A/B slot budget: p3={p3_mib} MiB yields usable={usable_mib} MiB (< minimum {min_required_mib} MiB for 2 symmetric slots + persist)"
            ),
            Self::InvariantViolation(msg) => write!(f, "safety invariant violated: {msg}"),
        }
    }
}

impl std::error::Error for LayoutError {}

fn validate_part_bounds(p: &MbrPartition, total_sectors: u64) -> Result<(), LayoutError> {
    if p.start_sector == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition overlaps MBR sector 0",
        ));
    }
    if p.sector_count == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition has zero sector_count",
        ));
    }
    let end = p.end_sector()?;
    if end > total_sectors {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition exceeds disk total_sectors",
        ));
    }
    Ok(())
}

fn ceil_div_u128(n: u128, d: u128) -> u128 {
    if n == 0 {
        0
    } else {
        (n - 1) / d + 1
    }
}

/// Compute minimum safe `mmcblk0p1` size in bytes from live `used_p1_bytes` (hard floor).
pub fn required_relfs_p1_bytes(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<u64, LayoutError> {
    relfs_p1_bytes_with_margin(used_p1_bytes, policy, policy.relfs_safety_margin_mib)
}

/// Compute target `mmcblk0p1` size in bytes including the generous Stock update cushion
/// (`relfs_target_cushion_mib`, default `+256 MiB` above `used * 1.05 + 16 MiB`).
pub fn target_relfs_p1_bytes(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<u64, LayoutError> {
    relfs_p1_bytes_with_margin(used_p1_bytes, policy, policy.relfs_target_cushion_mib)
}

fn relfs_p1_bytes_with_margin(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
    margin_mib: u64,
) -> Result<u64, LayoutError> {
    policy.validate()?;
    if used_p1_bytes == 0 {
        return Err(LayoutError::InvalidUsedBytes(
            "used_p1_bytes must be > 0 (refusing unmeasured /tmp/mnt/resources)",
        ));
    }
    let scaled = ceil_div_u128(
        u128::from(used_p1_bytes) * u128::from(policy.relfs_overhead_num),
        u128::from(policy.relfs_overhead_den),
    );
    let fixed_bytes = u128::from(policy.relfs_fixed_metadata_mib)
        .checked_add(u128::from(margin_mib))
        .and_then(|m| m.checked_mul(u128::from(MIB)))
        .ok_or(LayoutError::ArithmeticOverflow("fixed relfs reserve"))?;
    let total = scaled
        .checked_add(fixed_bytes)
        .ok_or(LayoutError::ArithmeticOverflow("required_p1_bytes"))?;
    u64::try_from(total).map_err(|_| LayoutError::ArithmeticOverflow("required_p1_bytes u64"))
}

/// Compute symmetric A/B OS slot and shared persistent state quotas inside `mmcblk0p3`.
pub fn compute_slot_budget(
    p3_total_mib: u64,
    policy: &ShrinkPolicy,
) -> Result<SlotBudget, LayoutError> {
    policy.validate()?;
    let pct_overhead = ceil_div_u128(
        u128::from(p3_total_mib) * u128::from(policy.ext4_overhead_pct),
        100,
    ) as u64;
    let ext4_overhead_mib = pct_overhead
        .checked_add(policy.ext4_fixed_reserve_mib)
        .ok_or(LayoutError::ArithmeticOverflow("ext4_overhead_mib"))?;
    let usable_mib = p3_total_mib.saturating_sub(ext4_overhead_mib);

    let min_required_mib = policy
        .min_slot_mib
        .checked_mul(2)
        .and_then(|s| s.checked_add(policy.min_persist_mib))
        .ok_or(LayoutError::ArithmeticOverflow("min_required_mib"))?;

    if usable_mib < min_required_mib {
        return Err(LayoutError::InsufficientSlotBudget {
            p3_mib: p3_total_mib,
            usable_mib,
            min_required_mib,
        });
    }

    let desired_persist =
        ((u128::from(usable_mib) * u128::from(policy.persist_target_pct)) / 100) as u64;
    let max_persist_allowing_min_slots = usable_mib - (policy.min_slot_mib * 2);
    let persist_mib = desired_persist
        .clamp(policy.min_persist_mib, policy.max_persist_mib)
        .min(max_persist_allowing_min_slots);

    let remaining_for_slots = usable_mib - persist_mib;
    let slot_mib = remaining_for_slots / 2;
    let unallocated_slack_mib = remaining_for_slots - (slot_mib * 2);

    if slot_mib < policy.min_slot_mib || persist_mib < policy.min_persist_mib {
        return Err(LayoutError::InsufficientSlotBudget {
            p3_mib: p3_total_mib,
            usable_mib,
            min_required_mib,
        });
    }

    Ok(SlotBudget {
        p3_total_mib,
        ext4_overhead_mib,
        usable_mib,
        slot_a_mib: slot_mib,
        slot_b_mib: slot_mib,
        persist_mib,
        unallocated_slack_mib,
    })
}

fn decode_mbr_entry(raw: &[u8], index: u8) -> Option<MbrPartition> {
    let partition_type = raw[4];
    let start_sector = u64::from(u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]));
    let sector_count = u64::from(u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]));
    if partition_type == 0 && start_sector == 0 && sector_count == 0 {
        return None;
    }
    Some(MbrPartition {
        index,
        start_sector,
        sector_count,
        partition_type,
        bootable: raw[0] == 0x80,
    })
}

/// Parse a raw 512-byte MBR sector into a validated `FactoryMbrLayout`.
pub fn parse_factory_mbr_sector(
    sector0: &[u8; 512],
    disk: DiskGeometry,
) -> Result<FactoryMbrLayout, LayoutError> {
    if sector0[MBR_SIG_OFFSET..512] != MBR_SIGNATURE {
        return Err(LayoutError::InvalidFactoryLayout(
            "missing 0x55AA MBR boot signature",
        ));
    }
    let e1 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + MBR_ENTRY_SIZE],
        1,
    );
    let e2 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE],
        2,
    );
    let e3 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE],
        3,
    );
    let e4 = decode_mbr_entry(
        &sector0[MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 4 * MBR_ENTRY_SIZE],
        4,
    );

    let p1 = e1.ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p1"))?;
    let p2 = e2.ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p2"))?;
    let layout = FactoryMbrLayout {
        disk,
        p1,
        p2,
        p3: e3,
        p4: e4,
    };
    layout.validate()?;
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_matches_verified_multi_region_bootloaders() {
        assert!(is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd0Bootstrap,
            "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e"
        ));
        assert!(is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd2Ibc1,
            "FF0BF2F3F58D23AFBD4607BBD40F805A0894D47F764AEA6CABDDDE45FFAF31FC"
        ));
        assert!(is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd3Ibc2,
            "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
        ));
        assert!(is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd2Ibc1,
            "9E0E81DA300587EA151F7E445D6BC7F3B582BD8179FBE545C1FCFA44F9B61C22"
        ));
        assert!(is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd3Ibc2,
            "9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22"
        ));
        assert!(!is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd0Bootstrap,
            "0000000000000000000000000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn relfs_cli_builders_enforce_devname_first_and_reject_protected_targets() {
        let mkfs_args = build_mkfs_relfs_args("/dev/mmcblk0p1").expect("p1 allowed");
        assert_eq!(
            mkfs_args,
            vec!["/dev/mmcblk0p1", "-B:4096", "-V:3", "-NoConfirm"]
        );

        // Hard safety invariant: bulk-restore RelFS mount opts must NEVER contain ignoresync or trans=0.
        assert_eq!(RELFS_BULK_RESTORE_MOUNT_OPTS, "trans=5020");
        assert!(validate_relfs_mount_opts("").is_ok());
        assert!(validate_relfs_mount_opts("ro,noatime").is_ok());
        assert!(validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS).is_ok());
        assert!(
            validate_relfs_mount_opts(&format!("noatime,{RELFS_BULK_RESTORE_MOUNT_OPTS}")).is_ok()
        );
        for bad_opts in [
            "ignoresync",
            "noatime,ignoresync",
            "IGNORESYNC",
            "trans=5020,ignoresync",
            "trans=0",
            "trans=0000",
            "trans=0x0",
            "noatime,trans=0",
            "trans=4000",
            "trans=0020",
            "trans=1000",
            "trans=",
            "trans=xyz",
            "trans=5020\n",
            "trans=5020\x01",
            "trans=5020\x1b",
            "trans=5020\x7f",
        ] {
            assert!(
                matches!(
                    validate_relfs_mount_opts(bad_opts),
                    Err(LayoutError::InvariantViolation(_))
                ),
                "expected rejection for forbidden relfs mount opts `{bad_opts}`"
            );
        }

        let fsck_full = build_fsck_relfs_args("/dev/mmcblk0p1", false).expect("p1 fsck allowed");
        assert_eq!(fsck_full, vec!["/dev/mmcblk0p1", "-V:3"]);

        let fsck_quick = build_fsck_relfs_args("/tmp/loop0", true).expect("loopback allowed");
        assert_eq!(fsck_quick, vec!["/tmp/loop0", "-V:3", "-Quick"]);

        for forbidden in [
            "/dev/mmcblk0p2",
            "/dev/mmcblk0p3",
            "/dev/mmcblk0",
            "/dev/mtd0",
            "/dev/sda1",
            "mmcblk0p1",
            "/dev/loop",
            "/dev/loop0/../mmcblk0p2",
        ] {
            assert!(
                matches!(
                    build_mkfs_relfs_args(forbidden),
                    Err(LayoutError::InvariantViolation(_))
                ),
                "expected rejection for {forbidden}"
            );
            assert!(
                matches!(
                    build_fsck_relfs_args(forbidden, false),
                    Err(LayoutError::InvariantViolation(_))
                ),
                "expected fsck rejection for {forbidden}"
            );
        }
    }

    #[test]
    fn compute_slot_budget_handles_u64_max_without_overflow() {
        let policy = ShrinkPolicy::default();
        let budget = compute_slot_budget(u64::MAX, &policy)
            .expect("u64::MAX p3_total_mib must not panic or overflow");
        assert_eq!(budget.p3_total_mib, u64::MAX);
        assert_eq!(budget.slot_a_mib, budget.slot_b_mib);
        assert_eq!(budget.persist_mib, policy.max_persist_mib);
        let sum = budget
            .ext4_overhead_mib
            .checked_add(budget.slot_a_mib)
            .and_then(|v| v.checked_add(budget.slot_b_mib))
            .and_then(|v| v.checked_add(budget.persist_mib))
            .and_then(|v| v.checked_add(budget.unallocated_slack_mib))
            .expect("checked sum must not overflow");
        assert_eq!(sum, u64::MAX);
    }

    #[test]
    fn factory_validate_rejects_non_linux_mbr_partition_types() {
        let base = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        for bad_type in [0x00u8, 0x05, 0x0C, 0x0F, 0xEE] {
            let mut bad_p1 = base;
            bad_p1.p1.partition_type = bad_type;
            assert!(
                matches!(bad_p1.validate(), Err(LayoutError::InvalidFactoryLayout(_))),
                "p1 type 0x{bad_type:02x} must be rejected"
            );
            assert!(matches!(
                two_stage_mbr::plan_two_stage_install(&bad_p1, 878 * MIB, &policy),
                Err(LayoutError::InvalidFactoryLayout(_))
            ));

            let mut bad_p2 = base;
            bad_p2.p2.partition_type = bad_type;
            assert!(
                matches!(bad_p2.validate(), Err(LayoutError::InvalidFactoryLayout(_))),
                "p2 type 0x{bad_type:02x} must be rejected"
            );
        }
    }

    #[test]
    fn slot_initramfs_format_single_source_magic_and_filenames() {
        let lz4 = SlotInitramfsFormat::classify_magic(&[0x02, 0x21, 0x4c, 0x18, 0x00])
            .expect("lz4-legacy");
        assert_eq!(lz4, SlotInitramfsFormat::Lz4Legacy);
        assert_eq!(lz4.usb_stick_filename(), "slot-initramfs.cpio.lz4");
        assert_eq!(lz4.os_boot_filename(), "initramfs.cpio.lz4");
        assert!(!lz4.is_stock_3_0_35_compatible());

        let zst =
            SlotInitramfsFormat::classify_magic(&[0x28, 0xb5, 0x2f, 0xfd, 0x20]).expect("zstd");
        assert_eq!(zst, SlotInitramfsFormat::Zstd);
        assert_eq!(zst.usb_stick_filename(), "slot-initramfs.cpio.zst");
        assert_eq!(zst.os_boot_filename(), "initramfs.cpio.zst");
        assert!(!zst.is_stock_3_0_35_compatible());

        let gz = SlotInitramfsFormat::classify_magic(&[0x1f, 0x8b, 0x08]).expect("gzip");
        assert_eq!(gz, SlotInitramfsFormat::Gzip);
        assert_eq!(gz.usb_stick_filename(), "slot-initramfs.cpio.gz");
        assert_eq!(gz.os_boot_filename(), "initramfs.cpio.gz");
        assert!(gz.is_stock_3_0_35_compatible());

        let cpio1 = SlotInitramfsFormat::classify_magic(b"070701000000").expect("newc");
        let cpio2 = SlotInitramfsFormat::classify_magic(b"070702000000").expect("crc");
        assert_eq!(cpio1, SlotInitramfsFormat::NewcCpio);
        assert_eq!(cpio2, SlotInitramfsFormat::NewcCpio);
        assert_eq!(cpio1.usb_stick_filename(), "slot-initramfs.cpio");
        assert_eq!(cpio1.os_boot_filename(), "initrd.cpio");
        assert!(cpio1.is_stock_3_0_35_compatible());

        // Reject standard LZ4 frame, xz, empty/short, and arbitrary garbage fail-closed.
        assert_eq!(
            SlotInitramfsFormat::classify_magic(&[0x04, 0x22, 0x4d, 0x18]),
            None
        );
        assert_eq!(
            SlotInitramfsFormat::classify_magic(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]),
            None
        );
        assert_eq!(SlotInitramfsFormat::classify_magic(b""), None);
        assert_eq!(SlotInitramfsFormat::classify_magic(b"07070"), None);

        for fmt in [lz4, zst, gz, cpio1] {
            assert!(
                SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES.contains(&fmt.os_boot_filename()),
                "ALL_OS_BOOT_FILENAMES missing {}",
                fmt.os_boot_filename()
            );
        }
    }
}
