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
/// Minimum plausible `/dev/ffx00` capacity (`8 MiB` = `16,384` sectors).
pub const FFX00_MIN_TOTAL_SECTORS: u32 = 16_384;
/// Maximum plausible `/dev/ffx00` capacity (`128 MiB` = `262,144` sectors).
pub const FFX00_MAX_TOTAL_SECTORS: u32 = 262_144;
pub const FFX00_MIN_TOTAL_BYTES: u64 = (FFX00_MIN_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);
pub const FFX00_MAX_TOTAL_BYTES: u64 = (FFX00_MAX_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);
/// Trailing FlashFX guard sectors preserved read-only past factory `TOOB` entries (`5` sectors,
/// matching Mazda `74.00.324A`'s empirical `7,784 + 5 = 7,789` -> `1..=7,788` boundary).
pub const STOCK_TAIL_GUARD_SECTORS: u32 = 5;
/// Alignment boundary for `type=2` cmdline placement past Stock (`512` sectors = `256 KiB`;
/// aligns Mazda `74.00.324A`'s `7,789` cleanly to exact `8,192`).
pub const FFX00_SLOT_ALIGN_SECTORS: u32 = 512;
/// Offset in sectors from `cmdline_sector` to 16-sector (`8 KiB`) aligned `type=0` payload start
/// (`16` sectors -> `8,192 + 16 = 8,208` on `74.00.324A`).
pub const FFX00_PAYLOAD_OFFSET_FROM_CMDLINE: u32 = 16;

/// Reference Mazda `74.00.324A` total sector count (`22,908,928 / 512`). Runtime code MUST derive
/// capacity dynamically via [`probe_ffx00_size_bytes`] / [`Ffx00Layout`]; kept for `74.00.324A`
/// reference assertions and offline fixtures.
pub const FFX00_TOTAL_SECTORS: u32 = 44_744;
/// Reference Mazda `74.00.324A` total byte length (`22,908,928` B).
pub const FFX00_TOTAL_BYTES: u64 = (FFX00_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);

/// First Stock 3.0.35 protected sector (inclusive).
pub const STOCK_PROTECTED_FIRST_SECTOR: u32 = 1;
/// Reference Mazda `74.00.324A` last Stock protected sector (inclusive; `7,783` + 5-sector tail).
pub const STOCK_PROTECTED_LAST_SECTOR_INCL: u32 = 7_788;
/// Reference Mazda `74.00.324A` protected sector count (`7,788` sectors = `3,987,456` bytes).
pub const STOCK_PROTECTED_SECTOR_COUNT: u32 =
    STOCK_PROTECTED_LAST_SECTOR_INCL - STOCK_PROTECTED_FIRST_SECTOR + 1;

/// Reference Mazda `74.00.324A` `type=2` cmdline sector (`8,192`); derived dynamically in [`Ffx00Layout`].
pub const LINUX7_CMDLINE_SECTOR: u32 = 8_192;
/// Reference Mazda `74.00.324A` `type=0` payload start sector (`8,208`); derived dynamically in [`Ffx00Layout`].
pub const LINUX7_KERNEL_START_SECTOR: u32 = 8_208;
/// Mandatory unused tail headroom before live `total_sectors` defeating the IBC
/// `0x00912af8` (`mov r5, #1`) FlashFX bulk-read off-by-one OOB bug across `spp in {1,2,4,8,16}`.
pub const IBC_TAIL_HEADROOM_SECTORS: u32 = 64;
/// Reference Mazda `74.00.324A` maximum exclusive end sector (`44,680`).
pub const LINUX7_MAX_END_SECTOR_EXCL: u32 = FFX00_TOTAL_SECTORS - IBC_TAIL_HEADROOM_SECTORS;
/// Reference Mazda `74.00.324A` maximum payload sectors (`36,472`).
pub const LINUX7_MAX_KERNEL_SECTORS: u32 = LINUX7_MAX_END_SECTOR_EXCL - LINUX7_KERNEL_START_SECTOR;
/// Reference Mazda `74.00.324A` maximum payload bytes (`18,673,664`).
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

/// Dynamic, per-vehicle `/dev/ffx00` FlashFX geometry derived strictly from the vehicle's own
/// parsed factory Sector 0 `TOOB` and live `/dev/ffx00` block-device capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ffx00Layout {
    pub total_sectors: u32,
    pub stock_first_sector: u32,
    /// Exclusive end sector of factory Stock `TOOB` payload entries (`max(start + num)`).
    pub stock_entries_end_excl: u32,
    /// Exclusive end sector of the read-only protected Stock region hashed before & after writes
    /// (`stock_first_sector..stock_protected_end_excl`).
    pub stock_protected_end_excl: u32,
    /// 1-sector NUL-terminated `type=2` cmdline start sector (`512`-sector aligned past Stock).
    pub cmdline_sector: u32,
    /// 16-sector (`8 KiB`) aligned `type=0` Stage 1 / kernel start sector (`cmdline_sector + 16`).
    pub payload_start_sector: u32,
    /// Maximum exclusive end sector leaving `>= 64` tail sectors for IBC `0x00912af8` safety.
    pub max_end_sector_excl: u32,
}

impl Ffx00Layout {
    /// Exact reference layout for Mazda `74.00.324A` (`44,744` sectors, Stock `1..=7,788`,
    /// cmdline `8,192`, payload `8,208..44,680`).
    pub const fn reference_74() -> Self {
        Self {
            total_sectors: FFX00_TOTAL_SECTORS,
            stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
            stock_entries_end_excl: STOCK_EMBED_SECTOR_COUNT,
            stock_protected_end_excl: STOCK_PROTECTED_LAST_SECTOR_INCL + 1,
            cmdline_sector: LINUX7_CMDLINE_SECTOR,
            payload_start_sector: LINUX7_KERNEL_START_SECTOR,
            max_end_sector_excl: LINUX7_MAX_END_SECTOR_EXCL,
        }
    }

    /// Derive a dynamic, IBC-safe [`Ffx00Layout`] strictly from a factory Sector 0 `TOOB` and
    /// live `/dev/ffx00` `total_sectors`.
    pub fn from_factory_toob(
        factory_sector0: &[u8],
        total_sectors: u32,
    ) -> Result<(ToobTable, Self), OptionA2Error> {
        if !(FFX00_MIN_TOTAL_SECTORS..=FFX00_MAX_TOTAL_SECTORS).contains(&total_sectors) {
            return Err(OptionA2Error::InvalidInput(format!(
                "/dev/ffx00 total_sectors {total_sectors} outside plausible range [{FFX00_MIN_TOTAL_SECTORS}, {FFX00_MAX_TOTAL_SECTORS}]"
            )));
        }
        let table = parse_toob_sector_for_total(factory_sector0, total_sectors)?;
        if is_valid_option_a2_toob_for_total(factory_sector0, total_sectors) {
            return Err(OptionA2Error::InvalidInput(
                "factory sector 0 appears to be an Option A2 / Stage 1 TOOB rather than factory Stock"
                    .to_string(),
            ));
        }

        let max_end_sector_excl = total_sectors
            .checked_sub(IBC_TAIL_HEADROOM_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::IbcReadBugRisk("device too small for IBC tail headroom".to_string())
            })?;

