// SPDX-License-Identifier: GPL-3.0-or-later
//! Isolated, opt-in, fail-closed Option A2 `/dev/ffx00` dual-slot writer, verifier, and
//! 1-command factory revert engine (Phase 2 Gate 2A, #46).
//!
//! Strictly outside default workspace builds, runtime Linux DTS/Kconfig, and SD-card scripts
//! (AGENTS.md Invariant #1). SPI NOR (`mtd*`), `ocotp`, `nvmem`, `mmcblk*`, and physical-memory
//! devices are unconditionally rejected.
//!
//! Hardware invariants empirically verified from IBC 1.68.21 (`mtd0`/`mtd2`) and `/dev/ffx00`:
//! - Total device geometry: `44,744` sectors x `512` bytes = `22,908,928` bytes (`21.848 MiB`).
//! - Stock 3.0.35 protected range: sectors `1..=7,788` (`7,788` sectors = `3,987,456` bytes) —
//!   **strictly read-only, never written, SHA-256 verified before and after every write!**
//! - Mandatory 2-entry Option A2 `TOOB` in sector 0:
//!   - `type = 0` (kernel `zImage-dtb`): `start_sector = 8,208` (16-sector / 8 KiB aligned),
//!     `end_sector_excl <= 44,680` (`<= 36,472` sectors = `18,673,664` bytes = `17.808 MiB`,
//!     leaving `>= 64` sectors tail headroom to defeat IBC `0x00912af8` `mov r5, #1` +1-page OOB bug!).
//!   - `type = 2` (cmdline): `start_sector = 8,192`, `num_sectors = 1`, NUL-terminated ASCII
//!     (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug!).
//!   - `type = 1` (initrd) & `type = 3` (FDT) are strictly omitted (`type = 1` @ `0x10800000`
//!     overlaps `> 7.97 MiB` payloads; Linux 7 uses embedded initramfs + appended DTB).

#[cfg(target_os = "linux")]
pub mod blkpg;
pub mod cpio;
pub mod fb_progress;
pub mod mzf1;
pub mod path_a;
pub mod pid1_helper;
pub mod preflight;
pub mod scratch;
pub mod sha256;
pub mod stage2_menu;
pub mod tar_stream;

use crate::sha256::{Digest, Sha256};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Sector size of Mazda Connect FlashFX `/dev/ffx00`.
pub const SECTOR_SIZE: usize = 512;
/// Exact total sector count of `/dev/ffx00` (`22,908,928 / 512`).
pub const FFX00_TOTAL_SECTORS: u32 = 44_744;
/// Exact total byte length of `/dev/ffx00`.
pub const FFX00_TOTAL_BYTES: u64 = (FFX00_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);

/// First Stock 3.0.35 protected sector (inclusive).
pub const STOCK_PROTECTED_FIRST_SECTOR: u32 = 1;
/// Last Stock 3.0.35 protected sector (inclusive; covers Stock trio `1..=7,783` + 5-sector tail).
pub const STOCK_PROTECTED_LAST_SECTOR_INCL: u32 = 7_788;
/// Number of protected Stock 3.0.35 sectors (`7,788` sectors = `3,987,456` bytes).
pub const STOCK_PROTECTED_SECTOR_COUNT: u32 =
    STOCK_PROTECTED_LAST_SECTOR_INCL - STOCK_PROTECTED_FIRST_SECTOR + 1;

/// Fixed 1-sector Linux 7 `type=2` NUL-terminated cmdline slot (4 MiB boundary).
pub const LINUX7_CMDLINE_SECTOR: u32 = 8_192;
/// Fixed 16-sector (8 KiB) aligned start sector for Linux 7 `type=0` `zImage-dtb`.
pub const LINUX7_KERNEL_START_SECTOR: u32 = 8_208;
/// Mandatory unused tail headroom before `FFX00_TOTAL_SECTORS` (`44,744`) defeating the IBC
/// `0x00912af8` (`mov r5, #1`) FlashFX bulk-read off-by-one OOB bug across `spp in {1,2,4,8,16}`.
pub const IBC_TAIL_HEADROOM_SECTORS: u32 = 64;
/// Maximum exclusive end sector for the Linux 7 `type=0` payload (`44,680`).
pub const LINUX7_MAX_END_SECTOR_EXCL: u32 = FFX00_TOTAL_SECTORS - IBC_TAIL_HEADROOM_SECTORS;
/// Maximum sector count for the Linux 7 `type=0` payload (`36,472` sectors = `17.808 MiB`).
pub const LINUX7_MAX_KERNEL_SECTORS: u32 = LINUX7_MAX_END_SECTOR_EXCL - LINUX7_KERNEL_START_SECTOR;
/// Maximum byte length for the Linux 7 `type=0` payload (`18,673,664` bytes).
pub const LINUX7_MAX_KERNEL_BYTES: usize = (LINUX7_MAX_KERNEL_SECTORS as usize) * SECTOR_SIZE;
/// Minimum plausible ARM `zImage-dtb` payload size (`4 KiB`).
pub const LINUX7_MIN_KERNEL_BYTES: usize = 4096;

/// Maximum `type=0` kernel size in Phase 2B **Split-TOOB** layout (`0x10800000 - 0x10008000`
/// = `7.96875 MiB`), guaranteeing `type=0` NEVER collides with IBC's hardcoded `type=1` initrd
/// load address at `0x10800000`.
pub const SPLIT_KERNEL_MAX_BYTES: usize = 0x007f_8000;
/// 16-sector (`8 KiB`) alignment for Split-TOOB `type=1` initrd start sector.
pub const SPLIT_INITRD_ALIGN_SECTORS: u32 = 16;
/// Exact number of factory Stock 3.0.35 sectors embedded in `/lib/stock/ffx00-stock.bin`
/// (`0..=7,783` = `7,784` sectors = `3,985,408` bytes: factory sector 0 + Stock kernel/cmdline/initrd).
pub const STOCK_EMBED_SECTOR_COUNT: u32 = 7_784;
/// Exact byte size of embedded Stock 3.0.35 image (`3,985,408` bytes).
pub const STOCK_EMBED_BYTES: usize = (STOCK_EMBED_SECTOR_COUNT as usize) * SECTOR_SIZE;

/// Factory FlashFX unallocated sector fill byte (verified from IBC `0x0091bbe6` `memset(0xfe)`).
pub const FFX_ERASED_FILL_BYTE: u8 = 0xfe;

/// Default 1-sector Linux 7 `type=2` cmdline string (NUL-terminated inside sector `8,192`).
pub const DEFAULT_LINUX7_CMDLINE: &str = "greenlight.direct_ibc=1";

/// IBC `TOOB` sector-0 magic (`"TOOB"` little-endian `u32`).
pub const TOOB_MAGIC: u32 = 0x424f_4f54;
/// Byte offset of entry array inside sector 0.
pub const TOOB_ENTRIES_OFFSET: usize = 0x40;
/// Exact size of each `TOOB` entry in bytes (`0x14 = 20`).
pub const TOOB_ENTRY_SIZE: u32 = 20;
/// Maximum entries that fit inside a 512-byte sector 0 (`(512 - 64) / 20 = 22`).
pub const TOOB_MAX_ENTRIES: usize =
    (SECTOR_SIZE - TOOB_ENTRIES_OFFSET) / (TOOB_ENTRY_SIZE as usize);

pub const TOOB_TYPE_KERNEL: u32 = 0;
pub const TOOB_TYPE_INITRD: u32 = 1;
pub const TOOB_TYPE_CMDLINE: u32 = 2;
pub const TOOB_TYPE_FDT: u32 = 3;

/// ARM32 Linux `zImage` header magic (`0x016f2818` little-endian at offset `0x24`).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = 0x016f_2818u32.to_le_bytes();
/// Flattened Device Tree (FDT) big-endian magic (`0xd00dfeed`).
pub const FDT_MAGIC_BE: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];

/// Supported NAND `sectors_per_page` values checked by the IBC `0x00912af8` simulator.
pub const IBC_SIM_SPP_VALUES: [u32; 5] = [1, 2, 4, 8, 16];

/// Structured errors (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionA2Error {
    ForbiddenTarget(String),
    SafetyInterlock(String),
    InvalidInput(String),
    IbcReadBugRisk(String),
    IntegrityMismatch(String),
    Io(String),
}

impl fmt::Display for OptionA2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenTarget(s) => write!(f, "FORBIDDEN TARGET (Zero-Brick Lock): {s}"),
            Self::SafetyInterlock(s) => write!(f, "SAFETY INTERLOCK REFUSED: {s}"),
            Self::InvalidInput(s) => write!(f, "invalid input: {s}"),
            Self::IbcReadBugRisk(s) => write!(f, "IBC 0x00912af8 read-bug hazard: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "integrity verification failed: {s}"),
            Self::Io(s) => write!(f, "I/O error: {s}"),
        }
    }
}

impl std::error::Error for OptionA2Error {}

/// One parsed 20-byte `TOOB` table entry from sector 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToobEntry {
    pub kind: u32,
    pub entry_size: u32,
    pub payload_bytes: u32,
    pub start_sector: u32,
    pub num_sectors: u32,
}

impl ToobEntry {
    pub fn end_sector_excl(&self) -> Option<u32> {
        self.start_sector.checked_add(self.num_sectors)
    }
}

/// Parsed sector-0 `TOOB` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToobTable {
    pub entries: Vec<ToobEntry>,
}

/// Explicit operator safety confirmation required for any mutating operation.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteSafetyAuth {
    /// Permit writing to a regular file (offline mock image tests).
    pub allow_regular_file: bool,
    /// Required for writing to a non-regular target (live block device `/dev/ffx00`).
    pub human_signoff_and_backup: bool,
    /// Must equal `FFX00_TOTAL_BYTES` (`22,908,928`) for any live block-device write.
    pub confirmed_device_size: Option<u64>,
}

/// Options for [`install_option_a2`].
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub cmdline: String,
    pub expected_stock_sha256: Option<Digest>,
    pub expected_zimage_sha256: Option<Digest>,
    pub allow_upgrade_from_option_a2: bool,
    pub stage_a_only: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            cmdline: DEFAULT_LINUX7_CMDLINE.to_string(),
            expected_stock_sha256: None,
            expected_zimage_sha256: None,
            allow_upgrade_from_option_a2: false,
            stage_a_only: false,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`inspect_target`].
#[derive(Debug, Clone)]
pub struct InspectReport {
    pub size_bytes: u64,
    pub total_sectors: u32,
    pub is_block_device: bool,
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub toob: Option<ToobTable>,
    pub toob_error: Option<String>,
    pub tail_is_erased_fe: bool,
    pub ibc_sim_all_ok: bool,
}

/// Summary returned by [`install_option_a2`].
#[derive(Debug, Clone)]
pub struct InstallReport {
    pub dry_run: bool,
    pub stage_a_only: bool,
    pub sector0_flipped: bool,
    pub zimage_bytes: usize,
    pub zimage_sectors: u32,
    pub tail_margin_sectors: u32,
    pub zimage_sha256: Digest,
    pub cmdline_sector_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub old_sector0_sha256: Digest,
    pub new_sector0_sha256: Digest,
}

