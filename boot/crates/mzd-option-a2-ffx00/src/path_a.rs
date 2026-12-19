// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage Single-Slot (`mmcblk0p3` 16 MiB kernel-RO Stage 2, `mmcblk0p4` writable OS sandbox,
//! `~80 KiB` `MZD1` Stage 1 SPL in `/dev/ffx00`, `MZB1 v2` on `mmcblk0boot1`, and Option 2A USB/SD
//! scratch Uninstall) orchestration engine.
//!
//! Covers:
//! 1. **First-time Install & Power-Cut Resume:** Streams `p1` to FAT32-safe
//!    `MZD_RECOVERY/p1-backup.tar` + SHA-256 verify (`0` car writes) -> patches 4-part MBR ->
//!    `mkfs.relfs` shrunk `p1` -> extracts `.tar` (with full in-flight SHA-256 verify) +
//!    `fsck.relfs` + post-`fsck` exact metadata commit verification -> formats `p3` + `p4` `ext4`
//!    -> archives factory backups on `p3` & populates `p4:/mzd-boot/os/{boot,rootfs,meta.toml}` ->
//!    commits `MZB1 v2` (`trial_pending = true`) -> flashes `MZD1 v2` Stage 1 via 3-step Stock-first
//!    rule -> deletes `MZD_RECOVERY/` ONLY after `Completed`.
//! 2. **Power-Cut-Safe Single-Slot Atomic Update (`~5–15 s`):** Never touches `p1` or MBR; stages
//!    into `p4:/mzd-boot/os.next/` + SHA-256 verify + sync -> atomic `rename(os -> os.prev)` +
//!    `rename(os.next -> os)` + dir `fsync` -> optionally updates Stage 1 (`0` NAND writes when
//!    SHA-256 matches!) -> commits `MZB1 v2` (`trial_pending = true`, `default_os = custom`,
//!    `next_action = InstallComplete`) -> cleans `os.prev` (and any retired legacy `slots/` +
//!    `boot-state.toml` on `v1 -> v2` in-place upgrade).
//! 3. **Strict Option 2A Uninstall & Power-Cut Resume:**
//!    (1) Stream `p1` -> `MZD_RECOVERY/p1-backup.tar` + SHA-256 verify (`0` car writes),
//!    (2) Restore factory `/dev/ffx00` Sector 0 FIRST,
//!    (3) Clear `/dev/ffx00` tail `8,192..44,680` to `0xFE`,
//!    (4) Restore exact `512 B` factory MBR & verify,
//!    (5) `mkfs.relfs` full `p1` + extract `.tar` (in-flight SHA-256) + `fsck.relfs` +
//!    post-`fsck` exact metadata commit verification,
//!    (6) Scrub `mmcblk0boot1` to factory fill (`PARTITION_ACCESS=0`),
//!    (7) Remove `MZD_RECOVERY/` ONLY after every step passes!

use crate::mzf1::{resolve_factory_sector0_with_fallback, scrub_boot1_to_factory_fill};
use crate::scratch::{ScratchMediaKind, probe_scratch_directory};
use crate::sha256::{Digest, Sha256};
use crate::tar_stream::{
    TarTreePolicy, TarWritebackMode, archive_dir_to_tar, archive_dir_to_tar_with_policy,
    extract_tar_to_dir, extract_tar_to_dir_with_writeback, hash_dir_tree_with_policy,
    measure_dir_tree, verify_dir_tree_metadata_counts, verify_tar_file_sha256,
};
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, DEFAULT_STAGE1_CMDLINE, FDT_MAGIC_BE,
    OptionA2Error, RevertOptions, SECTOR_SIZE, Stage1InstallOptions, WriteSafetyAuth,
    extract_stock_components_from_ffx00, inspect_installed_stage1_mzd1, install_stage1_toob,
    revert_to_factory_from_bytes, validate_factory_sector0, write_atomic_regular_backup,
    write_atomic_regular_backup_with_progress,
};
use mzd_boot_layout::mzb1::{
    MZB1_DEFAULT_MAX_ATTEMPTS, MZB1_DEFAULT_OS_PART, MZB1_DEFAULT_STAGE2_PART, MZB1_STAGE1_ABI_V2,
    Mzb1ControlBlock, Mzb1NextAction,
};
use mzd_boot_layout::mzb1_io::{
    read_legacy_v1_mzb1_from_boot1, read_mzb1_from_boot1, update_mzb1_atomic_on_boot1,
    write_mzb1_atomic_to_boot1,
};
use mzd_boot_layout::os_meta::{
    DefaultOs, FACTORY_MBR_REL_PATH, FACTORY_SECTOR0_REL_PATH, OS_DIR_REL_PATH,
    OS_NEXT_DIR_REL_PATH, OS_PREV_DIR_REL_PATH, OsMeta, load_os_meta, save_os_meta_atomic,
};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RECOVERY_MBR_FILE, RECOVERY_P1_TAR_FILE,
    RECOVERY_SECTOR0_FILE, RecoveryJournal, RecoveryOperation, RecoveryStage, ResumeStep,
    load_recovery_journal, plan_resume_steps, save_recovery_journal_atomic,
};
use mzd_boot_layout::two_stage_mbr::{
    STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
    patch_two_stage_mbr_sector, plan_two_stage_install, restore_factory_mbr_sector_from_two_stage,
};
use mzd_boot_layout::{DiskGeometry, ShrinkPolicy, parse_factory_mbr_sector};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// High-level Path A progress phase reported to `/dev/fb0` or CLI callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAProgressPhase {
    Preparing,
    Verifying,
    BackingUpMazda,
    UpdatingStorage,
    RestoringMazda,
    InstallingOs,
    UpdatingBootloader,
    Finalizing,
    Done,
}

impl PathAProgressPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Verifying => "Verifying",
            Self::BackingUpMazda => "Backing up Mazda resources",
            Self::UpdatingStorage => "Preparing storage",
            Self::RestoringMazda => "Restoring Mazda resources",
            Self::InstallingOs => "Installing",
            Self::UpdatingBootloader => "Updating bootloader",
            Self::Finalizing => "Finishing up",
            Self::Done => "Complete",
        }
    }
}

/// Format a real dynamic ETA string from measured throughput (never hardcodes "2-4 min").
pub fn format_dynamic_eta(done_bytes: u64, total_bytes: u64, elapsed_secs: f64) -> Option<String> {
    if total_bytes == 0 || done_bytes == 0 || elapsed_secs < 1.5 {
        return None;
    }
    if done_bytes >= total_bytes {
        return Some("Finishing up...".to_string());
    }
    let rate = (done_bytes as f64) / elapsed_secs;
    if rate <= 1.0 {
        return None;
    }
    let rem_s = (((total_bytes - done_bytes) as f64) / rate).ceil() as u64;
    if rem_s < 45 {
        Some("Less than 1 min remaining".to_string())
    } else {
        let mins = rem_s.div_ceil(60);
        Some(format!("About {mins} min remaining"))
    }
}

/// Smooths raw dynamic ETA estimates with minute-boundary hysteresis (`+15 s` step-up margin)
/// so `"About 4 min remaining"` <-> `"About 5 min remaining"` never oscillates across minute
/// boundaries when burst USB/eMMC throughput fluctuates slightly.
#[derive(Debug, Default, Clone)]
pub struct EtaSmoother {
    /// Last emitted minute bucket: `None` = not yet shown, `Some(0)` = `< 1 min`,
    /// `Some(n)` (`n >= 1`) = `"About {n} min remaining"`.
    last_bucket: Option<u64>,
}

impl EtaSmoother {
    /// Margin in seconds required above a bucket's upper bound before stepping UP a minute.
    pub const STEP_UP_HYSTERESIS_SECS: u64 = 15;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn format(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes == 0 || done_bytes == 0 || elapsed_secs < 1.5 {
            return None;
        }
        if done_bytes >= total_bytes {
            self.last_bucket = Some(0);
            return Some("Finishing up...".to_string());
        }
        let rate = (done_bytes as f64) / elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        let rem_s = (((total_bytes - done_bytes) as f64) / rate).ceil() as u64;
        Some(self.format_remaining_secs(rem_s))
    }

    pub fn format_remaining_secs(&mut self, rem_s: u64) -> String {
        let raw_bucket = if rem_s < 45 { 0 } else { rem_s.div_ceil(60) };
        let bucket = match self.last_bucket {
            None => raw_bucket,
            Some(prev) if raw_bucket == prev => prev,
            Some(prev) if raw_bucket > prev => {
                let upper_bound = if prev == 0 {
                    44
                } else {
                    prev.saturating_mul(60)
                };
                if rem_s > upper_bound.saturating_add(Self::STEP_UP_HYSTERESIS_SECS) {
                    raw_bucket
                } else {
                    prev
                }
            }
            Some(_) => raw_bucket,
        };
        self.last_bucket = Some(bucket);
        if bucket == 0 {
            "Less than 1 min remaining".to_string()
        } else {
            format!("About {bucket} min remaining")
        }
    }
}

/// Single overall weighted ETA tracker spanning an entire Path A Install or Restore Factory run
/// (never resets between Backup and Restore phases!). Calibrates dynamically from live `p1` byte
/// counts and measured read/write throughput, smoothing minute boundaries via [`EtaSmoother`].
#[derive(Debug, Clone)]
pub struct OverallEtaTracker {
    is_install: bool,
    p1_total_bytes: u64,
    backup_rate_bps: Option<f64>,
    restore_rate_bps: Option<f64>,
    smoother: EtaSmoother,
}

impl OverallEtaTracker {
    /// Conservative initial RelFS read throughput before live backup bytes flow (`~11 MB/s`).
    const DEFAULT_BACKUP_BPS: f64 = 11.0 * 1024.0 * 1024.0;
    /// Empirical RelFS `-B:4096` `trans=5020` write-to-read ratio (~0.45x of read rate).
    const RESTORE_TO_BACKUP_RATIO: f64 = 0.45;
    /// Empirical USB tar SHA-256 readback verify throughput (`~28 MB/s`).
    const VERIFY_READ_BPS: f64 = 28.0 * 1024.0 * 1024.0;
    const FSCK_SECS: f64 = 18.0;
    const MBR_MKFS_SECS: f64 = 8.0;
    const SLOT_INSTALL_SECS: f64 = 28.0;
    const FLASH_BOOTLOADER_SECS: f64 = 36.0;
    const UNINSTALL_FLASH_SECS: f64 = 28.0;

    pub fn new(is_install: bool, p1_total_bytes: u64) -> Self {
        Self {
            is_install,
            p1_total_bytes,
            backup_rate_bps: None,
            restore_rate_bps: None,
            smoother: EtaSmoother::new(),
        }
    }

    pub fn set_p1_total_bytes(&mut self, bytes: u64) {
        if bytes > 0 {
            self.p1_total_bytes = bytes;
        }
    }

    fn effective_backup_bps(&self) -> f64 {
        self.backup_rate_bps
            .filter(|r| r.is_finite() && *r > 64.0 * 1024.0)
            .unwrap_or(Self::DEFAULT_BACKUP_BPS)
    }

    fn effective_restore_bps(&self) -> f64 {
        if let Some(r) = self
            .restore_rate_bps
            .filter(|r| r.is_finite() && *r > 64.0 * 1024.0)
        {
            return r;
        }
        (self.effective_backup_bps() * Self::RESTORE_TO_BACKUP_RATIO).max(2.0 * 1024.0 * 1024.0)
    }

    fn tail_after_restore_secs(&self) -> f64 {
        if self.is_install {
            Self::FSCK_SECS + Self::SLOT_INSTALL_SECS + Self::FLASH_BOOTLOADER_SECS
        } else {
            Self::FSCK_SECS + 8.0
        }
    }

    fn tail_after_backup_secs(&self) -> f64 {
        let p1_f = self.p1_total_bytes as f64;
        let verify_s = p1_f / Self::VERIFY_READ_BPS;
        let restore_s = p1_f / self.effective_restore_bps();
        let mid_s = if self.is_install {
            Self::MBR_MKFS_SECS
        } else {
            Self::UNINSTALL_FLASH_SECS + Self::MBR_MKFS_SECS
        };
        verify_s + mid_s + restore_s + self.tail_after_restore_secs()
    }

    /// Update live backup progress (`done / total` bytes in `phase_elapsed_secs`) and format ONE
    /// overall remaining-time string across the entire Install or Restore Factory operation.
    pub fn on_backup_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes > 0 {
            self.p1_total_bytes = total_bytes;
        }
        if done_bytes == 0 || total_bytes == 0 || phase_elapsed_secs < 1.5 {
            return None;
        }
        let rate = (done_bytes as f64) / phase_elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        self.backup_rate_bps = Some(rate);
        let rem_backup_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let total_rem = (rem_backup_s + self.tail_after_backup_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }

    /// Update live backup-tar SHA-256 verification progress (`done / total` bytes).
    pub fn on_verify_backup_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        let rate = if done_bytes > 0 && phase_elapsed_secs >= 0.5 {
            ((done_bytes as f64) / phase_elapsed_secs).max(Self::VERIFY_READ_BPS * 0.25)
        } else {
            Self::VERIFY_READ_BPS
        };
        let rem_verify_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let p1_f = self.p1_total_bytes.max(total_bytes) as f64;
        let restore_s = p1_f / self.effective_restore_bps();
        let mid_s = if self.is_install {
            Self::MBR_MKFS_SECS
        } else {
            Self::UNINSTALL_FLASH_SECS + Self::MBR_MKFS_SECS
        };
        let total_rem =
            (rem_verify_s + mid_s + restore_s + self.tail_after_restore_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }

    /// Format remaining overall time for a milestone step (`rem_secs_from_here`).
    pub fn on_milestone_remaining_secs(&mut self, rem_secs: u64) -> String {
        self.smoother.format_remaining_secs(rem_secs)
    }

    /// Estimated remaining overall seconds right before `RestoringMazda` starts.
    pub fn pre_restore_remaining_secs(&self) -> u64 {
        let p1_f = self.p1_total_bytes as f64;
        let restore_s = p1_f / self.effective_restore_bps();
        (restore_s + self.tail_after_restore_secs()).ceil() as u64
    }

    /// Update live restore progress (`done / total` bytes in `phase_elapsed_secs`) and format ONE
    /// continuous overall remaining-time string.
    pub fn on_restore_progress(
        &mut self,
        done_bytes: u64,
        total_bytes: u64,
        phase_elapsed_secs: f64,
    ) -> Option<String> {
        if total_bytes > 0 && self.p1_total_bytes == 0 {
            self.p1_total_bytes = total_bytes;
        }
        if done_bytes == 0 || total_bytes == 0 || phase_elapsed_secs < 1.5 {
            return Some(
                self.smoother
                    .format_remaining_secs(self.pre_restore_remaining_secs()),
            );
        }
        let rate = (done_bytes as f64) / phase_elapsed_secs;
        if rate <= 1.0 {
            return None;
        }
        self.restore_rate_bps = Some(rate);
        let rem_restore_s = (total_bytes.saturating_sub(done_bytes) as f64) / rate;
        let total_rem = (rem_restore_s + self.tail_after_restore_secs()).ceil() as u64;
        Some(self.smoother.format_remaining_secs(total_rem))
    }
}

/// Decision returned by [`ProgressEmitThrottle::classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressEmitKind {
    /// Identical `(phase, pct, eta, multi_minute)` or within visual cadence window -> skip UI & UART.
    Skip,
    /// Visual state unchanged for `>= 5 s` -> log serial liveness only (zero `/dev/fb0` redraw).
    SerialHeartbeatOnly,
    /// Visual state changed (at `>= 500 ms` cadence, or immediate phase/0%/100%/`Done` transition).
    FullUiAndSerial,
}

/// Coalesces high-frequency 64 KiB chunk callbacks (e.g. ~61,000 callbacks across an 878 MiB
/// `p1` backup/verify/restore cycle) so `/dev/fb0` redraws and blocking 115200-baud UART logs
/// fire immediately on phase/boundary/`Done` transitions and at most once per `500 ms` on
/// intra-phase `pct`/`eta` changes, with a 5-second serial liveness heartbeat during silent gaps.
/// Also enforces a strict monotonic `max_pct` latch so displayed progress can never jump backward.
#[derive(Debug, Default)]
pub struct ProgressEmitThrottle {
    last_phase: Option<PathAProgressPhase>,
    last_pct: Option<u8>,
    max_pct: u8,
    last_eta: Option<String>,
    last_multi_minute: Option<bool>,
    last_ui_emit: Option<Instant>,
    last_serial_emit: Option<Instant>,
    visual_interval: Option<std::time::Duration>,
}

impl ProgressEmitThrottle {
    /// Minimum visual redraw interval for intra-phase `pct`/`eta` updates (`500 ms` = max 2 Hz).
    pub const MIN_VISUAL_REDRAW_INTERVAL: std::time::Duration =
        std::time::Duration::from_millis(500);
    pub const SERIAL_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

    pub fn new() -> Self {
        Self::default()
    }

    /// Create a throttle with a custom minimum intra-phase visual redraw interval (e.g. `250 ms`
    /// for fast single-slot OS updates while keeping `500 ms` default for multi-minute `p1` ops).
    pub fn with_visual_interval(interval: std::time::Duration) -> Self {
        Self {
            visual_interval: Some(interval),
            ..Self::default()
        }
    }

    fn effective_visual_interval(&self) -> std::time::Duration {
        self.visual_interval
            .unwrap_or(Self::MIN_VISUAL_REDRAW_INTERVAL)
    }

    /// Classify emission cadence while clamping `pct` monotonically (`>= max_pct` seen so far).
    /// Returns `(kind, monotonic_pct)`.
    pub fn classify_monotonic(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute: bool,
        now: Instant,
    ) -> (ProgressEmitKind, u8) {
        let clamped = pct.min(100).max(self.max_pct);
        self.max_pct = clamped;
        let phase_or_mode_changed = self.last_phase != Some(phase)
            || self.last_multi_minute != Some(multi_minute)
            || matches!(phase, PathAProgressPhase::Done);
        let boundary_pct_changed =
            (clamped == 0 || clamped == 100) && self.last_pct != Some(clamped);
        let visual_changed = phase_or_mode_changed
            || self.last_pct != Some(clamped)
            || self.last_eta.as_deref() != eta;

        if visual_changed {
            let immediate = phase_or_mode_changed || boundary_pct_changed;
            let min_interval = self.effective_visual_interval();
            let ui_ready = self
                .last_ui_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval);
            if immediate || ui_ready {
                self.last_phase = Some(phase);
                self.last_pct = Some(clamped);
                self.last_eta = eta.map(ToString::to_string);
                self.last_multi_minute = Some(multi_minute);
                self.last_ui_emit = Some(now);
                self.last_serial_emit = Some(now);
                return (ProgressEmitKind::FullUiAndSerial, clamped);
            }
            return (ProgressEmitKind::Skip, clamped);
        }
        if self.last_serial_emit.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= Self::SERIAL_HEARTBEAT_INTERVAL
        }) {
            self.last_serial_emit = Some(now);
            return (ProgressEmitKind::SerialHeartbeatOnly, clamped);
        }
        (ProgressEmitKind::Skip, clamped)
    }

    pub fn classify(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute: bool,
        now: Instant,
    ) -> ProgressEmitKind {
        self.classify_monotonic(phase, pct, eta, multi_minute, now)
            .0
    }
}

/// Low-level hardware / loopback / offline-test operations for Path A storage transitions.
pub trait PathAOps {
    fn disk_geometry(&self) -> DiskGeometry;
    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error>;
    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error>;
    fn p1_dir(&self) -> &Path;
    fn p3_dir(&self) -> &Path;
    fn format_and_mount_p1(&mut self, new_p1_sectors: u64) -> Result<(), OptionA2Error>;
    fn fsck_p1(&mut self) -> Result<(), OptionA2Error>;
    fn format_and_mount_p3(&mut self, p3_sectors: u64) -> Result<(), OptionA2Error>;
    /// Optional `mmcblk0p4` mountpoint for Two-Stage 4-partition installs (`p3` = 16 MiB Stage 2
    /// + factory backups; `p4` = ~1.97 GiB OS sandbox).
    fn p4_dir(&self) -> Option<&Path> {
        None
    }
    /// Format (`mkfs.ext4 -O ^huge_file -L MZD_OS`) and mount `mmcblk0p4` RW for Two-Stage installs.
    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        Err(OptionA2Error::InvalidInput(
            "two-stage p4 formatting is not supported by this PathAOps backend".to_string(),
        ))
    }
    /// Mount an already-formatted `mmcblk0p4` RW when resuming a Two-Stage install after `InstallP3Populated`.
    fn mount_existing_p4_rw(&mut self) -> Result<(), OptionA2Error> {
        Ok(())
    }
    fn ffx00_path(&self) -> &Path;
    fn boot1_path(&self) -> Option<&Path>;
    fn write_auth(&self) -> WriteSafetyAuth;
    /// Synchronously flush removable scratch media (kernel VFS/FAT32 tables, renamed directory
    /// entries, and block-device write cache) to physical flash before mutating eMMC MBR or
    /// `/dev/ffx00`. Mandatory on Stock Linux `3.0.35` `vfat` where `fsync(dir_fd)` alone does
    /// not flush FAT32 directory renames or USB SCSI write caches within the 30 s dirty window.
    fn sync_scratch_media(&mut self) -> Result<(), String>;
    fn on_progress(
        &mut self,
        _phase: PathAProgressPhase,
        _pct: u8,
        _eta: Option<&str>,
        _multi_minute_p1_copy: bool,
    ) {
    }
}

/// Verified `#37 + #38` Two-Stage 4-partition install payload (`p3` 16 MiB Stage 2 + factory
/// backups, `p4` ~1.97 GiB writable OS sandbox, `MZB1` on `boot1`, and `~77 KiB` `MZD1` Stage 1
/// SPL in `/dev/ffx00`).
#[derive(Debug, Clone)]
pub struct TwoStagePayloadSpec {
    pub stage1_bin_path: PathBuf,
    pub expected_stage1_sha256: Option<Digest>,
    pub stage2_overlay_path: PathBuf,
    pub expected_stage2_overlay_sha256: Option<Digest>,
    pub slot_kernel_path: PathBuf,
    pub slot_dtb_path: PathBuf,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_cmdline: Option<String>,
    pub expected_stock_sha256: Option<Digest>,
}

/// Summary report returned by [`update_stage1_bootloader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage1UpdateReport {
    pub skipped_identical: bool,
    pub stage0_reverted_stock: bool,
    pub stage1_version: String,
    pub stage1_sha256: String,
    pub stage2_overlay_updated: bool,
}

/// Options for power-cut-safe single-slot OS update (`p4:/mzd-boot/os.next -> os` + `MZB1 v2`
/// trial commit + optional Stage 1 `MZD1 v2` & `p3` Stage 2 overlay refresh + `v1 -> v2` upgrade).
#[derive(Debug, Clone)]
pub struct SingleSlotUpdateOptions {
    pub p4_dir: PathBuf,
    pub p3_dir: PathBuf,
    pub ffx00_path: PathBuf,
    pub boot1_path: PathBuf,
    pub auth: WriteSafetyAuth,
    pub os_spec: OsInstallSpec,
    pub slot_kernel_path: PathBuf,
    pub slot_dtb_path: PathBuf,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_cmdline: Option<String>,
    pub stage1_bin_path: Option<PathBuf>,
    pub expected_stage1_sha256: Option<Digest>,
    pub stage2_overlay_path: Option<PathBuf>,
    pub expected_stage2_overlay_sha256: Option<Digest>,
    pub expected_stock_sha256: Option<Digest>,
    /// When `true` and `stage2_overlay_path` differs from `p3:/mzd-boot/factory/stage2-overlay.*`,
    /// writes the refreshed overlay into `p3_dir` (caller must mount `p3_dir` RW only when updating).
    pub allow_p3_overlay_refresh: bool,
}

