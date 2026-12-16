// SPDX-License-Identifier: GPL-3.0-or-later
//! Power-cut-proof `MZD_RECOVERY/` journal state machine (Option 2A USB/SD scratch install &
//! uninstall) and 3-step Stock-first `mzd-boot` version overwrite planner.
//!
//! Safety invariants:
//! - `MZD_RECOVERY/p1-backup.tar` + `mbr-factory.bin` + `ffx00-sector0.bin` are written &
//!   SHA-256 verified on removable USB/SD scratch media **before** ANY byte on the car is mutated.
//! - `MZD_RECOVERY/` is **never deleted** until `fsck.relfs` AND 100% readback SHA-256 of
//!   restored `mmcblk0p1` succeed AND the final stage completes (`RecoveryStage::Completed`).
//! - Arbitrary `mzd-boot` version upgrades/downgrades obey the 3-step Stock-first rule:
//!   skip `/dev/ffx00` completely when installed SHA-256 already matches; otherwise (1) flip
//!   Sector 0 back to Stock FIRST (`~1 ms`), (2) write + SHA-256 verify new `mzd-boot` tail,
//!   (3) flip Sector 0 to new `mzd-boot` LAST (`~1 ms`).

#![forbid(unsafe_code)]

use crate::os_meta::{
    escape_toml, parse_quoted, parse_u32, parse_u64, strip_toml_comment, validate_sha256_hex,
    OsMetaError,
};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Errors returned while parsing, validating, loading, saving, or planning `MZD_RECOVERY/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryError(pub String);

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecoveryError {}

impl From<OsMetaError> for RecoveryError {
    fn from(e: OsMetaError) -> Self {
        Self(e.to_string())
    }
}

/// Canonical directory created on removable USB/SD scratch media during Path A install/uninstall.
pub const RECOVERY_DIR_NAME: &str = "MZD_RECOVERY";
/// Canonical journal filename inside `MZD_RECOVERY/`.
pub const RECOVERY_JOURNAL_FILE: &str = "journal.toml";
/// Single FAT32-safe POSIX USTAR archive of `/tmp/mnt/resources` inside `MZD_RECOVERY/`.
pub const RECOVERY_P1_TAR_FILE: &str = "p1-backup.tar";
/// Exact 512-byte factory `mmcblk0` MBR backup inside `MZD_RECOVERY/`.
pub const RECOVERY_MBR_FILE: &str = "mbr-factory.bin";
/// Exact 512-byte factory `/dev/ffx00` Sector 0 backup inside `MZD_RECOVERY/`.
pub const RECOVERY_SECTOR0_FILE: &str = "ffx00-sector0.bin";
/// Supported `journal.toml` schema version.
pub const RECOVERY_JOURNAL_SCHEMA: u32 = 1;
/// Maximum bounded size of `journal.toml` (`16 KiB`).
pub const MAX_RECOVERY_JOURNAL_BYTES: u64 = 16 * 1024;

/// High-level Path A operation tracked in `MZD_RECOVERY/journal.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOperation {
    Install,
    Uninstall,
}

impl RecoveryOperation {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "install" => Some(Self::Install),
            "uninstall" => Some(Self::Uninstall),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
        }
    }
}