/// Options for Phase 2B [`install_split_toob`] (`type=0` kernel @ `8,208` + `type=1`
/// concatenated `RD_ZSTD` initramfs `||` user's own `3.80 MiB` Stock `0..=7,783` CPIO @ next
/// 16-sector boundary + `type=2` cmdline @ `8,192`, all `<= 44,680` IBC safe cap!).
#[derive(Debug, Clone)]
pub struct SplitInstallOptions {
    pub cmdline: String,
    pub expected_stock_sha256: Option<Digest>,
    pub expected_kernel_sha256: Option<Digest>,
    pub expected_initramfs_sha256: Option<Digest>,
    /// Embed the user's own `/dev/ffx00` sectors `0..=7,783` (`3,985,408 B`) as a 4-byte-aligned
    /// `newc` CPIO trailer at `/lib/stock/ffx00-stock.bin` (default `true`).
    pub embed_stock_cpio: bool,
    /// Optional path (e.g. on USB Key) where a verified copy of the user's own `3,985,408 B`
    /// Stock `0..=7,783` image is written BEFORE any `/dev/ffx00` write (Layer 4 armor!).
    pub backup_stock_out: Option<std::path::PathBuf>,
    /// Optional `/dev/mmcblk0boot1` (or offline mock image) path where the immutable mirrored
    /// A/B `MZF1` factory Sector-0 anchor (`0x00400` / `0x00C00`) is written once on fresh
    /// install and preserved untouched across OS-to-OS overwrites.
    pub boot1_path: Option<std::path::PathBuf>,
    /// Require clean-canvas `0xfe` tail (`7,789..44,743`) on fresh install (default `true`).
    pub require_clean_canvas: bool,
    pub allow_upgrade_from_option_a2: bool,
    pub stage_a_only: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for SplitInstallOptions {
    fn default() -> Self {
        Self {
            cmdline: DEFAULT_LINUX7_CMDLINE.to_string(),
            expected_stock_sha256: None,
            expected_kernel_sha256: None,
            expected_initramfs_sha256: None,
            embed_stock_cpio: true,
            backup_stock_out: None,
            boot1_path: None,
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: false,
            stage_a_only: false,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`install_split_toob`].
#[derive(Debug, Clone)]
pub struct SplitInstallReport {
    pub dry_run: bool,
    pub stage_a_only: bool,
    pub sector0_flipped: bool,
    pub stage0_reverted_stock: bool,
    pub kernel_bytes: usize,
    pub kernel_sectors: u32,
    pub initrd_start_sector: u32,
    pub initrd_bytes: usize,
    pub initrd_sectors: u32,
    pub embedded_stock_cpio: bool,
    pub tail_margin_sectors: u32,
    pub kernel_sha256: Digest,
    pub base_initramfs_sha256: Digest,
    pub initrd_total_sha256: Digest,
    pub cmdline_sector_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub old_sector0_sha256: Digest,
    pub new_sector0_sha256: Digest,
    pub mzf1_outcome: Option<mzf1::Mzf1AnchorOutcome>,
}

/// Summary returned by [`verify_split_toob`].
#[derive(Debug, Clone)]
pub struct SplitVerifyReport {
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub kernel_sha256: Digest,
    pub base_initramfs_sha256: Digest,
    pub initrd_total_sha256: Digest,
    pub embedded_stock_verified: bool,
    pub cmdline: String,
    pub kernel_bytes: usize,
    pub kernel_sectors: u32,
    pub initrd_start_sector: u32,
    pub initrd_bytes: usize,
    pub initrd_sectors: u32,
    pub tail_margin_sectors: u32,
}

/// Summary returned by [`verify_option_a2`].
#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub zimage_sha256: Digest,
    pub cmdline: String,
    pub zimage_bytes: usize,
    pub zimage_start_sector: u32,
    pub zimage_sectors: u32,
    pub tail_margin_sectors: u32,
}

/// Options for [`revert_to_factory`].
#[derive(Debug, Clone)]
pub struct RevertOptions {
    pub expected_stock_sha256: Option<Digest>,
    /// After sector 0 is restored and verified, refill sectors `8,192..44,680` with `0xfe`.
    pub restore_erased_fill: bool,
    /// Optional `/dev/mmcblk0boot1` (or offline mock image) path to scrub back to factory fill
    /// AFTER `/dev/ffx00` is 100% restored and verified.
    pub boot1_path: Option<std::path::PathBuf>,
    /// Scrub `boot1_path` back to its factory fill byte (`MZF1.boot1_factory_fill`, else `0x00`)
    /// after `/dev/ffx00` revert succeeds, achieving 0-byte-diff across every flash chip.
    pub scrub_boot1: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for RevertOptions {
    fn default() -> Self {
        Self {
            expected_stock_sha256: None,
            restore_erased_fill: false,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`revert_to_factory`].
#[derive(Debug, Clone)]
pub struct RevertReport {
    pub dry_run: bool,
    pub restored_erased_fill: bool,
    pub factory_sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub full_image_sha256: Digest,
    pub boot1_scrub: Option<mzf1::Boot1ScrubReport>,
}

/// Unconditionally refuse any path targeting forbidden flash/eFuse/eMMC/physical-memory devices
/// (`mtd*`, `ocotp`, `nvmem`, `mmcblk*`, `spidev*`, `mem`, `kmem`, `port`).
pub fn validate_target_path(path: &Path) -> Result<(), OptionA2Error> {
    let raw = path.to_string_lossy();
    let lower_full = raw.to_ascii_lowercase();
    for forbidden_substr in ["ocotp", "nvmem", "mtdblock", "spidev", "mmcblk"] {
        if lower_full.contains(forbidden_substr) {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing forbidden path containing `{forbidden_substr}`: {}",
                path.display()
            )));
        }
    }

    let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "target path has no valid file name: {}",
            path.display()
        )));
    };
    let lower_base = base.to_ascii_lowercase();
    if lower_base.starts_with("mtd")
        || matches!(lower_base.as_str(), "mem" | "kmem" | "port" | "full")
        || lower_base.starts_with("nvme")
        || (lower_full.starts_with("/dev/")
            && (lower_base.starts_with("sd")
                || lower_base.starts_with("hd")
                || lower_base.starts_with("disk")
                || lower_base.starts_with("rdisk")))
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing forbidden device target `{base}`: {}",
            path.display()
        )));
    }

    Ok(())
}

/// Instruction-exact simulation of IBC 1.68.21's FlashFX sector reader (`0x009129fc..0x00912bec`
/// and Thumb bounds check `0x009192e8`), including the `0x00912af8` (`mov r5, #1`) bulk-loop
/// off-by-one bug (`page_count = floor(rem / spp) + 1`) across `spp in {1, 2, 4, 8, 16}`!
///
/// Returns `Ok(())` iff EVERY page geometry copies 100% of `[start_sector .. start_sector + num_sectors)`
/// without hitting `start_page + page_count > total_pages`!
pub fn simulate_ibc_ffx_read_ok(
    start_sector: u32,
    num_sectors: u32,
    total_sectors: u32,
) -> Result<(), OptionA2Error> {
    if start_sector == 0 || num_sectors == 0 {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "invalid sector range start={start_sector} count={num_sectors}"
        )));
    }
    let end_excl = start_sector
        .checked_add(num_sectors)
        .ok_or_else(|| OptionA2Error::IbcReadBugRisk("sector range overflow".to_string()))?;
    if end_excl > total_sectors {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "sector range [{start_sector}..{end_excl}) exceeds device sectors ({total_sectors})"
        )));
    }

    for spp in IBC_SIM_SPP_VALUES {
        let total_pages = total_sectors / spp;
        let mut cur = start_sector;
        let mut rem = num_sectors;

        // 1. Head partial page if start_sector is not page-aligned
        let head_off = cur % spp;
        if head_off != 0 {
            let head_page = cur / spp;
            if head_page >= total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "head partial OOB for spp={spp}: page {head_page} >= total_pages {total_pages}"
                )));
            }
            let take = (spp - head_off).min(rem);
            cur += take;
            rem -= take;
        }

        // 2. Bulk multi-page loop (0x00912af8: initializes r5=1 -> page_count = (rem / spp) + 1!)
        if rem >= spp {
            let start_page = cur / spp;
            let full_pages = rem / spp;
            let buggy_page_count = full_pages + 1; // exact 0x00912af8 `mov r5, #1` behavior!
            if start_page.saturating_add(buggy_page_count) > total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "IBC 0x00912af8 bulk-read OOB for spp={spp}: start_page({start_page}) + (full_pages({full_pages}) + 1) > total_pages({total_pages}) [sectors {start_sector}..{end_excl}]"
                )));
            }
            cur += full_pages * spp;
            rem -= full_pages * spp;
        }

        // 3. Tail partial page if remaining sectors > 0
        if rem > 0 {
            let tail_page = cur / spp;
            if tail_page >= total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "tail partial OOB for spp={spp}: page {tail_page} >= total_pages {total_pages}"
                )));
            }
        }
    }

    Ok(())
}

/// Parse and structurally validate a 512-byte sector-0 `"TOOB"` block.
pub fn parse_toob_sector(sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    if sector0.len() != SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "sector 0 must be exactly {SECTOR_SIZE} bytes, got {}",
            sector0.len()
        )));
    }
    let magic = u32::from_le_bytes(sector0[0..4].try_into().unwrap());
    if magic != TOOB_MAGIC {
        return Err(OptionA2Error::InvalidInput(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes(sector0[4..8].try_into().unwrap()) as usize;
    if count == 0 || count > TOOB_MAX_ENTRIES {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid TOOB count {count} (must be 1..={TOOB_MAX_ENTRIES})"
        )));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = TOOB_ENTRIES_OFFSET + i * (TOOB_ENTRY_SIZE as usize);
        let entry = ToobEntry {
            kind: u32::from_le_bytes(sector0[off..off + 4].try_into().unwrap()),
            entry_size: u32::from_le_bytes(sector0[off + 4..off + 8].try_into().unwrap()),
            payload_bytes: u32::from_le_bytes(sector0[off + 8..off + 12].try_into().unwrap()),
            start_sector: u32::from_le_bytes(sector0[off + 12..off + 16].try_into().unwrap()),
            num_sectors: u32::from_le_bytes(sector0[off + 16..off + 20].try_into().unwrap()),
        };
        if entry.entry_size != TOOB_ENTRY_SIZE {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] has invalid entry_size {} (expected {TOOB_ENTRY_SIZE})",
                entry.entry_size
            )));
        }
        let end = entry.end_sector_excl().ok_or_else(|| {
            OptionA2Error::InvalidInput(format!("TOOB entry[{i}] sector overflow"))
        })?;
        if entry.start_sector == 0 || entry.num_sectors == 0 || end > FFX00_TOTAL_SECTORS {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] range [{}..{end}) outside 1..{FFX00_TOTAL_SECTORS}",
                entry.start_sector
            )));
        }
        let capacity = (entry.num_sectors as u64) * (SECTOR_SIZE as u64);
        if entry.payload_bytes == 0 || (entry.payload_bytes as u64) > capacity {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] payload_bytes {} outside [1, {capacity}]",
                entry.payload_bytes
            )));
        }
        entries.push(entry);
    }
    Ok(ToobTable { entries })
}

/// Validate that a 512-byte factory sector-0 backup is a legitimate Stock 3.0.35 `TOOB` whose
/// entries all reside strictly inside the protected Stock region `1..=7,788`.
pub fn validate_factory_sector0(factory_sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    let table = parse_toob_sector(factory_sector0)?;
    let mut has_kernel = false;
    for (idx, e) in table.entries.iter().enumerate() {
        let end = e.end_sector_excl().unwrap();
        if e.start_sector < STOCK_PROTECTED_FIRST_SECTOR
            || end > STOCK_PROTECTED_LAST_SECTOR_INCL + 1
        {
            return Err(OptionA2Error::InvalidInput(format!(
                "factory sector0 entry[{idx}] range [{}..{end}) escapes protected Stock window 1..={STOCK_PROTECTED_LAST_SECTOR_INCL}",
                e.start_sector
            )));
        }
        if e.kind == TOOB_TYPE_KERNEL {
            has_kernel = true;
        }
    }
    if !has_kernel {
        return Err(OptionA2Error::InvalidInput(
            "factory sector0 missing type=0 kernel entry".to_string(),
        ));
    }
    Ok(table)
}

/// Validate that `zimage_dtb` is a valid ARM32 `zImage` with an appended FDT (`CONFIG_ARM_APPENDED_DTB=y`)
/// that fits within the safe Option A2 ceiling (`<= 17.808 MiB`, leaving `>= 64` tail sectors!).
pub fn validate_zimage_dtb(zimage_dtb: &[u8]) -> Result<u32, OptionA2Error> {
    if zimage_dtb.len() < LINUX7_MIN_KERNEL_BYTES || zimage_dtb.len() > LINUX7_MAX_KERNEL_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "Linux 7 zImage-dtb size {} bytes outside safe Option A2 window [{LINUX7_MIN_KERNEL_BYTES}, {LINUX7_MAX_KERNEL_BYTES}] (17.808 MiB cap for IBC 0x00912af8 headroom)",
            zimage_dtb.len()
        )));
    }
    if zimage_dtb[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(OptionA2Error::InvalidInput(
            "zImage-dtb missing ARM zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }
    let z_start = u32::from_le_bytes(zimage_dtb[0x28..0x2c].try_into().unwrap()) as usize;
    let z_end = u32::from_le_bytes(zimage_dtb[0x2c..0x30].try_into().unwrap()) as usize;
    if z_end <= z_start {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid zImage _start/_end header: start=0x{z_start:x} end=0x{z_end:x}"
        )));
    }
    let z_body_len = z_end - z_start;
    if z_body_len + 40 > zimage_dtb.len() {
        return Err(OptionA2Error::InvalidInput(format!(
            "zImage-dtb appears to lack an appended DTB (zImage body {z_body_len} bytes vs total {} bytes; Option A2 omits type=3 FDT and requires CONFIG_ARM_APPENDED_DTB=y)",
            zimage_dtb.len()
        )));
    }
    if zimage_dtb[z_body_len..z_body_len + 4] != FDT_MAGIC_BE {
        return Err(OptionA2Error::InvalidInput(format!(
            "missing appended FDT magic 0xd00dfeed at zImage end offset 0x{z_body_len:x}"
        )));
    }
    let fdt_totalsize = u32::from_be_bytes(
        zimage_dtb[z_body_len + 4..z_body_len + 8]
            .try_into()
            .unwrap(),
    ) as usize;
    if fdt_totalsize < 40
        || z_body_len
            .checked_add(fdt_totalsize)
            .is_none_or(|e| e > zimage_dtb.len())
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "corrupt appended FDT totalsize {fdt_totalsize} at offset 0x{z_body_len:x} (file len {})",
            zimage_dtb.len()
        )));
    }

    let num_sectors = zimage_dtb.len().div_ceil(SECTOR_SIZE) as u32;
    if num_sectors > LINUX7_MAX_KERNEL_SECTORS {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "payload requires {num_sectors} sectors (> max {LINUX7_MAX_KERNEL_SECTORS})"
        )));
    }
    simulate_ibc_ffx_read_ok(LINUX7_KERNEL_START_SECTOR, num_sectors, FFX00_TOTAL_SECTORS)?;
    Ok(num_sectors)
}

/// Build the 512-byte NUL-terminated Linux 7 `type=2` cmdline sector (`sector 8,192`).
pub fn build_cmdline_sector(cmdline: &str) -> Result<([u8; SECTOR_SIZE], u32), OptionA2Error> {
    if cmdline.is_empty() || cmdline.len() >= SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "type=2 cmdline must be 1..={} bytes (got {}) to prevent IBC strlen(NULL) bug",
            SECTOR_SIZE - 1,
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(OptionA2Error::InvalidInput(
            "type=2 cmdline must contain only printable ASCII without interior NUL".to_string(),
        ));
    }
    let mut sec = [0u8; SECTOR_SIZE];
    sec[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
    // Trailing bytes including NUL terminator are already 0.
    let payload_bytes = (cmdline.len() + 1) as u32;
    Ok((sec, payload_bytes))
}