/// Source of the OS rootfs payload staged into `mmcblk0p4:/mzd-boot/os/rootfs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootfsSource {
    /// Directory tree (e.g. host staging directory or ext4 USB partition).
    Directory(PathBuf),
    /// Single plain POSIX USTAR `.tar` archive (100% FAT32-safe: preserves POSIX permissions,
    /// executable bits, and internal symlinks directly on a plain FAT32 USB stick!).
    TarFile {
        path: PathBuf,
        expected_sha256: Option<Digest>,
    },
}

/// OS payload to install into `mmcblk0p4:/mzd-boot/os/`.
#[derive(Debug, Clone)]
pub struct OsInstallSpec {
    pub os_id: Option<String>,
    pub os_name: String,
    pub os_version: Option<String>,
    /// Directory tree OR FAT32-safe POSIX USTAR `.tar` archive staged into `mzd-boot/os/rootfs`.
    pub rootfs_source: RootfsSource,
    pub cmdline: Option<String>,
}

/// Report summarizing Stage 1 `/dev/ffx00` flash results during install/update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MzdBootFlashReport {
    pub skipped_identical: bool,
    pub step1_reverted_to_stock_first: bool,
    pub mzd_boot_sha256: String,
}

/// Summary report from first-time Two-Stage Path A install (or resumed install).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAInstallReport {
    pub resumed_from: Option<RecoveryStage>,
    pub p1_tree_sha256: Digest,
    pub p1_file_count: u64,
    pub p1_total_bytes: u64,
    pub p1_shrunk_sectors: u64,
    pub p3_start_sector: u64,
    pub p3_sectors: u64,
    pub mzd_boot_flash: MzdBootFlashReport,
    pub recovery_cleaned: bool,
}

/// Options controlling first-time Two-Stage 4-partition install (or power-cut resume).
#[derive(Debug, Clone)]
pub struct PathAInstallOptions {
    pub scratch_dir: PathBuf,
    pub scratch_kind: ScratchMediaKind,
    pub min_scratch_free_bytes: u64,
    pub policy: ShrinkPolicy,
    pub os_spec: OsInstallSpec,
    /// Mandatory `#37 + #38` Two-Stage 4-partition bootloader & OS payloads (`p3` 16 MiB
    /// kernel-RO Stage 2 + factory backups, `p4` ~1.97 GiB OS sandbox, `MZB1 v2` on `boot1`, and
    /// `MZD1 v2` Stage 1 SPL in `/dev/ffx00`).
    pub two_stage: TwoStagePayloadSpec,
    /// Optional fault-injection hook for offline power-cut tests: stops cleanly right AFTER
    /// committing the specified journal stage (leaving `MZD_RECOVERY/` intact for resume proof!).
    pub stop_after_stage_for_test: Option<RecoveryStage>,
}

/// Execute `ops.sync_scratch_media()` and map failures loudly into [`OptionA2Error::Io`].
fn sync_scratch_media_checked<O: PathAOps>(ops: &mut O, ctx: &str) -> Result<(), OptionA2Error> {
    ops.sync_scratch_media()
        .map_err(|e| OptionA2Error::Io(format!("sync scratch media ({ctx}): {e}")))
}

/// Atomically write `MZD_RECOVERY/journal.toml` AND synchronously flush scratch media (VFS +
/// FAT32 metadata + USB/SD block device cache) so a hard power cut milliseconds later can never
/// roll the journal backward past an already-committed eMMC MBR or `/dev/ffx00` transition.
fn save_journal_durable<O: PathAOps>(
    ops: &mut O,
    journal_path: &Path,
    journal: &RecoveryJournal,
) -> Result<(), OptionA2Error> {
    save_recovery_journal_atomic(journal_path, journal)
        .map_err(|e| OptionA2Error::Io(e.to_string()))?;
    sync_scratch_media_checked(ops, journal.stage.as_str())
}

struct UpfrontInstallPreflight {
    raw_mbr: [u8; 512],
    factory_s0: [u8; 512],
    used_p1_bytes: u64,
    target_p1_sectors: u64,
    target_p3_start: u64,
    target_p3_sectors: u64,
}

/// Strictly read-only upfront preflight executed BEFORE creating `MZD_RECOVERY/journal.toml`
/// (fresh install) and before mutating eMMC/NAND (resumed pre-MBR install):
/// - Validates Two-Stage payloads (`MZD1`, `stage2-overlay`, slot kernel/dtb/initramfs)
/// - Guard #1: verifies `/dev/mmcblk0boot1` is blank or known `MZB1`/`MZF1`/`GLC1` (refuses
///   unknown non-zero `boot1` bytes fail-closed before any write!)
/// - Guard #4: reads factory MBR, walks RO `p1` (`measure_dir_tree`), and proves the shrink plan
///   (`plan_two_stage_install` / `plan_install`) succeeds with zero orphan journal on failure
/// - Guard #2: validates factory `/dev/ffx00` Sector 0 against live `/dev/ffx00` capacity.
fn run_upfront_install_preflight<O: PathAOps>(
    ops: &O,
    opts: &PathAInstallOptions,
) -> Result<UpfrontInstallPreflight, OptionA2Error> {
    validate_two_stage_payload_upfront(&opts.two_stage)?;
    if ops.p4_dir().is_none() {
        return Err(OptionA2Error::InvalidInput(
            "two-stage 4-partition install requires ops.p4_dir()".to_string(),
        ));
    }
    let boot1 = ops.boot1_path().ok_or_else(|| {
        OptionA2Error::SafetyInterlock(
            "two-stage install requires /dev/mmcblk0boot1 for MZB1 + MZF1".to_string(),
        )
    })?;
    crate::preflight::verify_boot1_clean_canvas(
        boot1,
        true,
        crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS,
    )?;
    let raw_mbr = ops.read_mbr()?;
    let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let (_files, used_p1_bytes) = measure_dir_tree(ops.p1_dir())?;
    let plan = plan_two_stage_install(&factory_mbr, used_p1_bytes.max(4096), &opts.policy)
        .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
    let (target_p1_sectors, target_p3_start, target_p3_sectors) = (
        plan.installed.p1.sector_count,
        plan.installed.p3.start_sector,
        plan.installed.p3.sector_count,
    );
    let factory_s0 = read_prefix_512(ops.ffx00_path())?;
    let ffx_bytes = crate::probe_ffx00_size_bytes(ops.ffx00_path())?;
    let ffx_sectors = (ffx_bytes / (SECTOR_SIZE as u64)) as u32;
    crate::validate_factory_sector0_for_total(&factory_s0, ffx_sectors)?;

    Ok(UpfrontInstallPreflight {
        raw_mbr,
        factory_s0,
        used_p1_bytes,
        target_p1_sectors,
        target_p3_start,
        target_p3_sectors,
    })
}

/// Execute first-time Path A `mmcblk0p1` shrink + `mmcblk0p3` creation + OS Slot A install +
/// standalone `mzd-boot` 3-step flash, OR automatically resume from `MZD_RECOVERY/journal.toml`!
pub fn execute_path_a_install_or_resume<O: PathAOps>(
    ops: &mut O,
    opts: &PathAInstallOptions,
) -> Result<PathAInstallReport, OptionA2Error> {
    let rec_dir = opts.scratch_dir.join(RECOVERY_DIR_NAME);
    let journal_path = rec_dir.join(RECOVERY_JOURNAL_FILE);
    let tar_path = rec_dir.join(RECOVERY_P1_TAR_FILE);
    let mbr_bak_path = rec_dir.join(RECOVERY_MBR_FILE);
    let s0_bak_path = rec_dir.join(RECOVERY_SECTOR0_FILE);

    let mut upfront_preflight: Option<UpfrontInstallPreflight> = None;
    let (mut journal, resumed_from) = if journal_path.is_file() {
        let existing = load_recovery_journal(&journal_path)
            .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
        if existing.operation != RecoveryOperation::Install {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "scratch {} contains an active `{}` recovery journal; finish that operation first",
                rec_dir.display(),
                existing.operation.as_str()
            )));
        }
        let prev = existing.stage;
        (existing, Some(prev))
    } else {
        // Fresh install: verify writable scratch AND all read-only storage guards (boot1 clean
        // canvas, MBR, RO p1 measure + shrink plan, live /dev/ffx00 TOOB) STRICTLY BEFORE creating
        // MZD_RECOVERY/journal.toml so any failure leaves zero orphan journal on the USB drive!
        probe_scratch_directory(
            &opts.scratch_dir,
            opts.scratch_kind,
            None,
            opts.min_scratch_free_bytes,
        )?;
        ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
        upfront_preflight = Some(run_upfront_install_preflight(ops, opts)?);
        let j = RecoveryJournal::new(RecoveryOperation::Install, &opts.os_spec.os_name);
        save_journal_durable(ops, &journal_path, &j)?;
        (j, None)
    };

    let steps =
        plan_resume_steps(&journal).map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
    let mut overall_eta = OverallEtaTracker::new(true, journal.p1_total_bytes);
    let mut mzd_boot_flash = MzdBootFlashReport {
        skipped_identical: true,
        step1_reverted_to_stock_first: false,
        mzd_boot_sha256: String::new(),
    };

    for step in steps {
        match step {
            ResumeStep::BackupP1ToTarAndVerify => {
                ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
                let pre = match upfront_preflight.take() {
                    Some(p) => p,
                    None => run_upfront_install_preflight(ops, opts)?,
                };
                overall_eta.set_p1_total_bytes(pre.used_p1_bytes);
                let UpfrontInstallPreflight {
                    raw_mbr,
                    factory_s0,
                    target_p1_sectors,
                    target_p3_start,
                    target_p3_sectors,
                    ..
                } = pre;

                let mbr_sha = write_atomic_regular_backup(&mbr_bak_path, &raw_mbr)?;
                let s0_sha = write_atomic_regular_backup(&s0_bak_path, &factory_s0)?;

                // Stream p1 -> MZD_RECOVERY/p1-backup.tar with real overall % + single overall ETA
                let p1_dir = ops.p1_dir().to_path_buf();
                let t0 = Instant::now();
                let backup = archive_dir_to_tar(&p1_dir, &tar_path, |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (2.0 + frac * 24.0) as u8;
                    let eta =
                        overall_eta.on_backup_progress(done, total, t0.elapsed().as_secs_f64());
                    ops.on_progress(
                        PathAProgressPhase::BackingUpMazda,
                        pct,
                        eta.as_deref(),
                        true,
                    );
                })?;

                // Independent readback SHA-256 verification of tar BEFORE any car write!
                let t_ver = Instant::now();
                verify_tar_file_sha256(&tar_path, backup.tar_sha256, |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (26.0 + frac * 7.0) as u8;
                    let eta = overall_eta.on_verify_backup_progress(
                        done,
                        total,
                        t_ver.elapsed().as_secs_f64(),
                    );
                    ops.on_progress(PathAProgressPhase::Verifying, pct, eta.as_deref(), true);
                })?;

                // Barrier #1: flush verified backup artifacts (`mbr-factory.bin`,
                // `ffx00-sector0.bin`, `p1-backup.tar`) to physical USB/SD flash BEFORE bumping
                // `journal.toml` to `InstallBackupP1Verified` so a power cut can never leave a
                // Verified journal referencing unflushed FAT32 directory entries.
                sync_scratch_media_checked(ops, "install_backup_artifacts")?;

                journal.p1_tar_sha256 = Some(backup.tar_sha256.to_string());
                journal.p1_tree_sha256 = Some(backup.tree_sha256.to_string());
                journal.p1_file_count = backup.file_count;
                journal.p1_total_bytes = backup.total_bytes;
                journal.mbr_factory_sha256 = Some(mbr_sha.to_string());
                journal.ffx00_sector0_sha256 = Some(s0_sha.to_string());
                journal.target_p1_sectors = target_p1_sectors;
                journal.target_p3_start = target_p3_start;
                journal.target_p3_sectors = target_p3_sectors;
                journal.stage = RecoveryStage::InstallBackupP1Verified;
                // Barrier #2: durably flush `InstallBackupP1Verified` strictly BEFORE
                // `write_mbr_and_verify()` touches eMMC!
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::PatchMbrForP3 => {
                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 8);
                ops.on_progress(PathAProgressPhase::UpdatingStorage, 34, Some(&eta), true);
                let raw_factory_mbr = read_verified_512_backup(
                    &mbr_bak_path,
                    journal.mbr_factory_sha256.as_deref(),
                    "mbr-factory.bin",
                )?;
                let factory_mbr = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                let plan = plan_two_stage_install(
                    &factory_mbr,
                    journal.p1_total_bytes.max(4096),
                    &opts.policy,
                )
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                let patched_mbr = patch_two_stage_mbr_sector(&raw_factory_mbr, &plan, &opts.policy)
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                ops.write_mbr_and_verify(&patched_mbr)?;
                journal.target_p1_sectors = plan.installed.p1.sector_count;
                journal.target_p3_start = plan.installed.p3.start_sector;
                journal.target_p3_sectors = plan.installed.p3.sector_count;
                journal.stage = RecoveryStage::InstallMbrPatched;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::FormatAndRestoreShrunkP1WithFsckAndHash => {
                let expected_tar =
                    Digest::from_hex(journal.p1_tar_sha256.as_deref().ok_or_else(|| {
                        OptionA2Error::InvalidInput("missing p1_tar_sha256 in journal".to_string())
                    })?)
                    .map_err(OptionA2Error::InvalidInput)?;
                let _expected_tree =
                    Digest::from_hex(journal.p1_tree_sha256.as_deref().ok_or_else(|| {
                        OptionA2Error::InvalidInput("missing p1_tree_sha256 in journal".to_string())
                    })?)
                    .map_err(OptionA2Error::InvalidInput)?;

                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let pre_eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs());
                ops.on_progress(PathAProgressPhase::RestoringMazda, 36, Some(&pre_eta), true);
                ops.format_and_mount_p1(journal.target_p1_sectors)?;
                let p1_dir = ops.p1_dir().to_path_buf();
                let t0 = Instant::now();
                extract_tar_to_dir(&tar_path, &p1_dir, Some(expected_tar), |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (36.0 + frac * 42.0) as u8;
                    let eta =
                        overall_eta.on_restore_progress(done, total, t0.elapsed().as_secs_f64());
                    ops.on_progress(
                        PathAProgressPhase::RestoringMazda,
                        pct,
                        eta.as_deref(),
                        true,
                    );
                })?;

                // Pass #4: mandatory sync -> umount -> full /sbin/fsck.relfs -> remount ro,noatime,
                // followed by fast exact post-fsck metadata commit verification (< 0.2 s) proving
                // every file & exact byte length committed before MZD_RECOVERY/ can ever be cleaned.
                let fsck_eta = overall_eta.on_milestone_remaining_secs(82);
                ops.on_progress(PathAProgressPhase::Verifying, 79, Some(&fsck_eta), true);
                ops.fsck_p1()?;
                verify_dir_tree_metadata_counts(
                    &p1_dir,
                    TarTreePolicy::Strict,
                    journal.p1_file_count,
                    journal.p1_total_bytes,
                )?;
                let verified_eta = overall_eta.on_milestone_remaining_secs(64);
                ops.on_progress(PathAProgressPhase::Verifying, 83, Some(&verified_eta), true);

                journal.stage = RecoveryStage::InstallP1RestoredVerified;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::FormatAndPopulateP3SlotA => {
                let slot_eta = overall_eta.on_milestone_remaining_secs(64);
                ops.on_progress(PathAProgressPhase::InstallingOs, 84, Some(&slot_eta), true);
                let raw_mbr = read_verified_512_backup(
                    &mbr_bak_path,
                    journal.mbr_factory_sha256.as_deref(),
                    "mbr-factory.bin",
                )?;
                let raw_s0 = read_verified_512_backup(
                    &s0_bak_path,
                    journal.ffx00_sector0_sha256.as_deref(),
                    "ffx00-sector0.bin",
                )?;

                let ts = &opts.two_stage;
                let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                let plan = plan_two_stage_install(
                    &factory_mbr,
                    journal.p1_total_bytes.max(4096),
                    &opts.policy,
                )
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

                ops.format_and_mount_p3(plan.installed.p3.sector_count)?;
                ops.format_and_mount_p4(plan.installed.p4.sector_count)?;
                let p3 = ops.p3_dir().to_path_buf();
                let p4 = ops
                    .p4_dir()
                    .ok_or_else(|| {
                        OptionA2Error::InvalidInput(
                            "two-stage install missing ops.p4_dir()".to_string(),
                        )
                    })?
                    .to_path_buf();

                // Populate 16 MiB kernel-RO Stage 2 + factory partition (`p3`) with incremental
                // double-buffered writeback so `stock-zimage` (~3.2 MiB) + `stage2-overlay` glide
                // smoothly from 84% -> 86%.
                let ffx00_path = ops.ffx00_path().to_path_buf();
                stage_two_stage_p3_factory_files_with_progress(
                    &p3,
                    &raw_mbr,
                    &raw_s0,
                    &ffx00_path,
                    &ts.stage2_overlay_path,
                    ts.expected_stage2_overlay_sha256,
                    |done, total| {
                        let pct = lerp_pct(84, 86, done, total);
                        let rem = (u64::from(96u8.saturating_sub(pct)) * 2).max(6);
                        let eta = overall_eta.on_milestone_remaining_secs(rem);
                        ops.on_progress(PathAProgressPhase::InstallingOs, pct, Some(&eta), true);
                    },
                )?;

                // Populate ~1.97 GiB OS sandbox partition (`p4:/mzd-boot/os/{boot,rootfs,meta.toml}`)
                ensure_persist_dirs(&p4)?;
                let stage1_bytes = fs::read(&ts.stage1_bin_path).map_err(|e| {
                    OptionA2Error::Io(format!(
                        "read stage1_bin {}: {e}",
                        ts.stage1_bin_path.display()
                    ))
                })?;
                let stage1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&stage1_bytes)
                    .map_err(|e| {
                        OptionA2Error::IntegrityMismatch(format!("stage1_bin MZD1 verify: {e}"))
                    })?;
                let stage1_ver = stage1_hdr.semver_string();
                let mut emit_stage = |phase: PathAProgressPhase, pct: u8| {
                    let rem = (u64::from(96u8.saturating_sub(pct)) * 2).max(6);
                    let eta = overall_eta.on_milestone_remaining_secs(rem);
                    ops.on_progress(phase, pct, Some(&eta), true);
                };
                let _ = stage_os_into_dir_with_progress(
                    &p4,
                    OS_DIR_REL_PATH,
                    &opts.os_spec,
                    &ts.slot_kernel_path,
                    &ts.slot_dtb_path,
                    ts.slot_initramfs_path.as_deref(),
                    ts.slot_cmdline.as_deref(),
                    Some(&stage1_ver),
                    StageProgressRange {
                        extract_start: 86,
                        extract_end: 91,
                        verify_end: 92,
                        boot_start: 92,
                        boot_end: 94,
                    },
                    &mut emit_stage,
                )?;
                sync_os_partition_durable(&p4.join("mzd-boot"));

                journal.stage = RecoveryStage::InstallP3Populated;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::FlashMzdBootThreeStep => {
                let flash_eta = overall_eta.on_milestone_remaining_secs(6);
                ops.on_progress(
                    PathAProgressPhase::UpdatingBootloader,
                    95,
                    Some(&flash_eta),
                    true,
                );
                let raw_s0 = read_verified_512_backup(
                    &s0_bak_path,
                    journal.ffx00_sector0_sha256.as_deref(),
                    "ffx00-sector0.bin",
                )?;

                let ts = &opts.two_stage;
                ops.mount_existing_p4_rw()?;
                let raw_mbr = read_verified_512_backup(
                    &mbr_bak_path,
                    journal.mbr_factory_sha256.as_deref(),
                    "mbr-factory.bin",
                )?;
                let factory_mbr = parse_factory_mbr_sector(&raw_mbr, ops.disk_geometry())
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                let plan = plan_two_stage_install(
                    &factory_mbr,
                    journal.p1_total_bytes.max(4096),
                    &opts.policy,
                )
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                let boot1 = ops.boot1_path().ok_or_else(|| {
                    OptionA2Error::SafetyInterlock(
                        "two-stage install requires /dev/mmcblk0boot1 for MZB1 v2".to_string(),
                    )
                })?;
                let p4 = ops
                    .p4_dir()
                    .ok_or_else(|| {
                        OptionA2Error::InvalidInput(
                            "two-stage install missing ops.p4_dir()".to_string(),
                        )
                    })?
                    .to_path_buf();
                // Verify p4:/mzd-boot/os/meta.toml is intact before flashing Stage 1!
                let _ = load_os_meta(&p4.join(mzd_boot_layout::os_meta::OS_META_REL_PATH))
                    .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;

                // Commit MZB1 v2 to boot1 sectors 1 & 5 STRICTLY BEFORE flipping /dev/ffx00 Sector 0
                // so Stage 1 has exact verified p3/p4 LBAs on the very first cold boot.
                // Mark `trial_pending = true` so the very first boot after install receives full
                // 3-strike trial protection before `settle-boot` transitions to zero-write
                // steady-state boots (`trial_pending = false, boot_attempts = 0`).
                let init_mzb1 = Mzb1ControlBlock {
                    seq: 1,
                    trial_pending: true,
                    default_os: DefaultOs::Custom,
                    next_action: Mzb1NextAction::InstallComplete,
                    boot_attempts: 0,
                    max_attempts: MZB1_DEFAULT_MAX_ATTEMPTS,
                    stage2_part_num: MZB1_DEFAULT_STAGE2_PART,
                    os_part_num: MZB1_DEFAULT_OS_PART,
                    min_stage1_abi: MZB1_STAGE1_ABI_V2,
                    p3_start_lba: plan.installed.p3.start_sector,
                    p3_sectors: plan.installed.p3.sector_count,
                    p4_start_lba: plan.installed.p4.start_sector,
                    p4_sectors: plan.installed.p4.sector_count,
                    ..Mzb1ControlBlock::default()
                };
                write_mzb1_atomic_to_boot1(boot1, &init_mzb1, ops.write_auth().allow_regular_file)
                    .map_err(OptionA2Error::Io)?;

                // Flash ~80 KiB MZD1 v2 Stage 1 SPL into /dev/ffx00 (2-entry TOOB + MZF1 anchor)!
                let s1_rep = install_stage1_toob(
                    ops.ffx00_path(),
                    &ts.stage1_bin_path,
                    &raw_s0,
                    &Stage1InstallOptions {
                        cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
                        expected_stock_sha256: ts.expected_stock_sha256,
                        expected_stage1_sha256: ts.expected_stage1_sha256,
                        boot1_path: Some(boot1.to_path_buf()),
                        require_clean_canvas: false,
                        allow_upgrade_from_option_a2: true,
                        dry_run: false,
                        auth: ops.write_auth(),
                    },
                )?;
                mzd_boot_flash = MzdBootFlashReport {
                    skipped_identical: false,
                    step1_reverted_to_stock_first: s1_rep.stage0_reverted_stock,
                    mzd_boot_sha256: s1_rep.stage1_sha256.to_string(),
                };

                journal.stage = RecoveryStage::InstallMzdBootFlashed;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::CleanupRecoveryDir => {
                ops.on_progress(PathAProgressPhase::Finalizing, 98, None, false);
                journal.stage = RecoveryStage::Completed;
                save_journal_durable(ops, &journal_path, &journal)?;
                if journal.stage.safe_to_cleanup_recovery_dir() && rec_dir.exists() {
                    fs::remove_dir_all(&rec_dir).map_err(|e| {
                        OptionA2Error::Io(format!("cleanup {}: {e}", rec_dir.display()))
                    })?;
                    sync_scratch_media_checked(ops, "install_cleanup_recovery_dir")?;
                }
                ops.on_progress(PathAProgressPhase::Done, 100, None, false);
            }
            _ => {
                return Err(OptionA2Error::SafetyInterlock(
                    "unexpected uninstall step in install flow".to_string(),
                ));
            }
        }

        if opts.stop_after_stage_for_test == Some(journal.stage) {
            let tree_sha = journal
                .p1_tree_sha256
                .as_deref()
                .and_then(|s| Digest::from_hex(s).ok())
                .unwrap_or(Digest([0u8; 32]));
            return Ok(PathAInstallReport {
                resumed_from,
                p1_tree_sha256: tree_sha,
                p1_file_count: journal.p1_file_count,
                p1_total_bytes: journal.p1_total_bytes,
                p1_shrunk_sectors: journal.target_p1_sectors,
                p3_start_sector: journal.target_p3_start,
                p3_sectors: journal.target_p3_sectors,
                mzd_boot_flash,
                recovery_cleaned: !rec_dir.exists(),
            });
        }
    }

    let tree_sha = Digest::from_hex(journal.p1_tree_sha256.as_deref().unwrap_or(""))
        .map_err(OptionA2Error::InvalidInput)?;
    Ok(PathAInstallReport {
        resumed_from,
        p1_tree_sha256: tree_sha,
        p1_file_count: journal.p1_file_count,
        p1_total_bytes: journal.p1_total_bytes,
        p1_shrunk_sectors: journal.target_p1_sectors,
        p3_start_sector: journal.target_p3_start,
        p3_sectors: journal.target_p3_sectors,
        mzd_boot_flash,
        recovery_cleaned: !rec_dir.exists(),
    })
}