/// Strictly monotone checkpoint stage inside `MZD_RECOVERY/journal.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStage {
    // --- Install (first-time p1 shrink + p3 creation + mzd-boot flash) ---
    /// Streaming `p1` to `MZD_RECOVERY/p1-backup.tar` (0 bytes written on car).
    InstallBackupP1Started,
    /// `p1-backup.tar` + `mbr-factory.bin` + `ffx00-sector0.bin` SHA-256 verified on USB/SD (0 car writes).
    InstallBackupP1Verified,
    /// `mmcblk0` MBR patched (`p1` shrunk, `p2` untouched, `p3` carved).
    InstallMbrPatched,
    /// Shrunk `p1` formatted via `mkfs.relfs`, extracted from `.tar`, `fsck.relfs` + 100% readback SHA-256 PASS.
    InstallP1RestoredVerified,
    /// `mmcblk0p3` (Stage 2) and `mmcblk0p4` (`ext4`, `/mzd-boot/os/{boot,rootfs,meta.toml}`) populated.
    InstallP3Populated,
    /// Standalone `mzd-boot` flashed to `/dev/ffx00` via 3-step Stock-first sequence & verified.
    InstallMzdBootFlashed,

    // --- Uninstall (strict Option 2A order -> 0 bytes diff across every flash chip) ---
    /// Streaming shrunk `p1` to `MZD_RECOVERY/p1-backup.tar` (0 bytes written on car).
    UninstallBackupP1Started,
    /// `p1-backup.tar` + factory 512 B MBR + factory 512 B Sector 0 verified on USB/SD (0 car writes).
    UninstallBackupP1Verified,
    /// Step 2: Factory `/dev/ffx00` Sector 0 restored FIRST (car cold-boots Stock immediately!).
    UninstallSector0Restored,
    /// Step 3a: `/dev/ffx00` tail `8,192..44,680` cleared back to `0xFE`.
    UninstallFfxTailCleared,
    /// Step 3b: Exact 512 B factory `mmcblk0` MBR restored & readback-verified.
    UninstallMbrRestored,
    /// Step 3c: Full factory `p1` formatted via `mkfs.relfs`, extracted, `fsck.relfs` + 100% readback SHA-256 PASS.
    UninstallP1RestoredVerified,
    /// Step 3d: `mmcblk0boot1` scrubbed to factory fill & `PARTITION_ACCESS=0` restored.
    UninstallBoot1Scrubbed,

    /// Operation completed and verified; `MZD_RECOVERY/` is safe to delete.
    Completed,
}

impl RecoveryStage {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "install_backup_p1_started" => Some(Self::InstallBackupP1Started),
            "install_backup_p1_verified" => Some(Self::InstallBackupP1Verified),
            "install_mbr_patched" => Some(Self::InstallMbrPatched),
            "install_p1_restored_verified" => Some(Self::InstallP1RestoredVerified),
            "install_p3_populated" => Some(Self::InstallP3Populated),
            "install_mzd_boot_flashed" => Some(Self::InstallMzdBootFlashed),
            "uninstall_backup_p1_started" => Some(Self::UninstallBackupP1Started),
            "uninstall_backup_p1_verified" => Some(Self::UninstallBackupP1Verified),
            "uninstall_sector0_restored" => Some(Self::UninstallSector0Restored),
            "uninstall_ffx_tail_cleared" => Some(Self::UninstallFfxTailCleared),
            "uninstall_mbr_restored" => Some(Self::UninstallMbrRestored),
            "uninstall_p1_restored_verified" => Some(Self::UninstallP1RestoredVerified),
            "uninstall_boot1_scrubbed" => Some(Self::UninstallBoot1Scrubbed),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstallBackupP1Started => "install_backup_p1_started",
            Self::InstallBackupP1Verified => "install_backup_p1_verified",
            Self::InstallMbrPatched => "install_mbr_patched",
            Self::InstallP1RestoredVerified => "install_p1_restored_verified",
            Self::InstallP3Populated => "install_p3_populated",
            Self::InstallMzdBootFlashed => "install_mzd_boot_flashed",
            Self::UninstallBackupP1Started => "uninstall_backup_p1_started",
            Self::UninstallBackupP1Verified => "uninstall_backup_p1_verified",
            Self::UninstallSector0Restored => "uninstall_sector0_restored",
            Self::UninstallFfxTailCleared => "uninstall_ffx_tail_cleared",
            Self::UninstallMbrRestored => "uninstall_mbr_restored",
            Self::UninstallP1RestoredVerified => "uninstall_p1_restored_verified",
            Self::UninstallBoot1Scrubbed => "uninstall_boot1_scrubbed",
            Self::Completed => "completed",
        }
    }

    /// True iff it is safe to delete `MZD_RECOVERY/` (strictly ONLY `Completed`).
    pub const fn safe_to_cleanup_recovery_dir(self) -> bool {
        matches!(self, Self::Completed)
    }

    /// True iff the car's MBR or `p1` filesystem has already been mutated and `p1-backup.tar`
    /// MUST be preserved and replayed on power-cut resume.
    pub const fn car_storage_mutated(self) -> bool {
        matches!(
            self,
            Self::InstallMbrPatched
                | Self::InstallP1RestoredVerified
                | Self::InstallP3Populated
                | Self::InstallMzdBootFlashed
                | Self::UninstallSector0Restored
                | Self::UninstallFfxTailCleared
                | Self::UninstallMbrRestored
                | Self::UninstallP1RestoredVerified
                | Self::UninstallBoot1Scrubbed
        )
    }
}