/// Build and IBC-simulate the fail-closed 2-entry Option A2 sector-0 `TOOB`:
/// - `entry[0]`: `type=0` (Linux 7 `zImage-dtb` @ sector `8,208`, 16-sector aligned, end `<= 44,680`)
/// - `entry[1]`: `type=2` (1-sector NUL cmdline @ sector `8,192`)
/// - `type=1` and `type=3` strictly omitted; all unused bytes zeroed!
pub fn build_option_a2_toob_sector(
    zimage_bytes: u32,
    zimage_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    if zimage_bytes == 0 || zimage_sectors == 0 || zimage_sectors > LINUX7_MAX_KERNEL_SECTORS {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 kernel geometry bytes={zimage_bytes} sectors={zimage_sectors}"
        )));
    }
    if cmdline_payload_bytes == 0 || cmdline_payload_bytes as usize > SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 cmdline payload_bytes={cmdline_payload_bytes}"
        )));
    }
    // Verify BOTH entries pass the exact IBC 0x00912af8 simulator across spp in {1,2,4,8,16}!
    simulate_ibc_ffx_read_ok(
        LINUX7_KERNEL_START_SECTOR,
        zimage_sectors,
        FFX00_TOTAL_SECTORS,
    )?;
    simulate_ibc_ffx_read_ok(LINUX7_CMDLINE_SECTOR, 1, FFX00_TOTAL_SECTORS)?;

    let mut sec0 = [0u8; SECTOR_SIZE];
    sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    sec0[4..8].copy_from_slice(&2u32.to_le_bytes()); // count = 2

    let write_entry = |buf: &mut [u8; SECTOR_SIZE], idx: usize, e: ToobEntry| {
        let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
        buf[off..off + 4].copy_from_slice(&e.kind.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&e.entry_size.to_le_bytes());
        buf[off + 8..off + 12].copy_from_slice(&e.payload_bytes.to_le_bytes());
        buf[off + 12..off + 16].copy_from_slice(&e.start_sector.to_le_bytes());
        buf[off + 16..off + 20].copy_from_slice(&e.num_sectors.to_le_bytes());
    };

    write_entry(
        &mut sec0,
        0,
        ToobEntry {
            kind: TOOB_TYPE_KERNEL,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: zimage_bytes,
            start_sector: LINUX7_KERNEL_START_SECTOR,
            num_sectors: zimage_sectors,
        },
    );
    write_entry(
        &mut sec0,
        1,
        ToobEntry {
            kind: TOOB_TYPE_CMDLINE,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: cmdline_payload_bytes,
            start_sector: LINUX7_CMDLINE_SECTOR,
            num_sectors: 1,
        },
    );

    // Self-check parsed structure before returning
    let parsed = parse_toob_sector(&sec0)?;
    if parsed.entries.len() != 2 {
        return Err(OptionA2Error::IntegrityMismatch(
            "constructed Option A2 TOOB failed round-trip entry count check".to_string(),
        ));
    }
    Ok(sec0)
}

/// Round `val` up to the next multiple of `align` (must be power of two).
pub const fn align_up_u32(val: u32, align: u32) -> Option<u32> {
    let rem = val % align;
    if rem == 0 {
        Some(val)
    } else {
        val.checked_add(align - rem)
    }
}

/// Build and IBC-simulate the fail-closed **3-entry Phase 2B Split-TOOB** sector-0 header:
/// - `entry[0]`: `type=0` (Linux 7 kernel-only `zImage-dtb` @ `8,208`, `<= 7.96875 MiB` so it
///   NEVER collides with IBC's `0x10800000` `type=1` initrd load address!)
/// - `entry[1]`: `type=2` (1-sector NUL cmdline @ `8,192`, defeats IBC `strlen(NULL)` bug!)
/// - `entry[2]`: `type=1` (concatenated `RD_ZSTD` initramfs `||` user's `3.80 MiB` Stock CPIO @
///   16-sector aligned `initrd_start_sector`, end `<= 44,680`!)
/// - `type=3` (FDT) strictly omitted; entry order `[0, 2, 1]` matches Mazda factory Stock `TOOB`!
pub fn build_split_toob_sector(
    kernel_bytes: u32,
    kernel_sectors: u32,
    initrd_start_sector: u32,
    initrd_bytes: u32,
    initrd_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    if kernel_bytes == 0
        || (kernel_bytes as usize) > SPLIT_KERNEL_MAX_BYTES
        || kernel_sectors == 0
        || (kernel_bytes as u64) > (kernel_sectors as u64) * (SECTOR_SIZE as u64)
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Split-TOOB kernel geometry bytes={kernel_bytes} (max {SPLIT_KERNEL_MAX_BYTES}) sectors={kernel_sectors}"
        )));
    }
    let kernel_end_excl = LINUX7_KERNEL_START_SECTOR
        .checked_add(kernel_sectors)
        .ok_or_else(|| OptionA2Error::InvalidInput("kernel end sector overflow".to_string()))?;
    if initrd_start_sector < kernel_end_excl
        || !initrd_start_sector.is_multiple_of(SPLIT_INITRD_ALIGN_SECTORS)
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "Split-TOOB initrd_start_sector {initrd_start_sector} must be {SPLIT_INITRD_ALIGN_SECTORS}-sector aligned and >= kernel_end {kernel_end_excl}"
        )));
    }
    if initrd_bytes == 0
        || initrd_sectors == 0
        || (initrd_bytes as u64) > (initrd_sectors as u64) * (SECTOR_SIZE as u64)
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Split-TOOB initrd geometry bytes={initrd_bytes} sectors={initrd_sectors}"
        )));
    }
    let initrd_end_excl = initrd_start_sector
        .checked_add(initrd_sectors)
        .ok_or_else(|| OptionA2Error::InvalidInput("initrd end sector overflow".to_string()))?;
    if initrd_end_excl > LINUX7_MAX_END_SECTOR_EXCL {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "Split-TOOB initrd end_excl {initrd_end_excl} exceeds safe IBC cap {LINUX7_MAX_END_SECTOR_EXCL} (leaves < {IBC_TAIL_HEADROOM_SECTORS} tail sectors)"
        )));
    }
    if cmdline_payload_bytes == 0 || cmdline_payload_bytes as usize > SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Split-TOOB cmdline payload_bytes={cmdline_payload_bytes}"
        )));
    }

    // Verify ALL THREE entries pass the exact IBC 0x00912af8 simulator across spp in {1,2,4,8,16}!
    simulate_ibc_ffx_read_ok(
        LINUX7_KERNEL_START_SECTOR,
        kernel_sectors,
        FFX00_TOTAL_SECTORS,
    )?;
    simulate_ibc_ffx_read_ok(LINUX7_CMDLINE_SECTOR, 1, FFX00_TOTAL_SECTORS)?;
    simulate_ibc_ffx_read_ok(initrd_start_sector, initrd_sectors, FFX00_TOTAL_SECTORS)?;

    let mut sec0 = [0u8; SECTOR_SIZE];
    sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    sec0[4..8].copy_from_slice(&3u32.to_le_bytes()); // count = 3

    let write_entry = |buf: &mut [u8; SECTOR_SIZE], idx: usize, e: ToobEntry| {
        let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
        buf[off..off + 4].copy_from_slice(&e.kind.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&e.entry_size.to_le_bytes());
        buf[off + 8..off + 12].copy_from_slice(&e.payload_bytes.to_le_bytes());
        buf[off + 12..off + 16].copy_from_slice(&e.start_sector.to_le_bytes());
        buf[off + 16..off + 20].copy_from_slice(&e.num_sectors.to_le_bytes());
    };

    write_entry(
        &mut sec0,
        0,
        ToobEntry {
            kind: TOOB_TYPE_KERNEL,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: kernel_bytes,
            start_sector: LINUX7_KERNEL_START_SECTOR,
            num_sectors: kernel_sectors,
        },
    );
    write_entry(
        &mut sec0,
        1,
        ToobEntry {
            kind: TOOB_TYPE_CMDLINE,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: cmdline_payload_bytes,
            start_sector: LINUX7_CMDLINE_SECTOR,
            num_sectors: 1,
        },
    );
    write_entry(
        &mut sec0,
        2,
        ToobEntry {
            kind: TOOB_TYPE_INITRD,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: initrd_bytes,
            start_sector: initrd_start_sector,
            num_sectors: initrd_sectors,
        },
    );

    let parsed = parse_toob_sector(&sec0)?;
    if parsed.entries.len() != 3 {
        return Err(OptionA2Error::IntegrityMismatch(
            "constructed Split-TOOB failed round-trip entry count check".to_string(),
        ));
    }
    Ok(sec0)
}

/// Return `true` iff `sector0` matches an existing valid Option A2 `TOOB` (either Phase 2A
/// 2-entry Single-TOOB or Phase 2B 3-entry Split-TOOB) located strictly inside the safe
/// Linux 7 window (`8,192` cmdline + `8,208..=44,679` kernel/initrd).
pub fn is_valid_option_a2_toob(sector0: &[u8]) -> bool {
    let Ok(table) = parse_toob_sector(sector0) else {
        return false;
    };
    let k = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL);
    let c = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);
    let i = table.entries.iter().find(|e| e.kind == TOOB_TYPE_INITRD);
    match (table.entries.len(), k, c, i) {
        (2, Some(k), Some(c), None) => {
            k.start_sector == LINUX7_KERNEL_START_SECTOR
                && k.num_sectors <= LINUX7_MAX_KERNEL_SECTORS
                && c.start_sector == LINUX7_CMDLINE_SECTOR
                && c.num_sectors == 1
        }
        (3, Some(k), Some(c), Some(i)) => {
            let Some(k_end) = k.end_sector_excl() else {
                return false;
            };
            let Some(i_end) = i.end_sector_excl() else {
                return false;
            };
            k.start_sector == LINUX7_KERNEL_START_SECTOR
                && (k.payload_bytes as usize) <= SPLIT_KERNEL_MAX_BYTES
                && c.start_sector == LINUX7_CMDLINE_SECTOR
                && c.num_sectors == 1
                && i.start_sector >= k_end
                && i.start_sector.is_multiple_of(SPLIT_INITRD_ALIGN_SECTORS)
                && i_end <= LINUX7_MAX_END_SECTOR_EXCL
        }
        _ => false,
    }
}

pub(crate) const fn os_o_nofollow() -> i32 {
    OS_O_NOFOLLOW
}

pub(crate) const fn os_o_cloexec() -> i32 {
    OS_O_CLOEXEC
}

// ── OS-verified O_NOFOLLOW / O_CLOEXEC / BLKFLSBUF helpers (zero external deps) ──

// Verified in Linux 7.3.7 UAPI:
// - arch/arm/include/uapi/asm/fcntl.h:6    -> O_NOFOLLOW = 0100000 (1 << 15)
// - arch/arm64/include/uapi/asm/fcntl.h:24 -> O_NOFOLLOW = 0100000 (1 << 15)
// - include/uapi/asm-generic/fcntl.h       -> O_NOFOLLOW = 0400000 (1 << 17) (x86/x86_64/riscv64)
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_NOFOLLOW: i32 = 1 << 15;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_NOFOLLOW: i32 = 1 << 17;
#[cfg(target_os = "macos")]
const OS_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
const OS_O_CLOEXEC: i32 = 1 << 19;
#[cfg(target_os = "macos")]
const OS_O_CLOEXEC: i32 = 0x0100_0000;

#[cfg(target_os = "linux")]
const BLKFLSBUF: usize = 0x1261; // _IO(0x12, 97) verified linux-7.3.7 include/uapi/linux/fs.h

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn ioctl(fd: i32, request: usize, ...) -> i32;
}

struct OpenedTarget {
    file: File,
    size_bytes: u64,
    is_block_device: bool,
}

fn open_target(
    path: &Path,
    writable: bool,
    auth: Option<WriteSafetyAuth>,
) -> Result<OpenedTarget, OptionA2Error> {
    validate_target_path(path)?;

    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym_meta.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink target: {}",
            path.display()
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(writable)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC);
    let mut file = opts
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;

    let fd_meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if fd_meta.dev() != sym_meta.dev() || fd_meta.ino() != sym_meta.ino() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "TOCTOU target identity changed between lstat and open: {}",
            path.display()
        )));
    }

    let ft = fd_meta.file_type();
    let is_block_device = ft.is_block_device();
    let is_regular_file = ft.is_file();
    if !is_block_device && !is_regular_file {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block/non-regular target (char/FIFO/socket/dir forbidden): {}",
            path.display()
        )));
    }

    // Use lseek(SEEK_END) so both Linux block devices (/dev/ffx00 where st_size == 0) and
    // regular mock files return their true byte size!
    let size_bytes = file
        .seek(SeekFrom::End(0))
        .map_err(|e| OptionA2Error::Io(format!("seek(END) {}: {e}", path.display())))?;
    if size_bytes != FFX00_TOTAL_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "target {} size is {size_bytes} bytes (expected exact /dev/ffx00 geometry {FFX00_TOTAL_BYTES} bytes / {FFX00_TOTAL_SECTORS} sectors)",
            path.display()
        )));
    }

    if writable {
        let auth = auth.unwrap_or_default();
        if is_block_device {
            if !auth.human_signoff_and_backup {
                return Err(OptionA2Error::SafetyInterlock(
                    "live block-device write requires explicit `--i-have-human-signoff-and-backup`"
                        .to_string(),
                ));
            }
            if auth.confirmed_device_size != Some(FFX00_TOTAL_BYTES) {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "live block-device write requires `--confirm-device-size {FFX00_TOTAL_BYTES}`"
                )));
            }
        } else if !auth.allow_regular_file {
            return Err(OptionA2Error::SafetyInterlock(
                "writing to a regular file requires explicit `--allow-regular-file` (offline mock mode)"
                    .to_string(),
            ));
        }
    }

    Ok(OpenedTarget {
        file,
        size_bytes,
        is_block_device,
    })
}