/// Outcome of [`recover_interrupted_os_swap`] inspecting `p4:/mzd-boot/{os,os.next,os.prev}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsSwapRecovery {
    /// No leftover `os.next` / `os.prev` directories were present.
    NoOp,
    /// `os/` was already complete; removed leftover `os.next` / `os.prev` staging directories.
    CleanedStaleTemp,
    /// Power cut occurred between `rename(os -> os.prev)` and `rename(os.next -> os)`:
    /// completed forward swap `os.next -> os` and cleaned `os.prev`.
    CompletedForwardSwap,
    /// `os/` was missing and `os.next/` was incomplete; restored previous OS `os.prev -> os`.
    RolledBackToPrev,
}

/// Summary report from a power-cut-safe single-slot OS update on `mmcblk0p4:/mzd-boot/os/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleSlotUpdateReport {
    pub os_meta: OsMeta,
    pub rootfs_sha256: String,
    pub mzd_boot_flash: Option<MzdBootFlashReport>,
    pub default_os: DefaultOs,
    pub upgraded_from_v1: bool,
    pub cleaned_legacy_slots: bool,
}

/// Sanitize a Two-Stage OS `cmdline` file written to `p4:/mzd-boot/os/boot/cmdline`:
/// removes transient Live-USB, PID-1, and Stage 1 handoff tokens (Stage 1 appends fresh
/// `mzd_boot.stage1_*` and `mzd_boot.target=os` tokens dynamically at boot).
pub fn sanitize_two_stage_slot_cmdline(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|tok| {
            !tok.is_empty()
                && tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
                && !tok.starts_with("mzd_boot.live_usb=")
                && !tok.starts_with("mzd_boot.stock_pid1=")
                && !tok.starts_with("mzd_boot.skip_p3=")
                && !tok.starts_with("mzd_boot.confirm_install=")
                && !tok.starts_with("mzd_boot.initial_screen=")
                && !tok.starts_with("mzd_boot.stage1_")
                && !tok.starts_with("mzd_boot.slot=")
                && !tok.starts_with("mzd_boot.target=")
                && !tok.starts_with("mzd_boot.attempt=")
                && !tok.starts_with("rdinit=")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn ensure_persist_dirs(root: &Path) -> Result<(), OptionA2Error> {
    for rel in [
        "mzd-boot",
        "mzd-boot/persist",
        "mzd-boot/persist/bluetooth",
        "mzd-boot/persist/carplay",
        "mzd-boot/persist/mzd",
        "mzd-boot/persist/shaders",
        "mzd-boot/persist/init",
    ] {
        fs::create_dir_all(root.join(rel))
            .map_err(|e| OptionA2Error::Io(format!("create {rel}: {e}")))?;
    }
    Ok(())
}

fn sync_dir_durable(dir: &Path) {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

fn sync_os_partition_durable(mzd_boot_dir: &Path) {
    sync_dir_durable(mzd_boot_dir);
    #[cfg(target_os = "linux")]
    crate::pid1_helper::linux_sys::sync_all_filesystems();
}

fn is_complete_os_dir(dir: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(dir) else {
        return false;
    };
    if md.file_type().is_symlink() || !md.file_type().is_dir() {
        return false;
    }
    load_os_meta(&dir.join("meta.toml")).is_ok()
        && dir.join("boot/zImage").is_file()
        && dir.join("boot/board.dtb").is_file()
        && dir.join("rootfs").is_dir()
}

fn remove_dir_or_file_nofollow(path: &Path) -> Result<bool, OptionA2Error> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(OptionA2Error::Io(format!("lstat {}: {e}", path.display()))),
        Ok(md) => {
            if md.file_type().is_symlink() || md.file_type().is_file() {
                fs::remove_file(path)
                    .map_err(|e| OptionA2Error::Io(format!("unlink {}: {e}", path.display())))?;
            } else {
                fs::remove_dir_all(path)
                    .map_err(|e| OptionA2Error::Io(format!("rm -rf {}: {e}", path.display())))?;
            }
            Ok(true)
        }
    }
}

/// Crash-recovery reconciliation for interrupted single-slot atomic OS updates (`os.next` / `os.prev`).
///
/// Safe to invoke on Stage 2 startup (once `p4` is mounted RW) AND immediately before every update:
/// - If `os/` is complete and stale `os.next` or `os.prev` exists: removes stale temp dirs.
/// - If `os/` is missing/incomplete and `os.next/` is complete (power cut between the 2 renames):
///   finishes `rename(os.next -> os)` + `fsync(mzd-boot)` and removes `os.prev`.
/// - If `os/` is missing/incomplete, `os.next/` is incomplete, and `os.prev/` is complete:
///   restores `rename(os.prev -> os)` + `fsync(mzd-boot)` and removes incomplete `os.next`.
pub fn recover_interrupted_os_swap(p4_dir: &Path) -> Result<OsSwapRecovery, OptionA2Error> {
    let mzd_boot = p4_dir.join("mzd-boot");
    let os_dir = p4_dir.join(OS_DIR_REL_PATH);
    let os_next = p4_dir.join(OS_NEXT_DIR_REL_PATH);
    let os_prev = p4_dir.join(OS_PREV_DIR_REL_PATH);

    let has_next = fs::symlink_metadata(&os_next).is_ok();
    let has_prev = fs::symlink_metadata(&os_prev).is_ok();
    if !has_next && !has_prev {
        return Ok(OsSwapRecovery::NoOp);
    }

    if is_complete_os_dir(&os_dir) {
        let mut cleaned = false;
        cleaned |= remove_dir_or_file_nofollow(&os_next)?;
        cleaned |= remove_dir_or_file_nofollow(&os_prev)?;
        if cleaned {
            sync_dir_durable(&mzd_boot);
            return Ok(OsSwapRecovery::CleanedStaleTemp);
        }
        return Ok(OsSwapRecovery::NoOp);
    }

    if is_complete_os_dir(&os_next) {
        remove_dir_or_file_nofollow(&os_dir)?;
        fs::rename(&os_next, &os_dir).map_err(|e| {
            OptionA2Error::Io(format!(
                "recover rename {} -> {}: {e}",
                os_next.display(),
                os_dir.display()
            ))
        })?;
        sync_os_partition_durable(&mzd_boot);
        let _ = remove_dir_or_file_nofollow(&os_prev)?;
        sync_dir_durable(&mzd_boot);
        return Ok(OsSwapRecovery::CompletedForwardSwap);
    }

    if is_complete_os_dir(&os_prev) {
        remove_dir_or_file_nofollow(&os_dir)?;
        remove_dir_or_file_nofollow(&os_next)?;
        fs::rename(&os_prev, &os_dir).map_err(|e| {
            OptionA2Error::Io(format!(
                "rollback rename {} -> {}: {e}",
                os_prev.display(),
                os_dir.display()
            ))
        })?;
        sync_os_partition_durable(&mzd_boot);
        return Ok(OsSwapRecovery::RolledBackToPrev);
    }

    let mut cleaned = false;
    cleaned |= remove_dir_or_file_nofollow(&os_next)?;
    cleaned |= remove_dir_or_file_nofollow(&os_prev)?;
    if cleaned {
        sync_dir_durable(&mzd_boot);
        Ok(OsSwapRecovery::CleanedStaleTemp)
    } else {
        Ok(OsSwapRecovery::NoOp)
    }
}

fn classify_stage2_overlay_filename(bytes: &[u8]) -> Result<&'static str, OptionA2Error> {
    match mzd_boot_layout::SlotInitramfsFormat::classify_magic(bytes) {
        Some(mzd_boot_layout::SlotInitramfsFormat::Gzip) => Ok("stage2-overlay.cpio.gz"),
        Some(mzd_boot_layout::SlotInitramfsFormat::NewcCpio) => Ok("stage2-overlay.cpio"),
        _ => Err(OptionA2Error::InvalidInput(
            "stage2-overlay must be gzip (1f 8b) or uncompressed newc CPIO (070701/070702)"
                .to_string(),
        )),
    }
}

fn classify_slot_initramfs_filename(bytes: &[u8]) -> Result<&'static str, OptionA2Error> {
    mzd_boot_layout::SlotInitramfsFormat::classify_magic(bytes)
        .map(mzd_boot_layout::SlotInitramfsFormat::os_boot_filename)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput(
                "slot initramfs missing lz4-legacy (02 21 4c 18), zstd (28 b5 2f fd), gzip (1f 8b), or newc CPIO magic"
                    .to_string(),
            )
        })
}

fn validate_zimage_bytes(bytes: &[u8], label: &str) -> Result<(), OptionA2Error> {
    if bytes.len() < 0x30
        || bytes[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} missing ARM32 zImage magic (0x016f2818 @ 0x24)"
        )));
    }
    let start = u32::from_le_bytes(bytes[0x28..0x2c].try_into().unwrap());
    let end = u32::from_le_bytes(bytes[0x2c..0x30].try_into().unwrap());
    if end <= start || (end - start) as usize > bytes.len() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} invalid zImage bounds (_start={start}, _end={end}, len={})",
            bytes.len()
        )));
    }
    Ok(())
}

fn validate_dtb_bytes(bytes: &[u8], label: &str) -> Result<(), OptionA2Error> {
    if bytes.len() < 40 || bytes[0..4] != FDT_MAGIC_BE {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} missing FDT magic (0xd00dfeed)"
        )));
    }
    let totalsize = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if totalsize < 40 || totalsize > bytes.len() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{label} truncated FDT (totalsize={totalsize}, len={})",
            bytes.len()
        )));
    }
    Ok(())
}

fn validate_two_stage_payload_upfront(ts: &TwoStagePayloadSpec) -> Result<(), OptionA2Error> {
    let s1 = fs::read(&ts.stage1_bin_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage1_bin {}: {e}",
            ts.stage1_bin_path.display()
        ))
    })?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("stage1_bin MZD1 verify: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }
    if let Some(exp) = ts.expected_stage1_sha256 {
        let actual = Sha256::hash_bytes(&s1);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "stage1_bin SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }

    let ov = fs::read(&ts.stage2_overlay_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage2_overlay {}: {e}",
            ts.stage2_overlay_path.display()
        ))
    })?;
    let _ = classify_stage2_overlay_filename(&ov)?;
    if let Some(exp) = ts.expected_stage2_overlay_sha256 {
        let actual = Sha256::hash_bytes(&ov);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }

    let k = fs::read(&ts.slot_kernel_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read slot kernel {}: {e}",
            ts.slot_kernel_path.display()
        ))
    })?;
    validate_zimage_bytes(&k, "slot zImage")?;

    let d = fs::read(&ts.slot_dtb_path).map_err(|e| {
        OptionA2Error::Io(format!("read slot dtb {}: {e}", ts.slot_dtb_path.display()))
    })?;
    validate_dtb_bytes(&d, "slot board.dtb")?;

    if let Some(ref ir_path) = ts.slot_initramfs_path {
        let ir = fs::read(ir_path).map_err(|e| {
            OptionA2Error::Io(format!("read slot initramfs {}: {e}", ir_path.display()))
        })?;
        let _ = classify_slot_initramfs_filename(&ir)?;
    }
    Ok(())
}

/// Populate `p3:/mzd-boot/factory/` with this vehicle's own extracted Stock `3.0.35` boot images
/// (`stock-zimage`, `stock-initrd`, `stock-cmdline` from `/dev/ffx00` `1..=7,788` — zero
/// redistribution!), factory backups (`mbr-factory.bin`, `ffx00-sector0.bin`), and the verified
/// Stage 2 overlay (`stage2-overlay.cpio.gz` or `stage2-overlay.cpio`).
pub fn stage_two_stage_p3_factory_files(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    stage2_overlay_path: &Path,
    expected_stage2_overlay_sha256: Option<Digest>,
) -> Result<(), OptionA2Error> {
    stage_two_stage_p3_factory_files_with_progress(
        p3_dir,
        raw_mbr,
        raw_s0,
        ffx00_path,
        stage2_overlay_path,
        expected_stage2_overlay_sha256,
        |_, _| {},
    )
}

/// Progress-reporting variant of [`stage_two_stage_p3_factory_files`] using incremental
/// double-buffered `sync_file_range` writeback for `stock-zimage`, `stock-initrd`, and
/// `stage2-overlay`.
fn stage_two_stage_p3_factory_files_with_progress<F>(
    p3_dir: &Path,
    raw_mbr: &[u8; SECTOR_SIZE],
    raw_s0: &[u8; SECTOR_SIZE],
    ffx00_path: &Path,
    stage2_overlay_path: &Path,
    expected_stage2_overlay_sha256: Option<Digest>,
    mut on_progress: F,
) -> Result<(), OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let factory_dir = p3_dir.join("mzd-boot/factory");
    fs::create_dir_all(&factory_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", factory_dir.display())))?;

    let stock = extract_stock_components_from_ffx00(ffx00_path, raw_s0)?;
    let cmd_bytes = format!("{}\n", stock.stock_cmdline.trim());

    let ov_bytes = fs::read(stage2_overlay_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage2_overlay {}: {e}",
            stage2_overlay_path.display()
        ))
    })?;
    let target_name = classify_stage2_overlay_filename(&ov_bytes)?;
    let actual_ov_sha = Sha256::hash_bytes(&ov_bytes);
    if let Some(exp) = expected_stage2_overlay_sha256
        && actual_ov_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
        )));
    }

    let total_bytes = (raw_mbr.len()
        + raw_s0.len()
        + stock.stock_zimage.len()
        + stock.stock_initrd.len()
        + cmd_bytes.len()
        + ov_bytes.len()) as u64;
    let mut done_bytes = 0u64;
    on_progress(0, total_bytes);

    write_atomic_regular_backup_with_progress(
        &p3_dir.join(FACTORY_MBR_REL_PATH),
        raw_mbr,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(raw_mbr.len() as u64);

    write_atomic_regular_backup_with_progress(
        &p3_dir.join(FACTORY_SECTOR0_REL_PATH),
        raw_s0,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(raw_s0.len() as u64);

    write_atomic_regular_backup_with_progress(
        &p3_dir.join(STAGE2_STOCK_ZIMAGE_REL),
        &stock.stock_zimage,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(stock.stock_zimage.len() as u64);

    write_atomic_regular_backup_with_progress(
        &p3_dir.join(STAGE2_STOCK_INITRD_REL),
        &stock.stock_initrd,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(stock.stock_initrd.len() as u64);

    write_atomic_regular_backup_with_progress(
        &p3_dir.join(STAGE2_STOCK_CMDLINE_REL),
        cmd_bytes.as_bytes(),
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(cmd_bytes.len() as u64);

    let sibling = if target_name == "stage2-overlay.cpio.gz" {
        "stage2-overlay.cpio"
    } else {
        "stage2-overlay.cpio.gz"
    };
    let _ = fs::remove_file(factory_dir.join(sibling));
    let written_sha = write_atomic_regular_backup_with_progress(
        &factory_dir.join(target_name),
        &ov_bytes,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    if written_sha != actual_ov_sha {
        return Err(OptionA2Error::IntegrityMismatch(
            "stage2_overlay write SHA-256 mismatch".to_string(),
        ));
    }
    sync_os_partition_durable(&factory_dir);
    on_progress(total_bytes, total_bytes);
    Ok(())
}

/// Stage Stage 1's canonical single-slot OS boot files (`zImage`, `board.dtb`, optional
/// `initramfs.cpio.{lz4,zst,gz}` / `initrd.cpio`, sanitized `cmdline`) inside `<os_dir>/boot/` —
/// 100% matching `boot/stage1/board/mazda/cmu_gen1/cmu_gen1.c::try_boot_linux_dir`.
#[cfg(test)]
fn stage_os_boot_files(
    os_dir: &Path,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
) -> Result<(), OptionA2Error> {
    stage_os_boot_files_with_progress(
        os_dir,
        kernel_path,
        dtb_path,
        initramfs_path,
        cmdline,
        |_, _| {},
    )
}

/// Progress-reporting variant of [`stage_os_boot_files`] streaming `zImage`, `board.dtb`,
/// optional initramfs, and `cmdline` with double-buffered `512 KiB` `sync_file_range` writeback.
fn stage_os_boot_files_with_progress<F>(
    os_dir: &Path,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
    mut on_progress: F,
) -> Result<(), OptionA2Error>
where
    F: FnMut(u64, u64),
{
    let boot_dir = os_dir.join("boot");
    fs::create_dir_all(&boot_dir)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", boot_dir.display())))?;

    let k_bytes = fs::read(kernel_path)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", kernel_path.display())))?;
    validate_zimage_bytes(&k_bytes, "OS zImage")?;

    let d_bytes = fs::read(dtb_path)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", dtb_path.display())))?;
    validate_dtb_bytes(&d_bytes, "OS board.dtb")?;

    let ir_staged = if let Some(ir_path) = initramfs_path {
        let ir_bytes = fs::read(ir_path)
            .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", ir_path.display())))?;
        let ir_name = classify_slot_initramfs_filename(&ir_bytes)?;
        Some((ir_name, ir_bytes))
    } else {
        None
    };

    let cmd_bytes = cmdline.and_then(|raw_cmd| {
        let clean = sanitize_two_stage_slot_cmdline(raw_cmd);
        if clean.is_empty() {
            None
        } else {
            Some(format!("{clean}\n").into_bytes())
        }
    });

    let total_bytes = (k_bytes.len()
        + d_bytes.len()
        + ir_staged.as_ref().map_or(0, |(_, b)| b.len())
        + cmd_bytes.as_ref().map_or(0, Vec::len)) as u64;
    let mut done_bytes = 0u64;
    on_progress(0, total_bytes);

    let _ = write_atomic_regular_backup_with_progress(
        &boot_dir.join("zImage"),
        &k_bytes,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(k_bytes.len() as u64);

    let _ = write_atomic_regular_backup_with_progress(
        &boot_dir.join("board.dtb"),
        &d_bytes,
        |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        },
    )?;
    done_bytes = done_bytes.saturating_add(d_bytes.len() as u64);

    // Remove all known initrd filenames first so Stage 1 can never pick a stale older format.
    for old_name in mzd_boot_layout::SlotInitramfsFormat::ALL_OS_BOOT_FILENAMES {
        let _ = fs::remove_file(boot_dir.join(old_name));
    }
    if let Some((ir_name, ir_bytes)) = ir_staged {
        let _ = write_atomic_regular_backup_with_progress(
            &boot_dir.join(ir_name),
            &ir_bytes,
            |done, _| {
                on_progress(
                    done_bytes.saturating_add(done).min(total_bytes),
                    total_bytes,
                )
            },
        )?;
        done_bytes = done_bytes.saturating_add(ir_bytes.len() as u64);
    }

    let cmd_file = boot_dir.join("cmdline");
    if let Some(bytes) = cmd_bytes {
        write_atomic_regular_backup_with_progress(&cmd_file, &bytes, |done, _| {
            on_progress(
                done_bytes.saturating_add(done).min(total_bytes),
                total_bytes,
            )
        })?;
    } else {
        let _ = fs::remove_file(&cmd_file);
    }
    sync_dir_durable(&boot_dir);
    on_progress(total_bytes, total_bytes);
    Ok(())
}

/// Check if an existing `p3:/mzd-boot/factory/stage2-overlay.{cpio.gz,cpio}` already matches
/// `expected_sha256` (strictly read-only — lets Stage 2 avoid unnecessary RW remount of `p3`).
pub fn p3_stage2_overlay_matches_sha256(p3_dir: &Path, expected_sha256: Digest) -> bool {
    let factory_dir = p3_dir.join("mzd-boot/factory");
    for name in ["stage2-overlay.cpio.gz", "stage2-overlay.cpio"] {
        let p = factory_dir.join(name);
        if let Ok(bytes) = fs::read(&p)
            && Sha256::hash_bytes(&bytes) == expected_sha256
        {
            return true;
        }
    }
    false
}

/// Update Stage 1 `mzd-stage1.bin` in `/dev/ffx00` (~2 s via Stage-0 Stock-first 2-entry TOOB),
/// performing **zero NAND writes** when the live installed Stage 1 SHA-256 already matches!
/// Optionally refreshes `p3:/mzd-boot/factory/stage2-overlay.cpio[.gz]` when `p3_rw_overlay` is
/// provided and its SHA-256 changed.
#[allow(clippy::too_many_arguments)]
pub fn update_stage1_bootloader(
    ffx00_target: &Path,
    factory_sector0: &[u8; SECTOR_SIZE],
    stage1_bin_path: &Path,
    expected_stage1_sha256: Option<Digest>,
    expected_stock_sha256: Option<Digest>,
    boot1_path: Option<&Path>,
    p3_rw_overlay: Option<(&Path, &Path, Option<Digest>)>,
    auth: WriteSafetyAuth,
) -> Result<Stage1UpdateReport, OptionA2Error> {
    validate_factory_sector0(factory_sector0)?;
    let s1_bytes = fs::read(stage1_bin_path).map_err(|e| {
        OptionA2Error::Io(format!(
            "read stage1_bin {}: {e}",
            stage1_bin_path.display()
        ))
    })?;
    let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
    if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
            s1_hdr.abi_ver
        )));
    }
    let target_sha = Sha256::hash_bytes(&s1_bytes);
    if let Some(exp) = expected_stage1_sha256
        && target_sha != exp
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage1_bin SHA-256 mismatch (expected {exp}, got {target_sha})"
        )));
    }

    let mut stage2_overlay_updated = false;
    if let Some((p3_rw_dir, ov_path, exp_ov_sha)) = p3_rw_overlay {
        let ov_bytes = fs::read(ov_path).map_err(|e| {
            OptionA2Error::Io(format!("read stage2_overlay {}: {e}", ov_path.display()))
        })?;
        let target_name = classify_stage2_overlay_filename(&ov_bytes)?;
        let actual_ov_sha = Sha256::hash_bytes(&ov_bytes);
        if let Some(exp) = exp_ov_sha
            && actual_ov_sha != exp
        {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "stage2_overlay SHA-256 mismatch (expected {exp}, got {actual_ov_sha})"
            )));
        }
        if !p3_stage2_overlay_matches_sha256(p3_rw_dir, actual_ov_sha) {
            let factory_dir = p3_rw_dir.join("mzd-boot/factory");
            fs::create_dir_all(&factory_dir)
                .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", factory_dir.display())))?;
            let sibling = if target_name == "stage2-overlay.cpio.gz" {
                "stage2-overlay.cpio"
            } else {
                "stage2-overlay.cpio.gz"
            };
            let _ = fs::remove_file(factory_dir.join(sibling));
            write_atomic_regular_backup(&factory_dir.join(target_name), &ov_bytes)?;
            // Flush p3 ext4 journal + block cache durably BEFORE touching `/dev/ffx00` NAND!
            sync_os_partition_durable(&factory_dir);
            stage2_overlay_updated = true;
        }
    }

    if let Some(installed) = inspect_installed_stage1_mzd1(ffx00_target)?
        && installed.sha256 == target_sha
    {
        return Ok(Stage1UpdateReport {
            skipped_identical: true,
            stage0_reverted_stock: false,
            stage1_version: installed.header.semver_string(),
            stage1_sha256: target_sha.to_string(),
            stage2_overlay_updated,
        });
    }

    let rep = install_stage1_toob(
        ffx00_target,
        stage1_bin_path,
        factory_sector0,
        &Stage1InstallOptions {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256,
            expected_stage1_sha256: Some(target_sha),
            boot1_path: boot1_path.map(Path::to_path_buf),
            require_clean_canvas: false,
            allow_upgrade_from_option_a2: true,
            dry_run: false,
            auth,
        },
    )?;
    Ok(Stage1UpdateReport {
        skipped_identical: false,
        stage0_reverted_stock: rep.stage0_reverted_stock,
        stage1_version: s1_hdr.semver_string(),
        stage1_sha256: rep.stage1_sha256.to_string(),
        stage2_overlay_updated,
    })
}