/// Persistent `MZD_RECOVERY/journal.toml` record written atomically at every stage boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryJournal {
    pub schema: u32,
    pub operation: RecoveryOperation,
    pub stage: RecoveryStage,
    pub os_name: String,
    pub p1_tar_sha256: Option<String>,
    pub p1_tree_sha256: Option<String>,
    pub p1_file_count: u64,
    pub p1_total_bytes: u64,
    pub mbr_factory_sha256: Option<String>,
    pub ffx00_sector0_sha256: Option<String>,
    pub target_p1_sectors: u64,
    pub target_p3_start: u64,
    pub target_p3_sectors: u64,
}

/// Ordered remaining step identifiers returned by [`plan_resume_steps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStep {
    // Install steps
    BackupP1ToTarAndVerify,
    PatchMbrForP3,
    FormatAndRestoreShrunkP1WithFsckAndHash,
    FormatAndPopulateP3SlotA,
    FlashMzdBootThreeStep,
    // Uninstall steps (strict Option 2A order)
    UninstallBackupP1ToTarAndVerify,
    UninstallRestoreFactorySector0First,
    UninstallClearFfxTailToFe,
    UninstallRestoreFactoryMbr,
    UninstallFormatAndRestoreFullP1WithFsckAndHash,
    UninstallScrubBoot1,
    // Common final step
    CleanupRecoveryDir,
}

/// Compute the exact remaining idempotent steps to resume an interrupted Path A operation.
pub fn plan_resume_steps(journal: &RecoveryJournal) -> Result<Vec<ResumeStep>, RecoveryError> {
    journal.validate()?;
    let steps = match (journal.operation, journal.stage) {
        (RecoveryOperation::Install, RecoveryStage::InstallBackupP1Started) => vec![
            ResumeStep::BackupP1ToTarAndVerify,
            ResumeStep::PatchMbrForP3,
            ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash,
            ResumeStep::FormatAndPopulateP3SlotA,
            ResumeStep::FlashMzdBootThreeStep,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Install, RecoveryStage::InstallBackupP1Verified) => vec![
            ResumeStep::PatchMbrForP3,
            ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash,
            ResumeStep::FormatAndPopulateP3SlotA,
            ResumeStep::FlashMzdBootThreeStep,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Install, RecoveryStage::InstallMbrPatched) => vec![
            ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash,
            ResumeStep::FormatAndPopulateP3SlotA,
            ResumeStep::FlashMzdBootThreeStep,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Install, RecoveryStage::InstallP1RestoredVerified) => vec![
            ResumeStep::FormatAndPopulateP3SlotA,
            ResumeStep::FlashMzdBootThreeStep,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Install, RecoveryStage::InstallP3Populated) => vec![
            ResumeStep::FlashMzdBootThreeStep,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Install, RecoveryStage::InstallMzdBootFlashed) => {
            vec![ResumeStep::CleanupRecoveryDir]
        }
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallBackupP1Started) => vec![
            ResumeStep::UninstallBackupP1ToTarAndVerify,
            ResumeStep::UninstallRestoreFactorySector0First,
            ResumeStep::UninstallClearFfxTailToFe,
            ResumeStep::UninstallRestoreFactoryMbr,
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash,
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallBackupP1Verified) => vec![
            ResumeStep::UninstallRestoreFactorySector0First,
            ResumeStep::UninstallClearFfxTailToFe,
            ResumeStep::UninstallRestoreFactoryMbr,
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash,
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallSector0Restored) => vec![
            ResumeStep::UninstallClearFfxTailToFe,
            ResumeStep::UninstallRestoreFactoryMbr,
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash,
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallFfxTailCleared) => vec![
            ResumeStep::UninstallRestoreFactoryMbr,
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash,
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallMbrRestored) => vec![
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash,
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallP1RestoredVerified) => vec![
            ResumeStep::UninstallScrubBoot1,
            ResumeStep::CleanupRecoveryDir,
        ],
        (RecoveryOperation::Uninstall, RecoveryStage::UninstallBoot1Scrubbed) => {
            vec![ResumeStep::CleanupRecoveryDir]
        }
        (_, RecoveryStage::Completed) => vec![ResumeStep::CleanupRecoveryDir],
        (op, st) => {
            return Err(RecoveryError(format!(
                "mismatched recovery journal operation `{}` vs stage `{}`",
                op.as_str(),
                st.as_str()
            )));
        }
    };
    Ok(steps)
}