        let mut has_kernel = false;
        let mut stock_entries_end_excl = 0u32;
        for (idx, e) in table.entries.iter().enumerate() {
            let end = e.end_sector_excl().ok_or_else(|| {
                OptionA2Error::InvalidInput(format!("factory sector0 entry[{idx}] sector overflow"))
            })?;
            if e.start_sector < STOCK_PROTECTED_FIRST_SECTOR || end > max_end_sector_excl {
                return Err(OptionA2Error::InvalidInput(format!(
                    "factory sector0 entry[{idx}] range [{}..{end}) escapes safe Stock range 1..{max_end_sector_excl}",
                    e.start_sector
                )));
            }
            if e.kind == TOOB_TYPE_KERNEL {
                if e.start_sector >= FFX00_SLOT_ALIGN_SECTORS {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "factory sector0 type=0 kernel starts at {} >= {FFX00_SLOT_ALIGN_SECTORS} (not a factory Stock TOOB)",
                        e.start_sector
                    )));
                }
                has_kernel = true;
            }
            stock_entries_end_excl = stock_entries_end_excl.max(end);
        }
        if !has_kernel {
            return Err(OptionA2Error::InvalidInput(
                "factory sector0 missing type=0 kernel entry".to_string(),
            ));
        }

        let stock_protected_end_excl = stock_entries_end_excl
            .checked_add(STOCK_TAIL_GUARD_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("stock protected end overflow".to_string())
            })?;
        let cmdline_sector = align_up_u32(stock_protected_end_excl, FFX00_SLOT_ALIGN_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("cmdline sector alignment overflow".to_string())
            })?;
        let payload_start_sector = cmdline_sector
            .checked_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("payload start sector overflow".to_string())
            })?;

        if stock_protected_end_excl >= max_end_sector_excl
            || payload_start_sector.saturating_add(16) > max_end_sector_excl
        {
            return Err(OptionA2Error::IbcReadBugRisk(format!(
                "factory Stock ceiling {stock_entries_end_excl} leaves insufficient tail room before IBC cap {max_end_sector_excl} (payload_start={payload_start_sector})"
            )));
        }
        simulate_ibc_ffx_read_ok(cmdline_sector, 1, total_sectors)?;

        Ok((
            table,
            Self {
                total_sectors,
                stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
                stock_entries_end_excl,
                stock_protected_end_excl,
                cmdline_sector,
                payload_start_sector,
                max_end_sector_excl,
            },
        ))
    }

    pub const fn total_bytes(&self) -> u64 {
        (self.total_sectors as u64) * (SECTOR_SIZE as u64)
    }

    pub const fn stock_protected_last_sector_incl(&self) -> u32 {
        self.stock_protected_end_excl - 1
    }

    pub const fn stock_protected_sector_count(&self) -> u32 {
        self.stock_protected_end_excl - self.stock_first_sector
    }

    pub const fn stock_embed_bytes(&self) -> usize {
        (self.stock_entries_end_excl as usize) * SECTOR_SIZE
    }

    pub const fn max_payload_sectors(&self) -> u32 {
        self.max_end_sector_excl - self.payload_start_sector
    }

    pub const fn max_payload_bytes(&self) -> usize {
        (self.max_payload_sectors() as usize) * SECTOR_SIZE
    }
}

/// Summary returned by [`inspect_target`].
#[derive(Debug, Clone)]
pub struct InspectReport {
    pub size_bytes: u64,
    pub total_sectors: u32,
    /// Dynamic exclusive end of protected Stock sectors (`1..stock_protected_end_excl`).
    pub stock_protected_end_excl: u32,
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

/// Parse and structurally validate a 512-byte sector-0 `"TOOB"` block against a dynamic
/// `/dev/ffx00` `total_sectors` capacity.
pub fn parse_toob_sector_for_total(
    sector0: &[u8],
    total_sectors: u32,
) -> Result<ToobTable, OptionA2Error> {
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
        if entry.start_sector == 0 || entry.num_sectors == 0 || end > total_sectors {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] range [{}..{end}) outside 1..{total_sectors}",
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

/// Parse and structurally validate a 512-byte sector-0 `"TOOB"` block (bounded by
/// [`FFX00_MAX_TOTAL_SECTORS`]; prefer [`parse_toob_sector_for_total`] whenever live device
/// capacity is known).
pub fn parse_toob_sector(sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    parse_toob_sector_for_total(sector0, FFX00_MAX_TOTAL_SECTORS)
}

/// Validate that a 512-byte factory sector-0 backup is a legitimate Stock 3.0.35 `TOOB` against a
/// dynamic `/dev/ffx00` `total_sectors` capacity.
pub fn validate_factory_sector0_for_total(
    factory_sector0: &[u8],
    total_sectors: u32,
) -> Result<(ToobTable, Ffx00Layout), OptionA2Error> {
    Ffx00Layout::from_factory_toob(factory_sector0, total_sectors)
}

/// Validate that a 512-byte factory sector-0 backup is a legitimate Stock 3.0.35 `TOOB` (structural
/// check without live `/dev/ffx00` size; rejects Option A2 / Stage 1 tables, shifted `type=0`
/// kernels starting at `>= 512`, and missing `type=0` kernel). Prefer
/// [`validate_factory_sector0_for_total`] whenever live capacity is known.
pub fn validate_factory_sector0(factory_sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    let (table, _layout) =
        Ffx00Layout::from_factory_toob(factory_sector0, FFX00_MAX_TOTAL_SECTORS)?;
    Ok(table)
}

/// Validate that `zimage_dtb` is a valid ARM32 `zImage` with an appended FDT (`CONFIG_ARM_APPENDED_DTB=y`)
/// that fits within the dynamic [`Ffx00Layout`] ceiling (leaving `>= 64` tail sectors!).
pub fn validate_zimage_dtb_for_layout(
    zimage_dtb: &[u8],
    layout: &Ffx00Layout,
) -> Result<u32, OptionA2Error> {
    let max_bytes = layout.max_payload_bytes();
    if zimage_dtb.len() < LINUX7_MIN_KERNEL_BYTES || zimage_dtb.len() > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "Linux 7 zImage-dtb size {} bytes outside safe Option A2 window [{LINUX7_MIN_KERNEL_BYTES}, {max_bytes}] (IBC 0x00912af8 headroom)",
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
    if num_sectors > layout.max_payload_sectors() {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "payload requires {num_sectors} sectors (> max {})",
            layout.max_payload_sectors()
        )));
    }
    simulate_ibc_ffx_read_ok(
        layout.payload_start_sector,
        num_sectors,
        layout.total_sectors,
    )?;
    Ok(num_sectors)
}