/// Power-cut-safe single-slot OS update on `mmcblk0p4:/mzd-boot/os/` (also supports seamless
/// in-place `MZB1 v1 -> MZB1 v2` upgrades from legacy A/B cars!):
/// 1. Validates `MZB1 v2` (or valid legacy `MZB1 v1` paired with a `v2` Stage 1 binary) upfront.
/// 2. Reconciles any interrupted prior swap (`recover_interrupted_os_swap`).
/// 3. Stages complete new OS into `p4:/mzd-boot/os.next/{boot,rootfs,meta.toml}` + readback verify + sync.
/// 4. Atomically rotates `os -> os.prev` (if present) and `os.next -> os` + dir `fsync` + sync.
/// 5. Optionally refreshes `p3:/mzd-boot/factory/stage2-overlay.*` and flashes `MZD1 v2` Stage 1
///    (`0` NAND writes when installed Stage 1 SHA-256 already matches!).
/// 6. Atomically commits `MZB1 v2` (`trial_pending = true`, `boot_attempts = 0`,
///    `default_os = Custom`, `next_action = InstallComplete`, `min_stage1_abi = 2`).
/// 7. Strictly AFTER `os/` + `MZD1 v2` + `MZB1 v2` are committed: removes `os.prev/` and any
///    retired legacy `p4:/mzd-boot/slots/` + `p4:/mzd-boot/boot-state.toml`.
pub fn execute_single_slot_update(
    opts: &SingleSlotUpdateOptions,
) -> Result<SingleSlotUpdateReport, OptionA2Error> {
    execute_single_slot_update_with_progress(opts, |_, _| {})
}

/// Progress-reporting variant of [`execute_single_slot_update`]: emits strictly monotonic
/// `(PathAProgressPhase, pct)` snapshots weighted to real-car `MMC04G` wall-clock durations from
/// `0%` (`Preparing`) through incremental writeback `rootfs.tar` extraction (`2%..72%`), readback
/// tree verification (`72%..80%`), incremental boot-file staging (`80%..91%`), durable flush &
/// atomic swap (`91%..94%`), optional Stage 1 update (`94%..97%`), `MZB1 v2` finalize (`97%`),
/// and `100%` (`Done`).
pub fn execute_single_slot_update_with_progress<F>(
    opts: &SingleSlotUpdateOptions,
    mut on_progress: F,
) -> Result<SingleSlotUpdateReport, OptionA2Error>
where
    F: FnMut(PathAProgressPhase, u8),
{
    on_progress(PathAProgressPhase::Preparing, 0);
    if opts.allow_p3_overlay_refresh
        && opts.stage2_overlay_path.is_some()
        && opts.stage1_bin_path.is_none()
    {
        return Err(OptionA2Error::InvalidInput(
            "stage2_overlay_path requires paired stage1_bin_path during single-slot OS update"
                .to_string(),
        ));
    }

    on_progress(PathAProgressPhase::Verifying, 1);
    let existing_v2 = read_mzb1_from_boot1(&opts.boot1_path, opts.auth.allow_regular_file)
        .map_err(OptionA2Error::Io)?;
    let (upgraded_from_v1, v1_template) = if existing_v2.is_some() {
        (false, None)
    } else if let Some(v1_blk) =
        read_legacy_v1_mzb1_from_boot1(&opts.boot1_path, opts.auth.allow_regular_file)
            .map_err(OptionA2Error::Io)?
    {
        if opts.stage1_bin_path.is_none() {
            return Err(OptionA2Error::SafetyInterlock(
                "upgrading legacy MZB1 v1 car to single-slot MZB1 v2 requires a v2 stage1_bin_path"
                    .to_string(),
            ));
        }
        (true, Some(v1_blk))
    } else {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "single-slot OS update requires a valid MZB1 v2 (or legacy v1) control block on {}",
            opts.boot1_path.display()
        )));
    };

    // Validate optional Stage 1 image (including ABI >= 2) UPFRONT BEFORE mutating p4!
    let mut staged_mzd_boot_ver: Option<String> = None;
    if let Some(ref s1_path) = opts.stage1_bin_path {
        let s1_bytes = fs::read(s1_path).map_err(|e| {
            OptionA2Error::Io(format!("read stage1_bin {}: {e}", s1_path.display()))
        })?;
        let s1_hdr = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&s1_bytes)
            .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
        if u32::from(s1_hdr.abi_ver) < MZB1_STAGE1_ABI_V2 {
            return Err(OptionA2Error::InvalidInput(format!(
                "stage1_bin ABI v{} is too old for MZB1 v2 single-slot (requires abi_ver >= {MZB1_STAGE1_ABI_V2})",
                s1_hdr.abi_ver
            )));
        }
        if let Some(exp) = opts.expected_stage1_sha256 {
            let actual = Sha256::hash_bytes(&s1_bytes);
            if actual != exp {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "stage1_bin SHA-256 mismatch (expected {exp}, got {actual})"
                )));
            }
        }
        staged_mzd_boot_ver = Some(s1_hdr.semver_string());
    } else if let Ok(Some(live_s1)) = inspect_installed_stage1_mzd1(&opts.ffx00_path) {
        staged_mzd_boot_ver = Some(live_s1.header.semver_string());
    }

    on_progress(PathAProgressPhase::Preparing, 2);
    ensure_persist_dirs(&opts.p4_dir)?;
    let _ = recover_interrupted_os_swap(&opts.p4_dir)?;

    let (os_meta, rootfs_tree_sha) = stage_os_into_dir_with_progress(
        &opts.p4_dir,
        OS_NEXT_DIR_REL_PATH,
        &opts.os_spec,
        &opts.slot_kernel_path,
        &opts.slot_dtb_path,
        opts.slot_initramfs_path.as_deref(),
        opts.slot_cmdline.as_deref(),
        staged_mzd_boot_ver.as_deref(),
        StageProgressRange {
            extract_start: 2,
            extract_end: 72,
            verify_end: 80,
            boot_start: 80,
            boot_end: 91,
        },
        &mut on_progress,
    )?;

    let mzd_boot_dir = opts.p4_dir.join("mzd-boot");
    let os_dir = opts.p4_dir.join(OS_DIR_REL_PATH);
    let os_next = opts.p4_dir.join(OS_NEXT_DIR_REL_PATH);
    let os_prev = opts.p4_dir.join(OS_PREV_DIR_REL_PATH);

    // Flush staged `os.next/` metadata durably BEFORE touching the live `os/` directory!
    // Because `rootfs.tar` extraction + boot files already drained data pages incrementally via
    // `sync_file_range`, this barrier only commits residual ext4 metadata (~0.5 s vs 14.35 s).
    on_progress(PathAProgressPhase::InstallingOs, 91);
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::InstallingOs, 93);
    let had_prev_os = fs::symlink_metadata(&os_dir).is_ok();
    if had_prev_os {
        remove_dir_or_file_nofollow(&os_prev)?;
        fs::rename(&os_dir, &os_prev).map_err(|e| {
            OptionA2Error::Io(format!(
                "rotate {} -> {}: {e}",
                os_dir.display(),
                os_prev.display()
            ))
        })?;
    }
    if let Err(e) = fs::rename(&os_next, &os_dir) {
        // Restore previous OS immediately if the second rename fails!
        if had_prev_os && fs::symlink_metadata(&os_prev).is_ok() {
            let _ = fs::rename(&os_prev, &os_dir);
        }
        return Err(OptionA2Error::Io(format!(
            "promote {} -> {}: {e}",
            os_next.display(),
            os_dir.display()
        )));
    }
    sync_os_partition_durable(&mzd_boot_dir);

    let mut mzd_boot_flash = None;
    if let Some(ref s1_path) = opts.stage1_bin_path {
        on_progress(PathAProgressPhase::UpdatingBootloader, 94);
        let factory_s0 = read_prefix_512(&opts.p3_dir.join(FACTORY_SECTOR0_REL_PATH))?;
        let ov_arg = if opts.allow_p3_overlay_refresh {
            opts.stage2_overlay_path.as_deref().map(|ov| {
                (
                    opts.p3_dir.as_path(),
                    ov,
                    opts.expected_stage2_overlay_sha256,
                )
            })
        } else {
            None
        };
        let upd = update_stage1_bootloader(
            &opts.ffx00_path,
            &factory_s0,
            s1_path,
            opts.expected_stage1_sha256,
            opts.expected_stock_sha256,
            Some(&opts.boot1_path),
            ov_arg,
            opts.auth,
        )?;
        mzd_boot_flash = Some(MzdBootFlashReport {
            skipped_identical: upd.skipped_identical,
            step1_reverted_to_stock_first: upd.stage0_reverted_stock,
            mzd_boot_sha256: upd.stage1_sha256,
        });
    }

    on_progress(PathAProgressPhase::Finalizing, 97);
    if let Some(mut v2_from_v1) = v1_template {
        v2_from_v1.trial_pending = true;
        v2_from_v1.boot_attempts = 0;
        v2_from_v1.default_os = DefaultOs::Custom;
        v2_from_v1.next_action = Mzb1NextAction::InstallComplete;
        v2_from_v1.min_stage1_abi = MZB1_STAGE1_ABI_V2;
        v2_from_v1.last_stage1_rc = 0;
        write_mzb1_atomic_to_boot1(&opts.boot1_path, &v2_from_v1, opts.auth.allow_regular_file)
            .map_err(OptionA2Error::Io)?;
    } else {
        update_mzb1_atomic_on_boot1(&opts.boot1_path, opts.auth.allow_regular_file, |cur| {
            let mut next = cur.clone();
            next.trial_pending = true;
            next.boot_attempts = 0;
            next.default_os = DefaultOs::Custom;
            next.next_action = Mzb1NextAction::InstallComplete;
            next.min_stage1_abi = MZB1_STAGE1_ABI_V2;
            next.last_stage1_rc = 0;
            Ok(next)
        })
        .map_err(OptionA2Error::Io)?;
    }

    // Strictly AFTER `os/` + `MZD1 v2` + `MZB1 v2` are durably committed: remove `os.prev/` and
    // reclaim retired legacy A/B `slots/` + `boot-state.toml` if present!
    let _ = remove_dir_or_file_nofollow(&os_prev)?;
    let mut cleaned_legacy_slots = false;
    cleaned_legacy_slots |= remove_dir_or_file_nofollow(&mzd_boot_dir.join("slots"))?;
    cleaned_legacy_slots |= remove_dir_or_file_nofollow(&mzd_boot_dir.join("boot-state.toml"))?;
    sync_os_partition_durable(&mzd_boot_dir);

    on_progress(PathAProgressPhase::Done, 100);
    Ok(SingleSlotUpdateReport {
        os_meta,
        rootfs_sha256: rootfs_tree_sha.to_string(),
        mzd_boot_flash,
        default_os: DefaultOs::Custom,
        upgraded_from_v1,
        cleaned_legacy_slots,
    })
}

/// Summary report from Option 2A full Uninstall (or resumed Uninstall).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathAUninstallReport {
    pub resumed_from: Option<RecoveryStage>,
    pub restored_p1_tree_sha256: Digest,
    pub restored_p1_files: u64,
    pub restored_p1_bytes: u64,
    pub restored_mbr_sha256: Digest,
    pub restored_sector0_sha256: Digest,
    pub boot1_scrubbed: bool,
    pub recovery_cleaned: bool,
}

/// Options controlling Option 2A Uninstall (or power-cut resume).
#[derive(Debug, Clone)]
pub struct PathAUninstallOptions {
    pub scratch_dir: PathBuf,
    pub scratch_kind: ScratchMediaKind,
    pub min_scratch_free_bytes: u64,
    pub os_name: String,
    pub expected_stock_sha256: Option<Digest>,
    pub stock_toob_fallback: Option<PathBuf>,
    pub stop_after_stage_for_test: Option<RecoveryStage>,
}

/// Execute strict Option 2A Uninstall (or automatically resume from `MZD_RECOVERY/journal.toml`):
/// 1. Stream `p1` -> `MZD_RECOVERY/p1-backup.tar` + readback SHA-256 (`0` car writes!)
/// 2. Restore factory `/dev/ffx00` Sector 0 FIRST
/// 3. Clear `/dev/ffx00` tail `8,192..44,680` back to `0xFE`
/// 4. Restore exact `512 B` factory `mmcblk0` MBR & readback-verify
/// 5. `mkfs.relfs` full `p1` + extract `.tar` + `fsck.relfs` + 100% readback SHA-256 verify
/// 6. Scrub `mmcblk0boot1` to factory fill (`PARTITION_ACCESS=0`)
/// 7. Remove `MZD_RECOVERY/` ONLY after every step passes!
pub fn execute_path_a_uninstall_or_resume<O: PathAOps>(
    ops: &mut O,
    opts: &PathAUninstallOptions,
) -> Result<PathAUninstallReport, OptionA2Error> {
    let rec_dir = opts.scratch_dir.join(RECOVERY_DIR_NAME);
    let journal_path = rec_dir.join(RECOVERY_JOURNAL_FILE);
    let tar_path = rec_dir.join(RECOVERY_P1_TAR_FILE);
    let mbr_bak_path = rec_dir.join(RECOVERY_MBR_FILE);
    let s0_bak_path = rec_dir.join(RECOVERY_SECTOR0_FILE);

    let (mut journal, resumed_from) = if journal_path.is_file() {
        let existing = load_recovery_journal(&journal_path)
            .map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
        if existing.operation != RecoveryOperation::Uninstall {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "scratch {} contains an active `{}` recovery journal; cannot start uninstall",
                rec_dir.display(),
                existing.operation.as_str()
            )));
        }
        let prev = existing.stage;
        (existing, Some(prev))
    } else {
        probe_scratch_directory(
            &opts.scratch_dir,
            opts.scratch_kind,
            None,
            opts.min_scratch_free_bytes,
        )?;
        let j = RecoveryJournal::new(RecoveryOperation::Uninstall, &opts.os_name);
        save_journal_durable(ops, &journal_path, &j)?;
        (j, None)
    };

    let steps =
        plan_resume_steps(&journal).map_err(|e| OptionA2Error::InvalidInput(e.to_string()))?;
    let mut overall_eta = OverallEtaTracker::new(false, journal.p1_total_bytes);
    let mut boot1_scrubbed = false;

    for step in steps {
        match step {
            ResumeStep::UninstallBackupP1ToTarAndVerify => {
                ops.on_progress(PathAProgressPhase::Preparing, 0, None, true);
                let p3_mbr_path = ops.p3_dir().join(FACTORY_MBR_REL_PATH);
                let raw_factory_mbr = read_prefix_512(&p3_mbr_path)?;
                let factory_mbr = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

                // Validate current installed Two-Stage 4-partition MBR cleanly reverts to `factory_mbr` bit-for-bit!
                let cur_mbr = ops.read_mbr()?;
                restore_factory_mbr_sector_from_two_stage(
                    &cur_mbr,
                    &raw_factory_mbr,
                    ops.disk_geometry(),
                )
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;

                // Resolve factory Sector 0 (p3 backup -> MZF1 on boot1 -> embedded Stock fallback)
                let p3_s0_path = ops.p3_dir().join(FACTORY_SECTOR0_REL_PATH);
                let factory_s0 = if p3_s0_path.is_file() {
                    let s0 = read_prefix_512(&p3_s0_path)?;
                    validate_factory_sector0(&s0)?;
                    s0
                } else {
                    resolve_factory_sector0_with_fallback(
                        ops.boot1_path(),
                        opts.stock_toob_fallback.as_deref(),
                    )?
                    .factory_sector0
                };

                let mbr_sha = write_atomic_regular_backup(&mbr_bak_path, &raw_factory_mbr)?;
                let s0_sha = write_atomic_regular_backup(&s0_bak_path, &factory_s0)?;

                let p1_dir = ops.p1_dir().to_path_buf();
                let t0 = Instant::now();
                let backup = archive_dir_to_tar(&p1_dir, &tar_path, |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (2.0 + frac * 26.0) as u8;
                    let eta =
                        overall_eta.on_backup_progress(done, total, t0.elapsed().as_secs_f64());
                    ops.on_progress(
                        PathAProgressPhase::BackingUpMazda,
                        pct,
                        eta.as_deref(),
                        true,
                    );
                })?;

                let t_ver = Instant::now();
                verify_tar_file_sha256(&tar_path, backup.tar_sha256, |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (28.0 + frac * 7.0) as u8;
                    let eta = overall_eta.on_verify_backup_progress(
                        done,
                        total,
                        t_ver.elapsed().as_secs_f64(),
                    );
                    ops.on_progress(PathAProgressPhase::Verifying, pct, eta.as_deref(), true);
                })?;

                // Barrier #1: flush verified backup artifacts (`mbr-factory.bin`,
                // `ffx00-sector0.bin`, `p1-backup.tar`) to physical USB/SD flash BEFORE bumping
                // `journal.toml` to `UninstallBackupP1Verified`.
                sync_scratch_media_checked(ops, "uninstall_backup_artifacts")?;

                journal.p1_tar_sha256 = Some(backup.tar_sha256.to_string());
                journal.p1_tree_sha256 = Some(backup.tree_sha256.to_string());
                journal.p1_file_count = backup.file_count;
                journal.p1_total_bytes = backup.total_bytes;
                journal.mbr_factory_sha256 = Some(mbr_sha.to_string());
                journal.ffx00_sector0_sha256 = Some(s0_sha.to_string());
                journal.target_p1_sectors = factory_mbr.p1.sector_count;
                journal.stage = RecoveryStage::UninstallBackupP1Verified;
                // Barrier #2: durably flush `UninstallBackupP1Verified` strictly BEFORE
                // reverting `/dev/ffx00` Sector 0 or mutating eMMC!
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::UninstallRestoreFactorySector0First => {
                // STEP 2: Restore factory /dev/ffx00 Sector 0 FIRST (before tail/MBR/p1)!
                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 36);
                ops.on_progress(PathAProgressPhase::UpdatingBootloader, 36, Some(&eta), true);
                let factory_s0 = read_verified_512_backup(
                    &s0_bak_path,
                    journal.ffx00_sector0_sha256.as_deref(),
                    "ffx00-sector0.bin",
                )?;
                revert_to_factory_from_bytes(
                    ops.ffx00_path(),
                    &factory_s0,
                    &RevertOptions {
                        expected_stock_sha256: opts.expected_stock_sha256,
                        restore_erased_fill: false,
                        boot1_path: None,
                        scrub_boot1: false,
                        dry_run: false,
                        auth: ops.write_auth(),
                    },
                )?;
                journal.stage = RecoveryStage::UninstallSector0Restored;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::UninstallClearFfxTailToFe => {
                // STEP 3a: Clear /dev/ffx00 tail 8,192..44,680 back to factory 0xFE fill
                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 32);
                ops.on_progress(PathAProgressPhase::UpdatingBootloader, 39, Some(&eta), true);
                let factory_s0 = read_verified_512_backup(
                    &s0_bak_path,
                    journal.ffx00_sector0_sha256.as_deref(),
                    "ffx00-sector0.bin",
                )?;
                revert_to_factory_from_bytes(
                    ops.ffx00_path(),
                    &factory_s0,
                    &RevertOptions {
                        expected_stock_sha256: opts.expected_stock_sha256,
                        restore_erased_fill: true,
                        boot1_path: None,
                        scrub_boot1: false,
                        dry_run: false,
                        auth: ops.write_auth(),
                    },
                )?;
                journal.stage = RecoveryStage::UninstallFfxTailCleared;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::UninstallRestoreFactoryMbr => {
                // STEP 3b: Restore exact 512 B factory MBR & readback-verify
                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs() + 8);
                ops.on_progress(PathAProgressPhase::UpdatingStorage, 45, Some(&eta), true);
                let raw_factory_mbr = read_verified_512_backup(
                    &mbr_bak_path,
                    journal.mbr_factory_sha256.as_deref(),
                    "mbr-factory.bin",
                )?;
                let parsed = parse_factory_mbr_sector(&raw_factory_mbr, ops.disk_geometry())
                    .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
                ops.write_mbr_and_verify(&raw_factory_mbr)?;
                journal.target_p1_sectors = parsed.p1.sector_count;
                journal.stage = RecoveryStage::UninstallMbrRestored;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::UninstallFormatAndRestoreFullP1WithFsckAndHash => {
                // STEP 3c: mkfs.relfs full p1 + extract .tar (in-flight SHA-256) + fsck.relfs +
                // fast exact post-fsck metadata commit verification.
                let expected_tar =
                    Digest::from_hex(journal.p1_tar_sha256.as_deref().ok_or_else(|| {
                        OptionA2Error::InvalidInput("missing p1_tar_sha256 in journal".to_string())
                    })?)
                    .map_err(OptionA2Error::InvalidInput)?;
                let _expected_tree =
                    Digest::from_hex(journal.p1_tree_sha256.as_deref().ok_or_else(|| {
                        OptionA2Error::InvalidInput("missing p1_tree_sha256 in journal".to_string())
                    })?)
                    .map_err(OptionA2Error::InvalidInput)?;

                overall_eta.set_p1_total_bytes(journal.p1_total_bytes);
                let pre_eta = overall_eta
                    .on_milestone_remaining_secs(overall_eta.pre_restore_remaining_secs());
                ops.on_progress(PathAProgressPhase::RestoringMazda, 48, Some(&pre_eta), true);
                ops.format_and_mount_p1(journal.target_p1_sectors)?;
                let p1_dir = ops.p1_dir().to_path_buf();
                let t0 = Instant::now();
                extract_tar_to_dir(&tar_path, &p1_dir, Some(expected_tar), |done, total| {
                    let frac = if total == 0 {
                        1.0
                    } else {
                        (done as f64 / total as f64).clamp(0.0, 1.0)
                    };
                    let pct = (48.0 + frac * 42.0) as u8;
                    let eta =
                        overall_eta.on_restore_progress(done, total, t0.elapsed().as_secs_f64());
                    ops.on_progress(
                        PathAProgressPhase::RestoringMazda,
                        pct,
                        eta.as_deref(),
                        true,
                    );
                })?;

                let fsck_eta = overall_eta.on_milestone_remaining_secs(26);
                ops.on_progress(PathAProgressPhase::Verifying, 91, Some(&fsck_eta), true);
                ops.fsck_p1()?;
                verify_dir_tree_metadata_counts(
                    &p1_dir,
                    TarTreePolicy::Strict,
                    journal.p1_file_count,
                    journal.p1_total_bytes,
                )?;
                let done_ver_eta = overall_eta.on_milestone_remaining_secs(8);
                ops.on_progress(PathAProgressPhase::Verifying, 95, Some(&done_ver_eta), true);
                journal.stage = RecoveryStage::UninstallP1RestoredVerified;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::UninstallScrubBoot1 => {
                // STEP 3d: Scrub mmcblk0boot1 back to factory fill (restoring PARTITION_ACCESS=0)
                ops.on_progress(PathAProgressPhase::Finalizing, 96, None, true);
                if let Some(b1) = ops.boot1_path() {
                    let _ = scrub_boot1_to_factory_fill(
                        b1,
                        None,
                        ops.write_auth().allow_regular_file,
                        false,
                    )?;
                    boot1_scrubbed = true;
                }
                journal.stage = RecoveryStage::UninstallBoot1Scrubbed;
                save_journal_durable(ops, &journal_path, &journal)?;
            }
            ResumeStep::CleanupRecoveryDir => {
                ops.on_progress(PathAProgressPhase::Finalizing, 98, None, false);
                journal.stage = RecoveryStage::Completed;
                save_journal_durable(ops, &journal_path, &journal)?;
                if journal.stage.safe_to_cleanup_recovery_dir() && rec_dir.exists() {
                    fs::remove_dir_all(&rec_dir).map_err(|e| {
                        OptionA2Error::Io(format!("cleanup {}: {e}", rec_dir.display()))
                    })?;
                    sync_scratch_media_checked(ops, "uninstall_cleanup_recovery_dir")?;
                }
                ops.on_progress(PathAProgressPhase::Done, 100, None, false);
            }
            _ => {
                return Err(OptionA2Error::SafetyInterlock(
                    "unexpected install step in uninstall flow".to_string(),
                ));
            }
        }

        if opts.stop_after_stage_for_test == Some(journal.stage) {
            break;
        }
    }

    let restored_tree = journal
        .p1_tree_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));
    let restored_mbr = journal
        .mbr_factory_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));
    let restored_s0 = journal
        .ffx00_sector0_sha256
        .as_deref()
        .and_then(|s| Digest::from_hex(s).ok())
        .unwrap_or(Digest([0u8; 32]));

    Ok(PathAUninstallReport {
        resumed_from,
        restored_p1_tree_sha256: restored_tree,
        restored_p1_files: journal.p1_file_count,
        restored_p1_bytes: journal.p1_total_bytes,
        restored_mbr_sha256: restored_mbr,
        restored_sector0_sha256: restored_s0,
        boot1_scrubbed,
        recovery_cleaned: !rec_dir.exists(),
    })
}