fn flush_and_drop_cache(target: &OpenedTarget) -> Result<(), OptionA2Error> {
    target
        .file
        .sync_all()
        .map_err(|e| OptionA2Error::Io(format!("fsync target failed: {e}")))?;
    #[cfg(target_os = "linux")]
    if target.is_block_device {
        use std::os::fd::AsRawFd;
        let rc = unsafe { ioctl(target.file.as_raw_fd(), BLKFLSBUF) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(OptionA2Error::Io(format!(
                "ioctl(BLKFLSBUF) on block device failed: {err}"
            )));
        }
    }
    Ok(())
}

fn read_exact_at_offset(
    file: &File,
    mut buf: &mut [u8],
    mut off: u64,
) -> Result<(), OptionA2Error> {
    while !buf.is_empty() {
        let n = file
            .read_at(buf, off)
            .map_err(|e| OptionA2Error::Io(format!("pread at offset {off}: {e}")))?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "unexpected EOF during pread at offset {off}"
            )));
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn write_all_at_offset(file: &File, mut buf: &[u8], mut off: u64) -> Result<(), OptionA2Error> {
    while !buf.is_empty() {
        let n = file
            .write_at(buf, off)
            .map_err(|e| OptionA2Error::Io(format!("pwrite at offset {off}: {e}")))?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "zero-byte pwrite at offset {off}"
            )));
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn hash_range(file: &File, start_byte: u64, byte_len: u64) -> Result<Digest, OptionA2Error> {
    let mut hasher = Sha256::new();
    // Heap-allocated: Stock Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB stack), so
    // inlining multiple 64 KiB stack buffers into `inspect_target`/`revert_to_factory` SIGSEGVs.
    let mut buf = vec![0u8; 65_536];
    let mut remaining = byte_len;
    let mut off = start_byte;
    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        read_exact_at_offset(file, &mut buf[..chunk], off)?;
        hasher.update(&buf[..chunk]);
        off += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(hasher.finalize())
}

fn hash_stock_protected(file: &File) -> Result<Digest, OptionA2Error> {
    hash_range(
        file,
        (STOCK_PROTECTED_FIRST_SECTOR as u64) * (SECTOR_SIZE as u64),
        (STOCK_PROTECTED_SECTOR_COUNT as u64) * (SECTOR_SIZE as u64),
    )
}

fn check_range_is_all_byte(
    file: &File,
    start_byte: u64,
    byte_len: u64,
    expected: u8,
) -> Result<bool, OptionA2Error> {
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 65_536];
    let mut remaining = byte_len;
    let mut off = start_byte;
    while remaining > 0 {
        let chunk = (remaining as usize).min(buf.len());
        read_exact_at_offset(file, &mut buf[..chunk], off)?;
        if buf[..chunk].iter().any(|&b| b != expected) {
            return Ok(false);
        }
        off += chunk as u64;
        remaining -= chunk as u64;
    }
    Ok(true)
}

/// Read a regular input file safely (rejects symlinks and oversized files).
pub fn read_bounded_regular(path: &Path, max_bytes: u64) -> Result<Vec<u8>, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink input: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is {} bytes (exceeds limit {max_bytes})",
            path.display(),
            meta.len()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut out)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
    if out.len() as u64 > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} grew beyond {max_bytes} bytes during read",
            path.display()
        )));
    }
    Ok(out)
}

pub(crate) fn open_target_ro(path: &Path) -> Result<File, OptionA2Error> {
    Ok(open_target(path, false, None)?.file)
}

pub(crate) fn read_exact_at_offset_pub(
    file: &File,
    buf: &mut [u8],
    off: u64,
) -> Result<(), OptionA2Error> {
    read_exact_at_offset(file, buf, off)
}

fn write_sector_aligned_chunks(
    file: &File,
    start_offset: u64,
    parts: &[&[u8]],
) -> Result<(), OptionA2Error> {
    let mut off = start_offset;
    let mut carry = [0u8; SECTOR_SIZE];
    let mut carry_len = 0usize;

    for &part in parts {
        let mut rem = part;
        if carry_len > 0 {
            let take = (SECTOR_SIZE - carry_len).min(rem.len());
            carry[carry_len..carry_len + take].copy_from_slice(&rem[..take]);
            carry_len += take;
            rem = &rem[take..];
            if carry_len == SECTOR_SIZE {
                write_all_at_offset(file, &carry, off)?;
                off += SECTOR_SIZE as u64;
                carry_len = 0;
            }
        }
        let full = rem.len() & !(SECTOR_SIZE - 1);
        if full > 0 {
            write_all_at_offset(file, &rem[..full], off)?;
            off += full as u64;
            rem = &rem[full..];
        }
        if !rem.is_empty() {
            carry[..rem.len()].copy_from_slice(rem);
            carry_len = rem.len();
        }
    }
    if carry_len > 0 {
        carry[carry_len..].fill(0);
        write_all_at_offset(file, &carry, off)?;
    }
    Ok(())
}

/// Read the user's own factory Stock 3.0.35 image (`sectors 0..=7,783` = `3,985,408 B`) by
/// combining the validated 512 B `factory_sector0` with live `/dev/ffx00` sectors `1..=7,783`.
///
/// Even when live sector 0 currently holds Greenlight's Option A2 / Split-TOOB table (during
/// `--allow-upgrade`), the returned `3,985,408 B` buffer always begins with the verified
/// factory Stock sector 0 so `/lib/stock/ffx00-stock.bin` remains self-contained for both
/// `Reboot to Stock` and `Uninstall`.
pub fn extract_stock_toob_image(
    target_path: &Path,
    factory_sector0_path: &Path,
) -> Result<(Vec<u8>, Digest), OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    validate_factory_sector0(&factory_sec0)?;
    let opened = open_target(target_path, false, None)?;
    let stock_protected_sha = hash_stock_protected(&opened.file)?;

    let mut out = vec![0u8; STOCK_EMBED_BYTES];
    out[..SECTOR_SIZE].copy_from_slice(&factory_sec0);
    read_exact_at_offset(&opened.file, &mut out[SECTOR_SIZE..], SECTOR_SIZE as u64)?;
    Ok((out, stock_protected_sha))
}

/// Atomically write a regular backup file (`O_NOFOLLOW | O_CLOEXEC`, `fsync`, rename, and full
/// SHA-256 readback verification), refusing symlinks and directories at destination or temp path.
pub fn write_atomic_regular_backup(path: &Path, bytes: &[u8]) -> Result<Digest, OptionA2Error> {
    use std::io::Write;

    if let Ok(sym) = std::fs::symlink_metadata(path)
        && (sym.file_type().is_symlink() || sym.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory backup output: {}",
            path.display()
        )));
    }
    let expected = Sha256::hash_bytes(bytes);
    let tmp_path = path.with_extension("tmp-a2");
    if let Ok(sym) = std::fs::symlink_metadata(&tmp_path)
        && (sym.file_type().is_symlink() || sym.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory temp backup path: {}",
            tmp_path.display()
        )));
    }
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| OptionA2Error::Io(format!("create backup {}: {e}", tmp_path.display())))?;
    f.write_all(bytes)
        .map_err(|e| OptionA2Error::Io(format!("write backup {}: {e}", tmp_path.display())))?;
    f.sync_all()
        .map_err(|e| OptionA2Error::Io(format!("fsync backup {}: {e}", tmp_path.display())))?;
    drop(f);
    std::fs::rename(&tmp_path, path).map_err(|e| {
        OptionA2Error::Io(format!(
            "rename backup {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;
    let verify_bytes = read_bounded_regular(path, (bytes.len() as u64) + 1)?;
    let actual = Sha256::hash_bytes(&verify_bytes);
    if actual != expected {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "backup {} readback SHA-256 mismatch (got {actual}, expected {expected})",
            path.display()
        )));
    }
    Ok(actual)
}

