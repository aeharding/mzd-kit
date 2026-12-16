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

pub mod boot_state;
pub mod classifier;
pub mod mzb1;
pub mod mzb1_io;
pub mod mzd1;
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
/// Verified bit-identical across NA `74.00.324A` and 4A ADR `74.00.333A`.
pub const ALLOWLIST_MTD0_IBS_1_68_10_SHA256: &str =
    "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e";

/// Verified read-only SHA-256 of 128 KiB `0xFF`-padded `mtd2`/`mtd3` (`ibc1`/`ibc2`, IBC `1.68.21`).
/// Verified bit-identical across NA `74.00.324A` and 4A ADR `74.00.333A`.
pub const ALLOWLIST_MTD2_IBC_1_68_21_SHA256: &str =
    "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc";

/// SPI-NOR partition identifier used solely for read-only preflight allowlist checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootloaderPartition {
    Mtd0Bootstrap,
    Mtd2Ibc1,
    Mtd3Ibc2,
}

/// Check whether a read-only SPI-NOR SHA-256 digest matches the verified multi-region allowlist.
pub fn is_allowlisted_bootloader_sha256(part: BootloaderPartition, sha256_hex: &str) -> bool {
    let expected = match part {
        BootloaderPartition::Mtd0Bootstrap => ALLOWLIST_MTD0_IBS_1_68_10_SHA256,
        BootloaderPartition::Mtd2Ibc1 | BootloaderPartition::Mtd3Ibc2 => {
            ALLOWLIST_MTD2_IBC_1_68_21_SHA256
        }
    };
    sha256_hex.eq_ignore_ascii_case(expected)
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

/// Installed `mzd-boot` MBR layout (`p1` shrunk, `p2` untouched, `p3` carved for `ext4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstalledMbrLayout {
    pub disk: DiskGeometry,
    pub p1: MbrPartition,
    pub p2: MbrPartition,
    pub p3: MbrPartition,
    pub p4: Option<MbrPartition>,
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

/// Complete, invariant-verified dry-run install plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallPlan {
    pub factory: FactoryMbrLayout,
    pub installed: InstalledMbrLayout,
    pub used_p1_bytes: u64,
    pub required_p1_bytes: u64,
    pub p1_headroom_bytes: u64,
    pub slot_budget: SlotBudget,
}

/// Verified factory-revert plan proving bit-exact restoration of the factory MBR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevertPlan {
    pub current: InstalledMbrLayout,
    pub restored: FactoryMbrLayout,
    pub reclaimed_p3_sectors: u64,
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

fn align_up(val: u64, align: u64) -> Result<u64, LayoutError> {
    let rem = val % align;
    if rem == 0 {
        Ok(val)
    } else {
        val.checked_add(align - rem)
            .ok_or(LayoutError::ArithmeticOverflow("align_up"))
    }
}