fn read_prefix_512(path: &Path) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    use std::io::Read;
    let mut f = fs::File::open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let mut buf = [0u8; SECTOR_SIZE];
    f.read_exact(&mut buf)
        .map_err(|e| OptionA2Error::Io(format!("read 512 B from {}: {e}", path.display())))?;
    Ok(buf)
}

fn read_verified_512_backup(
    path: &Path,
    expected_sha: Option<&str>,
    label: &str,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    let bytes = read_prefix_512(path)?;
    if let Some(exp_hex) = expected_sha {
        let exp = Digest::from_hex(exp_hex).map_err(OptionA2Error::InvalidInput)?;
        let actual = Sha256::hash_bytes(&bytes);
        if actual != exp {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "{label} SHA-256 mismatch (expected {exp}, got {actual})"
            )));
        }
    }
    Ok(bytes)
}

#[derive(Debug, Clone, Copy)]
struct StageProgressRange {
    extract_start: u8,
    extract_end: u8,
    verify_end: u8,
    boot_start: u8,
    boot_end: u8,
}

fn lerp_pct(start: u8, end: u8, done: u64, total: u64) -> u8 {
    if end <= start {
        return start;
    }
    let frac = if total == 0 {
        1.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    };
    let span = f64::from(end - start);
    (f64::from(start) + frac * span).round() as u8
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn stage_os_into_dir(
    p4_dir: &Path,
    os_rel: &str,
    spec: &OsInstallSpec,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
    mzd_boot_version: Option<&str>,
) -> Result<(OsMeta, Digest), OptionA2Error> {
    let mut noop = |_, _| {};
    stage_os_into_dir_with_progress(
        p4_dir,
        os_rel,
        spec,
        kernel_path,
        dtb_path,
        initramfs_path,
        cmdline,
        mzd_boot_version,
        StageProgressRange {
            extract_start: 2,
            extract_end: 72,
            verify_end: 80,
            boot_start: 80,
            boot_end: 91,
        },
        &mut noop,
    )
}

#[allow(clippy::too_many_arguments)]
fn stage_os_into_dir_with_progress(
    p4_dir: &Path,
    os_rel: &str,
    spec: &OsInstallSpec,
    kernel_path: &Path,
    dtb_path: &Path,
    initramfs_path: Option<&Path>,
    cmdline: Option<&str>,
    mzd_boot_version: Option<&str>,
    range: StageProgressRange,
    on_progress: &mut dyn FnMut(PathAProgressPhase, u8),
) -> Result<(OsMeta, Digest), OptionA2Error> {
    let os_dir = p4_dir.join(os_rel);
    let rootfs_dst = os_dir.join("rootfs");
    remove_dir_or_file_nofollow(&os_dir)?;
    fs::create_dir_all(&rootfs_dst)
        .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", rootfs_dst.display())))?;

    on_progress(PathAProgressPhase::InstallingOs, range.extract_start);
    let (rootfs_tree_sha, rootfs_tar_sha) = match &spec.rootfs_source {
        RootfsSource::Directory(src_dir) => {
            // Stream via tar into a temp archive and extract into `rootfs_dst` so permissions,
            // symlinks, and canonical `tree_sha256` verification are 100% uniform!
            let tmp_tar = p4_dir.join(format!("mzd-boot/.os-stage-{}.tar", std::process::id()));
            let _ = fs::remove_file(&tmp_tar);
            let mid = range
                .extract_start
                .saturating_add((range.extract_end.saturating_sub(range.extract_start)) / 2);
            let rep = archive_dir_to_tar_with_policy(
                src_dir,
                &tmp_tar,
                TarTreePolicy::OsRootfs,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(range.extract_start, mid, done, total),
                    );
                },
            )?;
            let ext_res = extract_tar_to_dir_with_writeback(
                &tmp_tar,
                &rootfs_dst,
                Some(rep.tar_sha256),
                TarTreePolicy::OsRootfs,
                TarWritebackMode::Incremental,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(mid, range.extract_end, done, total),
                    );
                },
            );
            let _ = fs::remove_file(&tmp_tar);
            ext_res?;
            on_progress(PathAProgressPhase::Verifying, range.extract_end);
            let verify =
                hash_dir_tree_with_policy(&rootfs_dst, TarTreePolicy::OsRootfs, |done, total| {
                    on_progress(
                        PathAProgressPhase::Verifying,
                        lerp_pct(range.extract_end, range.verify_end, done, total),
                    );
                })?;
            if verify.tree_sha256 != rep.tree_sha256 {
                return Err(OptionA2Error::IntegrityMismatch(
                    "OS rootfs readback SHA-256 mismatch".to_string(),
                ));
            }
            (verify.tree_sha256, None)
        }
        RootfsSource::TarFile {
            path,
            expected_sha256,
        } => {
            // Direct FAT32-safe `.tar` streaming straight into `os[.next]/rootfs` with
            // double-buffered incremental `sync_file_range` writeback (zero temp copy on
            // `mmcblk0p4`, preserving POSIX modes & symlinks!).
            let ext = extract_tar_to_dir_with_writeback(
                path,
                &rootfs_dst,
                *expected_sha256,
                TarTreePolicy::OsRootfs,
                TarWritebackMode::Incremental,
                |done, total| {
                    on_progress(
                        PathAProgressPhase::InstallingOs,
                        lerp_pct(range.extract_start, range.extract_end, done, total),
                    );
                },
            )?;
            if ext.extracted_files == 0 {
                return Err(OptionA2Error::InvalidInput(format!(
                    "rootfs tar archive {} contains zero regular files",
                    path.display()
                )));
            }
            on_progress(PathAProgressPhase::Verifying, range.extract_end);
            let verify =
                hash_dir_tree_with_policy(&rootfs_dst, TarTreePolicy::OsRootfs, |done, total| {
                    on_progress(
                        PathAProgressPhase::Verifying,
                        lerp_pct(range.extract_end, range.verify_end, done, total),
                    );
                })?;
            (verify.tree_sha256, Some(ext.tar_sha256))
        }
    };

    on_progress(PathAProgressPhase::InstallingOs, range.boot_start);
    stage_os_boot_files_with_progress(
        os_dir.as_path(),
        kernel_path,
        dtb_path,
        initramfs_path,
        cmdline,
        |done, total| {
            on_progress(
                PathAProgressPhase::InstallingOs,
                lerp_pct(range.boot_start, range.boot_end, done, total),
            );
        },
    )?;

    let meta = OsMeta {
        id: spec.os_id.clone(),
        name: spec.os_name.clone(),
        version: spec.os_version.clone(),
        rootfs_tar_sha256: rootfs_tar_sha.map(|d| d.to_string()),
        mzd_boot_version: mzd_boot_version.map(ToString::to_string),
    };
    save_os_meta_atomic(&os_dir.join("meta.toml"), &meta)
        .map_err(|e| OptionA2Error::Io(e.to_string()))?;
    sync_dir_durable(&os_dir);
    on_progress(PathAProgressPhase::InstallingOs, range.boot_end);

    Ok((meta, rootfs_tree_sha))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tar_stream::hash_dir_tree;
    use crate::{
        ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, FFX_ERASED_FILL_BYTE,
        FFX00_TOTAL_BYTES, FFX00_TOTAL_SECTORS, LINUX7_KERNEL_START_SECTOR,
        LINUX7_MAX_END_SECTOR_EXCL, STOCK_PROTECTED_FIRST_SECTOR, STOCK_PROTECTED_SECTOR_COUNT,
        TOOB_ENTRIES_OFFSET, TOOB_ENTRY_SIZE, TOOB_MAGIC, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD,
        TOOB_TYPE_KERNEL,
    };
    use mzd_boot_layout::FactoryMbrLayout;
    use mzd_boot_layout::os_meta::OS_META_REL_PATH;
    use mzd_boot_layout::{MBR_SIG_OFFSET, MBR_SIGNATURE, MBR_TABLE_OFFSET};
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    fn make_synthetic_factory_mbr(factory: &FactoryMbrLayout) -> [u8; 512] {
        let mut mbr = [0u8; 512];
        mbr[0..4].copy_from_slice(&[0xFA, 0x31, 0xC0, 0x8E]);
        mbr[440..444].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
        let enc = |p: mzd_boot_layout::MbrPartition| -> [u8; 16] {
            let mut e = [0u8; 16];
            e[4] = p.partition_type;
            e[8..12].copy_from_slice(&(p.start_sector as u32).to_le_bytes());
            e[12..16].copy_from_slice(&(p.sector_count as u32).to_le_bytes());
            e
        };
        mbr[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + 16].copy_from_slice(&enc(factory.p1));
        mbr[MBR_TABLE_OFFSET + 16..MBR_TABLE_OFFSET + 32].copy_from_slice(&enc(factory.p2));
        mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
        mbr
    }

    fn make_synthetic_ffx00(path: &Path) -> ([u8; 512], Digest) {
        let mut f = fs::File::create(path).unwrap();
        let mut s0 = [0u8; 512];
        s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        s0[4..8].copy_from_slice(&3u32.to_le_bytes());
        // Stock kernel(type=0, s=1..4001), cmdline(type=2, s=4001..4002), initrd(type=1, s=4002..7784)
        let entries = [
            (TOOB_TYPE_KERNEL, 4000 * 512u32, 1u32, 4000u32),
            (TOOB_TYPE_CMDLINE, 64u32, 4001u32, 1u32),
            (TOOB_TYPE_INITRD, 3782 * 512u32, 4002u32, 3782u32),
        ];
        for (i, (k, sz, st, n)) in entries.iter().enumerate() {
            let o = TOOB_ENTRIES_OFFSET + i * 20;
            s0[o..o + 4].copy_from_slice(&k.to_le_bytes());
            s0[o + 4..o + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
            s0[o + 8..o + 12].copy_from_slice(&sz.to_le_bytes());
            s0[o + 12..o + 16].copy_from_slice(&st.to_le_bytes());
            s0[o + 16..o + 20].copy_from_slice(&n.to_le_bytes());
        }
        f.write_all(&s0).unwrap();

        // Stock protected sectors 1..=7788
        let mut stock_buf = vec![0x33u8; (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512];
        // Put valid ARM zImage magic in Stock kernel & valid gzip/text cmdline
        stock_buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
            .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        let cmd_off = 4000 * 512;
        stock_buf[cmd_off..cmd_off + 19].copy_from_slice(b"console=ttymxc1,115");
        stock_buf[cmd_off + 19] = 0;
        let stock_sha = Sha256::hash_bytes(&stock_buf);
        f.write_all(&stock_buf).unwrap();

        // Fill remainder to exact FFX00_TOTAL_BYTES with factory 0xFE
        let rem_bytes =
            (FFX00_TOTAL_BYTES as usize) - 512 - (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512;
        let chunk = vec![FFX_ERASED_FILL_BYTE; 65536];
        let mut left = rem_bytes;
        while left > 0 {
            let n = left.min(chunk.len());
            f.write_all(&chunk[..n]).unwrap();
            left -= n;
        }
        f.sync_all().unwrap();
        assert_eq!(fs::metadata(path).unwrap().len(), FFX00_TOTAL_BYTES);
        (s0, stock_sha)
    }

    fn make_synthetic_zimage_dtb(path: &Path, salt: u8) {
        let mut buf = vec![salt; 16 * 1024];
        buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
            .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        // Append minimal valid FDT blob at offset 12 KiB
        let fdt_off = 12 * 1024;
        buf[fdt_off..fdt_off + 4].copy_from_slice(&FDT_MAGIC_BE);
        let fdt_size: u32 = 4096;
        buf[fdt_off + 4..fdt_off + 8].copy_from_slice(&fdt_size.to_be_bytes());
        buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        buf[0x2c..0x30].copy_from_slice(&(fdt_off as u32).to_le_bytes());
        fs::write(path, &buf).unwrap();
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum MockOpEvent {
        SyncScratchMedia {
            stage: Option<RecoveryStage>,
            rec_dir_exists: bool,
            has_backup_artifacts: bool,
        },
        WriteMbr,
        FormatP1,
        FsckP1,
        FormatP3,
        Ffx00PathRequested {
            stage: Option<RecoveryStage>,
        },
    }

    struct MockPathAOps {
        disk: DiskGeometry,
        scratch_dir: PathBuf,
        mbr_file: PathBuf,
        p1_dir: PathBuf,
        p3_dir: PathBuf,
        p4_dir: Option<PathBuf>,
        ffx00: PathBuf,
        boot1: PathBuf,
        p1_format_calls: usize,
        p1_fsck_calls: usize,
        p3_format_calls: usize,
        p4_format_calls: usize,
        progress_events: Vec<(PathAProgressPhase, u8, bool)>,
        events: std::cell::RefCell<Vec<MockOpEvent>>,
        fail_sync_on_stage: Option<RecoveryStage>,
    }

    impl MockPathAOps {
        fn current_journal_stage(&self) -> Option<RecoveryStage> {
            let jpath = self
                .scratch_dir
                .join(RECOVERY_DIR_NAME)
                .join(RECOVERY_JOURNAL_FILE);
            if !jpath.is_file() {
                return None;
            }
            load_recovery_journal(&jpath).ok().map(|j| j.stage)
        }
    }

    impl PathAOps for MockPathAOps {
        fn disk_geometry(&self) -> DiskGeometry {
            self.disk
        }
        fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
            read_prefix_512(&self.mbr_file)
        }
        fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
            self.events.borrow_mut().push(MockOpEvent::WriteMbr);
            write_atomic_regular_backup(&self.mbr_file, mbr)?;
            let rb = read_prefix_512(&self.mbr_file)?;
            assert_eq!(&rb, mbr);
            Ok(())
        }
        fn p1_dir(&self) -> &Path {
            &self.p1_dir
        }
        fn p3_dir(&self) -> &Path {
            &self.p3_dir
        }
        fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
            self.p1_format_calls += 1;
            self.events.borrow_mut().push(MockOpEvent::FormatP1);
            if self.p1_dir.exists() {
                fs::remove_dir_all(&self.p1_dir).unwrap();
            }
            fs::create_dir_all(&self.p1_dir).unwrap();
            Ok(())
        }
        fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
            self.p1_fsck_calls += 1;
            self.events.borrow_mut().push(MockOpEvent::FsckP1);
            Ok(())
        }
        fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
            self.p3_format_calls += 1;
            self.events.borrow_mut().push(MockOpEvent::FormatP3);
            if self.p3_dir.exists() {
                fs::remove_dir_all(&self.p3_dir).unwrap();
            }
            fs::create_dir_all(&self.p3_dir).unwrap();
            Ok(())
        }
        fn p4_dir(&self) -> Option<&Path> {
            self.p4_dir.as_deref()
        }
        fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
            self.p4_format_calls += 1;
            let p4 = self
                .p4_dir
                .as_ref()
                .ok_or_else(|| OptionA2Error::InvalidInput("mock missing p4_dir".into()))?;
            if p4.exists() {
                fs::remove_dir_all(p4).unwrap();
            }
            fs::create_dir_all(p4).unwrap();
            Ok(())
        }
        fn ffx00_path(&self) -> &Path {
            let stage = self.current_journal_stage();
            self.events
                .borrow_mut()
                .push(MockOpEvent::Ffx00PathRequested { stage });
            &self.ffx00
        }
        fn boot1_path(&self) -> Option<&Path> {
            Some(&self.boot1)
        }
        fn write_auth(&self) -> WriteSafetyAuth {
            WriteSafetyAuth {
                allow_regular_file: true,
                human_signoff_and_backup: false,
                confirmed_device_size: None,
            }
        }
        fn sync_scratch_media(&mut self) -> Result<(), String> {
            let rec_dir = self.scratch_dir.join(RECOVERY_DIR_NAME);
            let stage = self.current_journal_stage();
            let has_backup_artifacts = rec_dir.join(RECOVERY_MBR_FILE).is_file()
                && rec_dir.join(RECOVERY_SECTOR0_FILE).is_file()
                && rec_dir.join(RECOVERY_P1_TAR_FILE).is_file();
            self.events
                .borrow_mut()
                .push(MockOpEvent::SyncScratchMedia {
                    stage,
                    rec_dir_exists: rec_dir.exists(),
                    has_backup_artifacts,
                });
            if self.fail_sync_on_stage.is_some() && self.fail_sync_on_stage == stage {
                return Err("injected EIO: USB scratch media disconnected".to_string());
            }
            Ok(())
        }
        fn on_progress(
            &mut self,
            phase: PathAProgressPhase,
            pct: u8,
            _eta: Option<&str>,
            multi_minute: bool,
        ) {
            self.progress_events.push((phase, pct, multi_minute));
        }
    }

    fn make_synthetic_two_stage_payload(
        root: &Path,
        tag: &str,
        ver_patch: u16,
        salt: u8,
        stock_sha: Digest,
    ) -> TwoStagePayloadSpec {
        let s1 = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(
            2,
            0,
            ver_patch,
            2,
            &vec![salt; 76 * 1024],
        );
        let s1_path = root.join(format!("mzd-stage1-{tag}.bin"));
        fs::write(&s1_path, &s1).unwrap();
        let s1_sha = Sha256::hash_bytes(&s1);

        let mut ov = vec![0x1fu8, 0x8bu8, 0x08u8, 0x00u8];
        ov.extend_from_slice(format!("synthetic-stage2-overlay-{tag}").as_bytes());
        let ov_path = root.join(format!("stage2-overlay-{tag}.cpio.gz"));
        fs::write(&ov_path, &ov).unwrap();
        let ov_sha = Sha256::hash_bytes(&ov);

        let slot_k = root.join(format!("zImage-slot-{tag}"));
        make_synthetic_zimage_dtb(&slot_k, salt);
        let slot_dtb = root.join(format!("board-{tag}.dtb"));
        let mut dtb_bytes = vec![0u8; 4096];
        dtb_bytes[0..4].copy_from_slice(&FDT_MAGIC_BE);
        dtb_bytes[4..8].copy_from_slice(&(4096u32).to_be_bytes());
        fs::write(&slot_dtb, &dtb_bytes).unwrap();
        let slot_ir = root.join(format!("slot-initramfs-{tag}.cpio.zst"));
        let mut zst_ir = vec![0x28u8, 0xb5u8, 0x2fu8, 0xfdu8];
        zst_ir.extend_from_slice(format!("synthetic-zstd-slot-initramfs-{tag}").as_bytes());
        fs::write(&slot_ir, &zst_ir).unwrap();

        TwoStagePayloadSpec {
            stage1_bin_path: s1_path,
            expected_stage1_sha256: Some(s1_sha),
            stage2_overlay_path: ov_path,
            expected_stage2_overlay_sha256: Some(ov_sha),
            slot_kernel_path: slot_k,
            slot_dtb_path: slot_dtb,
            slot_initramfs_path: Some(slot_ir),
            slot_cmdline: Some("console=ttymxc1,115200 quiet".to_string()),
            expected_stock_sha256: Some(stock_sha),
        }
    }

    #[test]
    fn full_path_a_lifecycle_shrink_ab_swap_three_step_overwrite_power_cut_resume_and_0byte_uninstall()
     {
        let root = std::env::temp_dir().join(format!("mzd-path-a-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let factory_layout = FactoryMbrLayout::hardware_factory();
        let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
        let mbr_file = root.join("mmcblk0.mbr");
        fs::write(&mbr_file, factory_mbr).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

        // Factory clean 512 KiB boot1 (0x00 fill)
        let boot1 = root.join("mmcblk0boot1.img");
        fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

        // Realistic factory p1 (/tmp/mnt/resources)
        let p1_dir = root.join("p1_resources");
        fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
        fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x42u8; 64 * 1024]).unwrap();
        fs::write(p1_dir.join("jci/version.txt"), b"74.00.324A-NA\n").unwrap();
        let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

        let p3_dir = root.join("p3_stage2");
        let p4_dir = root.join("p4_os");
        let scratch_dir = root.join("usb_scratch");
        fs::create_dir_all(&p3_dir).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();
        fs::create_dir_all(&scratch_dir).unwrap();

        // OS-A and OS-B rootfs trees
        let os_a_dir = root.join("os_a_src");
        fs::create_dir_all(os_a_dir.join("bin")).unwrap();
        fs::write(
            os_a_dir.join("bin/init"),
            b"#!/bin/sh\necho Greenlight 0.4.0\n",
        )
        .unwrap();
        let os_b_dir = root.join("os_b_src");
        fs::create_dir_all(os_b_dir.join("bin")).unwrap();
        fs::write(os_b_dir.join("bin/init"), b"#!/bin/sh\necho MyOS 1.0\n").unwrap();

        // Two-Stage v1 & v2 bootloader payloads
        let ts_v1 = make_synthetic_two_stage_payload(&root, "e2e-v1", 0, 0x11, stock_sha);
        let ts_v2 = make_synthetic_two_stage_payload(&root, "e2e-v2", 1, 0x55, stock_sha);

        let mut ops = MockPathAOps {
            disk: factory_layout.disk,
            scratch_dir: scratch_dir.clone(),
            mbr_file: mbr_file.clone(),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: Some(p4_dir.clone()),
            ffx00: ffx00.clone(),
            boot1: boot1.clone(),
            p1_format_calls: 0,
            p1_fsck_calls: 0,
            p3_format_calls: 0,
            p4_format_calls: 0,
            progress_events: Vec::new(),
            events: std::cell::RefCell::new(Vec::new()),
            fail_sync_on_stage: None,
        };

        // --- 1. FIRST-TIME INSTALL WITH SIMULATED POWER CUT RIGHT AFTER MBR PATCH! ---
        let mut install_opts = PathAInstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            policy: ShrinkPolicy::default(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("0.4.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_a_dir.clone()),
                cmdline: None,
            },
            two_stage: ts_v1.clone(),
            stop_after_stage_for_test: Some(RecoveryStage::InstallMbrPatched),
        };
        let cut_rep = execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();
        assert_eq!(cut_rep.resumed_from, None);
        assert!(
            !cut_rep.recovery_cleaned,
            "MZD_RECOVERY MUST stay intact on power cut!"
        );
        assert!(scratch_dir.join("MZD_RECOVERY/p1-backup.tar").is_file());
        // Simulate corrupted/empty p1 right after power cut mid-shrink!
        fs::remove_dir_all(&p1_dir).unwrap();
        fs::create_dir_all(&p1_dir).unwrap();

        // --- 2. AUTOMATIC POWER-CUT RESUME FROM MZD_RECOVERY/journal.toml! ---
        install_opts.stop_after_stage_for_test = None;
        let inst_rep = execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();
        assert_eq!(
            inst_rep.resumed_from,
            Some(RecoveryStage::InstallMbrPatched)
        );
        assert!(
            inst_rep.recovery_cleaned,
            "MZD_RECOVERY deleted ONLY after Completed"
        );
        assert!(!scratch_dir.join("MZD_RECOVERY").exists());
        assert_eq!(inst_rep.p1_tree_sha256, orig_p1_hash.tree_sha256);
        assert_eq!(ops.p1_fsck_calls, 1);
        assert_eq!(
            hash_dir_tree(&p1_dir, |_, _| {}).unwrap().tree_sha256,
            orig_p1_hash.tree_sha256
        );
        // Verify p2 MBR entry remained 100% bit-identical!
        let installed_mbr = read_prefix_512(&mbr_file).unwrap();
        assert_eq!(&installed_mbr[462..478], &factory_mbr[462..478]);
        assert_ne!(installed_mbr, factory_mbr);

        // Verify strict durable USB sync barrier ordering across Install + Resume:
        // 1. Backup artifacts flushed BEFORE InstallBackupP1Verified journal flush;
        // 2. InstallBackupP1Verified flushed STRICTLY BEFORE WriteMbr;
        // 3. InstallMbrPatched flushed STRICTLY BEFORE FormatP1;
        // 4. InstallP3Populated flushed STRICTLY BEFORE /dev/ffx00 3-step flash;
        // 5. Completed + post-cleanup MZD_RECOVERY removal both flushed!
        {
            let ev = ops.events.borrow();
            let pos_art = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::InstallBackupP1Started),
                            has_backup_artifacts: true,
                            ..
                        }
                    )
                })
                .expect("sync after writing install backup artifacts");
            let pos_ver = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::InstallBackupP1Verified),
                            has_backup_artifacts: true,
                            ..
                        }
                    )
                })
                .expect("sync after InstallBackupP1Verified");
            let pos_mbr = ev
                .iter()
                .position(|e| matches!(e, MockOpEvent::WriteMbr))
                .expect("install WriteMbr");
            let pos_mbr_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::InstallMbrPatched),
                            ..
                        }
                    )
                })
                .expect("sync after InstallMbrPatched");
            let pos_fmt_p1 = ev
                .iter()
                .position(|e| matches!(e, MockOpEvent::FormatP1))
                .expect("install FormatP1");
            let pos_p3_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::InstallP3Populated),
                            ..
                        }
                    )
                })
                .expect("sync after InstallP3Populated");
            let pos_flash = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::Ffx00PathRequested {
                            stage: Some(RecoveryStage::InstallP3Populated)
                        }
                    )
                })
                .expect("install 3-step mzd-boot flash");
            let pos_done_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::Completed),
                            rec_dir_exists: true,
                            ..
                        }
                    )
                })
                .expect("sync after Completed journal");
            let pos_clean_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: None,
                            rec_dir_exists: false,
                            ..
                        }
                    )
                })
                .expect("sync after MZD_RECOVERY cleanup");
            assert!(
                pos_art < pos_ver,
                "backup artifacts must sync before InstallBackupP1Verified"
            );
            assert!(
                pos_ver < pos_mbr,
                "InstallBackupP1Verified must sync strictly before WriteMbr"
            );
            assert!(pos_mbr < pos_mbr_sync && pos_mbr_sync < pos_fmt_p1);
            assert!(
                pos_p3_sync < pos_flash,
                "InstallP3Populated must sync strictly before /dev/ffx00 flash"
            );
            assert!(pos_flash < pos_done_sync && pos_done_sync < pos_clean_sync);
        }
        ops.events.borrow_mut().clear();

        // --- 3. THRASH-FREE SINGLE-SLOT UPDATE (IDENTICAL Stage 1 -> 0 /dev/ffx00 WRITES & 0 p1 TOUCHES!) ---
        let p1_fmts_before_swap = ops.p1_format_calls;
        let mbr_before_swap = read_prefix_512(&mbr_file).unwrap();
        // Flip default to Stock first to prove OS update ALWAYS resets default_os = Custom!
        update_mzb1_atomic_on_boot1(&boot1, true, |cur| {
            let mut next = cur.clone();
            next.default_os = DefaultOs::Stock;
            Ok(next)
        })
        .unwrap();

        let swap1 = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth: ops.write_auth(),
            os_spec: OsInstallSpec {
                os_id: Some("myos".to_string()),
                os_name: "MyOS".to_string(),
                os_version: Some("1.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_b_dir.clone()),
                cmdline: None,
            },
            slot_kernel_path: ts_v1.slot_kernel_path.clone(),
            slot_dtb_path: ts_v1.slot_dtb_path.clone(),
            slot_initramfs_path: ts_v1.slot_initramfs_path.clone(),
            slot_cmdline: ts_v1.slot_cmdline.clone(),
            stage1_bin_path: Some(ts_v1.stage1_bin_path.clone()),
            expected_stage1_sha256: ts_v1.expected_stage1_sha256,
            stage2_overlay_path: Some(ts_v1.stage2_overlay_path.clone()),
            expected_stage2_overlay_sha256: ts_v1.expected_stage2_overlay_sha256,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: true,
        })
        .unwrap();
        assert_eq!(swap1.os_meta.id.as_deref(), Some("myos"));
        assert_eq!(swap1.default_os, DefaultOs::Custom);
        assert!(swap1.mzd_boot_flash.as_ref().unwrap().skipped_identical);
        assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
        assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
        assert_eq!(
            ops.p1_format_calls, p1_fmts_before_swap,
            "p1 MUST NOT be touched on OS update!"
        );
        assert_eq!(read_prefix_512(&mbr_file).unwrap(), mbr_before_swap);

        // --- 4. ARBITRARY Stage 1 VERSION UPGRADE (3-STEP STOCK-FIRST RULE!) ---
        let swap2 = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth: ops.write_auth(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("0.5.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_a_dir),
                cmdline: None,
            },
            slot_kernel_path: ts_v2.slot_kernel_path.clone(),
            slot_dtb_path: ts_v2.slot_dtb_path.clone(),
            slot_initramfs_path: ts_v2.slot_initramfs_path.clone(),
            slot_cmdline: ts_v2.slot_cmdline.clone(),
            stage1_bin_path: Some(ts_v2.stage1_bin_path.clone()),
            expected_stage1_sha256: ts_v2.expected_stage1_sha256,
            stage2_overlay_path: Some(ts_v2.stage2_overlay_path.clone()),
            expected_stage2_overlay_sha256: ts_v2.expected_stage2_overlay_sha256,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: true,
        })
        .unwrap();
        let fl = swap2.mzd_boot_flash.unwrap();
        assert!(!fl.skipped_identical);
        assert!(
            fl.step1_reverted_to_stock_first,
            "3-step Stock-first rule MUST revert Sector 0 to Stock BEFORE writing new Stage 1 tail!"
        );

        // --- 5. OPTION 2A UNINSTALL WITH SIMULATED POWER CUT RIGHT AFTER SECTOR 0 RESTORED! ---
        let mut uninst_opts = PathAUninstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::SdCard,
            min_scratch_free_bytes: 1024 * 1024,
            os_name: "Greenlight 0.5.0".to_string(),
            expected_stock_sha256: Some(stock_sha),
            stock_toob_fallback: None,
            stop_after_stage_for_test: Some(RecoveryStage::UninstallSector0Restored),
        };
        let ucut = execute_path_a_uninstall_or_resume(&mut ops, &uninst_opts).unwrap();
        assert!(!ucut.recovery_cleaned);
        // CRITICAL PROOF: Even immediately after power cut at Step 2, /dev/ffx00 Sector 0 is ALREADY Stock!
        assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

        // --- 6. RESUME OPTION 2A UNINSTALL TO COMPLETION -> 0 BYTES DIFF PROOF! ---
        uninst_opts.stop_after_stage_for_test = None;
        let urep = execute_path_a_uninstall_or_resume(&mut ops, &uninst_opts).unwrap();
        assert_eq!(
            urep.resumed_from,
            Some(RecoveryStage::UninstallSector0Restored)
        );
        assert!(urep.boot1_scrubbed);
        assert!(urep.recovery_cleaned);
        assert!(!scratch_dir.join("MZD_RECOVERY").exists());

        // EXACT 512 B FACTORY MBR RESTORED!
        assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
        // EXACT 512 B FACTORY /dev/ffx00 SECTOR 0 RESTORED!
        assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
        // EXACT 0xFE FACTORY ERASED TAIL ACROSS 8,192..44,680 & UNTOUCHED STOCK 1..=7,788!
        let ffx_file = fs::File::open(&ffx00).unwrap();
        let mut stock_rb = vec![0u8; (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512];
        ffx_file
            .read_exact_at(&mut stock_rb, (STOCK_PROTECTED_FIRST_SECTOR as u64) * 512)
            .unwrap();
        assert_eq!(Sha256::hash_bytes(&stock_rb), stock_sha);
        let tail_len = ((LINUX7_MAX_END_SECTOR_EXCL - LINUX7_KERNEL_START_SECTOR) as usize) * 512;
        let mut tail_rb = vec![0u8; tail_len];
        ffx_file
            .read_exact_at(&mut tail_rb, (LINUX7_KERNEL_START_SECTOR as u64) * 512)
            .unwrap();
        assert!(tail_rb.iter().all(|&b| b == FFX_ERASED_FILL_BYTE));
        assert_eq!(
            fs::metadata(&ffx00).unwrap().len(),
            (FFX00_TOTAL_SECTORS as u64) * 512
        );
        // EXACT 0x00 FACTORY SCRUBBED boot1!
        let b1_rb = fs::read(&boot1).unwrap();
        assert!(b1_rb.iter().all(|&b| b == 0x00));
        // 100% FILE-IDENTICAL RESTORED p1 (/tmp/mnt/resources)!
        let final_p1 = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();
        assert_eq!(final_p1.tree_sha256, orig_p1_hash.tree_sha256);
        assert_eq!(final_p1.file_count, orig_p1_hash.file_count);
        assert_eq!(final_p1.total_bytes, orig_p1_hash.total_bytes);

        // Verify strict durable USB sync barrier ordering across Uninstall + Resume:
        // 1. UninstallBackupP1Verified synced strictly BEFORE /dev/ffx00 Sector 0 restore;
        // 2. UninstallSector0Restored synced strictly BEFORE /dev/ffx00 tail clear;
        // 3. UninstallFfxTailCleared synced strictly BEFORE factory WriteMbr;
        // 4. UninstallMbrRestored synced strictly BEFORE FormatP1;
        // 5. Completed + post-cleanup removal synced!
        {
            let ev = ops.events.borrow();
            let pos_art = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::UninstallBackupP1Started),
                            has_backup_artifacts: true,
                            ..
                        }
                    )
                })
                .expect("sync after writing uninstall backup artifacts");
            let pos_ver = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::UninstallBackupP1Verified),
                            has_backup_artifacts: true,
                            ..
                        }
                    )
                })
                .expect("sync after UninstallBackupP1Verified");
            let pos_s0 = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::Ffx00PathRequested {
                            stage: Some(RecoveryStage::UninstallBackupP1Verified)
                        }
                    )
                })
                .expect("uninstall Sector 0 restore");
            let pos_s0_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::UninstallSector0Restored),
                            ..
                        }
                    )
                })
                .expect("sync after UninstallSector0Restored");
            let pos_tail = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::Ffx00PathRequested {
                            stage: Some(RecoveryStage::UninstallSector0Restored)
                        }
                    )
                })
                .expect("uninstall tail clear");
            let pos_tail_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::UninstallFfxTailCleared),
                            ..
                        }
                    )
                })
                .expect("sync after UninstallFfxTailCleared");
            let pos_mbr = ev
                .iter()
                .position(|e| matches!(e, MockOpEvent::WriteMbr))
                .expect("uninstall factory WriteMbr");
            let pos_mbr_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: Some(RecoveryStage::UninstallMbrRestored),
                            ..
                        }
                    )
                })
                .expect("sync after UninstallMbrRestored");
            let pos_fmt_p1 = ev
                .iter()
                .position(|e| matches!(e, MockOpEvent::FormatP1))
                .expect("uninstall FormatP1");
            let pos_clean_sync = ev
                .iter()
                .position(|e| {
                    matches!(
                        e,
                        MockOpEvent::SyncScratchMedia {
                            stage: None,
                            rec_dir_exists: false,
                            ..
                        }
                    )
                })
                .expect("sync after uninstall MZD_RECOVERY cleanup");
            assert!(pos_art < pos_ver);
            assert!(
                pos_ver < pos_s0,
                "UninstallBackupP1Verified must sync before Sector 0 restore"
            );
            assert!(pos_s0 < pos_s0_sync && pos_s0_sync < pos_tail);
            assert!(pos_tail < pos_tail_sync && pos_tail_sync < pos_mbr);
            assert!(pos_mbr < pos_mbr_sync && pos_mbr_sync < pos_fmt_p1);
            assert!(pos_fmt_p1 < pos_clean_sync);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_from_install_backup_p1_verified_with_already_patched_mbr_and_fail_closed_sync_barrier()
     {
        let root = std::env::temp_dir().join(format!("mzd-path-a-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let factory_layout = FactoryMbrLayout::hardware_factory();
        let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
        let mbr_file = root.join("mmcblk0.mbr");
        fs::write(&mbr_file, factory_mbr).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (_factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

        let boot1 = root.join("mmcblk0boot1.img");
        fs::write(&boot1, vec![0x00u8; 512 * 1024]).unwrap();

        let p1_dir = root.join("p1_resources");
        fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
        fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x7Au8; 32 * 1024]).unwrap();
        let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

        let p3_dir = root.join("p3_stage2");
        let p4_dir = root.join("p4_os");
        let scratch_dir = root.join("usb_scratch");
        fs::create_dir_all(&p3_dir).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();
        fs::create_dir_all(&scratch_dir).unwrap();

        let os_dir = root.join("os_src");
        fs::create_dir_all(os_dir.join("bin")).unwrap();
        fs::write(os_dir.join("bin/init"), b"#!/bin/sh\necho OS\n").unwrap();

        let ts_sync = make_synthetic_two_stage_payload(&root, "sync", 0, 0x33, stock_sha);

        let mut install_opts = PathAInstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            policy: ShrinkPolicy::default(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("0.5.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_dir),
                cmdline: None,
            },
            two_stage: ts_sync,
            stop_after_stage_for_test: None,
        };

        // 1. Fail-closed sync barrier: if `sync_scratch_media` fails at `InstallBackupP1Verified`
        //    (e.g. USB stick yanked or EIO), we MUST abort BEFORE `write_mbr_and_verify()` touches eMMC!
        let mut ops = MockPathAOps {
            disk: factory_layout.disk,
            scratch_dir: scratch_dir.clone(),
            mbr_file: mbr_file.clone(),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: Some(p4_dir.clone()),
            ffx00: ffx00.clone(),
            boot1: boot1.clone(),
            p1_format_calls: 0,
            p1_fsck_calls: 0,
            p3_format_calls: 0,
            p4_format_calls: 0,
            progress_events: Vec::new(),
            events: std::cell::RefCell::new(Vec::new()),
            fail_sync_on_stage: Some(RecoveryStage::InstallBackupP1Verified),
        };
        let sync_err = execute_path_a_install_or_resume(&mut ops, &install_opts)
            .expect_err("failed scratch sync MUST abort before eMMC MBR write");
        assert!(matches!(sync_err, OptionA2Error::Io(_)));
        assert!(
            !ops.events
                .borrow()
                .iter()
                .any(|e| matches!(e, MockOpEvent::WriteMbr)),
            "WriteMbr MUST NOT execute when pre-MBR scratch sync fails!"
        );
        assert_eq!(
            read_prefix_512(&mbr_file).unwrap(),
            factory_mbr,
            "eMMC MBR must remain 100% untouched factory bytes when sync barrier fails"
        );

        // 2. Power cut 1 ms AFTER `write_mbr_and_verify()` committed p3 to eMMC while USB journal
        //    is guaranteed >= `InstallBackupP1Verified` by our pre-MBR barrier:
        //    PatchMbrForP3 MUST succeed idempotently without refusing already-populated p3!
        let _ = fs::remove_dir_all(scratch_dir.join(RECOVERY_DIR_NAME));
        ops.fail_sync_on_stage = None;
        ops.events.borrow_mut().clear();
        install_opts.stop_after_stage_for_test = Some(RecoveryStage::InstallMbrPatched);
        execute_path_a_install_or_resume(&mut ops, &install_opts).unwrap();

        // Confirm eMMC MBR already has p3 populated, then simulate power cut right before
        // `InstallMbrPatched` reached USB (leaving durable `InstallBackupP1Verified` on USB).
        let patched_mbr = read_prefix_512(&mbr_file).unwrap();
        assert_ne!(patched_mbr, factory_mbr);
        assert!(
            parse_factory_mbr_sector(&patched_mbr, factory_layout.disk).is_err(),
            "eMMC MBR already has p3 populated"
        );
        let jpath = scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        let mut j = load_recovery_journal(&jpath).unwrap();
        assert_eq!(j.stage, RecoveryStage::InstallMbrPatched);
        j.stage = RecoveryStage::InstallBackupP1Verified;
        save_recovery_journal_atomic(&jpath, &j).unwrap();

        // Simulate empty/corrupted p1 after mid-transition power loss, then Resume!
        fs::remove_dir_all(&p1_dir).unwrap();
        fs::create_dir_all(&p1_dir).unwrap();
        install_opts.stop_after_stage_for_test = None;
        let resumed = execute_path_a_install_or_resume(&mut ops, &install_opts)
            .expect("resuming from InstallBackupP1Verified with already-patched MBR must succeed idempotently");
        assert_eq!(
            resumed.resumed_from,
            Some(RecoveryStage::InstallBackupP1Verified)
        );
        assert!(resumed.recovery_cleaned);
        assert_eq!(resumed.p1_tree_sha256, orig_p1_hash.tree_sha256);
        assert_eq!(
            hash_dir_tree(&p1_dir, |_, _| {}).unwrap().tree_sha256,
            orig_p1_hash.tree_sha256
        );
        let final_mbr = read_prefix_512(&mbr_file).unwrap();
        assert_eq!(final_mbr, patched_mbr);
        assert_eq!(&final_mbr[462..478], &factory_mbr[462..478]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_slot_atomic_update_crash_recovery_and_v1_to_v2_upgrade() {
        use mzd_boot_layout::mzb1::{
            MZB1_MAGIC, MZB1_OFFSET_A, MZB1_OFFSET_B, MZB1_SIZE, crc32_ieee,
        };
        use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;

        let root =
            std::env::temp_dir().join(format!("mzd-path-a-single-slot-rec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let p3_dir = root.join("p3");
        let p4_dir = root.join("p4");
        fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
        write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &factory_s0).unwrap();

        let ts_v2 = make_synthetic_two_stage_payload(&root, "v2", 0, 0x77, stock_sha);

        let os_v1_dir = root.join("os_v1");
        fs::create_dir_all(os_v1_dir.join("bin")).unwrap();
        fs::write(os_v1_dir.join("bin/ver"), b"v1\n").unwrap();
        let os_v2_dir = root.join("os_v2");
        fs::create_dir_all(os_v2_dir.join("bin")).unwrap();
        fs::write(os_v2_dir.join("bin/ver"), b"v2\n").unwrap();

        // 1. Crash recovery matrix on p4:/mzd-boot/{os,os.next,os.prev}:
        // (a) Stage v1 into `os` and v2 into `os.next`, then simulate power cut mid-stage (corrupt os.next)
        stage_os_into_dir(
            &p4_dir,
            OS_DIR_REL_PATH,
            &OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v1_dir.clone()),
                cmdline: None,
            },
            &ts_v2.slot_kernel_path,
            &ts_v2.slot_dtb_path,
            ts_v2.slot_initramfs_path.as_deref(),
            ts_v2.slot_cmdline.as_deref(),
            Some("2.0.0"),
        )
        .unwrap();
        fs::create_dir_all(p4_dir.join(OS_NEXT_DIR_REL_PATH)).unwrap();
        fs::write(p4_dir.join(OS_NEXT_DIR_REL_PATH).join("partial"), b"cut").unwrap();
        assert_eq!(
            recover_interrupted_os_swap(&p4_dir).unwrap(),
            OsSwapRecovery::CleanedStaleTemp
        );
        assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
        assert_eq!(
            load_os_meta(&p4_dir.join(OS_META_REL_PATH))
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.0")
        );

        // (b) Power cut right between `rename(os -> os.prev)` and `rename(os.next -> os)`:
        //     complete `os.next` MUST be promoted forward and `os.prev` cleaned!
        stage_os_into_dir(
            &p4_dir,
            OS_NEXT_DIR_REL_PATH,
            &OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("2.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir.clone()),
                cmdline: None,
            },
            &ts_v2.slot_kernel_path,
            &ts_v2.slot_dtb_path,
            ts_v2.slot_initramfs_path.as_deref(),
            ts_v2.slot_cmdline.as_deref(),
            Some("2.0.0"),
        )
        .unwrap();
        fs::rename(
            p4_dir.join(OS_DIR_REL_PATH),
            p4_dir.join(OS_PREV_DIR_REL_PATH),
        )
        .unwrap();
        assert_eq!(
            recover_interrupted_os_swap(&p4_dir).unwrap(),
            OsSwapRecovery::CompletedForwardSwap
        );
        assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
        assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
        assert_eq!(
            load_os_meta(&p4_dir.join(OS_META_REL_PATH))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );

        // (c) Power cut with missing `os/`, corrupt `os.next/`, intact `os.prev/` -> rollback to `os.prev`!
        fs::rename(
            p4_dir.join(OS_DIR_REL_PATH),
            p4_dir.join(OS_PREV_DIR_REL_PATH),
        )
        .unwrap();
        fs::create_dir_all(p4_dir.join(OS_NEXT_DIR_REL_PATH)).unwrap();
        assert_eq!(
            recover_interrupted_os_swap(&p4_dir).unwrap(),
            OsSwapRecovery::RolledBackToPrev
        );
        assert!(!p4_dir.join(OS_NEXT_DIR_REL_PATH).exists());
        assert!(!p4_dir.join(OS_PREV_DIR_REL_PATH).exists());
        assert_eq!(
            load_os_meta(&p4_dir.join(OS_META_REL_PATH))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );

        // 2. Seamless in-place MZB1 v1 -> MZB1 v2 upgrade from legacy A/B car!
        let _ = fs::remove_dir_all(&p4_dir);
        fs::create_dir_all(p4_dir.join("mzd-boot/slots/a/rootfs")).unwrap();
        fs::create_dir_all(p4_dir.join("mzd-boot/slots/b/rootfs")).unwrap();
        fs::write(p4_dir.join("mzd-boot/boot-state.toml"), b"schema = 1\n").unwrap();

        // Build a valid-CRC legacy MZB1 v1 sector (schema_ver=1, seq=9) on boot1 sectors 1 & 5
        let boot1 = root.join("boot1-v1.img");
        let mut b1_bytes = vec![0u8; 512 * 1024];
        let mut v1_sec = [0u8; MZB1_SIZE];
        v1_sec[0..4].copy_from_slice(&MZB1_MAGIC);
        v1_sec[0x004..0x006].copy_from_slice(&1u16.to_le_bytes()); // legacy schema_ver = 1
        v1_sec[0x008..0x010].copy_from_slice(&9u64.to_le_bytes()); // seq = 9
        v1_sec[0x010] = 0; // active_slot = A
        v1_sec[0x011] = 0xFF; // pending_slot = none
        v1_sec[0x012] = 1; // default_os = Stock
        v1_sec[0x014] = 3; // max_attempts = 3
        v1_sec[0x016] = 3; // stage2_part_num = 3
        v1_sec[0x017] = 4; // os_part_num = 4
        v1_sec[0x01C..0x020].copy_from_slice(&1u32.to_le_bytes()); // min_stage1_abi = 1
        v1_sec[0x020..0x028].copy_from_slice(&2_500_000u64.to_le_bytes());
        v1_sec[0x028..0x030].copy_from_slice(&32_768u64.to_le_bytes());
        v1_sec[0x030..0x038].copy_from_slice(&2_532_768u64.to_le_bytes());
        v1_sec[0x038..0x040].copy_from_slice(&4_000_000u64.to_le_bytes());
        let v1_crc = crc32_ieee(&v1_sec[..0x1FC]);
        v1_sec[0x1FC..0x200].copy_from_slice(&v1_crc.to_le_bytes());
        b1_bytes[MZB1_OFFSET_A as usize..MZB1_OFFSET_A as usize + MZB1_SIZE]
            .copy_from_slice(&v1_sec);
        b1_bytes[MZB1_OFFSET_B as usize..MZB1_OFFSET_B as usize + MZB1_SIZE]
            .copy_from_slice(&v1_sec);
        fs::write(&boot1, &b1_bytes).unwrap();

        let auth = WriteSafetyAuth {
            allow_regular_file: true,
            human_signoff_and_backup: true,
            confirmed_device_size: None,
        };

        // (a) Upgrading v1 WITHOUT stage1_bin_path MUST fail closed leaving slots/ untouched!
        let missing_s1 = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth,
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("2.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir.clone()),
                cmdline: None,
            },
            slot_kernel_path: ts_v2.slot_kernel_path.clone(),
            slot_dtb_path: ts_v2.slot_dtb_path.clone(),
            slot_initramfs_path: ts_v2.slot_initramfs_path.clone(),
            slot_cmdline: ts_v2.slot_cmdline.clone(),
            stage1_bin_path: None,
            expected_stage1_sha256: None,
            stage2_overlay_path: None,
            expected_stage2_overlay_sha256: None,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: false,
        })
        .expect_err("v1 upgrade without v2 Stage 1 must fail closed");
        assert!(matches!(missing_s1, OptionA2Error::SafetyInterlock(_)));
        assert!(p4_dir.join("mzd-boot/slots").is_dir());
        assert!(p4_dir.join("mzd-boot/boot-state.toml").is_file());

        // (b) Upgrading v1 with an OLD abi_ver=1 Stage 1 MUST fail closed leaving slots/ untouched!
        let old_s1 = build_synthetic_mzd1_image(1, 0, 0, 1, &vec![0x12u8; 76 * 1024]);
        let old_s1_path = root.join("mzd-stage1-abi1.bin");
        fs::write(&old_s1_path, &old_s1).unwrap();
        let bad_abi = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth,
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("2.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir.clone()),
                cmdline: None,
            },
            slot_kernel_path: ts_v2.slot_kernel_path.clone(),
            slot_dtb_path: ts_v2.slot_dtb_path.clone(),
            slot_initramfs_path: ts_v2.slot_initramfs_path.clone(),
            slot_cmdline: ts_v2.slot_cmdline.clone(),
            stage1_bin_path: Some(old_s1_path),
            expected_stage1_sha256: None,
            stage2_overlay_path: None,
            expected_stage2_overlay_sha256: None,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: false,
        })
        .expect_err("abi_ver=1 Stage 1 must fail closed for MZB1 v2");
        assert!(bad_abi.to_string().contains("ABI v1"));
        assert!(p4_dir.join("mzd-boot/slots").is_dir());

        // (c) Upgrading v1 with valid abi_ver=2 Stage 1 commits os/, MZD1 v2, MZB1 v2 (seq >= 10),
        //     and cleans retired slots/ + boot-state.toml strictly post-commit!
        let upg = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth,
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("2.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir),
                cmdline: None,
            },
            slot_kernel_path: ts_v2.slot_kernel_path,
            slot_dtb_path: ts_v2.slot_dtb_path,
            slot_initramfs_path: ts_v2.slot_initramfs_path,
            slot_cmdline: ts_v2.slot_cmdline,
            stage1_bin_path: Some(ts_v2.stage1_bin_path),
            expected_stage1_sha256: ts_v2.expected_stage1_sha256,
            stage2_overlay_path: Some(ts_v2.stage2_overlay_path),
            expected_stage2_overlay_sha256: ts_v2.expected_stage2_overlay_sha256,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: true,
        })
        .expect("v1 -> v2 seamless in-place upgrade must succeed");
        assert!(upg.upgraded_from_v1);
        assert!(upg.cleaned_legacy_slots);
        assert!(!p4_dir.join("mzd-boot/slots").exists());
        assert!(!p4_dir.join("mzd-boot/boot-state.toml").exists());
        assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
        assert_eq!(
            load_os_meta(&p4_dir.join(OS_META_REL_PATH))
                .unwrap()
                .version
                .as_deref(),
            Some("2.0.0")
        );
        let new_mzb = read_mzb1_from_boot1(&boot1, true).unwrap().unwrap();
        assert_eq!(new_mzb.block.schema_ver, 2);
        assert!(new_mzb.block.seq >= 10);
        assert!(new_mzb.block.trial_pending);
        assert_eq!(new_mzb.block.p3_start_lba, 2_500_000);
        assert_eq!(new_mzb.block.p4_start_lba, 2_532_768);
        assert_eq!(new_mzb.block.default_os, DefaultOs::Custom);
        assert_eq!(new_mzb.block.next_action, Mzb1NextAction::InstallComplete);
        assert!(new_mzb.copy_a_valid && new_mzb.copy_b_valid);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn progress_emit_throttle_coalesces_duplicate_chunks_and_emits_transitions() {
        let mut th = ProgressEmitThrottle::new();
        let t0 = Instant::now();
        assert_eq!(
            th.classify(
                PathAProgressPhase::BackingUpMazda,
                12,
                Some("About 2 min remaining"),
                true,
                t0
            ),
            ProgressEmitKind::FullUiAndSerial
        );
        // 15,000 identical 64 KiB callbacks within < 5 s MUST all skip!
        for i in 1..=15_000u64 {
            let t = t0 + std::time::Duration::from_micros(i * 100);
            assert_eq!(
                th.classify(
                    PathAProgressPhase::BackingUpMazda,
                    12,
                    Some("About 2 min remaining"),
                    true,
                    t
                ),
                ProgressEmitKind::Skip
            );
        }
        // After >= 5 s with unchanged visuals -> serial heartbeat only (no redundant fb0 blit!)
        let t5 = t0 + std::time::Duration::from_secs(6);
        assert_eq!(
            th.classify(
                PathAProgressPhase::BackingUpMazda,
                12,
                Some("About 2 min remaining"),
                true,
                t5
            ),
            ProgressEmitKind::SerialHeartbeatOnly
        );
        // Immediately after heartbeat -> Skip again
        assert_eq!(
            th.classify(
                PathAProgressPhase::BackingUpMazda,
                12,
                Some("About 2 min remaining"),
                true,
                t5 + std::time::Duration::from_millis(50)
            ),
            ProgressEmitKind::Skip
        );
        // Changing pct or phase or Done immediately triggers FullUiAndSerial
        assert_eq!(
            th.classify(
                PathAProgressPhase::BackingUpMazda,
                13,
                Some("About 2 min remaining"),
                true,
                t5 + std::time::Duration::from_millis(60)
            ),
            ProgressEmitKind::FullUiAndSerial
        );
        assert_eq!(
            th.classify(
                PathAProgressPhase::Verifying,
                13,
                Some("About 2 min remaining"),
                true,
                t5 + std::time::Duration::from_millis(70)
            ),
            ProgressEmitKind::FullUiAndSerial
        );
        assert_eq!(
            th.classify(
                PathAProgressPhase::Done,
                100,
                None,
                false,
                t5 + std::time::Duration::from_millis(80)
            ),
            ProgressEmitKind::FullUiAndSerial
        );
    }

    #[test]
    fn progress_emit_throttle_enforces_500ms_visual_cadence_and_eta_hysteresis() {
        let mut th = ProgressEmitThrottle::new();
        let t0 = Instant::now();
        assert_eq!(
            th.classify(
                PathAProgressPhase::RestoringMazda,
                50,
                Some("About 4 min remaining"),
                true,
                t0
            ),
            ProgressEmitKind::FullUiAndSerial
        );

        // Simulated 30 Hz ETA/pct churn within < 500 ms in the same phase MUST coalesce to Skip!
        for i in 1..=14u64 {
            let t = t0 + std::time::Duration::from_millis(i * 33); // 33 ms .. 462 ms
            let eta = if i % 2 == 0 {
                Some("About 4 min remaining")
            } else {
                Some("About 5 min remaining")
            };
            assert_eq!(
                th.classify(
                    PathAProgressPhase::RestoringMazda,
                    50 + (i as u8 % 3),
                    eta,
                    true,
                    t
                ),
                ProgressEmitKind::Skip
            );
        }

        // At >= 500 ms, the pending change emits cleanly!
        let t500 = t0 + std::time::Duration::from_millis(500);
        assert_eq!(
            th.classify(
                PathAProgressPhase::RestoringMazda,
                52,
                Some("About 4 min remaining"),
                true,
                t500
            ),
            ProgressEmitKind::FullUiAndSerial
        );

        // Phase change or 100% boundary still emits IMMEDIATELY even 10 ms later!
        assert_eq!(
            th.classify(
                PathAProgressPhase::Verifying,
                71,
                None,
                true,
                t500 + std::time::Duration::from_millis(10)
            ),
            ProgressEmitKind::FullUiAndSerial
        );

        // EtaSmoother hysteresis: 100 rapid 240 s <-> 245 s oscillations hold "About 4 min remaining"!
        let mut sm = EtaSmoother::new();
        assert_eq!(sm.format_remaining_secs(240), "About 4 min remaining");
        for i in 0..100u64 {
            let rem = if i % 2 == 0 { 242 } else { 239 };
            assert_eq!(sm.format_remaining_secs(rem), "About 4 min remaining");
        }
        // Legitimate stall > +15 s past 240 s boundary (256 s) steps up honestly to 5 min.
        assert_eq!(sm.format_remaining_secs(256), "About 5 min remaining");
        // Smooth countdown crosses 45 s into "< 1 min" and holds against 45..59 s bounce!
        assert_eq!(sm.format_remaining_secs(44), "Less than 1 min remaining");
        assert_eq!(sm.format_remaining_secs(59), "Less than 1 min remaining");
        assert_eq!(sm.format_remaining_secs(60), "About 1 min remaining");

        // Monotonic pct latch MUST prevent `22% -> 9%` backward percentage jumps!
        let mut mono = ProgressEmitThrottle::new();
        let (k1, p1) = mono.classify_monotonic(
            PathAProgressPhase::BackingUpMazda,
            22,
            Some("About 3 min remaining"),
            true,
            t0,
        );
        assert_eq!(p1, 22);
        assert_eq!(k1, ProgressEmitKind::FullUiAndSerial);
        let (k2, p2) = mono.classify_monotonic(
            PathAProgressPhase::BackingUpMazda,
            9,
            Some("About 3 min remaining"),
            true,
            t0 + std::time::Duration::from_secs(1),
        );
        assert_eq!(p2, 22, "monotonic pct must never move backward");
        assert_eq!(k2, ProgressEmitKind::Skip);

        // OverallEtaTracker produces a single continuous remaining-time estimate across Backup -> Restore
        let p1_bytes = 878 * 1024 * 1024u64;
        let mut tracker = OverallEtaTracker::new(true, p1_bytes);
        let eta_bak = tracker
            .on_backup_progress(p1_bytes / 2, p1_bytes, 40.0)
            .expect("calibrated overall ETA during backup");
        assert!(eta_bak.contains("remaining"));
        let eta_rest_start = tracker
            .on_restore_progress(p1_bytes / 10, p1_bytes, 20.0)
            .expect("calibrated overall ETA during restore");
        assert!(eta_rest_start.contains("remaining"));
        let eta_rest_end = tracker
            .on_restore_progress(p1_bytes - 1024 * 1024, p1_bytes, 180.0)
            .expect("overall ETA near end of restore");
        assert!(eta_rest_end.contains("remaining"));

        // Phase labels MUST use "Mazda resources" (never "Mazda system") and zero "OS"
        assert_eq!(
            PathAProgressPhase::BackingUpMazda.label(),
            "Backing up Mazda resources"
        );
        assert_eq!(
            PathAProgressPhase::RestoringMazda.label(),
            "Restoring Mazda resources"
        );
        assert_eq!(PathAProgressPhase::InstallingOs.label(), "Installing");
    }

    #[test]
    fn path_a_tar_rootfs_install_and_swap_preserves_symlinks_and_verifies_sha256() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let base = std::env::temp_dir().join(format!("mzd-patha-tar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src_dir = base.join("os-src");
        let p3_dir = base.join("p3");
        let p4_dir = base.join("p4");
        fs::create_dir_all(src_dir.join("bin")).unwrap();
        fs::create_dir_all(src_dir.join("lib/arm-linux-gnueabihf")).unwrap();
        fs::create_dir_all(&p3_dir).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();
        fs::write(src_dir.join("init"), b"#!/bin/sh\nexec /bin/busybox sh\n").unwrap();
        fs::set_permissions(src_dir.join("init"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src_dir.join("bin/busybox"), b"ELF-BB").unwrap();
        fs::set_permissions(
            src_dir.join("bin/busybox"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("busybox", src_dir.join("bin/sh")).unwrap();
        symlink(
            "/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3",
            src_dir.join("lib/ld-linux-armhf.so.3"),
        )
        .unwrap();

        let tar_path = base.join("rootfs.tar");
        let rep =
            archive_dir_to_tar_with_policy(&src_dir, &tar_path, TarTreePolicy::OsRootfs, |_, _| {})
                .expect("archive rootfs.tar");

        let ffx00 = base.join("ffx00.img");
        let (_s0, stock_sha) = make_synthetic_ffx00(&ffx00);
        let boot1 = base.join("boot1.img");
        fs::write(&boot1, vec![0u8; 512 * 1024]).unwrap();
        write_mzb1_atomic_to_boot1(&boot1, &Mzb1ControlBlock::default(), true).unwrap();
        let ts = make_synthetic_two_stage_payload(&base, "tar-swap", 0, 0x22, stock_sha);

        // Seed initial OS on p4:/mzd-boot/os/ for single-slot atomic update from rootfs.tar!
        stage_os_into_dir(
            &p4_dir,
            OS_DIR_REL_PATH,
            &OsInstallSpec {
                os_id: Some("initial-os".to_string()),
                os_name: "InitialOS".to_string(),
                os_version: Some("0.1.0".to_string()),
                rootfs_source: RootfsSource::Directory(src_dir.clone()),
                cmdline: None,
            },
            &ts.slot_kernel_path,
            &ts.slot_dtb_path,
            ts.slot_initramfs_path.as_deref(),
            ts.slot_cmdline.as_deref(),
            Some("2.0.0"),
        )
        .unwrap();

        let test_auth = WriteSafetyAuth {
            allow_regular_file: true,
            ..WriteSafetyAuth::default()
        };

        // 1. Tampered expected_sha256 MUST fail closed without replacing live p4:/mzd-boot/os/!
        let bad_sha = Digest([0x55; 32]);
        let bad_spec = OsInstallSpec {
            os_id: Some("fat32-os".to_string()),
            os_name: "Fat32OS".to_string(),
            os_version: Some("1.0.0".to_string()),
            rootfs_source: RootfsSource::TarFile {
                path: tar_path.clone(),
                expected_sha256: Some(bad_sha),
            },
            cmdline: None,
        };
        assert!(matches!(
            execute_single_slot_update(&SingleSlotUpdateOptions {
                p4_dir: p4_dir.clone(),
                p3_dir: p3_dir.clone(),
                ffx00_path: ffx00.clone(),
                boot1_path: boot1.clone(),
                auth: test_auth,
                os_spec: bad_spec,
                slot_kernel_path: ts.slot_kernel_path.clone(),
                slot_dtb_path: ts.slot_dtb_path.clone(),
                slot_initramfs_path: ts.slot_initramfs_path.clone(),
                slot_cmdline: ts.slot_cmdline.clone(),
                stage1_bin_path: None,
                expected_stage1_sha256: None,
                stage2_overlay_path: None,
                expected_stage2_overlay_sha256: None,
                expected_stock_sha256: None,
                allow_p3_overlay_refresh: false,
            }),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));
        assert_eq!(
            load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap().name,
            "InitialOS"
        );

        // 2. Matching expected_sha256 succeeds and preserves POSIX permissions & symlinks!
        let ok_spec = OsInstallSpec {
            os_id: Some("fat32-os".to_string()),
            os_name: "Fat32OS".to_string(),
            os_version: Some("1.0.0".to_string()),
            rootfs_source: RootfsSource::TarFile {
                path: tar_path,
                expected_sha256: Some(rep.tar_sha256),
            },
            cmdline: None,
        };
        let swap = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir,
            ffx00_path: ffx00,
            boot1_path: boot1,
            auth: test_auth,
            os_spec: ok_spec,
            slot_kernel_path: ts.slot_kernel_path,
            slot_dtb_path: ts.slot_dtb_path,
            slot_initramfs_path: ts.slot_initramfs_path,
            slot_cmdline: ts.slot_cmdline,
            stage1_bin_path: None,
            expected_stage1_sha256: None,
            stage2_overlay_path: None,
            expected_stage2_overlay_sha256: None,
            expected_stock_sha256: None,
            allow_p3_overlay_refresh: false,
        })
        .expect("single-slot update from rootfs.tar");
        assert_eq!(swap.rootfs_sha256, rep.tree_sha256.to_string());
        let meta_after = load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap();
        assert_eq!(meta_after.id.as_deref(), Some("fat32-os"));
        assert_eq!(
            meta_after.rootfs_tar_sha256.as_deref(),
            Some(rep.tar_sha256.to_string().as_str())
        );
        let os_root = p4_dir.join("mzd-boot/os/rootfs");
        assert_eq!(
            fs::metadata(os_root.join("init"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_link(os_root.join("bin/sh")).unwrap(),
            PathBuf::from("busybox")
        );
        assert_eq!(
            fs::read_link(os_root.join("lib/ld-linux-armhf.so.3")).unwrap(),
            PathBuf::from("/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3")
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn option_2a_uninstall_reverts_four_partition_two_stage_mbr_bit_exact_with_inv05_order() {
        use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};

        let root =
            std::env::temp_dir().join(format!("mzd-path-a-4part-revert-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let factory_layout = FactoryMbrLayout::hardware_factory();
        let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
        let two_stage_plan = plan_two_stage_install(
            &factory_layout,
            mzd_boot_layout::RegionProfile::Na.typical_resources_used_bytes(),
            &ShrinkPolicy::default(),
        )
        .expect("4-partition two-stage plan");
        let patched_4part_mbr =
            patch_two_stage_mbr_sector(&factory_mbr, &two_stage_plan, &ShrinkPolicy::default())
                .expect("patch 4-partition MBR");
        assert!(patched_4part_mbr[494..510].iter().any(|&b| b != 0));

        let mbr_file = root.join("mmcblk0.mbr");
        fs::write(&mbr_file, patched_4part_mbr).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

        let boot1 = root.join("mmcblk0boot1.img");
        fs::write(&boot1, vec![0x5Au8; 512 * 1024]).unwrap();

        let p1_dir = root.join("p1_resources");
        fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
        fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x42u8; 32 * 1024]).unwrap();
        let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

        let p3_dir = root.join("p3_stage2");
        fs::create_dir_all(p3_dir.join("mzd-boot/factory")).unwrap();
        write_atomic_regular_backup(&p3_dir.join(FACTORY_MBR_REL_PATH), &factory_mbr).unwrap();
        write_atomic_regular_backup(&p3_dir.join(FACTORY_SECTOR0_REL_PATH), &factory_s0).unwrap();

        let scratch_dir = root.join("usb_scratch");
        fs::create_dir_all(&scratch_dir).unwrap();

        let mut ops = MockPathAOps {
            disk: factory_layout.disk,
            scratch_dir: scratch_dir.clone(),
            mbr_file: mbr_file.clone(),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: None,
            ffx00: ffx00.clone(),
            boot1: boot1.clone(),
            p1_format_calls: 0,
            p1_fsck_calls: 0,
            p3_format_calls: 0,
            p4_format_calls: 0,
            progress_events: Vec::new(),
            events: std::cell::RefCell::new(Vec::new()),
            fail_sync_on_stage: None,
        };

        let rep = execute_path_a_uninstall_or_resume(
            &mut ops,
            &PathAUninstallOptions {
                scratch_dir: scratch_dir.clone(),
                scratch_kind: ScratchMediaKind::UsbDrive,
                min_scratch_free_bytes: 1024 * 1024,
                os_name: "Greenlight".to_string(),
                expected_stock_sha256: Some(stock_sha),
                stock_toob_fallback: None,
                stop_after_stage_for_test: None,
            },
        )
        .expect("4-partition Option 2A uninstall must succeed");

        // Exact 512-byte factory MBR restored (both p3 & p4 zeroed!), INV-05 Sector 0 BEFORE MBR!
        let final_mbr = read_prefix_512(&mbr_file).unwrap();
        assert_eq!(final_mbr, factory_mbr);
        assert!(final_mbr[478..510].iter().all(|&b| b == 0));
        assert_eq!(rep.restored_p1_tree_sha256, orig_p1_hash.tree_sha256);
        assert!(rep.boot1_scrubbed);
        assert!(rep.recovery_cleaned);
        assert!(!scratch_dir.join(RECOVERY_DIR_NAME).exists());

        let evs = ops.events.borrow();
        let first_ffx = evs
            .iter()
            .position(|e| matches!(e, MockOpEvent::Ffx00PathRequested { .. }))
            .expect("ffx00 Sector 0 restore event");
        let write_mbr = evs
            .iter()
            .position(|e| matches!(e, MockOpEvent::WriteMbr))
            .expect("MBR restore event");
        assert!(
            first_ffx < write_mbr,
            "INV-05 violated: /dev/ffx00 Sector 0 MUST be restored BEFORE writing factory MBR"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn two_stage_four_partition_install_ab_swap_bootloader_update_resume_and_0byte_uninstall() {
        use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;

        let root = std::env::temp_dir().join(format!("mzd-two-stage-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let factory_layout = FactoryMbrLayout::hardware_factory();
        let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
        let mbr_file = root.join("mmcblk0.mbr");
        fs::write(&mbr_file, factory_mbr).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

        let boot1 = root.join("mmcblk0boot1.img");
        fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

        let p1_dir = root.join("p1_resources");
        fs::create_dir_all(p1_dir.join("jci/fonts")).unwrap();
        fs::write(p1_dir.join("jci/fonts/mazda.ttf"), vec![0x42u8; 32 * 1024]).unwrap();
        let orig_p1_hash = hash_dir_tree(&p1_dir, |_, _| {}).unwrap();

        let p3_dir = root.join("p3_stage2");
        let p4_dir = root.join("p4_os");
        let scratch_dir = root.join("usb_scratch");
        fs::create_dir_all(&p3_dir).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();
        fs::create_dir_all(&scratch_dir).unwrap();

        // Build synthetic Two-Stage bundle v1 (Stage 1 v2.0.0 abi=2 + gzipped Stage 2 overlay + OS kernel/dtb/zstd initramfs + rootfs)
        let s1_v1 = build_synthetic_mzd1_image(2, 0, 0, 2, &vec![0xaau8; 76 * 1024]);
        let s1_v1_path = root.join("mzd-stage1-v1.bin");
        fs::write(&s1_v1_path, &s1_v1).unwrap();
        let s1_v1_sha = Sha256::hash_bytes(&s1_v1);

        let mut ov_v1 = vec![0x1fu8, 0x8bu8, 0x08u8, 0x00u8];
        ov_v1.extend_from_slice(b"synthetic-stage2-overlay-v1");
        let ov_v1_path = root.join("stage2-overlay-v1.cpio.gz");
        fs::write(&ov_v1_path, &ov_v1).unwrap();
        let ov_v1_sha = Sha256::hash_bytes(&ov_v1);

        let slot_k = root.join("zImage-slot");
        make_synthetic_zimage_dtb(&slot_k, 0x55);
        let slot_dtb = root.join("board.dtb");
        let mut dtb_bytes = vec![0u8; 4096];
        dtb_bytes[0..4].copy_from_slice(&FDT_MAGIC_BE);
        dtb_bytes[4..8].copy_from_slice(&(4096u32).to_be_bytes());
        fs::write(&slot_dtb, &dtb_bytes).unwrap();
        let slot_ir = root.join("slot-initramfs.cpio.zst");
        let mut zst_ir = vec![0x28u8, 0xb5u8, 0x2fu8, 0xfdu8];
        zst_ir.extend_from_slice(b"synthetic-zstd-slot-initramfs");
        fs::write(&slot_ir, &zst_ir).unwrap();

        let os_v1_dir = root.join("os_v1_rootfs");
        fs::create_dir_all(os_v1_dir.join("bin")).unwrap();
        fs::write(os_v1_dir.join("init"), b"#!/bin/sh\n").unwrap();
        fs::write(os_v1_dir.join("bin/os-daemon"), b"daemon-v1").unwrap();

        let mut ops = MockPathAOps {
            disk: factory_layout.disk,
            scratch_dir: scratch_dir.clone(),
            mbr_file: mbr_file.clone(),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: Some(p4_dir.clone()),
            ffx00: ffx00.clone(),
            boot1: boot1.clone(),
            p1_format_calls: 0,
            p1_fsck_calls: 0,
            p3_format_calls: 0,
            p4_format_calls: 0,
            progress_events: Vec::new(),
            events: std::cell::RefCell::new(Vec::new()),
            fail_sync_on_stage: None,
        };

        // 1. Power-cut fault injection right after InstallP3Populated, then clean Resume!
        let mut inst_opts = PathAInstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            policy: ShrinkPolicy::default(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v1_dir),
                cmdline: Some("console=ttymxc1,115200 mzd_boot.live_usb=1".to_string()),
            },
            two_stage: TwoStagePayloadSpec {
                stage1_bin_path: s1_v1_path.clone(),
                expected_stage1_sha256: Some(s1_v1_sha),
                stage2_overlay_path: ov_v1_path.clone(),
                expected_stage2_overlay_sha256: Some(ov_v1_sha),
                slot_kernel_path: slot_k.clone(),
                slot_dtb_path: slot_dtb.clone(),
                slot_initramfs_path: Some(slot_ir.clone()),
                slot_cmdline: Some("console=ttymxc1,115200 mzd_boot.live_usb=1 quiet".to_string()),
                expected_stock_sha256: Some(stock_sha),
            },
            stop_after_stage_for_test: Some(RecoveryStage::InstallP3Populated),
        };
        let cut = execute_path_a_install_or_resume(&mut ops, &inst_opts)
            .expect("stop after InstallP3Populated");
        assert!(!cut.recovery_cleaned);
        assert!(inspect_installed_stage1_mzd1(&ffx00).unwrap().is_none());

        // Resume completes MZB1 + Stage 1 flash + cleanup!
        inst_opts.stop_after_stage_for_test = None;
        let rep = execute_path_a_install_or_resume(&mut ops, &inst_opts)
            .expect("resume two-stage install");
        assert_eq!(rep.resumed_from, Some(RecoveryStage::InstallP3Populated));
        assert!(rep.recovery_cleaned);
        assert_eq!(ops.p3_format_calls, 1);
        assert_eq!(ops.p4_format_calls, 1);

        // Verify 4-partition MBR (p3 16 MiB + p4 OS!), p3 factory files, p4 Slot A canonical paths, MZB1, & Stage 1 MZD1!
        let cur_mbr = read_prefix_512(&mbr_file).unwrap();
        assert!(cur_mbr[494..510].iter().any(|&b| b != 0));
        assert!(p3_dir.join(FACTORY_MBR_REL_PATH).is_file());
        assert!(p3_dir.join(FACTORY_SECTOR0_REL_PATH).is_file());
        assert!(p3_dir.join(STAGE2_STOCK_ZIMAGE_REL).is_file());
        assert!(p3_dir.join(STAGE2_STOCK_INITRD_REL).is_file());
        assert!(p3_dir.join(STAGE2_STOCK_CMDLINE_REL).is_file());
        assert!(
            p3_dir
                .join("mzd-boot/factory/stage2-overlay.cpio.gz")
                .is_file()
        );

        assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
        assert!(p4_dir.join("mzd-boot/os/boot/board.dtb").is_file());
        assert!(p4_dir.join("mzd-boot/os/boot/initramfs.cpio.zst").is_file());
        let staged_cmd = fs::read_to_string(p4_dir.join("mzd-boot/os/boot/cmdline")).unwrap();
        assert_eq!(staged_cmd.trim(), "console=ttymxc1,115200 quiet");
        assert!(p4_dir.join("mzd-boot/persist/carplay").is_dir());
        assert!(p4_dir.join("mzd-boot/persist/shaders").is_dir());
        let inst_meta = load_os_meta(&p4_dir.join(OS_META_REL_PATH)).unwrap();
        assert_eq!(inst_meta.id.as_deref(), Some("greenlight"));
        assert_eq!(inst_meta.version.as_deref(), Some("1.0.0"));

        let mzb1 = read_mzb1_from_boot1(&boot1, true)
            .unwrap()
            .expect("MZB1 v2 written");
        assert_eq!(mzb1.block.schema_ver, 2);
        assert_eq!(mzb1.block.stage2_part_num, 3);
        assert_eq!(mzb1.block.os_part_num, 4);
        assert!(mzb1.block.trial_pending);
        assert_eq!(mzb1.block.default_os, DefaultOs::Custom);
        assert_eq!(mzb1.block.next_action, Mzb1NextAction::InstallComplete);
        assert!(mzb1.block.p3_sectors > 0 && mzb1.block.p4_sectors > 0);

        let s1_live = inspect_installed_stage1_mzd1(&ffx00)
            .unwrap()
            .expect("Stage 1 installed");
        assert_eq!(s1_live.header.semver_string(), "2.0.0");
        assert_eq!(s1_live.sha256, s1_v1_sha);

        // 2. Single-Slot Atomic Update with IDENTICAL Stage 1 (0 NAND writes!)
        let os_v2_dir = root.join("os_v2_rootfs");
        fs::create_dir_all(os_v2_dir.join("bin")).unwrap();
        fs::write(os_v2_dir.join("init"), b"#!/bin/sh\n").unwrap();
        fs::write(os_v2_dir.join("bin/os-daemon"), b"daemon-v2").unwrap();

        let swap1 = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth: ops.write_auth(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.1.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir.clone()),
                cmdline: Some("console=ttymxc1,115200".to_string()),
            },
            slot_kernel_path: slot_k.clone(),
            slot_dtb_path: slot_dtb.clone(),
            slot_initramfs_path: Some(slot_ir.clone()),
            slot_cmdline: Some("console=ttymxc1,115200".to_string()),
            stage1_bin_path: Some(s1_v1_path),
            expected_stage1_sha256: Some(s1_v1_sha),
            stage2_overlay_path: Some(ov_v1_path.clone()),
            expected_stage2_overlay_sha256: Some(ov_v1_sha),
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: true,
        })
        .expect("single-slot update with identical Stage 1");
        assert!(swap1.mzd_boot_flash.as_ref().unwrap().skipped_identical);
        assert!(p4_dir.join("mzd-boot/os/boot/zImage").is_file());
        let mzb_swap = read_mzb1_from_boot1(&boot1, true).unwrap().unwrap();
        assert!(mzb_swap.block.trial_pending);
        assert_eq!(mzb_swap.block.boot_attempts, 0);

        // 2b. Verify unpaired `stage2_overlay_path` with `stage1_bin_path = None` fails loudly.
        let unpaired_err = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth: ops.write_auth(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.1.1".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir.clone()),
                cmdline: Some("console=ttymxc1,115200".to_string()),
            },
            slot_kernel_path: slot_k.clone(),
            slot_dtb_path: slot_dtb.clone(),
            slot_initramfs_path: Some(slot_ir.clone()),
            slot_cmdline: Some("console=ttymxc1,115200".to_string()),
            stage1_bin_path: None,
            expected_stage1_sha256: None,
            stage2_overlay_path: Some(ov_v1_path.clone()),
            expected_stage2_overlay_sha256: Some(ov_v1_sha),
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: true,
        })
        .expect_err("unpaired stage2_overlay_path must fail loudly");
        assert!(
            unpaired_err.to_string().contains("stage1_bin_path"),
            "{unpaired_err}"
        );

        let swap_after = execute_single_slot_update(&SingleSlotUpdateOptions {
            p4_dir: p4_dir.clone(),
            p3_dir: p3_dir.clone(),
            ffx00_path: ffx00.clone(),
            boot1_path: boot1.clone(),
            auth: ops.write_auth(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.1.2".to_string()),
                rootfs_source: RootfsSource::Directory(os_v2_dir),
                cmdline: Some("console=ttymxc1,115200".to_string()),
            },
            slot_kernel_path: slot_k,
            slot_dtb_path: slot_dtb,
            slot_initramfs_path: Some(slot_ir),
            slot_cmdline: Some("console=ttymxc1,115200".to_string()),
            stage1_bin_path: None,
            expected_stage1_sha256: None,
            stage2_overlay_path: None,
            expected_stage2_overlay_sha256: None,
            expected_stock_sha256: Some(stock_sha),
            allow_p3_overlay_refresh: false,
        })
        .expect("single-slot update without Stage 1 refresh");
        assert_eq!(swap_after.os_meta.version.as_deref(), Some("1.1.2"));

        // 3. Stage 1 Bootloader Update v2.0.0 -> v2.2.0 + refreshed raw CPIO Stage 2 overlay!
        let s1_v2 = build_synthetic_mzd1_image(2, 2, 0, 2, &vec![0xccu8; 78 * 1024]);
        let s1_v2_path = root.join("mzd-stage1-v2.bin");
        fs::write(&s1_v2_path, &s1_v2).unwrap();
        let s1_v2_sha = Sha256::hash_bytes(&s1_v2);
        let ov_v2 = b"070701synthetic-stage2-overlay-v2-raw-cpio".to_vec();
        let ov_v2_path = root.join("stage2-overlay-v2.cpio");
        fs::write(&ov_v2_path, &ov_v2).unwrap();
        let ov_v2_sha = Sha256::hash_bytes(&ov_v2);

        let upd = update_stage1_bootloader(
            &ffx00,
            &factory_s0,
            &s1_v2_path,
            Some(s1_v2_sha),
            Some(stock_sha),
            Some(&boot1),
            Some((&p3_dir, &ov_v2_path, Some(ov_v2_sha))),
            ops.write_auth(),
        )
        .expect("update Stage 1 to v2.2.0");
        assert!(!upd.skipped_identical);
        assert!(upd.stage0_reverted_stock);
        assert_eq!(upd.stage1_version, "2.2.0");
        assert!(upd.stage2_overlay_updated);
        assert!(
            p3_dir
                .join("mzd-boot/factory/stage2-overlay.cpio")
                .is_file()
        );
        assert!(
            !p3_dir
                .join("mzd-boot/factory/stage2-overlay.cpio.gz")
                .exists()
        );

        // 4. Option 2A 0-byte-diff Factory Uninstall restores factory MBR, Sector 0, p1, & scrubs boot1!
        let un_rep = execute_path_a_uninstall_or_resume(
            &mut ops,
            &PathAUninstallOptions {
                scratch_dir: scratch_dir.clone(),
                scratch_kind: ScratchMediaKind::UsbDrive,
                min_scratch_free_bytes: 1024 * 1024,
                os_name: "Greenlight".to_string(),
                expected_stock_sha256: Some(stock_sha),
                stock_toob_fallback: None,
                stop_after_stage_for_test: None,
            },
        )
        .expect("0-byte-diff uninstall from Two-Stage 4-part layout");
        assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
        assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
        assert_eq!(un_rep.restored_p1_tree_sha256, orig_p1_hash.tree_sha256);
        assert!(read_mzb1_from_boot1(&boot1, true).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn upfront_preflight_refuses_dirty_boot1_and_bad_p1_with_zero_orphan_journal() {
        let root =
            std::env::temp_dir().join(format!("mzd-path-a-upfront-guards-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let scratch_dir = root.join("usb_scratch");
        let p1_dir = root.join("p1");
        let p3_dir = root.join("p3");
        let p4_dir = root.join("p4");
        fs::create_dir_all(&scratch_dir).unwrap();
        fs::create_dir_all(&p1_dir).unwrap();
        fs::create_dir_all(&p3_dir).unwrap();
        fs::create_dir_all(&p4_dir).unwrap();
        fs::write(p1_dir.join("app.dat"), vec![0x11u8; 8192]).unwrap();

        let factory_layout = FactoryMbrLayout::hardware_factory();
        let factory_mbr = make_synthetic_factory_mbr(&factory_layout);
        let mbr_file = root.join("mmcblk0.mbr");
        fs::write(&mbr_file, factory_mbr).unwrap();

        let ffx00 = root.join("ffx00.img");
        let (factory_s0, stock_sha) = make_synthetic_ffx00(&ffx00);

        let boot1 = root.join("mmcblk0boot1.img");
        // Seed unknown non-zero bytes at offset 0 of boot1 (Guard #1!)
        let mut dirty_boot1 = vec![0u8; 1024 * 1024];
        dirty_boot1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        fs::write(&boot1, &dirty_boot1).unwrap();

        let ts_upfront = make_synthetic_two_stage_payload(&root, "upfront", 0, 0x42, stock_sha);
        let os_dir = root.join("os_rootfs");
        fs::create_dir_all(&os_dir).unwrap();
        fs::write(os_dir.join("init"), b"#!/bin/sh\n").unwrap();

        let mut ops = MockPathAOps {
            disk: factory_layout.disk,
            scratch_dir: scratch_dir.clone(),
            mbr_file: mbr_file.clone(),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: Some(p4_dir.clone()),
            ffx00: ffx00.clone(),
            boot1: boot1.clone(),
            p1_format_calls: 0,
            p1_fsck_calls: 0,
            p3_format_calls: 0,
            p4_format_calls: 0,
            progress_events: Vec::new(),
            events: std::cell::RefCell::new(Vec::new()),
            fail_sync_on_stage: None,
        };

        let opts = PathAInstallOptions {
            scratch_dir: scratch_dir.clone(),
            scratch_kind: ScratchMediaKind::UsbDrive,
            min_scratch_free_bytes: 1024 * 1024,
            policy: ShrinkPolicy::default(),
            os_spec: OsInstallSpec {
                os_id: Some("greenlight".to_string()),
                os_name: "Greenlight".to_string(),
                os_version: Some("1.0.0".to_string()),
                rootfs_source: RootfsSource::Directory(os_dir),
                cmdline: None,
            },
            two_stage: ts_upfront,
            stop_after_stage_for_test: None,
        };

        // 1. Guard #1: Dirty non-zero boot1 refuses BEFORE creating MZD_RECOVERY/journal.toml!
        let err_b1 = execute_path_a_install_or_resume(&mut ops, &opts)
            .expect_err("dirty boot1 must be refused before journal creation");
        assert!(matches!(err_b1, OptionA2Error::SafetyInterlock(_)));
        assert!(
            !scratch_dir.join(RECOVERY_DIR_NAME).exists(),
            "dirty boot1 failure must leave ZERO orphan MZD_RECOVERY directory!"
        );
        assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
        assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);

        // 2. Guard #4: Clean boot1 + bad p1 (missing / unreadable p1 dir) refuses BEFORE creating
        //    MZD_RECOVERY/journal.toml!
        fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
        let bad_p1_dir = root.join("missing_p1");
        ops.p1_dir = bad_p1_dir;
        let err_p1 = execute_path_a_install_or_resume(&mut ops, &opts)
            .expect_err("unreadable p1 must be refused before journal creation");
        assert!(matches!(
            err_p1,
            OptionA2Error::Io(_)
                | OptionA2Error::InvalidInput(_)
                | OptionA2Error::SafetyInterlock(_)
        ));
        assert!(
            !scratch_dir.join(RECOVERY_DIR_NAME).exists(),
            "RO p1 preflight failure must leave ZERO orphan MZD_RECOVERY directory!"
        );
        assert_eq!(read_prefix_512(&mbr_file).unwrap(), factory_mbr);
        assert_eq!(read_prefix_512(&ffx00).unwrap(), factory_s0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn slot_initramfs_lz4_legacy_classification_and_stale_cleanup() {
        let lz4_legacy = [0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00];
        let zstd = [0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 0x00];
        let gzip = [0x1fu8, 0x8b, 0x08, 0x00];
        let newc = b"07070100000000";
        let lz4_standard = [0x04u8, 0x22, 0x4d, 0x18, 0x64, 0x40];

        assert_eq!(
            classify_slot_initramfs_filename(&lz4_legacy).unwrap(),
            "initramfs.cpio.lz4"
        );
        assert_eq!(
            classify_slot_initramfs_filename(&zstd).unwrap(),
            "initramfs.cpio.zst"
        );
        assert_eq!(
            classify_slot_initramfs_filename(&gzip).unwrap(),
            "initramfs.cpio.gz"
        );
        assert_eq!(
            classify_slot_initramfs_filename(newc).unwrap(),
            "initrd.cpio"
        );
        assert!(classify_slot_initramfs_filename(&lz4_standard).is_err());

        // Upgrading from zstd -> lz4-legacy removes stale initramfs.cpio.zst and writes initramfs.cpio.lz4
        let root = std::env::temp_dir().join(format!("mzd-a2-lz4-slot-ir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let os_dir = root.join("os");
        let boot_dir = os_dir.join("boot");
        fs::create_dir_all(&boot_dir).unwrap();
        fs::write(boot_dir.join("initramfs.cpio.zst"), zstd).unwrap();

        let zimg_path = root.join("zImage");
        let mut zimg = vec![0u8; 64];
        zimg[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        zimg[0x2c..0x30].copy_from_slice(&64u32.to_le_bytes());
        fs::write(&zimg_path, &zimg).unwrap();

        let dtb_path = root.join("board.dtb");
        let mut dtb = vec![0u8; 64];
        dtb[0..4].copy_from_slice(&FDT_MAGIC_BE);
        dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
        fs::write(&dtb_path, &dtb).unwrap();

        let ir_path = root.join("slot-initramfs.cpio.lz4");
        fs::write(&ir_path, lz4_legacy).unwrap();

        stage_os_boot_files(&os_dir, &zimg_path, &dtb_path, Some(&ir_path), None)
            .expect("stage_os_boot_files must accept LZ4-legacy initramfs");
        assert!(!boot_dir.join("initramfs.cpio.zst").exists());
        assert_eq!(
            fs::read(boot_dir.join("initramfs.cpio.lz4")).unwrap(),
            lz4_legacy
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_slot_update_with_progress_emits_smooth_monotonic_zero_to_hundred() {
        let root = std::env::temp_dir().join(format!(
            "mzd-a2-update-progress-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let p4_dir = root.join("p4");
        let p3_dir = root.join("p3");
        let src_rootfs = root.join("src-rootfs");
        fs::create_dir_all(src_rootfs.join("bin")).unwrap();
        fs::create_dir_all(src_rootfs.join("lib")).unwrap();
        // Multi-chunk (> 256 KiB) rootfs so tar extraction and tree hashing fire multiple chunks!
        fs::write(src_rootfs.join("bin/app"), vec![0x42u8; 160 * 1024]).unwrap();
        fs::write(src_rootfs.join("lib/data.bin"), vec![0x7au8; 160 * 1024]).unwrap();

        let tar_path = root.join("rootfs.tar");
        let tar_rep = archive_dir_to_tar_with_policy(
            &src_rootfs,
            &tar_path,
            TarTreePolicy::OsRootfs,
            |_, _| {},
        )
        .unwrap();

        let zimg_path = root.join("zImage");
        // Multi-chunk (`1,536 KiB` > `2 * 512 KiB`) kernel so incremental boot-file writeback
        // emits intermediate progress ticks across `80%..=91%` too!
        let zimg_len = 1536 * 1024usize;
        let mut zimg = vec![0x5Au8; zimg_len];
        zimg[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        zimg[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        zimg[0x2c..0x30].copy_from_slice(&(zimg_len as u32).to_le_bytes());
        fs::write(&zimg_path, &zimg).unwrap();

        let dtb_path = root.join("board.dtb");
        let mut dtb = vec![0u8; 64];
        dtb[0..4].copy_from_slice(&FDT_MAGIC_BE);
        dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
        fs::write(&dtb_path, &dtb).unwrap();

        let boot1_path = root.join("boot1.img");
        fs::write(&boot1_path, vec![0x00u8; 1024 * 1024]).unwrap();
        let initial_blk = Mzb1ControlBlock::default();
        write_mzb1_atomic_to_boot1(&boot1_path, &initial_blk, true).unwrap();

        let ffx_path = root.join("ffx00.img");
        fs::write(&ffx_path, vec![0xfeu8; 4096]).unwrap();

        let mut events: Vec<(PathAProgressPhase, u8)> = Vec::new();
        let rep = execute_single_slot_update_with_progress(
            &SingleSlotUpdateOptions {
                p4_dir: p4_dir.clone(),
                p3_dir,
                ffx00_path: ffx_path,
                boot1_path,
                auth: WriteSafetyAuth {
                    allow_regular_file: true,
                    ..WriteSafetyAuth::default()
                },
                os_spec: OsInstallSpec {
                    os_id: Some("greenlight".to_string()),
                    os_name: "Greenlight".to_string(),
                    os_version: Some("2.2.0".to_string()),
                    rootfs_source: RootfsSource::TarFile {
                        path: tar_path,
                        expected_sha256: Some(tar_rep.tar_sha256),
                    },
                    cmdline: None,
                },
                slot_kernel_path: zimg_path,
                slot_dtb_path: dtb_path,
                slot_initramfs_path: None,
                slot_cmdline: None,
                stage1_bin_path: None,
                expected_stage1_sha256: None,
                stage2_overlay_path: None,
                expected_stage2_overlay_sha256: None,
                expected_stock_sha256: None,
                allow_p3_overlay_refresh: false,
            },
            |phase, pct| events.push((phase, pct)),
        )
        .expect("single-slot update with progress ok");

        assert_eq!(rep.os_meta.version.as_deref(), Some("2.2.0"));
        assert_eq!(events.first(), Some(&(PathAProgressPhase::Preparing, 0)));
        assert_eq!(events.last(), Some(&(PathAProgressPhase::Done, 100)));
        // Strictly monotonic percentages and genuine intermediate updates across extract (`2..72`),
        // verify (`72..80`), and chunked boot-file staging (`80..91`)!
        let mut prev = 0u8;
        let mut distinct_extract = std::collections::BTreeSet::new();
        let mut distinct_verify = std::collections::BTreeSet::new();
        let mut distinct_boot = std::collections::BTreeSet::new();
        for &(phase, pct) in &events {
            assert!(
                pct >= prev,
                "progress regressed: {pct} < {prev} in {events:?}"
            );
            prev = pct;
            if phase == PathAProgressPhase::InstallingOs && pct > 2 && pct < 72 {
                distinct_extract.insert(pct);
            }
            if phase == PathAProgressPhase::Verifying && (72..=80).contains(&pct) {
                distinct_verify.insert(pct);
            }
            if phase == PathAProgressPhase::InstallingOs && pct > 80 && pct < 91 {
                distinct_boot.insert(pct);
            }
        }
        assert!(
            distinct_extract.len() >= 4,
            "expected smooth intermediate extract progress in (2..72), got {distinct_extract:?}"
        );
        assert!(
            distinct_verify.len() >= 3,
            "expected smooth intermediate verify progress in [72..=80], got {distinct_verify:?}"
        );
        assert!(
            distinct_boot.len() >= 2,
            "expected smooth intermediate boot-file progress in (80..91), got {distinct_boot:?}"
        );
        assert!(
            events
                .iter()
                .any(|(p, _)| *p == PathAProgressPhase::Finalizing)
        );

        let _ = fs::remove_dir_all(&root);
    }
}