/// Fail-closed Phase 2B **Split-TOOB** installer (`#53`):
/// - `type=0` (`8,208..`): kernel-only `zImage-dtb` (`<= 7.96875 MiB`, strictly below `0x10800000`)
/// - `type=2` (`8,192`): 1-sector NUL-terminated cmdline
/// - `type=1` (16-sector aligned after kernel, end `<= 44,680`): `base_initramfs` (`RD_ZSTD` /
///   `GZIP` / `LZ4` / `CPIO`) concatenated with a 4-byte-aligned `newc` CPIO trailer carrying
///   the user's own `/dev/ffx00` sectors `0..=7,783` at `/lib/stock/ffx00-stock.bin`!
/// - Enforces Layer 2 clean-canvas tail check, Layer 4 Stock backup + Stock `1..=7,788` RO
///   integrity, Layer 6 **Stage-0 Safe Update** (flips Sector 0 back to factory Stock BEFORE
///   overwriting `8,192 / 8,208+`), Stage-A full SHA-256 readback, and Stage-B atomic 512 B
///   Sector 0 commit!
pub fn install_split_toob(
    target_path: &Path,
    kernel_dtb_path: &Path,
    base_initramfs_path: &Path,
    factory_sector0_path: &Path,
    opts: &SplitInstallOptions,
) -> Result<SplitInstallReport, OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    validate_factory_sector0(&factory_sec0)?;
    if !opts.embed_stock_cpio {
        return Err(OptionA2Error::SafetyInterlock(
            "embed_stock_cpio = true is mandatory for Split-TOOB installs so Zero-USB Uninstall and Boot Mazda Connect remain intact across OS overwrites".to_string(),
        ));
    }

    let kernel_dtb = read_bounded_regular(kernel_dtb_path, SPLIT_KERNEL_MAX_BYTES as u64)?;
    let kernel_sectors = validate_zimage_dtb(&kernel_dtb)?;
    if kernel_dtb.len() > SPLIT_KERNEL_MAX_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "Split-TOOB kernel {} bytes exceeds 0x10800000 clearance ceiling {SPLIT_KERNEL_MAX_BYTES}",
            kernel_dtb.len()
        )));
    }
    let kernel_sha256 = Sha256::hash_bytes(&kernel_dtb);
    if let Some(expected) = opts.expected_kernel_sha256
        && kernel_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB kernel SHA-256 mismatch: got {kernel_sha256}, expected {expected}"
        )));
    }

    let base_initramfs = read_bounded_regular(base_initramfs_path, LINUX7_MAX_KERNEL_BYTES as u64)?;
    cpio::validate_initramfs_magic(&base_initramfs)?;
    let base_initramfs_sha256 = Sha256::hash_bytes(&base_initramfs);
    if let Some(expected) = opts.expected_initramfs_sha256
        && base_initramfs_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB base initramfs SHA-256 mismatch: got {base_initramfs_sha256}, expected {expected}"
        )));
    }

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    let is_fresh_stock = cur_sec0.as_slice() == factory_sec0.as_slice();
    if !is_fresh_stock && !(opts.allow_upgrade_from_option_a2 && is_valid_option_a2_toob(&cur_sec0))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match --factory-sector0 ({}) (pass --allow-upgrade to update an existing Option A2/Split-TOOB slot)",
            Sha256::hash_bytes(&factory_sec0)
        )));
    }

    // Layer 2: clean-canvas tail check on fresh installs (no clobbering unknown tail data!)
    if is_fresh_stock && opts.require_clean_canvas {
        let tail_start = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as u64) * (SECTOR_SIZE as u64);
        let tail_len = opened.size_bytes - tail_start;
        let tail_clean =
            check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;
        if !tail_clean {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "Layer 2 REFUSED: {} tail sectors {}..{} are not pure 0x{:02x} on fresh install",
                target_path.display(),
                STOCK_PROTECTED_LAST_SECTOR_INCL + 1,
                FFX00_TOTAL_SECTORS - 1,
                FFX_ERASED_FILL_BYTE
            )));
        }
    }

    let stock_before_sha256 = hash_stock_protected(&opened.file)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}"
        )));
    }

    // Read user's own Stock 0..=7,783 (factory_sec0 || live sectors 1..=7,783) — zero blobs in git!
    let mut stock_0_7783 = vec![0u8; STOCK_EMBED_BYTES];
    stock_0_7783[..SECTOR_SIZE].copy_from_slice(&factory_sec0);
    read_exact_at_offset(
        &opened.file,
        &mut stock_0_7783[SECTOR_SIZE..],
        SECTOR_SIZE as u64,
    )?;

    // Layer 4: optional verified backup of user's own Stock 0..=7,783 onto USB before any flash write!
    if let Some(ref backup_path) = opts.backup_stock_out
        && !opts.dry_run
    {
        write_atomic_regular_backup(backup_path, &stock_0_7783)?;
    }

    // Phase 1 immutable mirrored A/B `MZF1` anchor in `mmcblk0boot1` (`0x00400` / `0x00C00`):
    // Written once on fresh install, cross-checked and preserved untouched across OS overwrites!
    let factory_sec0_arr: [u8; SECTOR_SIZE] = factory_sec0.as_slice().try_into().map_err(|_| {
        OptionA2Error::InvalidInput("factory_sector0 must be exactly 512 bytes".to_string())
    })?;
    let mzf1_outcome = if let Some(ref b1_path) = opts.boot1_path {
        Some(mzf1::ensure_mzf1_anchor(
            b1_path,
            &factory_sec0_arr,
            stock_before_sha256,
            opts.auth.allow_regular_file,
            opts.dry_run,
        )?)
    } else {
        None
    };

    let concat_pad_zeros = [0u8; 3];
    let (pad_slice, stock_trailer): (&[u8], Vec<u8>) = if opts.embed_stock_cpio {
        let pad_n = cpio::concat_pad_len(base_initramfs.len());
        let trailer = cpio::build_stock_cpio_trailer(&stock_0_7783, cpio::STOCK_EMBED_CPIO_PATH)?;
        (&concat_pad_zeros[..pad_n], trailer)
    } else {
        (&[], Vec::new())
    };
    drop(stock_0_7783);

    let initrd_total_bytes = base_initramfs.len() + pad_slice.len() + stock_trailer.len();
    let initrd_sectors = initrd_total_bytes.div_ceil(SECTOR_SIZE) as u32;
    let initrd_start_sector = align_up_u32(
        LINUX7_KERNEL_START_SECTOR + kernel_sectors,
        SPLIT_INITRD_ALIGN_SECTORS,
    )
    .ok_or_else(|| OptionA2Error::InvalidInput("initrd start sector overflow".to_string()))?;

    let mut initrd_hasher = Sha256::new();
    initrd_hasher.update(&base_initramfs);
    if !pad_slice.is_empty() {
        initrd_hasher.update(pad_slice);
    }
    if !stock_trailer.is_empty() {
        initrd_hasher.update(&stock_trailer);
    }
    let initrd_total_sha256 = initrd_hasher.finalize();

    let (cmdline_sec, cmdline_payload_bytes) = build_cmdline_sector(&opts.cmdline)?;
    let cmdline_sector_sha256 = Sha256::hash_bytes(&cmdline_sec);
    let new_sec0 = build_split_toob_sector(
        kernel_dtb.len() as u32,
        kernel_sectors,
        initrd_start_sector,
        initrd_total_bytes as u32,
        initrd_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);
    let tail_margin_sectors = FFX00_TOTAL_SECTORS - (initrd_start_sector + initrd_sectors);

    if opts.dry_run {
        return Ok(SplitInstallReport {
            dry_run: true,
            stage_a_only: opts.stage_a_only,
            sector0_flipped: false,
            stage0_reverted_stock: false,
            kernel_bytes: kernel_dtb.len(),
            kernel_sectors,
            initrd_start_sector,
            initrd_bytes: initrd_total_bytes,
            initrd_sectors,
            embedded_stock_cpio: opts.embed_stock_cpio,
            tail_margin_sectors,
            kernel_sha256,
            base_initramfs_sha256,
            initrd_total_sha256,
            cmdline_sector_sha256,
            stock_protected_sha256: stock_before_sha256,
            old_sector0_sha256,
            new_sector0_sha256,
            mzf1_outcome,
        });
    }

    // ── STAGE 0 (Layer 6 Safe Update): Revert sector 0 to Stock BEFORE touching 8,192/8,208+ ──
    let mut stage0_reverted_stock = false;
    if !is_fresh_stock {
        let factory_s0_sha = Sha256::hash_bytes(&factory_sec0);
        write_all_at_offset(&opened.file, &factory_sec0, 0)?;
        flush_and_drop_cache(&opened)?;
        let mut s0_check = [0u8; SECTOR_SIZE];
        read_exact_at_offset(&opened.file, &mut s0_check, 0)?;
        let s0_check_sha = Sha256::hash_bytes(&s0_check);
        if s0_check_sha != factory_s0_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "ABORTED BEFORE STAGE A: Stage-0 sector-0 revert to Stock failed readback (got {s0_check_sha}, expected {factory_s0_sha})"
            )));
        }
        stage0_reverted_stock = true;
    }

    // ── STAGE A: Write cmdline (8,192), kernel (8,208..), and concatenated type=1 initrd ──
    let cmd_offset = (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&opened.file, &cmdline_sec, cmd_offset)?;

    let kern_offset = (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64);
    write_sector_aligned_chunks(&opened.file, kern_offset, &[&kernel_dtb])?;

    let initrd_offset = (initrd_start_sector as u64) * (SECTOR_SIZE as u64);
    write_sector_aligned_chunks(
        &opened.file,
        initrd_offset,
        &[&base_initramfs, pad_slice, &stock_trailer],
    )?;

    flush_and_drop_cache(&opened)?;

    // Full Stage-A readback verification BEFORE touching sector 0!
    let stock_after_a = hash_stock_protected(&opened.file)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} changed during Stage A (before={stock_before_sha256}, after={stock_after_a})"
        )));
    }
    let cmd_readback = hash_range(&opened.file, cmd_offset, SECTOR_SIZE as u64)?;
    if cmd_readback != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: cmdline sector {LINUX7_CMDLINE_SECTOR} readback mismatch (got {cmd_readback}, expected {cmdline_sector_sha256})"
        )));
    }
    let kern_readback = hash_range(&opened.file, kern_offset, kernel_dtb.len() as u64)?;
    if kern_readback != kernel_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Split-TOOB kernel readback mismatch (got {kern_readback}, expected {kernel_sha256})"
        )));
    }
    let initrd_readback = hash_range(&opened.file, initrd_offset, initrd_total_bytes as u64)?;
    if initrd_readback != initrd_total_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Split-TOOB initrd readback mismatch (got {initrd_readback}, expected {initrd_total_sha256})"
        )));
    }

    if opts.stage_a_only {
        return Ok(SplitInstallReport {
            dry_run: false,
            stage_a_only: true,
            sector0_flipped: false,
            stage0_reverted_stock,
            kernel_bytes: kernel_dtb.len(),
            kernel_sectors,
            initrd_start_sector,
            initrd_bytes: initrd_total_bytes,
            initrd_sectors,
            embedded_stock_cpio: opts.embed_stock_cpio,
            tail_margin_sectors,
            kernel_sha256,
            base_initramfs_sha256,
            initrd_total_sha256,
            cmdline_sector_sha256,
            stock_protected_sha256: stock_after_a,
            old_sector0_sha256,
            new_sector0_sha256,
            mzf1_outcome,
        });
    }

    // ── STAGE B: Single atomic 512-byte sector-0 flip + fsync/BLKFLSBUF + SHA-256 readback ──
    write_all_at_offset(&opened.file, &new_sec0, 0)?;
    flush_and_drop_cache(&opened)?;

    let mut sec0_readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0_readback, 0)?;
    let sec0_readback_sha = Sha256::hash_bytes(&sec0_readback);
    if sec0_readback_sha != new_sector0_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "CRITICAL: sector-0 readback mismatch after Split-TOOB Stage B flip (got {sec0_readback_sha}, expected {new_sector0_sha256})"
        )));
    }

    Ok(SplitInstallReport {
        dry_run: false,
        stage_a_only: false,
        sector0_flipped: true,
        stage0_reverted_stock,
        kernel_bytes: kernel_dtb.len(),
        kernel_sectors,
        initrd_start_sector,
        initrd_bytes: initrd_total_bytes,
        initrd_sectors,
        embedded_stock_cpio: opts.embed_stock_cpio,
        tail_margin_sectors,
        kernel_sha256,
        base_initramfs_sha256,
        initrd_total_sha256,
        cmdline_sector_sha256,
        stock_protected_sha256: stock_after_a,
        old_sector0_sha256,
        new_sector0_sha256,
        mzf1_outcome,
    })
}

/// 100% read-only verification of a Phase 2B **Split-TOOB** installation on `target_path`,
/// verifying all 3 `TOOB` entries, IBC `0x00912af8` safety, stored kernel & base initramfs
/// SHA-256s, intact Stock `1..=7,788`, AND (when `factory_sector0_path` is provided) proving
/// that the concatenated `newc` CPIO trailer unpacks `/lib/stock/ffx00-stock.bin` bit-for-bit
/// identical to `factory_sector0 || target[1..=7,783]`!
pub fn verify_split_toob(
    target_path: &Path,
    kernel_dtb_path: &Path,
    base_initramfs_path: &Path,
    factory_sector0_path: Option<&Path>,
    expected_stock_sha256: Option<Digest>,
) -> Result<SplitVerifyReport, OptionA2Error> {
    let kernel_dtb = read_bounded_regular(kernel_dtb_path, SPLIT_KERNEL_MAX_BYTES as u64)?;
    let expected_kernel_sectors = validate_zimage_dtb(&kernel_dtb)?;
    let expected_kernel_sha = Sha256::hash_bytes(&kernel_dtb);

    let base_initramfs = read_bounded_regular(base_initramfs_path, LINUX7_MAX_KERNEL_BYTES as u64)?;
    cpio::validate_initramfs_magic(&base_initramfs)?;
    let expected_base_sha = Sha256::hash_bytes(&base_initramfs);

    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);
    let table = parse_toob_sector(&sec0)?;
    if table.entries.len() != 3 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "expected 3-entry Split-TOOB (type=0 + type=2 + type=1), found {} entries",
            table.entries.len()
        )));
    }
    let kern = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_KERNEL)
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("Split-TOOB missing type=0 kernel entry".to_string())
        })?;
    let cmd = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_CMDLINE)
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("Split-TOOB missing type=2 cmdline entry".to_string())
        })?;
    let initrd = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_INITRD)
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("Split-TOOB missing type=1 initrd entry".to_string())
        })?;

    if kern.start_sector != LINUX7_KERNEL_START_SECTOR
        || kern.num_sectors != expected_kernel_sectors
        || kern.payload_bytes as usize != kernel_dtb.len()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB type=0 mismatch: got start={} secs={} bytes={}, expected start={LINUX7_KERNEL_START_SECTOR} secs={expected_kernel_sectors} bytes={}",
            kern.start_sector,
            kern.num_sectors,
            kern.payload_bytes,
            kernel_dtb.len()
        )));
    }
    if cmd.start_sector != LINUX7_CMDLINE_SECTOR || cmd.num_sectors != 1 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB type=2 mismatch: got start={} secs={}, expected start={LINUX7_CMDLINE_SECTOR} secs=1",
            cmd.start_sector, cmd.num_sectors
        )));
    }
    let expected_initrd_start = align_up_u32(
        LINUX7_KERNEL_START_SECTOR + expected_kernel_sectors,
        SPLIT_INITRD_ALIGN_SECTORS,
    )
    .unwrap();
    if initrd.start_sector != expected_initrd_start
        || (initrd.payload_bytes as usize) < base_initramfs.len()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB type=1 geometry mismatch: start={} (expected {expected_initrd_start}) bytes={} (< base {})",
            initrd.start_sector,
            initrd.payload_bytes,
            base_initramfs.len()
        )));
    }
    simulate_ibc_ffx_read_ok(kern.start_sector, kern.num_sectors, FFX00_TOTAL_SECTORS)?;
    simulate_ibc_ffx_read_ok(cmd.start_sector, cmd.num_sectors, FFX00_TOTAL_SECTORS)?;
    simulate_ibc_ffx_read_ok(initrd.start_sector, initrd.num_sectors, FFX00_TOTAL_SECTORS)?;

    let mut cmd_buf = [0u8; SECTOR_SIZE];
    read_exact_at_offset(
        &opened.file,
        &mut cmd_buf,
        (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64),
    )?;
    let nul_pos = cmd_buf.iter().position(|&b| b == 0).ok_or_else(|| {
        OptionA2Error::IntegrityMismatch("type=2 cmdline sector is not NUL-terminated".to_string())
    })?;
    if nul_pos == 0 {
        return Err(OptionA2Error::IntegrityMismatch(
            "type=2 cmdline sector is empty".to_string(),
        ));
    }
    let cmdline = std::str::from_utf8(&cmd_buf[..nul_pos])
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("non-UTF-8 cmdline: {e}")))?
        .to_string();

    let kern_sha = hash_range(
        &opened.file,
        (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64),
        kernel_dtb.len() as u64,
    )?;
    if kern_sha != expected_kernel_sha {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stored Split-TOOB kernel SHA-256 mismatch: got {kern_sha}, expected {expected_kernel_sha}"
        )));
    }

    let initrd_off = (initrd.start_sector as u64) * (SECTOR_SIZE as u64);
    let stored_base_sha = hash_range(&opened.file, initrd_off, base_initramfs.len() as u64)?;
    if stored_base_sha != expected_base_sha {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stored Split-TOOB base initramfs prefix SHA-256 mismatch: got {stored_base_sha}, expected {expected_base_sha}"
        )));
    }
    let initrd_total_sha256 = hash_range(&opened.file, initrd_off, initrd.payload_bytes as u64)?;

    let stock_sha = hash_stock_protected(&opened.file)?;
    if let Some(expected) = expected_stock_sha256
        && stock_sha != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch: got {stock_sha}, expected {expected}"
        )));
    }

    let mut embedded_stock_verified = false;
    let pad_n = cpio::concat_pad_len(base_initramfs.len());
    let trailer_rel_start = base_initramfs.len() + pad_n;
    if (initrd.payload_bytes as usize) > trailer_rel_start {
        let trailer_len = (initrd.payload_bytes as usize) - trailer_rel_start;
        let mut trailer_buf = vec![0u8; trailer_len];
        read_exact_at_offset(
            &opened.file,
            &mut trailer_buf,
            initrd_off + (trailer_rel_start as u64),
        )?;
        let entries = cpio::parse_newc_entries(&trailer_buf)?;
        let stock_entry = entries
            .iter()
            .find(|e| e.name == cpio::STOCK_EMBED_CPIO_PATH)
            .ok_or_else(|| {
                OptionA2Error::IntegrityMismatch(format!(
                    "Split-TOOB CPIO trailer missing `{}`",
                    cpio::STOCK_EMBED_CPIO_PATH
                ))
            })?;
        if stock_entry.data.len() != STOCK_EMBED_BYTES {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "embedded `{}` size {} != expected {STOCK_EMBED_BYTES}",
                cpio::STOCK_EMBED_CPIO_PATH,
                stock_entry.data.len()
            )));
        }
        validate_factory_sector0(&stock_entry.data[..SECTOR_SIZE])?;
        if let Some(fs0_path) = factory_sector0_path {
            let expected_s0 = read_bounded_regular(fs0_path, SECTOR_SIZE as u64)?;
            if stock_entry.data[..SECTOR_SIZE] != expected_s0[..] {
                return Err(OptionA2Error::IntegrityMismatch(
                    "embedded /lib/stock/ffx00-stock.bin sector 0 does not match --factory-sector0"
                        .to_string(),
                ));
            }
        }
        // Verify embedded sectors 1..=7,783 match live /dev/ffx00 sectors 1..=7,783 bit-for-bit!
        let live_1_7783_sha = hash_range(
            &opened.file,
            SECTOR_SIZE as u64,
            (STOCK_EMBED_BYTES - SECTOR_SIZE) as u64,
        )?;
        let emb_1_7783_sha = Sha256::hash_bytes(&stock_entry.data[SECTOR_SIZE..]);
        if emb_1_7783_sha != live_1_7783_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "embedded /lib/stock/ffx00-stock.bin sectors 1..=7,783 SHA-256 ({emb_1_7783_sha}) != live target ({live_1_7783_sha})"
            )));
        }
        embedded_stock_verified = true;
    }

    Ok(SplitVerifyReport {
        sector0_sha256,
        stock_protected_sha256: stock_sha,
        kernel_sha256: kern_sha,
        base_initramfs_sha256: stored_base_sha,
        initrd_total_sha256,
        embedded_stock_verified,
        cmdline,
        kernel_bytes: kernel_dtb.len(),
        kernel_sectors: kern.num_sectors,
        initrd_start_sector: initrd.start_sector,
        initrd_bytes: initrd.payload_bytes as usize,
        initrd_sectors: initrd.num_sectors,
        tail_margin_sectors: FFX00_TOTAL_SECTORS - (initrd.start_sector + initrd.num_sectors),
    })
}