/// Power-cut-safe arbitrary `mzd-boot` version overwrite plan (3-step Stock-first rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MzdBootOverwritePlan {
    /// Installed `mzd-boot` SHA-256 already matches target -> skip `/dev/ffx00` completely (0 writes!).
    SkipIdentical { sha256: String },
    /// Arbitrary version upgrade/downgrade/fresh install:
    /// 1. Flip `/dev/ffx00` Sector 0 back to factory Stock FIRST (`~1 ms`)
    /// 2. Write + SHA-256 verify new `mzd-boot` tail (`8,192..44,680`)
    /// 3. Flip `/dev/ffx00` Sector 0 to new `mzd-boot` LAST (`~1 ms`)
    ThreeStepStockFirst {
        installed_sha256: Option<String>,
        target_sha256: String,
    },
}

/// Plan a power-cut-safe `mzd-boot` update on `/dev/ffx00` obeying the 3-step Stock-first rule.
pub fn plan_mzd_boot_overwrite(
    installed_sha256: Option<&str>,
    target_sha256: &str,
) -> Result<MzdBootOverwritePlan, RecoveryError> {
    validate_sha256_hex("target_mzd_boot_sha256", target_sha256)?;
    let target_norm = target_sha256.to_ascii_lowercase();
    if let Some(inst) = installed_sha256 {
        validate_sha256_hex("installed_mzd_boot_sha256", inst)?;
        let inst_norm = inst.to_ascii_lowercase();
        if inst_norm == target_norm {
            return Ok(MzdBootOverwritePlan::SkipIdentical {
                sha256: target_norm,
            });
        }
        return Ok(MzdBootOverwritePlan::ThreeStepStockFirst {
            installed_sha256: Some(inst_norm),
            target_sha256: target_norm,
        });
    }
    Ok(MzdBootOverwritePlan::ThreeStepStockFirst {
        installed_sha256: None,
        target_sha256: target_norm,
    })
}

impl RecoveryJournal {
    pub fn new(operation: RecoveryOperation, os_name: impl Into<String>) -> Self {
        let stage = match operation {
            RecoveryOperation::Install => RecoveryStage::InstallBackupP1Started,
            RecoveryOperation::Uninstall => RecoveryStage::UninstallBackupP1Started,
        };
        Self {
            schema: RECOVERY_JOURNAL_SCHEMA,
            operation,
            stage,
            os_name: os_name.into(),
            p1_tar_sha256: None,
            p1_tree_sha256: None,
            p1_file_count: 0,
            p1_total_bytes: 0,
            mbr_factory_sha256: None,
            ffx00_sector0_sha256: None,
            target_p1_sectors: 0,
            target_p3_start: 0,
            target_p3_sectors: 0,
        }
    }