/// Validate `zimage_dtb` against the reference `74.00.324A` layout (convenience wrapper; runtime
/// installers use [`validate_zimage_dtb_for_layout`] against live [`Ffx00Layout`]).
pub fn validate_zimage_dtb(zimage_dtb: &[u8]) -> Result<u32, OptionA2Error> {
    validate_zimage_dtb_for_layout(zimage_dtb, &Ffx00Layout::reference_74())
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

/// Build and IBC-simulate the fail-closed 2-entry Option A2 / Stage 1 sector-0 `TOOB` against a
/// dynamic [`Ffx00Layout`].
pub fn build_option_a2_toob_sector_for_layout(
    layout: &Ffx00Layout,
    zimage_bytes: u32,
    zimage_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    if zimage_bytes == 0 || zimage_sectors == 0 || zimage_sectors > layout.max_payload_sectors() {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 kernel geometry bytes={zimage_bytes} sectors={zimage_sectors} (max {})",
            layout.max_payload_sectors()
        )));
    }
    if cmdline_payload_bytes == 0 || cmdline_payload_bytes as usize > SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 cmdline payload_bytes={cmdline_payload_bytes}"
        )));
    }
    simulate_ibc_ffx_read_ok(
        layout.payload_start_sector,
        zimage_sectors,
        layout.total_sectors,
    )?;
    simulate_ibc_ffx_read_ok(layout.cmdline_sector, 1, layout.total_sectors)?;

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
            start_sector: layout.payload_start_sector,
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
            start_sector: layout.cmdline_sector,
            num_sectors: 1,
        },
    );

    let parsed = parse_toob_sector_for_total(&sec0, layout.total_sectors)?;
    if parsed.entries.len() != 2 {
        return Err(OptionA2Error::IntegrityMismatch(
            "constructed Option A2 TOOB failed round-trip entry count check".to_string(),
        ));
    }
    Ok(sec0)
}

/// Build the 2-entry Option A2 sector-0 `TOOB` against the reference `74.00.324A` layout.
pub fn build_option_a2_toob_sector(
    zimage_bytes: u32,
    zimage_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    build_option_a2_toob_sector_for_layout(
        &Ffx00Layout::reference_74(),
        zimage_bytes,
        zimage_sectors,
        cmdline_payload_bytes,
    )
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

/// Build and IBC-simulate the fail-closed **3-entry Phase 2B Split-TOOB** sector-0 header against
/// a dynamic [`Ffx00Layout`].
pub fn build_split_toob_sector_for_layout(
    layout: &Ffx00Layout,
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
    let kernel_end_excl = layout
        .payload_start_sector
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
    if initrd_end_excl > layout.max_end_sector_excl {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "Split-TOOB initrd end_excl {initrd_end_excl} exceeds safe IBC cap {} (leaves < {IBC_TAIL_HEADROOM_SECTORS} tail sectors)",
            layout.max_end_sector_excl
        )));
    }
    if cmdline_payload_bytes == 0 || cmdline_payload_bytes as usize > SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Split-TOOB cmdline payload_bytes={cmdline_payload_bytes}"
        )));
    }

    simulate_ibc_ffx_read_ok(
        layout.payload_start_sector,
        kernel_sectors,
        layout.total_sectors,
    )?;
    simulate_ibc_ffx_read_ok(layout.cmdline_sector, 1, layout.total_sectors)?;
    simulate_ibc_ffx_read_ok(initrd_start_sector, initrd_sectors, layout.total_sectors)?;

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
            start_sector: layout.payload_start_sector,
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
            start_sector: layout.cmdline_sector,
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

    let parsed = parse_toob_sector_for_total(&sec0, layout.total_sectors)?;
    if parsed.entries.len() != 3 {
        return Err(OptionA2Error::IntegrityMismatch(
            "constructed Split-TOOB failed round-trip entry count check".to_string(),
        ));
    }
    Ok(sec0)
}

/// Build a 3-entry Split-TOOB against the reference `74.00.324A` layout.
pub fn build_split_toob_sector(
    kernel_bytes: u32,
    kernel_sectors: u32,
    initrd_start_sector: u32,
    initrd_bytes: u32,
    initrd_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    build_split_toob_sector_for_layout(
        &Ffx00Layout::reference_74(),
        kernel_bytes,
        kernel_sectors,
        initrd_start_sector,
        initrd_bytes,
        initrd_sectors,
        cmdline_payload_bytes,
    )
}

/// Return `true` iff `sector0` matches an existing valid Option A2 / Stage 1 / Split-TOOB table
/// inside the dynamic `[512 .. total_sectors - 64)` slot window.
pub fn is_valid_option_a2_toob_for_total(sector0: &[u8], total_sectors: u32) -> bool {
    let Ok(table) = parse_toob_sector_for_total(sector0, total_sectors) else {
        return false;
    };
    let max_end_excl = total_sectors.saturating_sub(IBC_TAIL_HEADROOM_SECTORS);
    let k = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL);
    let c = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);
    let i = table.entries.iter().find(|e| e.kind == TOOB_TYPE_INITRD);
    match (table.entries.len(), k, c, i) {
        (2, Some(k), Some(c), None) => {
            let Some(k_end) = k.end_sector_excl() else {
                return false;
            };
            c.num_sectors == 1
                && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
                && c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
                && k.start_sector
                    == c.start_sector
                        .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
                && k_end <= max_end_excl
        }
        (3, Some(k), Some(c), Some(i)) => {
            let Some(k_end) = k.end_sector_excl() else {
                return false;
            };
            let Some(i_end) = i.end_sector_excl() else {
                return false;
            };
            c.num_sectors == 1
                && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
                && c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
                && k.start_sector
                    == c.start_sector
                        .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
                && (k.payload_bytes as usize) <= SPLIT_KERNEL_MAX_BYTES
                && i.start_sector >= k_end
                && i.start_sector.is_multiple_of(SPLIT_INITRD_ALIGN_SECTORS)
                && i_end <= max_end_excl
        }
        _ => false,
    }
}

/// Convenience wrapper checking [`is_valid_option_a2_toob_for_total`] against [`FFX00_MAX_TOTAL_SECTORS`].
pub fn is_valid_option_a2_toob(sector0: &[u8]) -> bool {
    is_valid_option_a2_toob_for_total(sector0, FFX00_MAX_TOTAL_SECTORS)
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
/// Linux `BLKGETSIZE64`: `_IOR(0x12, 114, size_t)` — note kernel UAPI encodes `sizeof(size_t)`
/// (4 on ARM32 -> `0x80041272`, 8 on 64-bit -> `0x80081272`) while always writing a `u64` byte size!
#[cfg(target_os = "linux")]
const BLKGETSIZE64: usize = 0x8000_1272 | (std::mem::size_of::<usize>() << 16);

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn ioctl(fd: i32, request: usize, ...) -> i32;
}

struct OpenedTarget {
    file: File,
    size_bytes: u64,
    total_sectors: u32,
    is_block_device: bool,
}

fn probe_opened_size_bytes(
    file: &mut File,
    path: &Path,
    is_block_device: bool,
) -> Result<u64, OptionA2Error> {
    #[cfg(target_os = "linux")]
    if is_block_device {
        use std::os::fd::AsRawFd;
        let mut blk_bytes: u64 = 0;
        // SAFETY: Valid open block-device fd and aligned `u64` output pointer for `BLKGETSIZE64`.
        let rc = unsafe { ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut blk_bytes as *mut u64) };
        if rc == 0 && blk_bytes > 0 {
            return Ok(blk_bytes);
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let sys_size = Path::new("/sys/block").join(name).join("size");
            if let Ok(txt) = std::fs::read_to_string(&sys_size)
                && let Ok(sectors) = txt.trim().parse::<u64>()
                && sectors > 0
                && let Some(bytes) = sectors.checked_mul(SECTOR_SIZE as u64)
            {
                return Ok(bytes);
            }
        }
    }
    let _ = is_block_device;
    file.seek(SeekFrom::End(0))
        .map_err(|e| OptionA2Error::Io(format!("seek(END) {}: {e}", path.display())))
}