/// 100% read-only inspection of a `/dev/ffx00` device or mock image.
pub fn inspect_target(target_path: &Path) -> Result<InspectReport, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);
    let stock_protected_sha256 = hash_stock_protected(&opened.file)?;

    let (toob, toob_error, ibc_sim_all_ok) = match parse_toob_sector(&sec0) {
        Ok(tbl) => {
            let mut all_ok = true;
            for e in &tbl.entries {
                if simulate_ibc_ffx_read_ok(e.start_sector, e.num_sectors, FFX00_TOTAL_SECTORS)
                    .is_err()
                {
                    all_ok = false;
                }
            }
            (Some(tbl), None, all_ok)
        }
        Err(e) => (None, Some(e.to_string()), false),
    };

    let tail_start = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as u64) * (SECTOR_SIZE as u64);
    let tail_len = opened.size_bytes - tail_start;
    let tail_is_erased_fe =
        check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;

    Ok(InspectReport {
        size_bytes: opened.size_bytes,
        total_sectors: FFX00_TOTAL_SECTORS,
        is_block_device: opened.is_block_device,
        sector0_sha256,
        stock_protected_sha256,
        toob,
        toob_error,
        tail_is_erased_fe,
        ibc_sim_all_ok,
    })
}

/// Fail-closed 2-stage Option A2 dual-slot installer:
/// - **Stage A:** Writes cmdline (`sector 8,192`) + Linux 7 `zImage-dtb` (`sector 8,208..`),
///   `fsync` + `BLKFLSBUF`, then re-reads and verifies SHA-256 of Stock `1..=7,788` (untouched!),
///   cmdline `8,192`, and Linux 7 `8,208..` while sector 0 still boots Stock 3.0.35.
/// - **Stage B:** Single atomic 512-byte `pwrite` to sector 0 + `fsync` + `BLKFLSBUF` + SHA-256
///   readback verify!
pub fn install_option_a2(
    target_path: &Path,
    zimage_dtb_path: &Path,
    factory_sector0_path: &Path,
    opts: &InstallOptions,
) -> Result<InstallReport, OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    validate_factory_sector0(&factory_sec0)?;

    let zimage_dtb = read_bounded_regular(zimage_dtb_path, LINUX7_MAX_KERNEL_BYTES as u64)?;
    let zimage_sectors = validate_zimage_dtb(&zimage_dtb)?;
    let zimage_sha256 = Sha256::hash_bytes(&zimage_dtb);
    if let Some(expected) = opts.expected_zimage_sha256
        && zimage_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "zImage-dtb SHA-256 mismatch: got {zimage_sha256}, expected {expected}"
        )));
    }

    let (cmdline_sec, cmdline_payload_bytes) = build_cmdline_sector(&opts.cmdline)?;
    let cmdline_sector_sha256 = Sha256::hash_bytes(&cmdline_sec);
    let new_sec0 = build_option_a2_toob_sector(
        zimage_dtb.len() as u32,
        zimage_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    if cur_sec0.as_slice() != factory_sec0.as_slice()
        && !(opts.allow_upgrade_from_option_a2 && is_valid_option_a2_toob(&cur_sec0))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match --factory-sector0 ({}) (pass --allow-upgrade to update an existing Option A2 slot)",
            Sha256::hash_bytes(&factory_sec0)
        )));
    }

    let stock_before_sha256 = hash_stock_protected(&opened.file)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}"
        )));
    }

    let tail_margin_sectors = FFX00_TOTAL_SECTORS - (LINUX7_KERNEL_START_SECTOR + zimage_sectors);
    if opts.dry_run {
        return Ok(InstallReport {
            dry_run: true,
            stage_a_only: opts.stage_a_only,
            sector0_flipped: false,
            zimage_bytes: zimage_dtb.len(),
            zimage_sectors,
            tail_margin_sectors,
            zimage_sha256,
            cmdline_sector_sha256,
            stock_protected_sha256: stock_before_sha256,
            old_sector0_sha256,
            new_sector0_sha256,
        });
    }

    // ── STAGE 0 (--allow-upgrade safety): Revert sector 0 to Stock BEFORE overwriting 8,192/8,208.. ──
    // IBC 1.68.21 has zero fallback paths; never overwrite the live Linux 7 slot while sector 0
    // still points to it! Flipping sector 0 back to verified factory_sec0 first guarantees power
    // loss, Stage-A verification failure, or --stage-a-only always leaves untouched Stock bootable.
    if cur_sec0.as_slice() != factory_sec0.as_slice() {
        let factory_s0_sha = Sha256::hash_bytes(&factory_sec0);
        write_all_at_offset(&opened.file, &factory_sec0, 0)?;
        flush_and_drop_cache(&opened)?;
        let mut s0_check = [0u8; SECTOR_SIZE];
        read_exact_at_offset(&opened.file, &mut s0_check, 0)?;
        let s0_check_sha = Sha256::hash_bytes(&s0_check);
        if s0_check_sha != factory_s0_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "ABORTED BEFORE STAGE A: pre-upgrade sector-0 revert to Stock failed readback (got {s0_check_sha}, expected {factory_s0_sha})"
            )));
        }
    }

    // ── STAGE A: Write cmdline (8,192) & strictly 512 B sector-aligned zImage-dtb (8,208..) ──
    let cmd_offset = (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&opened.file, &cmdline_sec, cmd_offset)?;

    let kern_offset = (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64);
    let full_sector_bytes = zimage_dtb.len() & !(SECTOR_SIZE - 1);
    if full_sector_bytes > 0 {
        write_all_at_offset(&opened.file, &zimage_dtb[..full_sector_bytes], kern_offset)?;
    }
    let tail_bytes = zimage_dtb.len() - full_sector_bytes;
    if tail_bytes > 0 {
        let mut last_sector = [0u8; SECTOR_SIZE];
        last_sector[..tail_bytes].copy_from_slice(&zimage_dtb[full_sector_bytes..]);
        write_all_at_offset(
            &opened.file,
            &last_sector,
            kern_offset + (full_sector_bytes as u64),
        )?;
    }

    flush_and_drop_cache(&opened)?;

    // Full Stage-A readback verification BEFORE touching sector 0!
    let stock_after_a = hash_stock_protected(&opened.file)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} changed during Stage A (before={stock_before_sha256}, after={stock_after_a})"
        )));
    }
    let cmd_readback = hash_range(&opened.file, cmd_offset, SECTOR_SIZE as u64)?;
    if cmd_readback != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: cmdline sector {LINUX7_CMDLINE_SECTOR} readback mismatch (got {cmd_readback}, expected {cmdline_sector_sha256})"
        )));
    }
    let kern_readback = hash_range(&opened.file, kern_offset, zimage_dtb.len() as u64)?;
    if kern_readback != zimage_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: zImage-dtb readback mismatch (got {kern_readback}, expected {zimage_sha256})"
        )));
    }

    if opts.stage_a_only {
        return Ok(InstallReport {
            dry_run: false,
            stage_a_only: true,
            sector0_flipped: false,
            zimage_bytes: zimage_dtb.len(),
            zimage_sectors,
            tail_margin_sectors,
            zimage_sha256,
            cmdline_sector_sha256,
            stock_protected_sha256: stock_after_a,
            old_sector0_sha256,
            new_sector0_sha256,
        });
    }

    // ── STAGE B: Single atomic 512-byte sector-0 flip + fsync/BLKFLSBUF + SHA-256 readback ──
    write_all_at_offset(&opened.file, &new_sec0, 0)?;
    flush_and_drop_cache(&opened)?;

    let mut sec0_readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0_readback, 0)?;
    let sec0_readback_sha = Sha256::hash_bytes(&sec0_readback);
    if sec0_readback_sha != new_sector0_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "CRITICAL: sector-0 readback mismatch after Stage B flip (got {sec0_readback_sha}, expected {new_sector0_sha256})"
        )));
    }

    Ok(InstallReport {
        dry_run: false,
        stage_a_only: false,
        sector0_flipped: true,
        zimage_bytes: zimage_dtb.len(),
        zimage_sectors,
        tail_margin_sectors,
        zimage_sha256,
        cmdline_sector_sha256,
        stock_protected_sha256: stock_after_a,
        old_sector0_sha256,
        new_sector0_sha256,
    })
}

/// 100% read-only verification that `target_path` holds a valid Option A2 installation matching
/// `zimage_dtb_path` and intact Stock sectors `1..=7,788`.
pub fn verify_option_a2(
    target_path: &Path,
    zimage_dtb_path: &Path,
    expected_stock_sha256: Option<Digest>,
) -> Result<VerifyReport, OptionA2Error> {
    let zimage_dtb = read_bounded_regular(zimage_dtb_path, LINUX7_MAX_KERNEL_BYTES as u64)?;
    let expected_sectors = validate_zimage_dtb(&zimage_dtb)?;
    let expected_zimage_sha = Sha256::hash_bytes(&zimage_dtb);

    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);
    let table = parse_toob_sector(&sec0)?;
    if table.entries.len() != 2 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "expected 2-entry Option A2 TOOB (type=0 + type=2), found {} entries",
            table.entries.len()
        )));
    }
    let kern = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_KERNEL)
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch("TOOB missing type=0 kernel entry".to_string())
        })?;
    let cmd = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_CMDLINE)
        .ok_or_else(|| {
            OptionA2Error::IntegrityMismatch(
                "TOOB missing mandatory type=2 cmdline entry (IBC strlen(NULL) hazard)".to_string(),
            )
        })?;
    if kern.start_sector != LINUX7_KERNEL_START_SECTOR
        || kern.num_sectors != expected_sectors
        || kern.payload_bytes as usize != zimage_dtb.len()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "TOOB type=0 geometry mismatch: got start={} secs={} bytes={}, expected start={LINUX7_KERNEL_START_SECTOR} secs={expected_sectors} bytes={}",
            kern.start_sector,
            kern.num_sectors,
            kern.payload_bytes,
            zimage_dtb.len()
        )));
    }
    if cmd.start_sector != LINUX7_CMDLINE_SECTOR || cmd.num_sectors != 1 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "TOOB type=2 geometry mismatch: got start={} secs={}, expected start={LINUX7_CMDLINE_SECTOR} secs=1",
            cmd.start_sector, cmd.num_sectors
        )));
    }
    simulate_ibc_ffx_read_ok(kern.start_sector, kern.num_sectors, FFX00_TOTAL_SECTORS)?;
    simulate_ibc_ffx_read_ok(cmd.start_sector, cmd.num_sectors, FFX00_TOTAL_SECTORS)?;

    let mut cmd_buf = [0u8; SECTOR_SIZE];
    read_exact_at_offset(
        &opened.file,
        &mut cmd_buf,
        (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64),
    )?;
    let nul_pos = cmd_buf.iter().position(|&b| b == 0).ok_or_else(|| {
        OptionA2Error::IntegrityMismatch("type=2 cmdline sector is not NUL-terminated".to_string())
    })?;
    if nul_pos == 0 {
        return Err(OptionA2Error::IntegrityMismatch(
            "type=2 cmdline sector is empty".to_string(),
        ));
    }
    let cmdline = std::str::from_utf8(&cmd_buf[..nul_pos])
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("non-UTF-8 cmdline: {e}")))?
        .to_string();

    let kern_sha = hash_range(
        &opened.file,
        (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64),
        zimage_dtb.len() as u64,
    )?;
    if kern_sha != expected_zimage_sha {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stored Linux 7 zImage-dtb SHA-256 mismatch: got {kern_sha}, expected {expected_zimage_sha}"
        )));
    }

    let stock_sha = hash_stock_protected(&opened.file)?;
    if let Some(expected) = expected_stock_sha256
        && stock_sha != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch: got {stock_sha}, expected {expected}"
        )));
    }

    Ok(VerifyReport {
        sector0_sha256,
        stock_protected_sha256: stock_sha,
        zimage_sha256: kern_sha,
        cmdline,
        zimage_bytes: zimage_dtb.len(),
        zimage_start_sector: kern.start_sector,
        zimage_sectors: kern.num_sectors,
        tail_margin_sectors: FFX00_TOTAL_SECTORS - (kern.start_sector + kern.num_sectors),
    })
}