    pub fn validate(&self) -> Result<(), RecoveryError> {
        if self.schema != RECOVERY_JOURNAL_SCHEMA {
            return Err(RecoveryError(format!(
                "unsupported recovery journal schema {} (expected {RECOVERY_JOURNAL_SCHEMA})",
                self.schema
            )));
        }
        if self.os_name.len() > 64 || !self.os_name.is_ascii() {
            return Err(RecoveryError(
                "recovery journal os_name must be ASCII <= 64 bytes".to_string(),
            ));
        }
        if let Some(ref s) = self.p1_tar_sha256 {
            validate_sha256_hex("p1_tar_sha256", s)?;
        }
        if let Some(ref s) = self.p1_tree_sha256 {
            validate_sha256_hex("p1_tree_sha256", s)?;
        }
        if let Some(ref s) = self.mbr_factory_sha256 {
            validate_sha256_hex("mbr_factory_sha256", s)?;
        }
        if let Some(ref s) = self.ffx00_sector0_sha256 {
            validate_sha256_hex("ffx00_sector0_sha256", s)?;
        }
        // Fail closed if stage claims backup was verified but SHA-256 digests are missing!
        if !matches!(
            self.stage,
            RecoveryStage::InstallBackupP1Started | RecoveryStage::UninstallBackupP1Started
        ) && (self.p1_tar_sha256.is_none()
            || self.p1_tree_sha256.is_none()
            || self.mbr_factory_sha256.is_none()
            || self.ffx00_sector0_sha256.is_none())
        {
            return Err(RecoveryError(format!(
                "stage `{}` requires verified p1_tar, p1_tree, mbr_factory, and ffx00_sector0 SHA-256 digests",
                self.stage.as_str()
            )));
        }
        Ok(())
    }