/// Strictly read-only block-device / regular-file size discovery (no `/dev/ffx00` `[8, 128] MiB`
/// range gate), used for read-only `/dev/mmcblk0` and Guard #3 `/dev/ffx00` geometry probing so
/// out-of-range `/dev/ffx00` sizes surface as `CMU-FFX-02` (`Ffx00Geometry`) rather than
/// `CMU-FFX-01` (`Ffx00Unreadable`).
pub(crate) fn probe_block_device_size_bytes_ro(path: &Path) -> Result<u64, OptionA2Error> {
    let sym_meta = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym_meta.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink target: {}",
            path.display()
        )));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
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
    let is_block = ft.is_block_device();
    if !is_block && !ft.is_file() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block/non-regular target: {}",
            path.display()
        )));
    }
    probe_opened_size_bytes(&mut file, path, is_block)
}

/// Strictly read-only live `/dev/ffx00` (or mock image) capacity discovery using Linux
/// `BLKGETSIZE64`, `/sys/block/<name>/size` fallback, and `lseek(SEEK_END)`.
pub fn probe_ffx00_size_bytes(path: &Path) -> Result<u64, OptionA2Error> {
    Ok(open_target(path, false, None)?.size_bytes)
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

    let size_bytes = probe_opened_size_bytes(&mut file, path, is_block_device)?;
    if !(FFX00_MIN_TOTAL_BYTES..=FFX00_MAX_TOTAL_BYTES).contains(&size_bytes)
        || !size_bytes.is_multiple_of(SECTOR_SIZE as u64)
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "target {} size {size_bytes} bytes is invalid (must be a 512-byte multiple in [{FFX00_MIN_TOTAL_BYTES}, {FFX00_MAX_TOTAL_BYTES}])",
            path.display()
        )));
    }
    let total_sectors = (size_bytes / (SECTOR_SIZE as u64)) as u32;

    if writable {
        let auth = auth.unwrap_or_default();
        if is_block_device {
            if !auth.human_signoff_and_backup {
                return Err(OptionA2Error::SafetyInterlock(
                    "live block-device write requires explicit `--i-have-human-signoff-and-backup`"
                        .to_string(),
                ));
            }
            if auth.confirmed_device_size != Some(size_bytes) {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "live block-device write requires `--confirm-device-size {size_bytes}`"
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
        total_sectors,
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

fn hash_stock_protected_range(
    file: &File,
    stock_protected_end_excl: u32,
) -> Result<Digest, OptionA2Error> {
    if stock_protected_end_excl <= STOCK_PROTECTED_FIRST_SECTOR {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid stock_protected_end_excl {stock_protected_end_excl}"
        )));
    }
    let count = stock_protected_end_excl - STOCK_PROTECTED_FIRST_SECTOR;
    hash_range(
        file,
        (STOCK_PROTECTED_FIRST_SECTOR as u64) * (SECTOR_SIZE as u64),
        (count as u64) * (SECTOR_SIZE as u64),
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
    let opened = open_target(target_path, false, None)?;
    let (_tbl, layout) = validate_factory_sector0_for_total(&factory_sec0, opened.total_sectors)?;
    let stock_protected_sha =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;

    let mut out = vec![0u8; layout.stock_embed_bytes()];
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
    if !opts.embed_stock_cpio {
        return Err(OptionA2Error::SafetyInterlock(
            "embed_stock_cpio = true is mandatory for Split-TOOB installs so Zero-USB Uninstall and Boot Mazda Connect remain intact across OS overwrites".to_string(),
        ));
    }

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_factory_tbl, layout) =
        validate_factory_sector0_for_total(&factory_sec0, opened.total_sectors)?;

    let kernel_dtb = read_bounded_regular(kernel_dtb_path, SPLIT_KERNEL_MAX_BYTES as u64)?;
    let kernel_sectors = validate_zimage_dtb_for_layout(&kernel_dtb, &layout)?;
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

    let base_initramfs =
        read_bounded_regular(base_initramfs_path, layout.max_payload_bytes() as u64)?;
    cpio::validate_initramfs_magic(&base_initramfs)?;
    let base_initramfs_sha256 = Sha256::hash_bytes(&base_initramfs);
    if let Some(expected) = opts.expected_initramfs_sha256
        && base_initramfs_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB base initramfs SHA-256 mismatch: got {base_initramfs_sha256}, expected {expected}"
        )));
    }

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    let is_fresh_stock = cur_sec0.as_slice() == factory_sec0.as_slice();
    if !is_fresh_stock
        && !(opts.allow_upgrade_from_option_a2
            && is_valid_option_a2_toob_for_total(&cur_sec0, opened.total_sectors))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match --factory-sector0 ({}) (pass --allow-upgrade to update an existing Option A2/Split-TOOB slot)",
            Sha256::hash_bytes(&factory_sec0)
        )));
    }

    // Layer 2: clean-canvas tail check on fresh installs (no clobbering unknown tail data!)
    if is_fresh_stock && opts.require_clean_canvas {
        let tail_start = (layout.stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
        let tail_len = opened.size_bytes - tail_start;
        let tail_clean =
            check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;
        if !tail_clean {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "Layer 2 REFUSED: {} tail sectors {}..{} are not pure 0x{:02x} on fresh install",
                target_path.display(),
                layout.stock_protected_end_excl,
                layout.total_sectors - 1,
                FFX_ERASED_FILL_BYTE
            )));
        }
    }

    let stock_before_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}",
            layout.stock_protected_last_sector_incl()
        )));
    }

    // Read user's own Stock 0..stock_entries_end_excl (factory_sec0 || live Stock sectors) — zero blobs in git!
    let mut stock_embed = vec![0u8; layout.stock_embed_bytes()];
    stock_embed[..SECTOR_SIZE].copy_from_slice(&factory_sec0);
    read_exact_at_offset(
        &opened.file,
        &mut stock_embed[SECTOR_SIZE..],
        SECTOR_SIZE as u64,
    )?;

    // Layer 4: optional verified backup of user's own Stock image onto USB before any flash write!
    if let Some(ref backup_path) = opts.backup_stock_out
        && !opts.dry_run
    {
        write_atomic_regular_backup(backup_path, &stock_embed)?;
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
        let trailer = cpio::build_stock_cpio_trailer(&stock_embed, cpio::STOCK_EMBED_CPIO_PATH)?;
        (&concat_pad_zeros[..pad_n], trailer)
    } else {
        (&[], Vec::new())
    };
    drop(stock_embed);

    let initrd_total_bytes = base_initramfs.len() + pad_slice.len() + stock_trailer.len();
    let initrd_sectors = initrd_total_bytes.div_ceil(SECTOR_SIZE) as u32;
    let initrd_start_sector = align_up_u32(
        layout.payload_start_sector + kernel_sectors,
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
    let new_sec0 = build_split_toob_sector_for_layout(
        &layout,
        kernel_dtb.len() as u32,
        kernel_sectors,
        initrd_start_sector,
        initrd_total_bytes as u32,
        initrd_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);
    let tail_margin_sectors = layout.total_sectors - (initrd_start_sector + initrd_sectors);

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

    // ── STAGE 0 (Layer 6 Safe Update): Revert sector 0 to Stock BEFORE touching custom slot ──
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

    // ── STAGE A: Write cmdline, kernel, and concatenated type=1 initrd ──
    let cmd_offset = (layout.cmdline_sector as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&opened.file, &cmdline_sec, cmd_offset)?;

    let kern_offset = (layout.payload_start_sector as u64) * (SECTOR_SIZE as u64);
    write_sector_aligned_chunks(&opened.file, kern_offset, &[&kernel_dtb])?;

    let initrd_offset = (initrd_start_sector as u64) * (SECTOR_SIZE as u64);
    write_sector_aligned_chunks(
        &opened.file,
        initrd_offset,
        &[&base_initramfs, pad_slice, &stock_trailer],
    )?;

    flush_and_drop_cache(&opened)?;

    // Full Stage-A readback verification BEFORE touching sector 0!
    let stock_after_a = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stock protected sectors 1..={} changed during Stage A (before={stock_before_sha256}, after={stock_after_a})",
            layout.stock_protected_last_sector_incl()
        )));
    }
    let cmd_readback = hash_range(&opened.file, cmd_offset, SECTOR_SIZE as u64)?;
    if cmd_readback != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: cmdline sector {} readback mismatch (got {cmd_readback}, expected {cmdline_sector_sha256})",
            layout.cmdline_sector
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
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);
    let table = parse_toob_sector_for_total(&sec0, opened.total_sectors)?;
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

    let factory_layout = if let Some(fs0_path) = factory_sector0_path {
        let expected_s0 = read_bounded_regular(fs0_path, SECTOR_SIZE as u64)?;
        let (_tbl, lay) = validate_factory_sector0_for_total(&expected_s0, opened.total_sectors)?;
        Some((expected_s0, lay))
    } else {
        None
    };

    let (expected_cmd_start, expected_kern_start, stock_protected_end_excl) =
        if let Some((_, ref lay)) = factory_layout {
            (
                lay.cmdline_sector,
                lay.payload_start_sector,
                lay.stock_protected_end_excl,
            )
        } else {
            if cmd.start_sector < FFX00_SLOT_ALIGN_SECTORS
                || !cmd.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
            {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "Split-TOOB type=2 start {} is not aligned past Stock",
                    cmd.start_sector
                )));
            }
            let stock_end = if cmd.start_sector == LINUX7_CMDLINE_SECTOR {
                STOCK_PROTECTED_LAST_SECTOR_INCL + 1
            } else {
                cmd.start_sector
            };
            (
                cmd.start_sector,
                cmd.start_sector + FFX00_PAYLOAD_OFFSET_FROM_CMDLINE,
                stock_end,
            )
        };

    let layout_for_val = Ffx00Layout {
        total_sectors: opened.total_sectors,
        stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
        stock_entries_end_excl: stock_protected_end_excl.saturating_sub(STOCK_TAIL_GUARD_SECTORS),
        stock_protected_end_excl,
        cmdline_sector: expected_cmd_start,
        payload_start_sector: expected_kern_start,
        max_end_sector_excl: opened
            .total_sectors
            .saturating_sub(IBC_TAIL_HEADROOM_SECTORS),
    };

    let kernel_dtb = read_bounded_regular(kernel_dtb_path, SPLIT_KERNEL_MAX_BYTES as u64)?;
    let expected_kernel_sectors = validate_zimage_dtb_for_layout(&kernel_dtb, &layout_for_val)?;
    let expected_kernel_sha = Sha256::hash_bytes(&kernel_dtb);

    let base_initramfs = read_bounded_regular(
        base_initramfs_path,
        layout_for_val.max_payload_bytes() as u64,
    )?;
    cpio::validate_initramfs_magic(&base_initramfs)?;
    let expected_base_sha = Sha256::hash_bytes(&base_initramfs);

    if kern.start_sector != expected_kern_start
        || kern.num_sectors != expected_kernel_sectors
        || kern.payload_bytes as usize != kernel_dtb.len()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB type=0 mismatch: got start={} secs={} bytes={}, expected start={expected_kern_start} secs={expected_kernel_sectors} bytes={}",
            kern.start_sector,
            kern.num_sectors,
            kern.payload_bytes,
            kernel_dtb.len()
        )));
    }
    if cmd.start_sector != expected_cmd_start || cmd.num_sectors != 1 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Split-TOOB type=2 mismatch: got start={} secs={}, expected start={expected_cmd_start} secs=1",
            cmd.start_sector, cmd.num_sectors
        )));
    }
    let expected_initrd_start = align_up_u32(
        expected_kern_start + expected_kernel_sectors,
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
    simulate_ibc_ffx_read_ok(kern.start_sector, kern.num_sectors, opened.total_sectors)?;
    simulate_ibc_ffx_read_ok(cmd.start_sector, cmd.num_sectors, opened.total_sectors)?;
    simulate_ibc_ffx_read_ok(
        initrd.start_sector,
        initrd.num_sectors,
        opened.total_sectors,
    )?;

    let mut cmd_buf = [0u8; SECTOR_SIZE];
    read_exact_at_offset(
        &opened.file,
        &mut cmd_buf,
        (cmd.start_sector as u64) * (SECTOR_SIZE as u64),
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
        (kern.start_sector as u64) * (SECTOR_SIZE as u64),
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

    let stock_sha = hash_stock_protected_range(&opened.file, stock_protected_end_excl)?;
    if let Some(expected) = expected_stock_sha256
        && stock_sha != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch: got {stock_sha}, expected {expected}",
            stock_protected_end_excl - 1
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
        if stock_entry.data.len() < SECTOR_SIZE {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "embedded `{}` truncated ({} bytes)",
                cpio::STOCK_EMBED_CPIO_PATH,
                stock_entry.data.len()
            )));
        }
        let (_emb_tbl, emb_layout) = validate_factory_sector0_for_total(
            &stock_entry.data[..SECTOR_SIZE],
            opened.total_sectors,
        )?;
        let expected_embed_bytes = emb_layout.stock_embed_bytes();
        if stock_entry.data.len() != expected_embed_bytes {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "embedded `{}` size {} != expected {expected_embed_bytes}",
                cpio::STOCK_EMBED_CPIO_PATH,
                stock_entry.data.len()
            )));
        }
        if let Some((ref expected_s0, _)) = factory_layout
            && stock_entry.data[..SECTOR_SIZE] != expected_s0[..]
        {
            return Err(OptionA2Error::IntegrityMismatch(
                "embedded /lib/stock/ffx00-stock.bin sector 0 does not match --factory-sector0"
                    .to_string(),
            ));
        }
        let live_stock_sha = hash_range(
            &opened.file,
            SECTOR_SIZE as u64,
            (expected_embed_bytes - SECTOR_SIZE) as u64,
        )?;
        let emb_stock_sha = Sha256::hash_bytes(&stock_entry.data[SECTOR_SIZE..]);
        if emb_stock_sha != live_stock_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "embedded /lib/stock/ffx00-stock.bin sectors 1..{} SHA-256 ({emb_stock_sha}) != live target ({live_stock_sha})",
                emb_layout.stock_entries_end_excl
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
        tail_margin_sectors: opened.total_sectors - (initrd.start_sector + initrd.num_sectors),
    })
}