/// 1-command atomic factory revert:
/// 1. Validates `factory_sector0_path` (512 B valid Stock `TOOB` strictly inside `1..=7,788`).
/// 2. Verifies Stock sectors `1..=7,788` are intact before flipping sector 0.
/// 3. Atomically writes the 512 B factory sector 0 + `fsync` + `BLKFLSBUF` + SHA-256 readback.
/// 4. Optionally (`restore_erased_fill = true`): refills sectors `8,192..44,680` back to `0xfe`
///    AFTER sector 0 is verified restored, proving byte-identical revert to factory SHA-256!
pub fn revert_to_factory(
    target_path: &Path,
    factory_sector0_path: &Path,
    opts: &RevertOptions,
) -> Result<RevertReport, OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    let factory_sec0_arr: [u8; SECTOR_SIZE] = factory_sec0.as_slice().try_into().map_err(|_| {
        OptionA2Error::InvalidInput("factory_sector0 must be exactly 512 bytes".to_string())
    })?;
    revert_to_factory_from_bytes(target_path, &factory_sec0_arr, opts)
}

/// 1-command atomic factory revert directly from a validated in-memory 512-byte factory Sector 0
/// (e.g., resolved from mirrored `MZF1` in `mmcblk0boot1` or read-only `/lib/stock/ffx00-stock.bin`).
pub fn revert_to_factory_from_bytes(
    target_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &RevertOptions,
) -> Result<RevertReport, OptionA2Error> {
    validate_factory_sector0(factory_sec0)?;
    let factory_sector0_sha256 = Sha256::hash_bytes(factory_sec0);

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let stock_before = hash_stock_protected(&opened.file)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch: got {stock_before}, expected {expected}"
        )));
    }

    if opts.dry_run {
        let full_image_sha256 = hash_range(&opened.file, 0, opened.size_bytes)?;
        let boot1_scrub = if opts.scrub_boot1
            && let Some(ref b1) = opts.boot1_path
        {
            Some(mzf1::scrub_boot1_to_factory_fill(
                b1,
                None,
                opts.auth.allow_regular_file,
                true,
            )?)
        } else {
            None
        };
        return Ok(RevertReport {
            dry_run: true,
            restored_erased_fill: false,
            factory_sector0_sha256,
            stock_protected_sha256: stock_before,
            full_image_sha256,
            boot1_scrub,
        });
    }

    // 1. Atomic 512 B sector-0 restore to Stock FIRST (so Stock is immediately bootable!)
    write_all_at_offset(&opened.file, factory_sec0, 0)?;
    flush_and_drop_cache(&opened)?;

    let mut readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut readback, 0)?;
    let readback_sha = Sha256::hash_bytes(&readback);
    if readback_sha != factory_sector0_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "sector-0 readback mismatch after factory revert (got {readback_sha}, expected {factory_sector0_sha256})"
        )));
    }

    // 2. Optional byte-for-byte FlashFX 0xfe refill of Linux 7 slot (8,192..44,680)
    if opts.restore_erased_fill {
        let fill_start = (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64);
        let fill_end = (LINUX7_MAX_END_SECTOR_EXCL as u64) * (SECTOR_SIZE as u64);
        // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
        let fill_buf = vec![FFX_ERASED_FILL_BYTE; 65_536];
        let mut off = fill_start;
        while off < fill_end {
            let chunk = ((fill_end - off) as usize).min(fill_buf.len());
            write_all_at_offset(&opened.file, &fill_buf[..chunk], off)?;
            off += chunk as u64;
        }
        flush_and_drop_cache(&opened)?;
    }

    let stock_after = hash_stock_protected(&opened.file)?;
    if stock_after != stock_before {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} changed during revert (before={stock_before}, after={stock_after})"
        )));
    }
    let full_image_sha256 = hash_range(&opened.file, 0, opened.size_bytes)?;

    // 3. ONLY AFTER `/dev/ffx00` is 100% restored & verified, scrub `mmcblk0boot1` back to
    //    its recorded factory fill byte (`MZF1.boot1_factory_fill`, else `0x00`).
    let boot1_scrub = if opts.scrub_boot1
        && let Some(ref b1) = opts.boot1_path
    {
        Some(mzf1::scrub_boot1_to_factory_fill(
            b1,
            None,
            opts.auth.allow_regular_file,
            false,
        )?)
    } else {
        None
    };

    Ok(RevertReport {
        dry_run: false,
        restored_erased_fill: opts.restore_erased_fill,
        factory_sector0_sha256,
        stock_protected_sha256: stock_after,
        full_image_sha256,
        boot1_scrub,
    })
}

/// Extracted per-vehicle Stock `3.0.35` components read strictly from `/dev/ffx00` sectors
/// `1..=7,788` using the validated factory Sector 0 `TOOB` (zero proprietary blobs in git!).
#[derive(Debug, Clone)]
pub struct ExtractedStockComponents {
    pub stock_zimage: Vec<u8>,
    pub stock_initrd: Vec<u8>,
    pub stock_cmdline: String,
    pub stock_protected_sha256: Digest,
}

/// Read the vehicle's own Stock `3.0.35` `type=0` (`stock-zimage`), `type=1` (`stock-initrd`),
/// and `type=2` (`stock-cmdline`) strictly from live `/dev/ffx00` sectors `1..=7,788` so Stage 2
/// can populate kernel-RO `mmcblk0p3:/mzd-boot/factory/` without redistributing any OEM image.
pub fn extract_stock_components_from_ffx00(
    target_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
) -> Result<ExtractedStockComponents, OptionA2Error> {
    let table = validate_factory_sector0(factory_sec0)?;
    let opened = open_target(target_path, false, None)?;
    let stock_protected_sha256 = hash_stock_protected(&opened.file)?;

    let k_entry = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_KERNEL)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("factory TOOB missing type=0 Stock kernel".to_string())
        })?;
    let i_entry = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_INITRD)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("factory TOOB missing type=1 Stock initrd".to_string())
        })?;
    let c_entry = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);

    let read_entry = |entry: &ToobEntry, label: &str| -> Result<Vec<u8>, OptionA2Error> {
        let end_excl = entry
            .end_sector_excl()
            .ok_or_else(|| OptionA2Error::InvalidInput(format!("{label} sector overflow")))?;
        if entry.start_sector < STOCK_PROTECTED_FIRST_SECTOR
            || end_excl > STOCK_PROTECTED_LAST_SECTOR_INCL + 1
        {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "{label} sectors {}..{end_excl} lie outside protected Stock range 1..={STOCK_PROTECTED_LAST_SECTOR_INCL}",
                entry.start_sector
            )));
        }
        let max_len = (entry.num_sectors as usize) * SECTOR_SIZE;
        let payload_len = entry.payload_bytes as usize;
        if payload_len == 0 || payload_len > max_len {
            return Err(OptionA2Error::InvalidInput(format!(
                "{label} payload_bytes={payload_len} outside 1..={max_len}"
            )));
        }
        let mut buf = vec![0u8; payload_len];
        read_exact_at_offset(
            &opened.file,
            &mut buf,
            (entry.start_sector as u64) * (SECTOR_SIZE as u64),
        )?;
        Ok(buf)
    };

    let stock_zimage = read_entry(k_entry, "Stock zImage")?;
    if stock_zimage.len() < ARM_ZIMAGE_MAGIC_OFFSET + 4
        || stock_zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE
    {
        return Err(OptionA2Error::IntegrityMismatch(
            "extracted Stock zImage missing ARM32 zImage magic 0x016f2818".to_string(),
        ));
    }
    let stock_initrd = read_entry(i_entry, "Stock initrd")?;
    let stock_cmdline = if let Some(ce) = c_entry {
        let raw = read_entry(ce, "Stock cmdline")?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let s = std::str::from_utf8(&raw[..end]).map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("extracted Stock cmdline non-UTF-8: {e}"))
        })?;
        s.trim_end_matches(['\r', '\n', ' ']).to_string()
    } else {
        "console=ttymxc1,115200".to_string()
    };

    Ok(ExtractedStockComponents {
        stock_zimage,
        stock_initrd,
        stock_cmdline,
        stock_protected_sha256,
    })
}

/// Default 1-sector NUL-terminated `type=2` cmdline written alongside Stage 1 in `/dev/ffx00`
/// (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug; Stage 1 reads Stock's factory
/// cmdline from `p3:/mzd-boot/factory/stock-cmdline` or falls back to this ATAG_CMDLINE).
pub const DEFAULT_STAGE1_CMDLINE: &str = "console=ttymxc1,115200";

/// Options for [`install_stage1_toob`] (`#38` Two-Stage bare-metal Stage 1 SPL in `/dev/ffx00`).
#[derive(Debug, Clone)]
pub struct Stage1InstallOptions {
    /// 1-sector NUL-terminated `type=2` cmdline at sector `8,192` (non-empty ASCII).
    pub cmdline: String,
    pub expected_stock_sha256: Option<Digest>,
    pub expected_stage1_sha256: Option<Digest>,
    /// Optional `/dev/mmcblk0boot1` (or offline mock) path to write/verify the immutable `MZF1`
    /// mirrored factory Sector-0 anchor (`0x00400` / `0x00C00`).
    pub boot1_path: Option<std::path::PathBuf>,
    /// Require clean-canvas `0xFE` tail on fresh Stock installs (default `true`).
    pub require_clean_canvas: bool,
    /// Permit upgrading from an existing valid Option A2 / Split-TOOB / Stage 1 `/dev/ffx00`
    /// via Layer 6 Stage-0 Stock-First sector-0 safety revert.
    pub allow_upgrade_from_option_a2: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for Stage1InstallOptions {
    fn default() -> Self {
        Self {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: None,
            expected_stage1_sha256: None,
            boot1_path: None,
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: true,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`install_stage1_toob`].
#[derive(Debug, Clone)]
pub struct Stage1InstallReport {
    pub dry_run: bool,
    pub sector0_flipped: bool,
    pub stage0_reverted_stock: bool,
    pub stage1_header: mzd_boot_layout::mzd1::Mzd1Header,
    pub stage1_bytes: usize,
    pub stage1_sectors: u32,
    pub tail_margin_sectors: u32,
    pub stage1_sha256: Digest,
    pub cmdline_sector_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub old_sector0_sha256: Digest,
    pub new_sector0_sha256: Digest,
    pub mzf1_outcome: Option<mzf1::Mzf1AnchorOutcome>,
}

/// Flash a verified `MZD1` Stage 1 SPL (`mzd-stage1.bin`, `~77 KiB`) into `/dev/ffx00` using
/// Stage 1's mandatory 2-entry `TOOB` (`type=0` @ sector `8,208` + 1-sector NUL `type=2` @ sector
/// `8,192`, leaving `>= 64` tail sectors and preserving Stock `1..=7,788` 100% untouched!).
///
/// Enforces ALL 6 zero-brick armor layers: `MZD1` header + payload CRC-32 validation, clean-canvas
/// check on fresh Stock, immutable `MZF1` anchor on `boot1`, Layer-6 Stage-0 Stock-first revert on
/// upgrades, Stage-A SHA-256 readback before touching Sector 0, and Stage-B atomic 512 B Sector 0
/// flip with `BLKFLSBUF` readback verification.
pub fn install_stage1_toob(
    target_path: &Path,
    stage1_bin_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &Stage1InstallOptions,
) -> Result<Stage1InstallReport, OptionA2Error> {
    validate_factory_sector0(factory_sec0)?;

    let stage1_bytes = read_bounded_regular(
        stage1_bin_path,
        mzd_boot_layout::mzd1::MZD1_MAX_BYTES as u64,
    )?;
    let stage1_header = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&stage1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
    let stage1_sha256 = Sha256::hash_bytes(&stage1_bytes);
    if let Some(expected) = opts.expected_stage1_sha256
        && stage1_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stage 1 SHA-256 mismatch: got {stage1_sha256}, expected {expected}"
        )));
    }

    let stage1_sectors = stage1_bytes.len().div_ceil(SECTOR_SIZE) as u32;
    let (cmdline_sec, cmdline_payload_bytes) = build_cmdline_sector(&opts.cmdline)?;
    let cmdline_sector_sha256 = Sha256::hash_bytes(&cmdline_sec);
    let new_sec0 = build_option_a2_toob_sector(
        stage1_bytes.len() as u32,
        stage1_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);
    let tail_margin_sectors = FFX00_TOTAL_SECTORS - (LINUX7_KERNEL_START_SECTOR + stage1_sectors);
    if tail_margin_sectors < IBC_TAIL_HEADROOM_SECTORS {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "Stage 1 tail margin {tail_margin_sectors} < required {IBC_TAIL_HEADROOM_SECTORS}"
        )));
    }

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    let is_fresh_stock = cur_sec0 == *factory_sec0;
    if !is_fresh_stock && !(opts.allow_upgrade_from_option_a2 && is_valid_option_a2_toob(&cur_sec0))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match factory Sector 0 ({}) and upgrade is disallowed",
            Sha256::hash_bytes(factory_sec0)
        )));
    }

    if is_fresh_stock && opts.require_clean_canvas {
        let tail_start = ((STOCK_PROTECTED_LAST_SECTOR_INCL + 1) as u64) * (SECTOR_SIZE as u64);
        let tail_len = opened.size_bytes - tail_start;
        let tail_clean =
            check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;
        if !tail_clean {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "Layer 2 REFUSED: {} tail sectors {}..{} are not pure 0x{:02x} on fresh install",
                target_path.display(),
                STOCK_PROTECTED_LAST_SECTOR_INCL + 1,
                FFX00_TOTAL_SECTORS - 1,
                FFX_ERASED_FILL_BYTE
            )));
        }
    }

    let stock_before_sha256 = hash_stock_protected(&opened.file)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={STOCK_PROTECTED_LAST_SECTOR_INCL} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}"
        )));
    }

    let mzf1_outcome = if let Some(ref b1_path) = opts.boot1_path {
        Some(mzf1::ensure_mzf1_anchor(
            b1_path,
            factory_sec0,
            stock_before_sha256,
            opts.auth.allow_regular_file,
            opts.dry_run,
        )?)
    } else {
        None
    };

    if opts.dry_run {
        return Ok(Stage1InstallReport {
            dry_run: true,
            sector0_flipped: false,
            stage0_reverted_stock: false,
            stage1_header,
            stage1_bytes: stage1_bytes.len(),
            stage1_sectors,
            tail_margin_sectors,
            stage1_sha256,
            cmdline_sector_sha256,
            stock_protected_sha256: stock_before_sha256,
            old_sector0_sha256,
            new_sector0_sha256,
            mzf1_outcome,
        });
    }

    // STAGE 0 (Layer 6 Safe Update): revert Sector 0 to Stock BEFORE overwriting 8,192 / 8,208+
    let mut stage0_reverted_stock = false;
    if !is_fresh_stock {
        let factory_s0_sha = Sha256::hash_bytes(factory_sec0);
        write_all_at_offset(&opened.file, factory_sec0, 0)?;
        flush_and_drop_cache(&opened)?;
        let mut s0_check = [0u8; SECTOR_SIZE];
        read_exact_at_offset(&opened.file, &mut s0_check, 0)?;
        if Sha256::hash_bytes(&s0_check) != factory_s0_sha {
            return Err(OptionA2Error::IntegrityMismatch(
                "ABORTED BEFORE STAGE A: Stage-0 sector-0 revert to Stock failed readback"
                    .to_string(),
            ));
        }
        stage0_reverted_stock = true;
    }

    // STAGE A: write cmdline (8,192) + Stage 1 MZD1 image (8,208..), flush & SHA-256 readback verify!
    write_all_at_offset(
        &opened.file,
        &cmdline_sec,
        (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64),
    )?;
    write_sector_aligned_chunks(
        &opened.file,
        (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64),
        &[&stage1_bytes],
    )?;
    flush_and_drop_cache(&opened)?;

    let mut cmd_readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(
        &opened.file,
        &mut cmd_readback,
        (LINUX7_CMDLINE_SECTOR as u64) * (SECTOR_SIZE as u64),
    )?;
    if Sha256::hash_bytes(&cmd_readback) != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 cmdline sector 8,192 readback mismatch"
                .to_string(),
        ));
    }
    let stage1_readback_sha = hash_range(
        &opened.file,
        (LINUX7_KERNEL_START_SECTOR as u64) * (SECTOR_SIZE as u64),
        stage1_bytes.len() as u64,
    )?;
    if stage1_readback_sha != stage1_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 readback SHA-256 mismatch (got {stage1_readback_sha}, expected {stage1_sha256})"
        )));
    }
    let stock_after_a = hash_stock_protected(&opened.file)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(
            "ABORTED BEFORE SECTOR-0 FLIP: protected Stock 1..=7,788 changed during Stage A"
                .to_string(),
        ));
    }

    // STAGE B: atomic 512 B Sector 0 commit + readback verify!
    write_all_at_offset(&opened.file, &new_sec0, 0)?;
    flush_and_drop_cache(&opened)?;
    let mut final_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut final_sec0, 0)?;
    if Sha256::hash_bytes(&final_sec0) != new_sector0_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(
            "Stage 1 Sector 0 readback SHA-256 mismatch after atomic flip".to_string(),
        ));
    }
    let stock_final = hash_stock_protected(&opened.file)?;
    if stock_final != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(
            "protected Stock 1..=7,788 changed after Stage B".to_string(),
        ));
    }

    Ok(Stage1InstallReport {
        dry_run: false,
        sector0_flipped: true,
        stage0_reverted_stock,
        stage1_header,
        stage1_bytes: stage1_bytes.len(),
        stage1_sectors,
        tail_margin_sectors,
        stage1_sha256,
        cmdline_sector_sha256,
        stock_protected_sha256: stock_final,
        old_sector0_sha256,
        new_sector0_sha256,
        mzf1_outcome,
    })
}