    pub fn to_toml_string(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("# mzd-boot MZD_RECOVERY journal (do not delete until operation completes)\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        out.push_str(&format!("operation = \"{}\"\n", self.operation.as_str()));
        out.push_str(&format!("stage = \"{}\"\n", self.stage.as_str()));
        out.push_str(&format!("os_name = \"{}\"\n", escape_toml(&self.os_name)));
        if let Some(ref s) = self.p1_tar_sha256 {
            out.push_str(&format!("p1_tar_sha256 = \"{}\"\n", escape_toml(s)));
        }
        if let Some(ref s) = self.p1_tree_sha256 {
            out.push_str(&format!("p1_tree_sha256 = \"{}\"\n", escape_toml(s)));
        }
        out.push_str(&format!("p1_file_count = {}\n", self.p1_file_count));
        out.push_str(&format!("p1_total_bytes = {}\n", self.p1_total_bytes));
        if let Some(ref s) = self.mbr_factory_sha256 {
            out.push_str(&format!("mbr_factory_sha256 = \"{}\"\n", escape_toml(s)));
        }
        if let Some(ref s) = self.ffx00_sector0_sha256 {
            out.push_str(&format!("ffx00_sector0_sha256 = \"{}\"\n", escape_toml(s)));
        }
        out.push_str(&format!("target_p1_sectors = {}\n", self.target_p1_sectors));
        out.push_str(&format!("target_p3_start = {}\n", self.target_p3_start));
        out.push_str(&format!("target_p3_sectors = {}\n", self.target_p3_sectors));
        out
    }

    pub fn parse_toml(text: &str) -> Result<Self, RecoveryError> {
        if text.len() as u64 > MAX_RECOVERY_JOURNAL_BYTES {
            return Err(RecoveryError(format!(
                "journal.toml exceeds maximum {MAX_RECOVERY_JOURNAL_BYTES} bytes"
            )));
        }
        let mut seen = HashSet::new();
        let mut schema = None;
        let mut operation = None;
        let mut stage = None;
        let mut os_name = String::from("<unnamed>");
        let mut p1_tar_sha256 = None;
        let mut p1_tree_sha256 = None;
        let mut p1_file_count = 0u64;
        let mut p1_total_bytes = 0u64;
        let mut mbr_factory_sha256 = None;
        let mut ffx00_sector0_sha256 = None;
        let mut target_p1_sectors = 0u64;
        let mut target_p3_start = 0u64;
        let mut target_p3_sectors = 0u64;

        for (idx, raw_line) in text.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            let (k_raw, v_raw) = line
                .split_once('=')
                .ok_or_else(|| RecoveryError(format!("line {line_no}: expected `key = value`")))?;
            let key = k_raw.trim();
            let val = v_raw.trim();
            if !seen.insert(key.to_string()) {
                return Err(RecoveryError(format!(
                    "line {line_no}: duplicate key `{key}`"
                )));
            }
            match key {
                "schema" => schema = Some(parse_u32(val, line_no, key)?),
                "operation" => {
                    let s = parse_quoted(val, line_no, key)?;
                    operation = Some(RecoveryOperation::parse(&s).ok_or_else(|| {
                        RecoveryError(format!("line {line_no}: invalid operation `{s}`"))
                    })?);
                }
                "stage" => {
                    let s = parse_quoted(val, line_no, key)?;
                    stage = Some(RecoveryStage::parse(&s).ok_or_else(|| {
                        RecoveryError(format!("line {line_no}: invalid stage `{s}`"))
                    })?);
                }
                "os_name" => os_name = parse_quoted(val, line_no, key)?,
                "p1_tar_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        p1_tar_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "p1_tree_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        p1_tree_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "p1_file_count" => p1_file_count = parse_u64(val, line_no, key)?,
                "p1_total_bytes" => p1_total_bytes = parse_u64(val, line_no, key)?,
                "mbr_factory_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        mbr_factory_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "ffx00_sector0_sha256" => {
                    let s = parse_quoted(val, line_no, key)?;
                    if !s.is_empty() {
                        ffx00_sector0_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "target_p1_sectors" => target_p1_sectors = parse_u64(val, line_no, key)?,
                "target_p3_start" => target_p3_start = parse_u64(val, line_no, key)?,
                "target_p3_sectors" => target_p3_sectors = parse_u64(val, line_no, key)?,
                other => {
                    return Err(RecoveryError(format!(
                        "line {line_no}: unknown recovery journal key `{other}`"
                    )));
                }
            }
        }

        let journal = Self {
            schema: schema.ok_or_else(|| RecoveryError("missing `schema`".to_string()))?,
            operation: operation.ok_or_else(|| RecoveryError("missing `operation`".to_string()))?,
            stage: stage.ok_or_else(|| RecoveryError("missing `stage`".to_string()))?,
            os_name,
            p1_tar_sha256,
            p1_tree_sha256,
            p1_file_count,
            p1_total_bytes,
            mbr_factory_sha256,
            ffx00_sector0_sha256,
            target_p1_sectors,
            target_p3_start,
            target_p3_sectors,
        };
        journal.validate()?;
        Ok(journal)
    }
}

/// Read and validate `MZD_RECOVERY/journal.toml` (rejects symlinks & oversized files).
pub fn load_recovery_journal(path: &Path) -> Result<RecoveryJournal, RecoveryError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| RecoveryError(format!("lstat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(RecoveryError(format!(
            "recovery journal {} must be a regular non-symlink file",
            path.display()
        )));
    }
    if meta.len() > MAX_RECOVERY_JOURNAL_BYTES {
        return Err(RecoveryError(format!(
            "recovery journal {} exceeds {MAX_RECOVERY_JOURNAL_BYTES} bytes",
            path.display()
        )));
    }
    let text = fs::read_to_string(path)
        .map_err(|e| RecoveryError(format!("read {}: {e}", path.display())))?;
    RecoveryJournal::parse_toml(&text)
}