fn align_down(val: u64, align: u64) -> u64 {
    val - (val % align)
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

/// Plan a fail-closed dynamic `mmcblk0p1` shrink and `mmcblk0p3` carve-out.
pub fn plan_install(
    factory: &FactoryMbrLayout,
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<InstallPlan, LayoutError> {
    factory.validate()?;
    policy.validate()?;

    let orig_p1_bytes = factory.p1.size_bytes(factory.disk.sector_size)?;
    if used_p1_bytes > orig_p1_bytes {
        return Err(LayoutError::InvalidUsedBytes(
            "used_p1_bytes exceeds factory mmcblk0p1 capacity",
        ));
    }

    let required_p1_bytes = required_relfs_p1_bytes(used_p1_bytes, policy)?;
    let required_p1_sectors = u64::try_from(ceil_div_u128(
        u128::from(required_p1_bytes),
        u128::from(factory.disk.sector_size),
    ))
    .map_err(|_| LayoutError::ArithmeticOverflow("required_p1_sectors"))?;

    let orig_p1_end = factory.p1.end_sector()?;
    let min_p1_end = factory
        .p1
        .start_sector
        .checked_add(required_p1_sectors)
        .ok_or(LayoutError::ArithmeticOverflow("min_p1_end"))?;

    // Align p3_start_sector to an erase-block / 1 MiB boundary and ensure p3 stays
    // strictly inside [p1.start_sector, orig_p1_end] with aligned end sector.
    let min_p3_start = align_up(min_p1_end, policy.align_sectors)?;
    let p3_end_sector = align_down(orig_p1_end, policy.align_sectors);

    let required_p1_mib = ceil_div_u128(u128::from(required_p1_bytes), u128::from(MIB)) as u64;
    let available_p1_mib = orig_p1_bytes / MIB;

    if min_p3_start >= p3_end_sector {
        return Err(LayoutError::InsufficientSpace {
            required_p1_mib,
            available_p1_mib,
            reclaimed_p3_mib: 0,
            min_p3_mib: policy.min_p3_mib,
        });
    }

    let max_p3_sectors = p3_end_sector - min_p3_start;
    let max_p3_mib = (max_p3_sectors * factory.disk.sector_size) / MIB;
    if max_p3_mib < policy.min_p3_mib {
        return Err(LayoutError::InsufficientSpace {
            required_p1_mib,
            available_p1_mib,
            reclaimed_p3_mib: max_p3_mib,
            min_p3_mib: policy.min_p3_mib,
        });
    }

    // Apply the generous Stock update cushion (`relfs_target_cushion_mib`) when space allows,
    // gracefully clamping down toward the `relfs_safety_margin_mib` floor ONLY if needed so
    // `mmcblk0p3` remains `>= min_p3_mib` and satisfies `compute_slot_budget` (zero cap on p3!).
    let target_p1_bytes = target_relfs_p1_bytes(used_p1_bytes, policy)?;
    let target_p1_sectors = u64::try_from(ceil_div_u128(
        u128::from(target_p1_bytes),
        u128::from(factory.disk.sector_size),
    ))
    .map_err(|_| LayoutError::ArithmeticOverflow("target_p1_sectors"))?;
    let target_p1_end = factory.p1.start_sector.saturating_add(target_p1_sectors);
    let target_p3_start =
        align_up(target_p1_end.min(p3_end_sector), policy.align_sectors).unwrap_or(p3_end_sector);

    let min_p3_sectors_needed = policy
        .min_p3_mib
        .checked_mul(MIB / factory.disk.sector_size)
        .ok_or(LayoutError::ArithmeticOverflow("min_p3_sectors_needed"))?;
    let max_p3_start_raw = p3_end_sector.saturating_sub(min_p3_sectors_needed);
    let mut max_p3_start = align_down(max_p3_start_raw, policy.align_sectors).max(min_p3_start);
    while max_p3_start > min_p3_start {
        let cand_mib = ((p3_end_sector - max_p3_start) * factory.disk.sector_size) / MIB;
        if cand_mib >= policy.min_p3_mib && compute_slot_budget(cand_mib, policy).is_ok() {
            break;
        }
        max_p3_start = max_p3_start
            .saturating_sub(policy.align_sectors)
            .max(min_p3_start);
    }

    let p3_start_sector = target_p3_start.clamp(min_p3_start, max_p3_start);
    let p3_sectors = p3_end_sector - p3_start_sector;
    let p3_mib = (p3_sectors * factory.disk.sector_size) / MIB;

    let new_p1_sectors = p3_start_sector - factory.p1.start_sector;
    let new_p1 = MbrPartition {
        index: 1,
        start_sector: factory.p1.start_sector,
        sector_count: new_p1_sectors,
        partition_type: factory.p1.partition_type,
        bootable: factory.p1.bootable,
    };
    let new_p3 = MbrPartition {
        index: 3,
        start_sector: p3_start_sector,
        sector_count: p3_sectors,
        partition_type: MBR_TYPE_LINUX,
        bootable: false,
    };
    let installed = InstalledMbrLayout {
        disk: factory.disk,
        p1: new_p1,
        p2: factory.p2, // INV-02: bit-for-bit preserved!
        p3: new_p3,
        p4: None,
    };

    let slot_budget = compute_slot_budget(p3_mib, policy)?;
    let new_p1_bytes = new_p1.size_bytes(factory.disk.sector_size)?;
    let p1_headroom_bytes =
        new_p1_bytes
            .checked_sub(used_p1_bytes)
            .ok_or(LayoutError::InvariantViolation(
                "new p1 smaller than used_p1_bytes",
            ))?;

    let plan = InstallPlan {
        factory: *factory,
        installed,
        used_p1_bytes,
        required_p1_bytes,
        p1_headroom_bytes,
        slot_budget,
    };
    verify_install_invariants(&plan, policy)?;
    Ok(plan)
}

/// Independently audit every zero-brick invariant on a generated `InstallPlan`.
pub fn verify_install_invariants(
    plan: &InstallPlan,
    policy: &ShrinkPolicy,
) -> Result<(), LayoutError> {
    plan.factory.validate()?;
    policy.validate()?;

    let inst = &plan.installed;
    if inst.disk != plan.factory.disk {
        return Err(LayoutError::InvariantViolation("disk geometry mutated"));
    }
    // INV-02: p2 must be strictly bit-identical!
    if inst.p2 != plan.factory.p2 {
        return Err(LayoutError::InvariantViolation(
            "mmcblk0p2 mutated (INV-02 violation)",
        ));
    }
    if inst.p4.is_some() {
        return Err(LayoutError::InvariantViolation(
            "unexpected p4 created on mmcblk0",
        ));
    }
    if inst.p1.index != 1 || inst.p3.index != 3 {
        return Err(LayoutError::InvariantViolation(
            "expected installed partition indices p1=1 and p3=3",
        ));
    }
    validate_part_bounds(&inst.p1, inst.disk.total_sectors)?;
    validate_part_bounds(&inst.p3, inst.disk.total_sectors)?;
    // INV-04: p1 start unchanged, p1 + p3 strictly bounded inside original p1!
    if inst.p1.start_sector != plan.factory.p1.start_sector {
        return Err(LayoutError::InvariantViolation("p1 start_sector moved"));
    }
    if inst.p1.partition_type != plan.factory.p1.partition_type {
        return Err(LayoutError::InvariantViolation("p1 partition_type changed"));
    }
    let orig_p1_end = plan.factory.p1.end_sector()?;
    let new_p1_end = inst.p1.end_sector()?;
    let p3_end = inst.p3.end_sector()?;
    if new_p1_end > orig_p1_end || p3_end > orig_p1_end {
        return Err(LayoutError::InvariantViolation(
            "new p1 or p3 extends past original factory p1",
        ));
    }
    if inst.p3.start_sector < new_p1_end {
        return Err(LayoutError::InvariantViolation("p3 overlaps shrunk p1"));
    }
    if inst.p3.start_sector % policy.align_sectors != 0 {
        return Err(LayoutError::InvariantViolation("p3 start_sector unaligned"));
    }
    if inst.p3.partition_type != MBR_TYPE_LINUX {
        return Err(LayoutError::InvariantViolation("p3 type must be 0x83"));
    }
    if inst.p1.overlaps(&inst.p2)? || inst.p1.overlaps(&inst.p3)? || inst.p2.overlaps(&inst.p3)? {
        return Err(LayoutError::InvariantViolation(
            "installed partitions overlap",
        ));
    }
    // Cross-check p3 size against slot_budget and min_p3_mib
    let p3_mib = inst.p3.size_mib(inst.disk.sector_size)?;
    if p3_mib < policy.min_p3_mib {
        return Err(LayoutError::InvariantViolation(
            "installed p3 smaller than policy.min_p3_mib",
        ));
    }
    if p3_mib != plan.slot_budget.p3_total_mib {
        return Err(LayoutError::InvariantViolation(
            "slot_budget.p3_total_mib does not match installed p3 size",
        ));
    }
    // INV-03: Recompute required RelFS bytes from used_p1_bytes & verify headroom
    let recomputed_required = required_relfs_p1_bytes(plan.used_p1_bytes, policy)?;
    if plan.required_p1_bytes != recomputed_required {
        return Err(LayoutError::InvariantViolation(
            "plan.required_p1_bytes does not match recomputed RelFS requirement",
        ));
    }
    let new_p1_bytes = inst.p1.size_bytes(inst.disk.sector_size)?;
    if new_p1_bytes < recomputed_required {
        return Err(LayoutError::InvariantViolation(
            "new p1 smaller than required RelFS bytes",
        ));
    }
    let expected_headroom =
        new_p1_bytes
            .checked_sub(plan.used_p1_bytes)
            .ok_or(LayoutError::InvariantViolation(
                "new p1 smaller than used_p1_bytes",
            ))?;
    if plan.p1_headroom_bytes != expected_headroom {
        return Err(LayoutError::InvariantViolation(
            "plan.p1_headroom_bytes mismatch",
        ));
    }
    // Symmetric A/B slots & overflow-checked accounting
    if plan.slot_budget.slot_a_mib != plan.slot_budget.slot_b_mib
        || plan.slot_budget.slot_a_mib < policy.min_slot_mib
        || plan.slot_budget.persist_mib < policy.min_persist_mib
    {
        return Err(LayoutError::InvariantViolation(
            "slot budget violated A/B symmetry or minimums",
        ));
    }
    let accounted = plan
        .slot_budget
        .ext4_overhead_mib
        .checked_add(plan.slot_budget.slot_a_mib)
        .and_then(|v| v.checked_add(plan.slot_budget.slot_b_mib))
        .and_then(|v| v.checked_add(plan.slot_budget.persist_mib))
        .and_then(|v| v.checked_add(plan.slot_budget.unallocated_slack_mib))
        .ok_or(LayoutError::ArithmeticOverflow("slot_budget accounting"))?;
    if accounted != plan.slot_budget.p3_total_mib {
        return Err(LayoutError::InvariantViolation(
            "slot budget accounting mismatch",
        ));
    }
    Ok(())
}

/// Plan and verify a 100% bit-exact factory MBR revert from an installed layout.
pub fn plan_factory_revert(
    factory_backup: &FactoryMbrLayout,
    installed: &InstalledMbrLayout,
) -> Result<RevertPlan, LayoutError> {
    factory_backup.validate()?;
    if installed.disk != factory_backup.disk {
        return Err(LayoutError::InvariantViolation(
            "revert disk geometry mismatch",
        ));
    }
    if installed.p4.is_some() {
        return Err(LayoutError::InvariantViolation(
            "revert detected unexpected p4 on mmcblk0",
        ));
    }
    if installed.p2 != factory_backup.p2 {
        return Err(LayoutError::InvariantViolation(
            "revert detected unexpected p2 drift",
        ));
    }
    validate_part_bounds(&installed.p1, installed.disk.total_sectors)?;
    validate_part_bounds(&installed.p3, installed.disk.total_sectors)?;
    if installed.p1.start_sector != factory_backup.p1.start_sector {
        return Err(LayoutError::InvariantViolation(
            "revert detected unexpected p1 start_sector drift",
        ));
    }
    let orig_p1_end = factory_backup.p1.end_sector()?;
    let new_p1_end = installed.p1.end_sector()?;
    let p3_end = installed.p3.end_sector()?;
    if installed.p3.start_sector < new_p1_end || p3_end > orig_p1_end {
        return Err(LayoutError::InvariantViolation(
            "installed p3 lies outside backed-up factory p1 extent",
        ));
    }

    let restored = FactoryMbrLayout {
        disk: installed.disk,
        p1: factory_backup.p1,
        p2: installed.p2,
        p3: None,
        p4: None,
    };
    if restored != *factory_backup {
        return Err(LayoutError::InvariantViolation(
            "restored MBR does not match factory backup bit-for-bit",
        ));
    }

    Ok(RevertPlan {
        current: *installed,
        restored,
        reclaimed_p3_sectors: installed.p3.sector_count,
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

fn encode_mbr_entry(part: &MbrPartition) -> Result<[u8; MBR_ENTRY_SIZE], LayoutError> {
    let start_lba = u32::try_from(part.start_sector)
        .map_err(|_| LayoutError::ArithmeticOverflow("mbr start_lba u32"))?;
    let count_lba = u32::try_from(part.sector_count)
        .map_err(|_| LayoutError::ArithmeticOverflow("mbr sector_count u32"))?;
    let mut out = [0u8; MBR_ENTRY_SIZE];
    out[0] = if part.bootable { 0x80 } else { 0x00 };
    // LBA-only CHS sentinel bytes (0xFE, 0xFF, 0xFF) per modern Linux/fdisk LBA convention
    out[1] = 0xFE;
    out[2] = 0xFF;
    out[3] = 0xFF;
    out[4] = part.partition_type;
    out[5] = 0xFE;
    out[6] = 0xFF;
    out[7] = 0xFF;
    out[8..12].copy_from_slice(&start_lba.to_le_bytes());
    out[12..16].copy_from_slice(&count_lba.to_le_bytes());
    Ok(out)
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

/// Produce a patched 512-byte MBR sector for `plan` while preserving bytes `0..446`,
/// `p2`'s exact 16-byte raw entry (`462..478`), empty `p4` (`494..510`), and `0x55AA`
/// signature (`510..512`) bit-for-bit.
pub fn patch_mbr_sector(
    factory_sector0: &[u8; 512],
    plan: &InstallPlan,
    policy: &ShrinkPolicy,
) -> Result<[u8; 512], LayoutError> {
    verify_install_invariants(plan, policy)?;
    let parsed = parse_factory_mbr_sector(factory_sector0, plan.factory.disk)?;
    if parsed != plan.factory {
        return Err(LayoutError::InvariantViolation(
            "raw factory MBR does not match plan.factory",
        ));
    }
    let mut out = *factory_sector0;
    let p1_bytes = encode_mbr_entry(&plan.installed.p1)?;
    let p3_bytes = encode_mbr_entry(&plan.installed.p3)?;
    out[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + MBR_ENTRY_SIZE].copy_from_slice(&p1_bytes);
    // p2 (462..478) and p4 (494..510) are deliberately left byte-for-byte untouched!
    out[MBR_TABLE_OFFSET + 2 * MBR_ENTRY_SIZE..MBR_TABLE_OFFSET + 3 * MBR_ENTRY_SIZE]
        .copy_from_slice(&p3_bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regional_na_4a_eu_dynamic_plans_succeed_with_expected_carveouts() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();

        // Confirm exact live bench geometry: p2 first (16..=1,171,967), p1 at tail (1,171,968..=7,684,095)
        assert_eq!(factory.p2.start_sector, 16);
        assert_eq!(factory.p2.end_sector().unwrap(), 1_171_968);
        assert_eq!(factory.p1.start_sector, 1_171_968);
        assert_eq!(factory.p1.end_sector().unwrap(), 7_684_096);

        // NA: ~878 MiB used -> ~316 MiB free cushion on Stock p1 AND ~1,985 MiB (~2.0 GiB) p3!
        let na = plan_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .expect("NA plan must succeed");
        let na_p3_mib = na.installed.p3.size_mib(SECTOR_SIZE).unwrap();
        let na_headroom_mib = na.p1_headroom_bytes / MIB;
        assert!(
            (1950..=2100).contains(&na_p3_mib),
            "NA p3 should be ~2.0 GiB with +256 MiB Stock cushion (got {na_p3_mib})"
        );
        assert!(
            na_headroom_mib >= 300,
            "NA Stock p1 should keep >= 300 MiB free cushion (got {na_headroom_mib})"
        );
        assert_eq!(na.installed.p2, factory.p2);
        assert_eq!(
            na.installed.p1.start_sector,
            HARDWARE_FACTORY_P1_START_SECTOR
        );
        assert_eq!(
            na.installed.p3.end_sector().unwrap(),
            HARDWARE_EMMC_TOTAL_SECTORS
        );
        assert_eq!(na.slot_budget.slot_a_mib, na.slot_budget.slot_b_mib);
        assert!(na.slot_budget.slot_a_mib >= 750);

        // 4A ADR: ~1,978.6 MiB used -> full +256 MiB cushion (~371 MiB free on p1) + ~830 MiB p3
        let adr = plan_install(
            &factory,
            RegionProfile::Adr4a.typical_resources_used_bytes(),
            &policy,
        )
        .expect("4A ADR plan must succeed");
        let adr_p3_mib = adr.installed.p3.size_mib(SECTOR_SIZE).unwrap();
        let adr_headroom_mib = adr.p1_headroom_bytes / MIB;
        assert!(
            (800..=1050).contains(&adr_p3_mib),
            "4A p3 should be ~830 MiB with +256 MiB Stock cushion (got {adr_p3_mib})"
        );
        assert!(
            adr_headroom_mib >= 270,
            "4A Stock p1 should keep generous update cushion (got {adr_headroom_mib})"
        );
        assert_eq!(adr.installed.p2, factory.p2);
        assert_eq!(
            adr.installed.p3.end_sector().unwrap(),
            HARDWARE_EMMC_TOTAL_SECTORS
        );
        assert_eq!(adr.slot_budget.slot_a_mib, adr.slot_budget.slot_b_mib);

        // EU: ~2,437 MiB used -> gracefully clamps cushion down toward +32 MiB floor so p3 stays >= 512 MiB!
        let eu = plan_install(
            &factory,
            RegionProfile::Eu.typical_resources_used_bytes(),
            &policy,
        )
        .expect("EU plan must succeed");
        let eu_p3_mib = eu.installed.p3.size_mib(SECTOR_SIZE).unwrap();
        let eu_headroom_mib = eu.p1_headroom_bytes / MIB;
        assert!(
            (512..=650).contains(&eu_p3_mib),
            "EU p3 must stay >= 512 MiB after graceful cushion clamp (got {eu_p3_mib})"
        );
        assert!(
            eu_headroom_mib >= 170,
            "EU Stock p1 keeps >= 170 MiB free headroom (got {eu_headroom_mib})"
        );
        assert_eq!(eu.installed.p2, factory.p2);
        assert_eq!(
            eu.installed.p3.end_sector().unwrap(),
            HARDWARE_EMMC_TOTAL_SECTORS
        );
        assert_eq!(eu.slot_budget.slot_a_mib, eu.slot_budget.slot_b_mib);
        assert!(eu.slot_budget.slot_a_mib >= policy.min_slot_mib);
        assert!(eu.slot_budget.persist_mib >= policy.min_persist_mib);

        // No artificial upper cap on p3 when p1 usage is low (e.g. 400 MiB used -> > 2.4 GiB p3)
        let small_p1 = plan_install(&factory, 400 * MIB, &policy).expect("low usage plan ok");
        assert!(
            small_p1.installed.p3.size_mib(SECTOR_SIZE).unwrap() >= 2400,
            "p3 must never have an artificial cap"
        );
    }

    #[test]
    fn supports_alternative_p1_before_p2_ordering_and_unaligned_starts() {
        let disk = DiskGeometry::hardware_mmc04g();
        let p1 = MbrPartition {
            index: 1,
            start_sector: 2065, // intentionally unaligned start
            sector_count: 3180 * SECTORS_PER_MIB,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        };
        let p2 = MbrPartition {
            index: 2,
            start_sector: p1.end_sector().unwrap() + 128,
            sector_count: 548 * SECTORS_PER_MIB,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        };
        let factory = FactoryMbrLayout {
            disk,
            p1,
            p2,
            p3: None,
            p4: None,
        };
        let policy = ShrinkPolicy::default();
        let plan = plan_install(
            &factory,
            RegionProfile::Adr4a.typical_resources_used_bytes(),
            &policy,
        )
        .expect("p1-before-p2 geometry must succeed");

        assert_eq!(plan.installed.p2, p2);
        assert_eq!(plan.installed.p1.start_sector, 2065);
        assert_eq!(plan.installed.p3.start_sector % policy.align_sectors, 0);
        assert!(plan.installed.p3.end_sector().unwrap() <= p1.end_sector().unwrap());
        assert!(!plan.installed.p3.overlaps(&p2).unwrap());

        let revert = plan_factory_revert(&factory, &plan.installed).expect("revert must pass");
        assert_eq!(revert.restored, factory);
    }

    #[test]
    fn raw_512b_mbr_patch_preserves_p2_and_bootstrap_bytes_bit_for_bit() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let mut raw_factory = [0u8; 512];
        raw_factory[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        raw_factory[440..444].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        raw_factory[446..462].copy_from_slice(&encode_mbr_entry(&factory.p1).unwrap());
        let mut p2_entry = encode_mbr_entry(&factory.p2).unwrap();
        p2_entry[1..4].copy_from_slice(&[0x00, 0x11, 0x00]);
        raw_factory[462..478].copy_from_slice(&p2_entry);
        raw_factory[510..512].copy_from_slice(&MBR_SIGNATURE);

        let parsed = parse_factory_mbr_sector(&raw_factory, factory.disk).unwrap();
        assert_eq!(parsed, factory);

        let plan = plan_install(
            &parsed,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();
        let patched = patch_mbr_sector(&raw_factory, &plan, &policy).unwrap();

        assert_eq!(&patched[0..446], &raw_factory[0..446]);
        assert_eq!(&patched[462..478], &raw_factory[462..478]);
        assert_eq!(&patched[494..510], &raw_factory[494..510]);
        assert_eq!(&patched[510..512], &MBR_SIGNATURE);

        assert_eq!(
            decode_mbr_entry(&patched[446..462], 1).unwrap(),
            plan.installed.p1
        );
        assert_eq!(
            decode_mbr_entry(&patched[478..494], 3).unwrap(),
            plan.installed.p3
        );
    }

    #[test]
    fn factory_revert_is_bit_identical_for_all_regions() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        for region in [RegionProfile::Na, RegionProfile::Adr4a, RegionProfile::Eu] {
            let plan = plan_install(&factory, region.typical_resources_used_bytes(), &policy)
                .expect("plan must pass");
            let revert = plan_factory_revert(&factory, &plan.installed).expect("revert must pass");
            assert_eq!(revert.restored, factory);
            assert_eq!(revert.reclaimed_p3_sectors, plan.installed.p3.sector_count);
        }
    }

    #[test]
    fn fails_closed_on_overflow_tight_disk_and_non_factory_mbr() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();

        assert!(matches!(
            plan_install(&factory, 0, &policy),
            Err(LayoutError::InvalidUsedBytes(_))
        ));
        assert!(matches!(
            plan_install(&factory, 3200 * MIB, &policy),
            Err(LayoutError::InvalidUsedBytes(_))
        ));
        assert!(matches!(
            plan_install(&factory, 2600 * MIB, &policy),
            Err(LayoutError::InsufficientSpace { .. })
        ));

        let mut already_installed = factory;
        already_installed.p3 = Some(MbrPartition {
            index: 3,
            start_sector: 7_640_000,
            sector_count: 4096,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        });
        assert!(matches!(
            plan_install(&already_installed, 878 * MIB, &policy),
            Err(LayoutError::NonFactoryPartitionsPresent)
        ));
    }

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
        assert!(!is_allowlisted_bootloader_sha256(
            BootloaderPartition::Mtd0Bootstrap,
            "0000000000000000000000000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn invariant_verifier_catches_mutated_p2() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let mut plan = plan_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();
        plan.installed.p2.start_sector += 2048;
        assert!(matches!(
            verify_install_invariants(&plan, &policy),
            Err(LayoutError::InvariantViolation(_))
        ));
        assert!(matches!(
            plan_factory_revert(&factory, &plan.installed),
            Err(LayoutError::InvariantViolation(_))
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
    fn verify_install_invariants_rejects_forged_plans() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let base = plan_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();

        // 1. Forged 0-sector p3 rejected via validate_part_bounds
        let mut zero_p3 = base;
        zero_p3.installed.p3.sector_count = 0;
        assert!(matches!(
            verify_install_invariants(&zero_p3, &policy),
            Err(LayoutError::InvalidFactoryLayout(_))
        ));

        // 2. Forged tampered required_p1_bytes rejected via recomputation
        let mut bad_req = base;
        bad_req.required_p1_bytes = 1;
        assert!(matches!(
            verify_install_invariants(&bad_req, &policy),
            Err(LayoutError::InvariantViolation(_))
        ));

        // 3. Forged slot_budget.p3_total_mib mismatching inst.p3 rejected
        let mut bad_p3_mib = base;
        bad_p3_mib.slot_budget.p3_total_mib += 1;
        bad_p3_mib.slot_budget.unallocated_slack_mib += 1;
        assert!(matches!(
            verify_install_invariants(&bad_p3_mib, &policy),
            Err(LayoutError::InvariantViolation(_))
        ));

        // 4. Forged inst.p3 smaller than policy.min_p3_mib rejected
        let mut tiny_p3 = base;
        tiny_p3.installed.p3.sector_count = 256 * SECTORS_PER_MIB;
        tiny_p3.slot_budget.p3_total_mib = 256;
        assert!(matches!(
            verify_install_invariants(&tiny_p3, &policy),
            Err(LayoutError::InvariantViolation(_))
        ));

        // 5. Forged overflowing slot_budget fields return ArithmeticOverflow (never wrap/panic!)
        let mut ovf_budget = base;
        ovf_budget.slot_budget.slot_a_mib = u64::MAX;
        ovf_budget.slot_budget.slot_b_mib = u64::MAX;
        assert!(matches!(
            verify_install_invariants(&ovf_budget, &policy),
            Err(LayoutError::ArithmeticOverflow("slot_budget accounting"))
        ));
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
                plan_install(&bad_p1, 878 * MIB, &policy),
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
    fn plan_factory_revert_rejects_unexpected_p4_and_zero_sector_p3() {
        let factory = FactoryMbrLayout::hardware_factory();
        let policy = ShrinkPolicy::default();
        let plan = plan_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();

        let mut with_p4 = plan.installed;
        with_p4.p4 = Some(MbrPartition {
            index: 4,
            start_sector: 7_680_000,
            sector_count: 2048,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        });
        assert!(matches!(
            plan_factory_revert(&factory, &with_p4),
            Err(LayoutError::InvariantViolation(_))
        ));

        let mut zero_p3 = plan.installed;
        zero_p3.p3.sector_count = 0;
        assert!(matches!(
            plan_factory_revert(&factory, &zero_p3),
            Err(LayoutError::InvalidFactoryLayout(_))
        ));
    }
}