/// Verified live Stage 1 `MZD1` SPL currently installed in `/dev/ffx00`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledStage1Info {
    pub header: mzd_boot_layout::mzd1::Mzd1Header,
    pub sha256: Digest,
}

/// Read-only inspection of `/dev/ffx00` returning the installed Stage 1 [`InstalledStage1Info`]
/// when Sector 0 points to a valid `MZD1` Stage 1 SPL (`Ok(None)` for factory Stock or legacy
/// Split-TOOB).
pub fn inspect_installed_stage1_mzd1(
    target_path: &Path,
) -> Result<Option<InstalledStage1Info>, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let Ok(table) = parse_toob_sector(&sec0) else {
        return Ok(None);
    };
    if table.entries.len() != 2 {
        return Ok(None);
    }
    let Some(k) = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL) else {
        return Ok(None);
    };
    if k.start_sector != LINUX7_KERNEL_START_SECTOR
        || (k.payload_bytes as usize) < mzd_boot_layout::mzd1::MZD1_MIN_BYTES
        || (k.payload_bytes as usize) > mzd_boot_layout::mzd1::MZD1_MAX_BYTES
    {
        return Ok(None);
    }
    let mut buf = vec![0u8; k.payload_bytes as usize];
    read_exact_at_offset(
        &opened.file,
        &mut buf,
        (k.start_sector as u64) * (SECTOR_SIZE as u64),
    )?;
    match mzd_boot_layout::mzd1::parse_and_verify_mzd1(&buf) {
        Ok(header) => Ok(Some(InstalledStage1Info {
            header,
            sha256: Sha256::hash_bytes(&buf),
        })),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod stage1_tests {
    use super::*;
    use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;
    use std::fs;

    fn make_synthetic_factory_ffx00(path: &Path) -> [u8; SECTOR_SIZE] {
        let mut img = vec![0xfeu8; FFX00_TOTAL_BYTES as usize];
        // Synthetic Stock kernel (sectors 1..=32), initrd (33..=40), cmdline (41..=41)
        let mut k = vec![0x11u8; 16 * 1024];
        let k_len = k.len() as u32;
        k[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        k[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        k[0x2c..0x30].copy_from_slice(&k_len.to_le_bytes());
        let initrd = b"070701synthetic-stock-initrd-bytes".to_vec();
        let cmd = b"console=ttymxc1,115200 video=mxcfb0:dev=ldb\0";

        let mut sec0 = [0u8; SECTOR_SIZE];
        sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        sec0[4..8].copy_from_slice(&3u32.to_le_bytes());
        let rows: [(u32, u32, u32, u32); 3] = [
            (
                TOOB_TYPE_KERNEL,
                k.len() as u32,
                1,
                (k.len() / SECTOR_SIZE) as u32,
            ),
            (TOOB_TYPE_INITRD, initrd.len() as u32, 33, 1),
            (TOOB_TYPE_CMDLINE, cmd.len() as u32, 41, 1),
        ];
        for (idx, (kind, payload_bytes, start_sector, num_sectors)) in rows.iter().enumerate() {
            let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
            sec0[off..off + 4].copy_from_slice(&kind.to_le_bytes());
            sec0[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
            sec0[off + 8..off + 12].copy_from_slice(&payload_bytes.to_le_bytes());
            sec0[off + 12..off + 16].copy_from_slice(&start_sector.to_le_bytes());
            sec0[off + 16..off + 20].copy_from_slice(&num_sectors.to_le_bytes());
        }
        img[0..SECTOR_SIZE].copy_from_slice(&sec0);
        img[SECTOR_SIZE..SECTOR_SIZE + k.len()].copy_from_slice(&k);
        img[33 * SECTOR_SIZE..33 * SECTOR_SIZE + initrd.len()].copy_from_slice(&initrd);
        img[41 * SECTOR_SIZE..41 * SECTOR_SIZE + cmd.len()].copy_from_slice(cmd);
        fs::write(path, &img).unwrap();
        sec0
    }

    #[test]
    fn stage1_toob_install_upgrade_inspect_and_stock_extract_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mzd-stage1-toob-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let ffx = dir.join("ffx00.img");
        let boot1 = dir.join("boot1.img");
        fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();
        let factory_sec0 = make_synthetic_factory_ffx00(&ffx);

        // 1. Extract Stock components directly from live ffx00 (zero redistribution!)
        let stock = extract_stock_components_from_ffx00(&ffx, &factory_sec0)
            .expect("extract stock components");
        assert_eq!(stock.stock_zimage.len(), 16 * 1024);
        assert!(stock.stock_initrd.starts_with(b"070701"));
        assert_eq!(
            stock.stock_cmdline,
            "console=ttymxc1,115200 video=mxcfb0:dev=ldb"
        );
        assert!(inspect_installed_stage1_mzd1(&ffx).unwrap().is_none());

        // 2. Install Stage 1 v1.0.0 into ffx00
        let s1_v1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0xaau8; 76 * 1024]);
        let s1_v1_path = dir.join("mzd-stage1-v1.bin");
        fs::write(&s1_v1_path, &s1_v1).unwrap();
        let s1_v1_sha = Sha256::hash_bytes(&s1_v1);

        let rep1 = install_stage1_toob(
            &ffx,
            &s1_v1_path,
            &factory_sec0,
            &Stage1InstallOptions {
                cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                expected_stock_sha256: None,
                expected_stage1_sha256: Some(s1_v1_sha),
                boot1_path: Some(boot1.clone()),
                require_clean_canvas: true,
                allow_upgrade_from_option_a2: false,
                dry_run: false,
                auth: WriteSafetyAuth {
                    allow_regular_file: true,
                    human_signoff_and_backup: false,
                    confirmed_device_size: None,
                },
            },
        )
        .expect("install Stage 1 v1.0.0");
        assert!(rep1.sector0_flipped);
        assert!(!rep1.stage0_reverted_stock);
        assert_eq!(rep1.stage1_header.semver_string(), "1.0.0");
        assert!(rep1.tail_margin_sectors >= 64);

        // Live inspect reads MZD1 v1.0.0 + exact SHA-256!
        let info1 = inspect_installed_stage1_mzd1(&ffx)
            .unwrap()
            .expect("Stage 1 detected");
        assert_eq!(info1.header.semver_string(), "1.0.0");
        assert_eq!(info1.sha256, s1_v1_sha);

        // Protected Stock 1..=7,788 can STILL be extracted via factory_sec0 even after Stage 1 flash!
        let stock_after = extract_stock_components_from_ffx00(&ffx, &factory_sec0)
            .expect("extract stock after Stage 1 install");
        assert_eq!(stock_after.stock_zimage, stock.stock_zimage);
        assert_eq!(stock_after.stock_initrd, stock.stock_initrd);

        // 3. Upgrade to Stage 1 v1.1.0 triggers Stage-0 Stock-first revert!
        let s1_v2 = build_synthetic_mzd1_image(1, 1, 0, 1, &vec![0xbbu8; 79 * 1024]);
        let s1_v2_path = dir.join("mzd-stage1-v2.bin");
        fs::write(&s1_v2_path, &s1_v2).unwrap();
        let s1_v2_sha = Sha256::hash_bytes(&s1_v2);

        let rep2 = install_stage1_toob(
            &ffx,
            &s1_v2_path,
            &factory_sec0,
            &Stage1InstallOptions {
                cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                expected_stock_sha256: Some(rep1.stock_protected_sha256),
                expected_stage1_sha256: Some(s1_v2_sha),
                boot1_path: Some(boot1.clone()),
                require_clean_canvas: true,
                allow_upgrade_from_option_a2: true,
                dry_run: false,
                auth: WriteSafetyAuth {
                    allow_regular_file: true,
                    human_signoff_and_backup: false,
                    confirmed_device_size: None,
                },
            },
        )
        .expect("upgrade Stage 1 v1.1.0");
        assert!(rep2.stage0_reverted_stock);
        assert_eq!(rep2.stage1_header.semver_string(), "1.1.0");
        let info2 = inspect_installed_stage1_mzd1(&ffx)
            .unwrap()
            .expect("Stage 1 v1.1.0 detected");
        assert_eq!(info2.header.semver_string(), "1.1.0");
        assert_eq!(info2.sha256, s1_v2_sha);

        // 4. Tampered MZD1 CRC fails closed BEFORE touching Sector 0!
        let mut bad_s1 = s1_v2;
        bad_s1[0x90] ^= 0x55;
        let bad_path = dir.join("mzd-stage1-bad.bin");
        fs::write(&bad_path, &bad_s1).unwrap();
        assert!(
            install_stage1_toob(
                &ffx,
                &bad_path,
                &factory_sec0,
                &Stage1InstallOptions {
                    cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                    expected_stock_sha256: None,
                    expected_stage1_sha256: None,
                    boot1_path: Some(boot1),
                    require_clean_canvas: true,
                    allow_upgrade_from_option_a2: true,
                    dry_run: false,
                    auth: WriteSafetyAuth {
                        allow_regular_file: true,
                        human_signoff_and_backup: false,
                        confirmed_device_size: None,
                    },
                },
            )
            .is_err()
        );
        // Live ffx00 remains untouched on v1.1.0!
        assert_eq!(
            inspect_installed_stage1_mzd1(&ffx).unwrap().unwrap().sha256,
            s1_v2_sha
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