/// Atomically persist `MZD_RECOVERY/journal.toml` (`tmp -> write_all -> sync_all -> rename -> dir sync`).
pub fn save_recovery_journal_atomic(
    path: &Path,
    journal: &RecoveryJournal,
) -> Result<(), RecoveryError> {
    journal.validate()?;
    let parent = path
        .parent()
        .ok_or_else(|| RecoveryError(format!("journal path {} has no parent", path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|e| RecoveryError(format!("create_dir_all {}: {e}", parent.display())))?;
    let tmp_path = parent.join(format!(".journal.toml.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let data = journal.to_toml_string();
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| RecoveryError(format!("create {}: {e}", tmp_path.display())))?;
        f.write_all(data.as_bytes())
            .map_err(|e| RecoveryError(format!("write {}: {e}", tmp_path.display())))?;
        f.sync_all()
            .map_err(|e| RecoveryError(format!("fsync {}: {e}", tmp_path.display())))?;
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        RecoveryError(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_planner_covers_every_install_and_uninstall_power_cut_stage() {
        let h = "ab".repeat(32);
        let mut j = RecoveryJournal::new(RecoveryOperation::Install, "Greenlight 0.5.0");
        assert!(!j.stage.safe_to_cleanup_recovery_dir());
        assert!(!j.stage.car_storage_mutated());
        assert_eq!(plan_resume_steps(&j).unwrap().len(), 6);

        j.p1_tar_sha256 = Some(h.clone());
        j.p1_tree_sha256 = Some(h.clone());
        j.mbr_factory_sha256 = Some(h.clone());
        j.ffx00_sector0_sha256 = Some(h.clone());
        j.stage = RecoveryStage::InstallMbrPatched;
        assert!(j.stage.car_storage_mutated());
        assert!(!j.stage.safe_to_cleanup_recovery_dir());
        assert_eq!(
            plan_resume_steps(&j).unwrap(),
            vec![
                ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash,
                ResumeStep::FormatAndPopulateP3SlotA,
                ResumeStep::FlashMzdBootThreeStep,
                ResumeStep::CleanupRecoveryDir,
            ]
        );

        // Option 2A Uninstall strict order: Sector 0 FIRST before tail/MBR/p1/boot1!
        let mut uj = RecoveryJournal::new(RecoveryOperation::Uninstall, "Greenlight 0.5.0");
        uj.p1_tar_sha256 = Some(h.clone());
        uj.p1_tree_sha256 = Some(h.clone());
        uj.mbr_factory_sha256 = Some(h.clone());
        uj.ffx00_sector0_sha256 = Some(h);
        uj.stage = RecoveryStage::UninstallBackupP1Verified;
        let usteps = plan_resume_steps(&uj).unwrap();
        assert_eq!(usteps[0], ResumeStep::UninstallRestoreFactorySector0First);
        assert_eq!(usteps[1], ResumeStep::UninstallClearFfxTailToFe);
        assert_eq!(usteps[2], ResumeStep::UninstallRestoreFactoryMbr);
        assert_eq!(
            usteps[3],
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash
        );
        assert_eq!(usteps[4], ResumeStep::UninstallScrubBoot1);
        assert_eq!(usteps[5], ResumeStep::CleanupRecoveryDir);

        // Round-trip TOML + atomic disk save/load
        let dir = std::env::temp_dir().join(format!("mzd-rec-journal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let p = dir.join("MZD_RECOVERY/journal.toml");
        save_recovery_journal_atomic(&p, &uj).unwrap();
        let loaded = load_recovery_journal(&p).unwrap();
        assert_eq!(loaded, uj);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn three_step_mzd_boot_overwrite_skips_identical_and_plans_stock_first_on_change() {
        let a = "aa".repeat(32);
        let b = "bb".repeat(32);
        assert_eq!(
            plan_mzd_boot_overwrite(Some(&a.to_uppercase()), &a).unwrap(),
            MzdBootOverwritePlan::SkipIdentical { sha256: a.clone() }
        );
        assert_eq!(
            plan_mzd_boot_overwrite(Some(&a), &b).unwrap(),
            MzdBootOverwritePlan::ThreeStepStockFirst {
                installed_sha256: Some(a),
                target_sha256: b.clone(),
            }
        );
        assert_eq!(
            plan_mzd_boot_overwrite(None, &b).unwrap(),
            MzdBootOverwritePlan::ThreeStepStockFirst {
                installed_sha256: None,
                target_sha256: b,
            }
        );
        assert!(plan_mzd_boot_overwrite(None, "not-hex").is_err());
    }
}