/// 100% read-only inspection of a `/dev/ffx00` device or mock image (dynamic geometry & Stock ceiling).
pub fn inspect_target(target_path: &Path) -> Result<InspectReport, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);

    let (toob, toob_error, ibc_sim_all_ok) =
        match parse_toob_sector_for_total(&sec0, opened.total_sectors) {
            Ok(tbl) => {
                let mut all_ok = true;
                for e in &tbl.entries {
                    if simulate_ibc_ffx_read_ok(e.start_sector, e.num_sectors, opened.total_sectors)
                        .is_err()
                    {
                        all_ok = false;
                    }
                }
                (Some(tbl), None, all_ok)
            }
            Err(e) => (None, Some(e.to_string()), false),
        };

    let stock_protected_end_excl =
        if let Ok((_, lay)) = Ffx00Layout::from_factory_toob(&sec0, opened.total_sectors) {
            lay.stock_protected_end_excl
        } else if let Some(ref tbl) = toob
            && let Some(min_start) = tbl.entries.iter().map(|e| e.start_sector).min()
        {
            if min_start == LINUX7_CMDLINE_SECTOR
                && opened.total_sectors > STOCK_PROTECTED_LAST_SECTOR_INCL + 1
            {
                STOCK_PROTECTED_LAST_SECTOR_INCL + 1
            } else {
                min_start.clamp(STOCK_PROTECTED_FIRST_SECTOR + 1, opened.total_sectors)
            }
        } else {
            (STOCK_PROTECTED_LAST_SECTOR_INCL + 1).min(opened.total_sectors)
        };

    let stock_protected_sha256 =
        hash_stock_protected_range(&opened.file, stock_protected_end_excl)?;

    let tail_start = (stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
    let tail_len = opened.size_bytes.saturating_sub(tail_start);
    let tail_is_erased_fe =
        check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;

    Ok(InspectReport {
        size_bytes: opened.size_bytes,
        total_sectors: opened.total_sectors,
        stock_protected_end_excl,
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
    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_tbl, layout) = validate_factory_sector0_for_total(&factory_sec0, opened.total_sectors)?;

    let zimage_dtb = read_bounded_regular(zimage_dtb_path, layout.max_payload_bytes() as u64)?;
    let zimage_sectors = validate_zimage_dtb_for_layout(&zimage_dtb, &layout)?;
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
    let new_sec0 = build_option_a2_toob_sector_for_layout(
        &layout,
        zimage_dtb.len() as u32,
        zimage_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    if cur_sec0.as_slice() != factory_sec0.as_slice()
        && !(opts.allow_upgrade_from_option_a2
            && is_valid_option_a2_toob_for_total(&cur_sec0, opened.total_sectors))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match --factory-sector0 ({}) (pass --allow-upgrade to update an existing Option A2 slot)",
            Sha256::hash_bytes(&factory_sec0)
        )));
    }

    let stock_before_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}",
            layout.stock_protected_last_sector_incl()
        )));
    }

    let tail_margin_sectors = layout.total_sectors - (layout.payload_start_sector + zimage_sectors);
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

    // ── STAGE 0 (--allow-upgrade safety): Revert sector 0 to Stock BEFORE overwriting slot ──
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

    // ── STAGE A: Write cmdline & strictly 512 B sector-aligned zImage-dtb ──
    let cmd_offset = (layout.cmdline_sector as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&opened.file, &cmdline_sec, cmd_offset)?;

    let kern_offset = (layout.payload_start_sector as u64) * (SECTOR_SIZE as u64);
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
    let stock_after_a = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stock protected sectors 1..={} changed during Stage A (before={stock_before_sha256}, after={stock_after_a})",
            layout.stock_protected_last_sector_incl()
        )));
    }
    let cmd_readback = hash_range(&opened.file, cmd_offset, SECTOR_SIZE as u64)?;
    if cmd_readback != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: cmdline sector {} readback mismatch (got {cmd_readback}, expected {cmdline_sector_sha256})",
            layout.cmdline_sector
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
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);
    let table = parse_toob_sector_for_total(&sec0, opened.total_sectors)?;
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
    if cmd.start_sector < FFX00_SLOT_ALIGN_SECTORS
        || !cmd.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
        || cmd.num_sectors != 1
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "TOOB type=2 geometry invalid: start={} secs={}",
            cmd.start_sector, cmd.num_sectors
        )));
    }
    let expected_kern_start = cmd.start_sector + FFX00_PAYLOAD_OFFSET_FROM_CMDLINE;
    let stock_protected_end_excl = if cmd.start_sector == LINUX7_CMDLINE_SECTOR {
        STOCK_PROTECTED_LAST_SECTOR_INCL + 1
    } else {
        cmd.start_sector
    };
    let layout = Ffx00Layout {
        total_sectors: opened.total_sectors,
        stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
        stock_entries_end_excl: stock_protected_end_excl.saturating_sub(STOCK_TAIL_GUARD_SECTORS),
        stock_protected_end_excl,
        cmdline_sector: cmd.start_sector,
        payload_start_sector: expected_kern_start,
        max_end_sector_excl: opened
            .total_sectors
            .saturating_sub(IBC_TAIL_HEADROOM_SECTORS),
    };

    let zimage_dtb = read_bounded_regular(zimage_dtb_path, layout.max_payload_bytes() as u64)?;
    let expected_sectors = validate_zimage_dtb_for_layout(&zimage_dtb, &layout)?;
    let expected_zimage_sha = Sha256::hash_bytes(&zimage_dtb);

    if kern.start_sector != expected_kern_start
        || kern.num_sectors != expected_sectors
        || kern.payload_bytes as usize != zimage_dtb.len()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "TOOB type=0 geometry mismatch: got start={} secs={} bytes={}, expected start={expected_kern_start} secs={expected_sectors} bytes={}",
            kern.start_sector,
            kern.num_sectors,
            kern.payload_bytes,
            zimage_dtb.len()
        )));
    }
    simulate_ibc_ffx_read_ok(kern.start_sector, kern.num_sectors, opened.total_sectors)?;
    simulate_ibc_ffx_read_ok(cmd.start_sector, cmd.num_sectors, opened.total_sectors)?;

    let mut cmd_buf = [0u8; SECTOR_SIZE];
    read_exact_at_offset(
        &opened.file,
        &mut cmd_buf,
        (cmd.start_sector as u64) * (SECTOR_SIZE as u64),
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
        (kern.start_sector as u64) * (SECTOR_SIZE as u64),
        zimage_dtb.len() as u64,
    )?;
    if kern_sha != expected_zimage_sha {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stored Linux 7 zImage-dtb SHA-256 mismatch: got {kern_sha}, expected {expected_zimage_sha}"
        )));
    }

    let stock_sha = hash_stock_protected_range(&opened.file, stock_protected_end_excl)?;
    if let Some(expected) = expected_stock_sha256
        && stock_sha != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch: got {stock_sha}, expected {expected}",
            stock_protected_end_excl - 1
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
        tail_margin_sectors: opened.total_sectors - (kern.start_sector + kern.num_sectors),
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
    let factory_sector0_sha256 = Sha256::hash_bytes(factory_sec0);

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_tbl, layout) = validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;
    let stock_before = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch: got {stock_before}, expected {expected}",
            layout.stock_protected_last_sector_incl()
        )));
    }

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let refill_start_sector = parse_toob_sector_for_total(&cur_sec0, opened.total_sectors)
        .ok()
        .and_then(|t| t.entries.iter().map(|e| e.start_sector).min())
        .filter(|&s| s >= layout.stock_protected_end_excl && s < layout.cmdline_sector)
        .unwrap_or(layout.cmdline_sector);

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

    // 2. Optional byte-for-byte FlashFX 0xfe refill of dynamic custom slot (strictly past Stock!)
    if opts.restore_erased_fill {
        let fill_start = (refill_start_sector as u64) * (SECTOR_SIZE as u64);
        let fill_end = (layout.max_end_sector_excl as u64) * (SECTOR_SIZE as u64);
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

    let stock_after = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_after != stock_before {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} changed during revert (before={stock_before}, after={stock_after})",
            layout.stock_protected_last_sector_incl()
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
    let opened = open_target(target_path, false, None)?;
    let (table, layout) = validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;
    let stock_protected_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;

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
        if entry.start_sector < layout.stock_first_sector
            || end_excl > layout.stock_protected_end_excl
        {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "{label} sectors {}..{end_excl} lie outside protected Stock range 1..={}",
                entry.start_sector,
                layout.stock_protected_last_sector_incl()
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

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_factory_tbl, layout) =
        validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;

    let stage1_sectors = stage1_bytes.len().div_ceil(SECTOR_SIZE) as u32;
    let (cmdline_sec, cmdline_payload_bytes) = build_cmdline_sector(&opts.cmdline)?;
    let cmdline_sector_sha256 = Sha256::hash_bytes(&cmdline_sec);
    let new_sec0 = build_option_a2_toob_sector_for_layout(
        &layout,
        stage1_bytes.len() as u32,
        stage1_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);
    let tail_margin_sectors = layout.total_sectors - (layout.payload_start_sector + stage1_sectors);
    if tail_margin_sectors < IBC_TAIL_HEADROOM_SECTORS {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "Stage 1 tail margin {tail_margin_sectors} < required {IBC_TAIL_HEADROOM_SECTORS}"
        )));
    }

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    let is_fresh_stock = cur_sec0 == *factory_sec0;
    if !is_fresh_stock
        && !(opts.allow_upgrade_from_option_a2
            && is_valid_option_a2_toob_for_total(&cur_sec0, opened.total_sectors))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match factory Sector 0 ({}) and upgrade is disallowed",
            Sha256::hash_bytes(factory_sec0)
        )));
    }

    if is_fresh_stock && opts.require_clean_canvas {
        let tail_start = (layout.stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
        let tail_len = opened.size_bytes - tail_start;
        let tail_clean =
            check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;
        if !tail_clean {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "Layer 2 REFUSED: {} tail sectors {}..{} are not pure 0x{:02x} on fresh install",
                target_path.display(),
                layout.stock_protected_end_excl,
                layout.total_sectors - 1,
                FFX_ERASED_FILL_BYTE
            )));
        }
    }

    let stock_before_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}",
            layout.stock_protected_last_sector_incl()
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

    // STAGE 0 (Layer 6 Safe Update): revert Sector 0 to Stock BEFORE overwriting dynamic slot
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

    // STAGE A: write cmdline + Stage 1 MZD1 image at dynamic slot, flush & SHA-256 readback verify!
    let cmd_off = (layout.cmdline_sector as u64) * (SECTOR_SIZE as u64);
    let payload_off = (layout.payload_start_sector as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&opened.file, &cmdline_sec, cmd_off)?;
    write_sector_aligned_chunks(&opened.file, payload_off, &[&stage1_bytes])?;
    flush_and_drop_cache(&opened)?;

    let mut cmd_readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cmd_readback, cmd_off)?;
    if Sha256::hash_bytes(&cmd_readback) != cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 cmdline sector {} readback mismatch",
            layout.cmdline_sector
        )));
    }
    let stage1_readback_sha = hash_range(&opened.file, payload_off, stage1_bytes.len() as u64)?;
    if stage1_readback_sha != stage1_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 readback SHA-256 mismatch (got {stage1_readback_sha}, expected {stage1_sha256})"
        )));
    }
    let stock_after_a = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_after_a != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: protected Stock 1..={} changed during Stage A",
            layout.stock_protected_last_sector_incl()
        )));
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
    let stock_final = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_final != stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "protected Stock 1..={} changed after Stage B",
            layout.stock_protected_last_sector_incl()
        )));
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
/// Split-TOOB). Works across any dynamic Stage 1 slot offset (`cmdline + 16`).
pub fn inspect_installed_stage1_mzd1(
    target_path: &Path,
) -> Result<Option<InstalledStage1Info>, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let Ok(table) = parse_toob_sector_for_total(&sec0, opened.total_sectors) else {
        return Ok(None);
    };
    if table.entries.len() != 2 {
        return Ok(None);
    }
    let Some(k) = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL) else {
        return Ok(None);
    };
    let Some(c) = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE) else {
        return Ok(None);
    };
    if c.num_sectors != 1
        || c.start_sector < FFX00_SLOT_ALIGN_SECTORS
        || !c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
        || k.start_sector
            != c.start_sector
                .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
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

    #[test]
    fn dynamic_ffx00_layout_parity_74_and_larger_stock_and_varied_ffx_sizes() {
        // 1. Exact 74.00.324A parity check
        let ref_layout = Ffx00Layout::reference_74();
        assert_eq!(ref_layout.total_sectors, FFX00_TOTAL_SECTORS);
        assert_eq!(ref_layout.stock_entries_end_excl, 7_784);
        assert_eq!(
            ref_layout.stock_protected_end_excl,
            STOCK_PROTECTED_LAST_SECTOR_INCL + 1
        );
        assert_eq!(ref_layout.cmdline_sector, LINUX7_CMDLINE_SECTOR);
        assert_eq!(ref_layout.payload_start_sector, LINUX7_KERNEL_START_SECTOR);
        assert_eq!(ref_layout.max_end_sector_excl, LINUX7_MAX_END_SECTOR_EXCL);

        // 2. Synthetic larger Stock firmware (entries_end = 9,500 -> protected = 9,505 ->
        //    cmdline = 9,728 -> payload = 9,744) on BOTH smaller (32,768 sectors = 16 MiB) and
        //    larger (65,536 sectors = 32 MiB) /dev/ffx00 images!
        for total_sectors in [32_768u32, FFX00_TOTAL_SECTORS, 65_536u32] {
            let dir = std::env::temp_dir().join(format!(
                "mzd-dyn-ffx-{total_sectors}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();

            let total_bytes = (total_sectors as usize) * SECTOR_SIZE;
            let mut img = vec![0xfeu8; total_bytes];
            // Stock kernel: sectors 1..=5,700 (5,700 sectors), cmdline: 5,701 (1), initrd: 5,702..=9,499 (3,798) -> end = 9,500
            img[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
            img[4..8].copy_from_slice(&3u32.to_le_bytes());
            let entries: [(u32, u32, u32, u32); 3] = [
                (TOOB_TYPE_KERNEL, 5_700 * 512 - 17, 1, 5_700),
                (TOOB_TYPE_CMDLINE, 128, 5_701, 1),
                (TOOB_TYPE_INITRD, 3_798 * 512 - 33, 5_702, 3_798),
            ];
            for (idx, (kind, pbytes, start, nsec)) in entries.iter().enumerate() {
                let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
                img[off..off + 4].copy_from_slice(&kind.to_le_bytes());
                img[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
                img[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
                img[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
                img[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
            }
            // Seed deterministic Stock bytes across sectors 1..9,505 (including the 5-sector guard band!)
            for sec in 1..9_505usize {
                img[sec * SECTOR_SIZE..(sec + 1) * SECTOR_SIZE]
                    .fill(((sec * 37 + 13) & 0xff) as u8);
            }
            // Stamp valid ARM32 zImage header + NUL cmdline + CPIO/gzip initrd header so
            // `extract_stock_components_from_ffx00` validates Stock components cleanly.
            let k_bytes = 5_700u32 * 512 - 17;
            img[SECTOR_SIZE + 0x24..SECTOR_SIZE + 0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
            img[SECTOR_SIZE + 0x28..SECTOR_SIZE + 0x2c].copy_from_slice(&0u32.to_le_bytes());
            img[SECTOR_SIZE + 0x2c..SECTOR_SIZE + 0x30].copy_from_slice(&k_bytes.to_le_bytes());
            let cmd_off = 5_701 * SECTOR_SIZE;
            img[cmd_off..cmd_off + SECTOR_SIZE].fill(0);
            let cmd_bytes = b"console=ttymxc1,115200 video=mxcfb0:dev=ldb\0";
            img[cmd_off..cmd_off + cmd_bytes.len()].copy_from_slice(cmd_bytes);
            let ir_off = 5_702 * SECTOR_SIZE;
            img[ir_off..ir_off + 6].copy_from_slice(b"070701");
            let factory_sec0: [u8; SECTOR_SIZE] = img[0..SECTOR_SIZE].try_into().unwrap();
            let (_parsed_factory, layout) =
                Ffx00Layout::from_factory_toob(&factory_sec0, total_sectors).unwrap();
            assert_eq!(layout.stock_entries_end_excl, 9_500);
            assert_eq!(layout.stock_protected_end_excl, 9_505);
            assert_eq!(layout.cmdline_sector, 9_728);
            assert_eq!(layout.payload_start_sector, 9_744);
            assert_eq!(layout.max_end_sector_excl, total_sectors - 64);

            let orig_stock_bytes = img[SECTOR_SIZE..9_505 * SECTOR_SIZE].to_vec();
            let orig_stock_sha = Sha256::hash_bytes(&orig_stock_bytes);

            let ffx = dir.join("ffx00.img");
            fs::write(&ffx, &img).unwrap();
            let boot1 = dir.join("boot1.img");
            fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

            let s1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x9au8; 80 * 1024]);
            let s1_path = dir.join("mzd-stage1.bin");
            fs::write(&s1_path, &s1).unwrap();
            let s1_sha = Sha256::hash_bytes(&s1);

            let rep = install_stage1_toob(
                &ffx,
                &s1_path,
                &factory_sec0,
                &Stage1InstallOptions {
                    cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                    expected_stock_sha256: Some(orig_stock_sha),
                    expected_stage1_sha256: Some(s1_sha),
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
            .expect("install Stage 1 onto dynamic larger Stock /dev/ffx00");
            assert_eq!(rep.stock_protected_sha256, orig_stock_sha);

            // Verify Stage 1 placed at dynamic sector 9,744 (NOT hardcoded 8,208!) and Stock 1..9,505 untouched!
            let post_img = fs::read(&ffx).unwrap();
            assert_eq!(
                &post_img[SECTOR_SIZE..9_505 * SECTOR_SIZE],
                orig_stock_bytes.as_slice()
            );
            let live_toob = parse_toob_sector_for_total(
                post_img[0..SECTOR_SIZE].try_into().unwrap(),
                total_sectors,
            )
            .unwrap();
            assert_eq!(
                live_toob
                    .entries
                    .iter()
                    .find(|e| e.kind == TOOB_TYPE_CMDLINE)
                    .unwrap()
                    .start_sector,
                9_728
            );
            assert_eq!(
                live_toob
                    .entries
                    .iter()
                    .find(|e| e.kind == TOOB_TYPE_KERNEL)
                    .unwrap()
                    .start_sector,
                9_744
            );

            // Live inspect + Stock extraction + full revert all work dynamically!
            let live_s1 = inspect_installed_stage1_mzd1(&ffx)
                .unwrap()
                .expect("Stage 1 detected at dynamic offset");
            assert_eq!(live_s1.sha256, s1_sha);

            let extracted = extract_stock_components_from_ffx00(&ffx, &factory_sec0).unwrap();
            assert_eq!(extracted.stock_zimage.len(), 5_700 * 512 - 17);
            assert_eq!(extracted.stock_initrd.len(), 3_798 * 512 - 33);

            revert_to_factory_from_bytes(
                &ffx,
                &factory_sec0,
                &RevertOptions {
                    expected_stock_sha256: Some(orig_stock_sha),
                    restore_erased_fill: true,
                    boot1_path: Some(boot1),
                    scrub_boot1: true,
                    dry_run: false,
                    auth: WriteSafetyAuth {
                        allow_regular_file: true,
                        human_signoff_and_backup: false,
                        confirmed_device_size: None,
                    },
                },
            )
            .expect("revert dynamic ffx00 back to exact factory bytes");
            assert_eq!(fs::read(&ffx).unwrap(), img);
            let _ = fs::remove_dir_all(&dir);
        }

        // 3. Overflow / insufficient headroom fails closed!
        let mut tight_s0 = [0u8; SECTOR_SIZE];
        tight_s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        tight_s0[4..8].copy_from_slice(&2u32.to_le_bytes());
        let tight_entries: [(u32, u32, u32, u32); 2] = [
            (TOOB_TYPE_KERNEL, 10_000 * 512, 1, 10_000),
            (TOOB_TYPE_INITRD, 6_300 * 512, 10_001, 6_300),
        ];
        for (idx, (kind, pbytes, start, nsec)) in tight_entries.iter().enumerate() {
            let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
            tight_s0[off..off + 4].copy_from_slice(&kind.to_le_bytes());
            tight_s0[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
            tight_s0[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
            tight_s0[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
            tight_s0[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
        }
        assert!(Ffx00Layout::from_factory_toob(&tight_s0, 16_384).is_err());

        // 4. Shifted custom TOOB with type=0 starting at >= 512 (e.g. sector 1000, not a valid
        //    Option A2 aligned table) MUST be rejected by Ffx00Layout::from_factory_toob()!
        let mut shifted_s0 = [0u8; SECTOR_SIZE];
        shifted_s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        shifted_s0[4..8].copy_from_slice(&2u32.to_le_bytes());
        let shifted_entries: [(u32, u32, u32, u32); 2] = [
            (TOOB_TYPE_KERNEL, 2_000 * 512, 1_000, 2_000),
            (TOOB_TYPE_INITRD, 1_000 * 512, 3_000, 1_000),
        ];
        for (idx, (kind, pbytes, start, nsec)) in shifted_entries.iter().enumerate() {
            let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
            shifted_s0[off..off + 4].copy_from_slice(&kind.to_le_bytes());
            shifted_s0[off + 4..off + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
            shifted_s0[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
            shifted_s0[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
            shifted_s0[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
        }
        assert!(Ffx00Layout::from_factory_toob(&shifted_s0, FFX00_TOTAL_SECTORS).is_err());
        assert!(validate_factory_sector0_for_total(&shifted_s0, FFX00_TOTAL_SECTORS).is_err());
        assert!(validate_factory_sector0(&shifted_s0).is_err());
    }
}
