// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Stock-`3.0.35` Stage 2 interactive `mzd-boot` menu runner (`#37` + `#38` Single-Slot `MZB1 v2`).
//!
//! Drives the complete interactive [`mzd_boot_menu::state::MenuState`] state machine directly on
//! Stock `3.0.35` `/dev/fb0` (`mzd_boot_menu::fbdev::Fb0Display` + `render`) in **ONE continuous
//! zero-flicker `/dev/fb0` session** (no DRM-to-fb0 handover, no Linux 7 hop!):
//! - `ConfirmInstall` -> `0%..100%` Path A Install -> `Install Complete`
//! - `MainMenu` (`Boot <OS>`, `Boot Mazda Connect`, `★` Default toggle via [`BootControlStore`],
//!   live USB single-slot atomic `Update <OS>`, `Try <OS>` via `oc_kexec_jump.ko`, `Restore Factory`
//!   restoring `/dev/ffx00` Sector 0 FIRST per INV-05 -> expanding `relfs` `p1` -> removing
//!   `p3`/`p4` -> `Restore Complete`)
//! - `Recovery` & calm `Error` screens!
//!
//! [`BootControlStore`] abstracts single-slot `MZB1 v2` (`mmcblk0boot1` sectors `1`/`5`) +
//! immutable `p4:/mzd-boot/os/meta.toml` metadata for both live Stock `3.0.35` execution and
//! deterministic offline tests.

use crate::fb_progress::FbProgressKind;
use crate::path_a::PathAProgressPhase;
use mzd_boot_layout::classifier::{
    Boot1ProbeState, CmuStorageSnapshot, CmuStorageState, classify_cmu_storage,
};
use mzd_boot_layout::mzb1::{
    MZB1_RC_OS_LOAD_ERR, MZB1_RC_STRIKE_EXHAUSTED, Mzb1Arbitration, Mzb1ControlBlock,
    Mzb1NextAction,
};
use mzd_boot_layout::mzb1_io::{
    has_legacy_v1_mzb1_on_boot1, read_legacy_v1_mzb1_from_boot1, read_mzb1_from_boot1,
    update_mzb1_atomic_on_boot1, write_mzb1_atomic_to_boot1,
};
use mzd_boot_layout::os_meta::{DefaultOs, OS_META_REL_PATH, OsMeta, load_os_meta};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, load_recovery_journal,
};
use mzd_boot_menu::state::{
    CompleteKind, DEFAULT_COMPLETE_AUTO_RESTART_S, DEFAULT_RECOVERY_COUNTDOWN_S, DefaultOsChoice,
    ErrorScreenKind, InitialScreen, MenuAction, MenuState, Screen, UsbBundleInfo,
};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Relative path of the one-shot Stage 2 boot intent file inside the OS data partition (`p4` or
/// legacy `p3`). Consumed and unlinked immediately before dispatch so power cuts never boot-loop.
pub const NEXT_ACTION_REL_PATH: &str = "mzd-boot/next-action";
const MAX_NEXT_ACTION_BYTES: u64 = 64;

/// Initial screen selector for Pure-Stock-`3.0.35` Stage 2 `mzd-boot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage2InitialScreen {
    #[default]
    Menu,
    ConfirmInstall,
    ConfirmRestore,
    Recovery,
}

impl Stage2InitialScreen {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            "recovery" => Some(Self::Recovery),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Menu => "menu",
            Self::ConfirmInstall => "confirm-install",
            Self::ConfirmRestore => "confirm-restore",
            Self::Recovery => "recovery",
        }
    }

    pub const fn to_menu_initial_screen(self) -> InitialScreen {
        match self {
            Self::Menu | Self::Recovery => InitialScreen::Menu,
            Self::ConfirmInstall => InitialScreen::ConfirmInstall,
            Self::ConfirmRestore => InitialScreen::ConfirmRestore,
        }
    }
}

/// One-shot boot intent persisted by a running OS before rebooting into Stage 2 `mzd-boot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage2BootIntent {
    BootStock,
    Menu,
    ConfirmInstall,
    ConfirmRestore,
}

impl Stage2BootIntent {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "boot-stock" => Some(Self::BootStock),
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            _ => None,
        }
    }
}

/// Convert between `mzd-boot-layout`'s [`DefaultOs`] and `mzd-boot-menu`'s [`DefaultOsChoice`].
pub const fn default_os_to_choice(d: DefaultOs) -> DefaultOsChoice {
    match d {
        DefaultOs::Custom => DefaultOsChoice::Custom,
        DefaultOs::Stock => DefaultOsChoice::Stock,
    }
}

/// Convert between `mzd-boot-menu`'s [`DefaultOsChoice`] and `mzd-boot-layout`'s [`DefaultOs`].
pub const fn choice_to_default_os(c: DefaultOsChoice) -> DefaultOs {
    match c {
        DefaultOsChoice::Custom => DefaultOs::Custom,
        DefaultOsChoice::Stock => DefaultOs::Stock,
    }
}

/// Parse exact `mzd_boot.stage1_rc=<N>` token from `/proc/cmdline`.
pub fn parse_stage1_cmdline_rc(cmdline: &str) -> Option<u32> {
    cmdline
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("mzd_boot.stage1_rc="))
        .and_then(|val| val.parse::<u32>().ok())
}

/// Return `true` when Stage 1 passed `mzd_boot.stage1_rc=2` (`MZB1_RC_STRIKE_EXHAUSTED`) or
/// `mzd_boot.stage1_rc=3` (`MZB1_RC_OS_LOAD_ERR`).
pub fn cmdline_indicates_stage1_recovery(cmdline: &str) -> bool {
    matches!(
        parse_stage1_cmdline_rc(cmdline),
        Some(MZB1_RC_STRIKE_EXHAUSTED | MZB1_RC_OS_LOAD_ERR)
    )
}

/// Snapshot of single-slot OS metadata (`p4:/mzd-boot/os/meta.toml`) paired with live Stage 1
/// boot-control policy from `MZB1 v2` (`/dev/mmcblk0boot1` sectors `1` & `5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage2BootSnapshot {
    pub os_meta: Option<OsMeta>,
    pub default_os: DefaultOs,
    pub trial_pending: bool,
    pub boot_attempts: u8,
    pub max_attempts: u8,
    pub mzd_boot_sha256: Option<String>,
    /// True when `/dev/mmcblk0boot1` holds a valid retired legacy `MZB1 v1` block (`schema_ver=1`)
    /// awaiting a seamless single-slot `v1 -> v2` in-place upgrade in Stage 2.
    pub has_legacy_v1_mzb1: bool,
}

impl Stage2BootSnapshot {
    /// True when this vehicle already has a Two-Stage installation (either current single-slot
    /// `os/meta.toml` or a legacy `MZB1 v1` installation ready for in-place `v1 -> v2` upgrade).
    pub const fn is_installed_two_stage(&self) -> bool {
        self.os_meta.is_some() || self.has_legacy_v1_mzb1
    }

    /// True when a 3-strike trial exhausted `max_attempts` and should open Recovery.
    pub const fn is_boot_loop_exhausted(&self) -> bool {
        self.os_meta.is_some()
            && self.trial_pending
            && self.max_attempts > 0
            && self.boot_attempts >= self.max_attempts
    }
}

/// Abstract boot-control persistence store for Stage 2 `mzd-boot`.
///
/// Implemented by [`Mzb1BootControlStore`] (`mmcblk0boot1` atomic alternating `MZB1 v2` sectors
/// `1`/`5` paired with immutable `p4:/mzd-boot/os/meta.toml` metadata).
pub trait BootControlStore {
    /// Load the current [`Stage2BootSnapshot`] (`Ok(None)` on a Bone-Stock car with neither
    /// `os/meta.toml` nor `MZB1` on `boot1`).
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String>;

    /// Persist a `★` Favorites power-on default toggle (`Custom` vs `Stock`) atomically.
    /// Must fail loudly (`Err`) if persistence cannot be durably committed so the UI reverts the
    /// star and shows `"Could not save default."`.
    fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String>;

    /// Atomically read & remove any one-shot `next-action` boot intent before acting on it.
    fn consume_next_action(&mut self) -> Option<Stage2BootIntent>;

    /// Optional live installed Stage 1 `MZD1` version string (e.g. `"2.0.0"`) read from `/dev/ffx00`.
    fn installed_mzd_boot_version(&self) -> Option<String> {
        None
    }

    /// Return `true` when a valid Stage 1 `MZB1 v2` control block is present in `mmcblk0boot1`.
    fn has_valid_mzb1(&self) -> bool {
        false
    }

    /// Return `true` when either valid `MZB1 v2` OR a valid legacy `MZB1 v1` block (upgradeable
    /// in-place to `v2`) is present in `mmcblk0boot1`.
    fn has_valid_or_legacy_v1_mzb1(&self) -> bool {
        self.has_valid_mzb1()
    }

    /// Arm Stage 1 `MZB1 v2` to cold-boot the installed single-slot OS once (clearing
    /// `boot_attempts = 0` while preserving `trial_pending` so Recovery `Retry <OS>` keeps full
    /// 3-strike protection). Returns `Ok(true)` if `MZB1 v2` was updated, `Ok(false)` when absent.
    fn prepare_stage1_boot_custom(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    /// Arm Stage 1 `MZB1 v2` to cold-boot factory Stock Mazda Connect once (`Mzb1NextAction::BootStock`).
    /// Returns `Ok(true)` if `MZB1 v2` was updated, `Ok(false)` when absent.
    fn prepare_stage1_boot_stock(&mut self) -> Result<bool, String> {
        Ok(false)
    }
}

/// Atomic `#38` Stage 1 `MZB1 v2` (`mmcblk0boot1` sectors `1` & `5`) + immutable
/// `p4:/mzd-boot/os/meta.toml` implementation of [`BootControlStore`].
#[derive(Debug, Clone)]
pub struct Mzb1BootControlStore {
    data_root: PathBuf,
    boot1_path: Option<PathBuf>,
    ffx00_path: Option<PathBuf>,
    allow_regular_boot1: bool,
    sync_on_write: bool,
}

impl Mzb1BootControlStore {
    pub fn new(
        data_root: impl Into<PathBuf>,
        boot1_path: Option<PathBuf>,
        ffx00_path: Option<PathBuf>,
        allow_regular_boot1: bool,
        sync_on_write: bool,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            boot1_path,
            ffx00_path,
            allow_regular_boot1,
            sync_on_write,
        }
    }

    pub fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn os_meta_path(&self) -> PathBuf {
        self.data_root.join(OS_META_REL_PATH)
    }

    pub fn next_action_path(&self) -> PathBuf {
        self.data_root.join(NEXT_ACTION_REL_PATH)
    }

    pub fn boot1_path(&self) -> Option<&Path> {
        self.boot1_path.as_deref()
    }

    fn load_os_meta_opt(&self) -> Result<Option<OsMeta>, String> {
        let p = self.os_meta_path();
        match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("lstat {}: {e}", p.display())),
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(format!("refusing non-regular os meta file {}", p.display()));
                }
                load_os_meta(&p)
                    .map(Some)
                    .map_err(|e| format!("load {}: {e}", p.display()))
            }
        }
    }

    fn consume_next_action_file(&self) -> Option<Stage2BootIntent> {
        let p = self.next_action_path();
        let meta = fs::symlink_metadata(&p).ok()?;
        let parsed = if !meta.file_type().is_symlink()
            && meta.file_type().is_file()
            && meta.len() <= MAX_NEXT_ACTION_BYTES
        {
            fs::read_to_string(&p)
                .ok()
                .and_then(|raw| Stage2BootIntent::parse(&raw))
        } else {
            None
        };
        // Unlink unconditionally BEFORE acting so a power cut can never boot-loop!
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "STAGE2_NEXT_ACTION_UNLINK_WARN: failed to remove {}: {e}",
                p.display()
            );
        }
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        parsed
    }

    pub fn read_mzb1(&self) -> Result<Option<Mzb1Arbitration>, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(None);
        };
        if !boot1.exists() {
            return Ok(None);
        }
        read_mzb1_from_boot1(boot1, self.allow_regular_boot1).map_err(|e| e.to_string())
    }

    pub fn read_legacy_v1_mzb1(&self) -> Result<Option<Mzb1ControlBlock>, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(None);
        };
        if !boot1.exists() {
            return Ok(None);
        }
        read_legacy_v1_mzb1_from_boot1(boot1, self.allow_regular_boot1)
    }

    pub fn write_mzb1_block(
        &mut self,
        block: &Mzb1ControlBlock,
    ) -> Result<Mzb1Arbitration, String> {
        let boot1 = self
            .boot1_path
            .as_deref()
            .ok_or_else(|| "boot1 path not configured for MZB1 write".to_string())?;
        let out = write_mzb1_atomic_to_boot1(boot1, block, self.allow_regular_boot1)?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(out)
    }

    pub fn set_mzb1_next_action(&mut self, action: Mzb1NextAction) -> Result<bool, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(false);
        };
        if self.read_mzb1()?.is_none() {
            return Ok(false);
        }
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            next.next_action = action;
            next.last_stage1_rc = 0;
            Ok(next)
        })?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(true)
    }

    pub fn inspect_installed_stage1(&self) -> Option<crate::InstalledStage1Info> {
        let ffx00 = self.ffx00_path.as_deref()?;
        crate::inspect_installed_stage1_mzd1(ffx00).ok().flatten()
    }
}

impl BootControlStore for Mzb1BootControlStore {
    fn load(&self) -> Result<Option<Stage2BootSnapshot>, String> {
        let os_meta = self.load_os_meta_opt()?;
        let mzb_v2 = match self.read_mzb1() {
            Ok(opt) => opt,
            Err(e) => {
                eprintln!("STAGE2_MZB1_READ_WARN: {e}");
                None
            }
        };
        let legacy_v1 = if mzb_v2.is_none() {
            match self.read_legacy_v1_mzb1() {
                Ok(opt) => opt,
                Err(e) => {
                    eprintln!("STAGE2_MZB1_V1_READ_WARN: {e}");
                    None
                }
            }
        } else {
            None
        };
        if os_meta.is_none() && mzb_v2.is_none() && legacy_v1.is_none() {
            return Ok(None);
        }
        let mzd_boot_sha256 = self
            .inspect_installed_stage1()
            .map(|info| info.sha256.to_string());
        if let Some(arb) = mzb_v2 {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: arb.block.default_os,
                trial_pending: arb.block.trial_pending,
                boot_attempts: arb.block.boot_attempts,
                max_attempts: arb.block.max_attempts.max(1),
                mzd_boot_sha256,
                has_legacy_v1_mzb1: false,
            }))
        } else if let Some(v1_blk) = legacy_v1 {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: v1_blk.default_os,
                trial_pending: false,
                boot_attempts: 0,
                max_attempts: v1_blk.max_attempts.max(1),
                mzd_boot_sha256,
                has_legacy_v1_mzb1: true,
            }))
        } else {
            Ok(Some(Stage2BootSnapshot {
                os_meta,
                default_os: DefaultOs::Custom,
                trial_pending: false,
                boot_attempts: 0,
                max_attempts: mzd_boot_layout::mzb1::MZB1_DEFAULT_MAX_ATTEMPTS,
                mzd_boot_sha256,
                has_legacy_v1_mzb1: false,
            }))
        }
    }

    fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String> {
        if self.read_mzb1()?.is_none() {
            return Err("no valid MZB1 v2 control block to persist default_os".to_string());
        }
        let boot1 = self
            .boot1_path
            .as_deref()
            .ok_or_else(|| "boot1 path missing for MZB1 default_os update".to_string())?;
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            next.default_os = choice_to_default_os(choice);
            Ok(next)
        })
        .map_err(|e| format!("persist MZB1 default_os: {e}"))?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(())
    }

    fn consume_next_action(&mut self) -> Option<Stage2BootIntent> {
        let file_intent = self.consume_next_action_file();
        let mut mzb_intent = None;
        if let Ok(Some(arb)) = self.read_mzb1() {
            match arb.block.next_action {
                Mzb1NextAction::BootStock => {
                    mzb_intent = Some(Stage2BootIntent::BootStock);
                    if let Err(e) = self.set_mzb1_next_action(Mzb1NextAction::None) {
                        eprintln!("STAGE2_MZB1_CLEAR_ACTION_WARN: {e}");
                    }
                }
                Mzb1NextAction::BootMenu => {
                    mzb_intent = Some(Stage2BootIntent::Menu);
                    if let Err(e) = self.set_mzb1_next_action(Mzb1NextAction::None) {
                        eprintln!("STAGE2_MZB1_CLEAR_ACTION_WARN: {e}");
                    }
                }
                Mzb1NextAction::None
                | Mzb1NextAction::BootCustomOnce
                | Mzb1NextAction::InstallComplete => {}
            }
        }
        match file_intent {
            Some(Stage2BootIntent::ConfirmInstall | Stage2BootIntent::ConfirmRestore) => {
                file_intent
            }
            _ => mzb_intent.or(file_intent),
        }
    }

    fn installed_mzd_boot_version(&self) -> Option<String> {
        self.inspect_installed_stage1()
            .map(|info| info.header.semver_string())
    }

    fn has_valid_mzb1(&self) -> bool {
        matches!(self.read_mzb1(), Ok(Some(_)))
    }

    fn has_valid_or_legacy_v1_mzb1(&self) -> bool {
        matches!(self.read_mzb1(), Ok(Some(_))) || matches!(self.read_legacy_v1_mzb1(), Ok(Some(_)))
    }

    fn prepare_stage1_boot_custom(&mut self) -> Result<bool, String> {
        let Some(ref boot1) = self.boot1_path else {
            return Ok(false);
        };
        if self.read_mzb1()?.is_none() {
            return Ok(false);
        }
        update_mzb1_atomic_on_boot1(boot1, self.allow_regular_boot1, |cur| {
            let mut next = cur.clone();
            // Preserve `trial_pending` so retrying an unsettled OS from Recovery keeps full
            // 3-strike rollback protection, while resetting `boot_attempts = 0` for a fresh retry!
            next.boot_attempts = 0;
            next.next_action = Mzb1NextAction::BootCustomOnce;
            next.last_stage1_rc = 0;
            Ok(next)
        })
        .map_err(|e| format!("arm MZB1 BootCustomOnce: {e}"))?;
        if self.sync_on_write {
            mzd_boot_menu::hw_linux::sync_filesystems();
        }
        Ok(true)
    }

    fn prepare_stage1_boot_stock(&mut self) -> Result<bool, String> {
        self.set_mzb1_next_action(Mzb1NextAction::BootStock)
    }
}

/// Configuration for a Pure-Stock-`3.0.35` Stage 2 interactive menu session.
#[derive(Debug, Clone)]
pub struct Stage2SessionConfig {
    pub version: String,
    pub initial_screen: Stage2InitialScreen,
    pub bench_stdin: bool,
    pub usb_settle_ms: u64,
    pub allow_install: bool,
    pub allow_uninstall: bool,
    pub cancel_exits_to_stock: bool,
    pub stock_toob_fallback_dst: Option<PathBuf>,
    pub recovery_countdown_s: u8,
}

impl Default for Stage2SessionConfig {
    fn default() -> Self {
        Self {
            version: concat!("v", env!("CARGO_PKG_VERSION")).to_string(),
            initial_screen: Stage2InitialScreen::Menu,
            bench_stdin: false,
            usb_settle_ms: mzd_boot_menu::hw_linux::DEFAULT_USB_SETTLE_MS,
            allow_install: true,
            allow_uninstall: true,
            cancel_exits_to_stock: false,
            stock_toob_fallback_dst: Some(PathBuf::from("/run/mzd-boot/ffx00-stock.bin")),
            recovery_countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
        }
    }
}

/// Output of one interactive menu step returned to the Stage 2 orchestrator.
#[derive(Debug, Clone)]
pub struct Stage2MenuRunResult {
    pub action: MenuAction,
    pub usb_dev: Option<PathBuf>,
    pub scratch_dev: Option<PathBuf>,
    pub recovered_stock_toob: Option<PathBuf>,
    /// Most recent calibrated Renesas VIP ATOD battery voltage reading in millivolts (`None` if
    /// no ATOD response has been observed yet).
    pub last_battery_mv: Option<u16>,
}

/// Validate the latest calibrated Renesas VIP ATOD battery voltage against the single-source
/// [`mzd_boot_layout::MIN_SAFE_BATTERY_MV`] (`11,000 mV`) safety floor before any mutating
/// internal flash write.
///
/// Returns `Ok(())` when `battery_mv` is `>= 11,000 mV` or `None` (no ATOD sample yet); returns
/// `Err(mv)` when a calibrated reading is strictly below `11,000 mV`.
pub const fn check_stage2_battery_mv(battery_mv: Option<u16>) -> Result<(), u16> {
    match battery_mv {
        Some(mv) if mv < mzd_boot_layout::MIN_SAFE_BATTERY_MV => Err(mv),
        _ => Ok(()),
    }
}

fn read_prefix_512_nofollow(path: &Path) -> Option<[u8; 512]> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .ok()?;
    let mut buf = [0u8; 512];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Strictly read-only probe of `/dev/mmcblk0boot1` (or an offline regular-file fixture) into
/// [`Boot1ProbeState`] for upfront Guard #3 classification.
pub fn probe_boot1_state(boot1_path: Option<&Path>, allow_regular_file: bool) -> Boot1ProbeState {
    let Some(path) = boot1_path else {
        return Boot1ProbeState::Unavailable;
    };
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return Boot1ProbeState::Unavailable,
    };

    // Heap-allocated 64 KiB buffer to stay safely within Stock 3.0.35's 128 KiB stack limit.
    let mut buf = vec![0u8; 65_536];
    let mut total: u64 = 0;
    let mut all_zero = true;
    let mut all_ff = true;
    let mut first4 = [0u8; 4];
    let mut have_first4 = 0usize;

    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Boot1ProbeState::Unavailable,
        };
        if have_first4 < 4 {
            let take = (4 - have_first4).min(n);
            first4[have_first4..have_first4 + take].copy_from_slice(&buf[..take]);
            have_first4 += take;
        }
        if all_zero && buf[..n].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..n].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        total = total.saturating_add(n as u64);
        if total > crate::preflight::MAX_BOOT1_BYTES {
            return Boot1ProbeState::Unavailable;
        }
    }

    if total < crate::preflight::MIN_BOOT1_BYTES {
        return Boot1ProbeState::TooSmall { bytes: total };
    }
    if all_zero || all_ff {
        return Boot1ProbeState::Blank;
    }
    if read_mzb1_from_boot1(path, allow_regular_file)
        .ok()
        .flatten()
        .is_some()
    {
        return Boot1ProbeState::HasMzb1;
    }
    if has_legacy_v1_mzb1_on_boot1(path, allow_regular_file).unwrap_or(false) {
        return Boot1ProbeState::HasLegacyMzb1V1;
    }
    if crate::mzf1::read_mzf1_anchor(path).ok().flatten().is_some() {
        return Boot1ProbeState::HasLegacyGreenlight;
    }
    if crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS
        .iter()
        .any(|m| m.as_slice() == first4.as_slice())
    {
        return Boot1ProbeState::HasLegacyGreenlight;
    }
    Boot1ProbeState::UnknownNonZero { first4 }
}

/// Strictly read-only file-level storage probe feeding [`classify_cmu_storage`].
pub fn probe_cmu_storage_from_paths(
    emmc_path: &Path,
    emmc_total_sectors: u64,
    boot1_path: Option<&Path>,
    ffx00_path: &Path,
    allow_regular_file: bool,
    has_incomplete_recovery_journal: bool,
) -> CmuStorageState {
    let emmc_mbr = read_prefix_512_nofollow(emmc_path);
    let boot1 = probe_boot1_state(boot1_path, allow_regular_file);
    let ffx00_sector0 = read_prefix_512_nofollow(ffx00_path);
    let ffx00_total_sectors = crate::probe_block_device_size_bytes_ro(ffx00_path)
        .ok()
        .and_then(|bytes| (bytes % 512 == 0).then_some(bytes / 512))
        .and_then(|secs| u32::try_from(secs).ok());
    classify_cmu_storage(&CmuStorageSnapshot {
        emmc_total_sectors,
        emmc_mbr,
        boot1,
        ffx00_total_sectors,
        ffx00_sector0,
        has_incomplete_recovery_journal,
    })
}

/// Result of executing a mutating Stage 2 operation (First-Time Install, Single-Slot Update, Restore Factory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2ActionOutcome {
    Succeeded {
        watched_dev: Option<PathBuf>,
    },
    Failed {
        err: String,
        recovery_in_progress: bool,
    },
}

/// Terminal exit reason of [`run_stage2_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2ExitReason {
    BootedInstalled,
    BootedStock,
    TriedUsb { os_name: String },
    RestartRequested,
    UnsupportedStorageRefused { code: &'static str },
    Preempted,
    Dismissed,
}

/// Hardware / execution backend for [`run_stage2_session`], enabling 100% deterministic
/// cross-platform tests of every Stage 2 screen transition and live Stock `3.0.35` `/dev/fb0`
/// execution with zero duplicated state-machine logic.
pub trait Stage2HardwareOps {
    /// Strictly read-only upfront classification of Mazda CMU internal storage (`Guard #3`).
    fn classify_storage(&mut self) -> CmuStorageState;

    fn run_menu_step(
        &mut self,
        state: &mut MenuState,
        initial_screen: InitialScreen,
        skip_initial_screen_override: bool,
        watch_removed_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Result<Stage2MenuRunResult, String>;

    fn execute_first_time_install(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        scratch_dev: Option<&Path>,
        recovered_stock_toob: Option<&Path>,
    ) -> Stage2ActionOutcome;

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome;

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        scratch_dev: Option<&Path>,
    ) -> Stage2ActionOutcome;

    fn boot_installed_os(
        &mut self,
        meta: &OsMeta,
        store: &mut dyn BootControlStore,
    ) -> Result<(), String>;

    fn boot_stock_mazda_connect(&mut self, store: &mut dyn BootControlStore) -> Result<(), String>;

    fn try_usb_bundle(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
    ) -> Result<(), String>;

    fn is_media_removed(&self, dev: &Path) -> bool;

    fn reboot_system(&mut self) -> Result<(), String>;
}

/// Construct the initial [`MenuState`] from persisted [`BootControlStore`] metadata and session
/// configuration (entering Recovery automatically when `trial_pending && boot_attempts >= max_attempts`).
pub fn build_initial_menu_state(
    store: &dyn BootControlStore,
    cfg: &Stage2SessionConfig,
) -> MenuState {
    let loaded = match store.load() {
        Ok(opt) => opt,
        Err(e) => {
            eprintln!("STAGE2_OS_META_LOAD_WARN: {e}");
            None
        }
    };

    let (installed_meta, is_installed_two_stage, default_os, mzd_boot_sha, failed_boot_loop) =
        match loaded {
            Some(ref snap) => (
                snap.os_meta.clone(),
                snap.is_installed_two_stage(),
                default_os_to_choice(snap.default_os),
                snap.mzd_boot_sha256.clone(),
                snap.is_boot_loop_exhausted(),
            ),
            None => (None, false, DefaultOsChoice::Custom, None, false),
        };

    let installed_name_opt = installed_meta.as_ref().map(|m| m.name.as_str());
    let installed_id = installed_meta.as_ref().and_then(|m| m.id.clone());
    let installed_version = installed_meta.as_ref().and_then(|m| m.version.clone());
    let installed_rootfs_sha256 = installed_meta
        .as_ref()
        .and_then(|m| m.rootfs_tar_sha256.clone());
    let is_first_time = !is_installed_two_stage;
    let effective_version = store
        .installed_mzd_boot_version()
        .map(|v| format!("v{v}"))
        .unwrap_or_else(|| cfg.version.clone());

    let mut state = if cfg.initial_screen == Stage2InitialScreen::Recovery || failed_boot_loop {
        MenuState::new_recovery(
            &effective_version,
            installed_name_opt,
            cfg.recovery_countdown_s,
            cfg.allow_install,
            cfg.allow_uninstall && !is_first_time,
        )
    } else {
        MenuState::new_main(
            &effective_version,
            installed_name_opt,
            None,
            cfg.allow_install,
            cfg.allow_uninstall && !is_first_time,
        )
    };

    state.installed_id = installed_id;
    state.installed_version = installed_version;
    state.installed_rootfs_sha256 = installed_rootfs_sha256;
    state.installed_mzd_boot_sha256 = mzd_boot_sha;
    state.is_first_time_install = is_first_time;
    state.default_os = default_os;
    state.require_scratch_for_uninstall = true;
    state.cancel_exits_to_stock = cfg.cancel_exits_to_stock || is_first_time;
    state
}

/// Resolve the Stage-2 OS update progress presentation (`FbProgressKind::Upgrading` + optional
/// `(old8, new8)` short-SHA transition for same-OS upgrades vs `FbProgressKind::Installing` for
/// different-OS swaps or unknown legacy metadata).
pub fn resolve_os_update_progress(
    installed: Option<&OsMeta>,
    bundle: &UsbBundleInfo,
) -> (FbProgressKind, Option<(String, String)>) {
    let Some(meta) = installed else {
        return (FbProgressKind::Installing, None);
    };
    let mut probe = MenuState::new_main("", Some(&meta.name), Some(bundle.clone()), true, true);
    probe.installed_id = meta.id.clone();
    probe.installed_version = meta.version.clone();
    probe.installed_rootfs_sha256 = meta.rootfs_tar_sha256.clone();
    if probe.is_same_os_upgrade() {
        (FbProgressKind::Upgrading, probe.upgrade_sha_transition())
    } else {
        (FbProgressKind::Installing, None)
    }
}

/// Map a [`PathAProgressPhase`] to the driver-facing step label for an OS update/install progress
/// screen (`"Upgrading"` on same-OS upgrades, `"Installing"` on fresh installs / OS swaps).
pub const fn update_phase_label(kind: FbProgressKind, phase: PathAProgressPhase) -> &'static str {
    match (kind, phase) {
        (FbProgressKind::Upgrading, PathAProgressPhase::InstallingOs) => "Upgrading",
        (_, p) => p.label(),
    }
}

fn refresh_menu_state_from_store(state: &mut MenuState, store: &dyn BootControlStore) {
    if let Ok(Some(snap)) = store.load()
        && let Some(meta) = snap.os_meta
    {
        state.installed_id = meta.id;
        state.installed_name = mzd_boot_menu::state::sanitize_os_label(
            Some(&meta.name),
            mzd_boot_menu::state::DEFAULT_INSTALLED_NAME,
        );
        state.installed_version = meta.version;
        state.installed_rootfs_sha256 = meta.rootfs_tar_sha256;
        state.installed_mzd_boot_sha256 = snap.mzd_boot_sha256;
        state.default_os = default_os_to_choice(snap.default_os);
        state.is_first_time_install = false;
        state.allow_uninstall = true;
    }
}

fn usb_bundle_has_install_resume_journal(bundle_dir: &Path) -> bool {
    let jpath = bundle_dir
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    std::fs::symlink_metadata(&jpath)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
        && load_recovery_journal(&jpath).is_ok_and(|j| j.operation == RecoveryOperation::Install)
}

/// Drive the full interactive Pure-Stock-`3.0.35` Stage 2 `mzd-boot` session across all screens
/// (`ConfirmInstall`, `MainMenu`, `MainWithUsb`, `ConfirmUninstall`, `Progress`, `ActionComplete`,
/// `Recovery`, `Error`) in ONE continuous `/dev/fb0` session.
pub fn run_stage2_session<S: BootControlStore, H: Stage2HardwareOps>(
    cfg: &Stage2SessionConfig,
    store: &mut S,
    hw: &mut H,
) -> Result<Stage2ExitReason, String> {
    // Guard #3: Strictly read-only upfront CMU storage classification BEFORE consuming any
    // boot-control intent or allowing Install / Restore / Update actions. Any unrecognized,
    // incompatible, or unsafe storage layout renders a calm refusal screen with zero writes!
    match hw.classify_storage() {
        CmuStorageState::UnsupportedStorage(reason) => {
            let code = reason.code();
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STORAGE_REFUSED: code={code} reason={reason}"
            ));
            let mut refusal_state = MenuState::new_error(
                &cfg.version,
                ErrorScreenKind::UnsupportedStorage { code },
                false,
            );
            let res =
                hw.run_menu_step(&mut refusal_state, InitialScreen::Menu, true, None, store)?;
            return match res.action {
                MenuAction::Preempted => Ok(Stage2ExitReason::Preempted),
                MenuAction::Dismiss => Ok(Stage2ExitReason::Dismissed),
                _ => {
                    hw.reboot_system()?;
                    Ok(Stage2ExitReason::UnsupportedStorageRefused { code })
                }
            };
        }
        CmuStorageState::LegacyThreePartInstalled => {
            let code = "CMU-LEG-01";
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STORAGE_REFUSED: code={code} reason=legacy 3-partition Split-TOOB layout is retired; restore factory Mazda Connect with a legacy recovery build before reinstalling Two-Stage"
            ));
            let mut refusal_state = MenuState::new_error(
                &cfg.version,
                ErrorScreenKind::UnsupportedStorage { code },
                false,
            );
            let res =
                hw.run_menu_step(&mut refusal_state, InitialScreen::Menu, true, None, store)?;
            return match res.action {
                MenuAction::Preempted => Ok(Stage2ExitReason::Preempted),
                MenuAction::Dismiss => Ok(Stage2ExitReason::Dismissed),
                _ => {
                    hw.reboot_system()?;
                    Ok(Stage2ExitReason::UnsupportedStorageRefused { code })
                }
            };
        }
        CmuStorageState::IncompleteRecovery { ref detail } => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: IncompleteRecovery detail={detail}"
            ));
        }
        other => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_STORAGE_CLASS: {}",
                other.as_str()
            ));
        }
    }

    let mut effective_initial = cfg.initial_screen;
    if let Some(intent) = store.consume_next_action() {
        mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_NEXT_ACTION: {intent:?}"));
        match intent {
            Stage2BootIntent::BootStock => match hw.boot_stock_mazda_connect(store) {
                Ok(()) => return Ok(Stage2ExitReason::BootedStock),
                Err(e) => {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_NEXT_ACTION_BOOT_STOCK_FAIL: {e}"
                    ));
                    effective_initial = Stage2InitialScreen::Menu;
                }
            },
            Stage2BootIntent::Menu => effective_initial = Stage2InitialScreen::Menu,
            Stage2BootIntent::ConfirmInstall => {
                effective_initial = Stage2InitialScreen::ConfirmInstall;
            }
            Stage2BootIntent::ConfirmRestore => {
                effective_initial = Stage2InitialScreen::ConfirmRestore;
            }
        }
    }

    let mut eff_cfg = cfg.clone();
    eff_cfg.initial_screen = effective_initial;
    let mut state = build_initial_menu_state(store, &eff_cfg);
    let mut first_entry = true;
    let mut watch_removed_dev: Option<PathBuf> = None;

    loop {
        let skip_override = !first_entry || matches!(state.screen, Screen::Recovery { .. });
        let init_screen = if first_entry {
            effective_initial.to_menu_initial_screen()
        } else {
            InitialScreen::Menu
        };
        first_entry = false;

        let res = hw.run_menu_step(
            &mut state,
            init_screen,
            skip_override,
            watch_removed_dev.as_deref(),
            store,
        )?;

        match res.action {
            MenuAction::BootInstalled => {
                let target = match store.load() {
                    Ok(Some(snap)) => match snap.os_meta {
                        Some(meta) => Ok(meta),
                        None if snap.has_legacy_v1_mzb1 => Err(
                            "legacy MZB1 v1 install detected; plug in an OS USB drive to upgrade to single-slot MZB1 v2"
                                .to_string(),
                        ),
                        None => Err("no installed OS found in /mzd-boot/os/meta.toml".to_string()),
                    },
                    Ok(None) => Err("no installed OS found in /mzd-boot/os/meta.toml".to_string()),
                    Err(e) => Err(e),
                };
                match target.and_then(|meta| hw.boot_installed_os(&meta, store)) {
                    Ok(()) => return Ok(Stage2ExitReason::BootedInstalled),
                    Err(e) => {
                        mzd_boot_menu::diag_log::log_stderr(&format!(
                            "STAGE2_BOOT_INSTALLED_FAIL: {e}"
                        ));
                        watch_removed_dev = None;
                        state.screen = Screen::Error {
                            kind: ErrorScreenKind::InstallFailedPreWrite,
                            can_return_to_menu: true,
                        };
                    }
                }
            }
            MenuAction::BootStock => match hw.boot_stock_mazda_connect(store) {
                Ok(()) => return Ok(Stage2ExitReason::BootedStock),
                Err(e) => {
                    mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_BOOT_STOCK_FAIL: {e}"));
                    watch_removed_dev = None;
                    state.screen = Screen::Error {
                        kind: ErrorScreenKind::RestoreFailedPreWrite,
                        can_return_to_menu: true,
                    };
                }
            },
            MenuAction::TryUsb(bundle) => {
                let os_name = bundle.name.clone();
                match hw.try_usb_bundle(&bundle, res.usb_dev.as_deref()) {
                    Ok(()) => return Ok(Stage2ExitReason::TriedUsb { os_name }),
                    Err(e) => {
                        mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_TRY_USB_FAIL: {e}"));
                        watch_removed_dev = None;
                        state.screen = Screen::Error {
                            kind: ErrorScreenKind::InstallFailedPreWrite,
                            can_return_to_menu: true,
                        };
                    }
                }
            }
            MenuAction::InstallUsb(bundle) => {
                if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_LOW_BATTERY_REFUSED: action=install battery_mv={mv} min_mv={}",
                        mzd_boot_layout::MIN_SAFE_BATTERY_MV
                    ));
                    watch_removed_dev = None;
                    state.screen = Screen::Error {
                        kind: ErrorScreenKind::LowBatteryPreWrite,
                        can_return_to_menu: !state.is_first_time_install,
                    };
                    continue;
                }
                let is_first_time = state.is_first_time_install
                    || usb_bundle_has_install_resume_journal(&bundle.bundle_dir);
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "STAGE2_INSTALL_START: mode={} os={} ver={}",
                    if is_first_time {
                        "first_time"
                    } else {
                        "update"
                    },
                    bundle.name,
                    bundle.version.as_deref().unwrap_or("")
                ));
                let is_same_os_upgrade = !is_first_time && state.is_same_os_upgrade();
                let outcome = if is_first_time {
                    hw.execute_first_time_install(
                        &bundle,
                        res.usb_dev.as_deref(),
                        res.scratch_dev.as_deref(),
                        res.recovered_stock_toob.as_deref(),
                    )
                } else {
                    hw.execute_os_update(&bundle, res.usb_dev.as_deref(), store)
                };
                match outcome {
                    Stage2ActionOutcome::Succeeded { watched_dev: _ } => {
                        mzd_boot_menu::diag_log::log_stdout(&format!(
                            "STAGE2_INSTALL_OK: mode={}",
                            if is_first_time {
                                "first_time"
                            } else {
                                "update"
                            }
                        ));
                        refresh_menu_state_from_store(&mut state, store);
                        // Both First-Time Install and OS Update commit `MZB1_ACTION_INSTALL_COMPLETE`
                        // which boots directly into the installed custom OS (NOT Stock Mazda Connect),
                        // and `mzdd` suppresses identical-bundle USB prompts — so we auto-restart in
                        // 3 s (with immediate OK override) without forcing USB unplug!
                        watch_removed_dev = None;
                        state.screen = Screen::ActionComplete {
                            kind: if is_same_os_upgrade {
                                CompleteKind::Update
                            } else {
                                CompleteKind::Install
                            },
                            media_removed: true,
                            auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
                        };
                    }
                    Stage2ActionOutcome::Failed {
                        err,
                        recovery_in_progress,
                    } => {
                        mzd_boot_menu::diag_log::log_stderr(&format!(
                            "STAGE2_INSTALL_FAIL: recovery={recovery_in_progress} {err}"
                        ));
                        watch_removed_dev = None;
                        state.screen = Screen::Error {
                            kind: if recovery_in_progress {
                                ErrorScreenKind::RecoverySafeToResume
                            } else if is_same_os_upgrade {
                                ErrorScreenKind::UpdateFailedPreWrite
                            } else {
                                ErrorScreenKind::InstallFailedPreWrite
                            },
                            can_return_to_menu: !recovery_in_progress,
                        };
                    }
                }
            }
            MenuAction::UninstallStock => {
                if let Err(mv) = check_stage2_battery_mv(res.last_battery_mv) {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_LOW_BATTERY_REFUSED: action=restore battery_mv={mv} min_mv={}",
                        mzd_boot_layout::MIN_SAFE_BATTERY_MV
                    ));
                    watch_removed_dev = None;
                    state.screen = Screen::Error {
                        kind: ErrorScreenKind::LowBatteryPreWrite,
                        can_return_to_menu: !state.is_first_time_install,
                    };
                    continue;
                }
                let os_name = state.installed_name.clone();
                mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_RESTORE_START: os={os_name}"));
                match hw.execute_restore_factory(&os_name, res.scratch_dev.as_deref()) {
                    Stage2ActionOutcome::Succeeded { watched_dev } => {
                        mzd_boot_menu::diag_log::log_stdout("STAGE2_RESTORE_OK");
                        state.is_first_time_install = true;
                        state.allow_uninstall = false;
                        state.installed_id = None;
                        state.installed_version = None;
                        state.installed_rootfs_sha256 = None;
                        state.installed_mzd_boot_sha256 = None;
                        // No-deadlock fallback: if no removable device handle is available to watch,
                        // initialize media_removed = true so Restart is immediately active.
                        let removed = watched_dev
                            .as_deref()
                            .is_none_or(|d| hw.is_media_removed(d));
                        watch_removed_dev = watched_dev;
                        state.screen = Screen::ActionComplete {
                            kind: CompleteKind::Restore,
                            media_removed: removed,
                            auto_restart_s: None,
                        };
                    }
                    Stage2ActionOutcome::Failed {
                        err,
                        recovery_in_progress,
                    } => {
                        mzd_boot_menu::diag_log::log_stderr(&format!(
                            "STAGE2_RESTORE_FAIL: recovery={recovery_in_progress} {err}"
                        ));
                        watch_removed_dev = None;
                        state.screen = Screen::Error {
                            kind: if recovery_in_progress {
                                ErrorScreenKind::RecoverySafeToResume
                            } else {
                                ErrorScreenKind::RestoreFailedPreWrite
                            },
                            can_return_to_menu: !recovery_in_progress,
                        };
                    }
                }
            }
            MenuAction::Restart => {
                hw.reboot_system()?;
                return Ok(Stage2ExitReason::RestartRequested);
            }
            MenuAction::Preempted => return Ok(Stage2ExitReason::Preempted),
            MenuAction::Dismiss => return Ok(Stage2ExitReason::Dismissed),
            MenuAction::None | MenuAction::PersistDefaultOs(_) => {}
        }
    }
}

/// Pure helper selecting the active Two-Stage OS data block device on Stock `3.0.35`
/// (strictly `mmcblk0p4`; legacy 3-partition `p3`-as-OS-data is retired).
pub fn select_stage2_os_data_dev(p4_exists: bool) -> Option<&'static str> {
    if p4_exists {
        Some("/dev/mmcblk0p4")
    } else {
        None
    }
}

/// Build the `mzd-carrier boot` CLI argument list for Live-USB `Try <OS>` (uses the bundle's
/// own SHA-256-verified `kexec_module` from `cmu-boot.toml`, zero flash writes, `MzdFlags::LIVE_USB`
/// enabled, FMVSS 111 Reverse check intact).
pub fn build_stage2_try_usb_args(bundle_dir: &Path, extra_cmdline: Option<&str>) -> Vec<String> {
    let mut cmdline = String::from("mzd_boot.live_usb=1");
    if let Some(extra) = extra_cmdline {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            cmdline.push(' ');
            cmdline.push_str(trimmed);
        }
    }
    vec![
        "boot".to_string(),
        "--boot-dir".to_string(),
        bundle_dir.to_string_lossy().to_string(),
        "--extra-cmdline".to_string(),
        cmdline,
        "--no-bootloop-track".to_string(),
    ]
}

/// Build the `mzd-carrier boot` CLI argument list for booting an installed OS slot from Stage 2
/// (uses the slot's own verified `cmu-boot.toml` `kexec_module` and skips `cmu-boot.state`
/// writes because Stage 2 `BootControlStore` owns boot-attempt tracking).
pub fn build_stage2_boot_installed_args(
    boot_dir: &Path,
    extra_cmdline: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "boot".to_string(),
        "--boot-dir".to_string(),
        boot_dir.to_string_lossy().to_string(),
        "--no-bootloop-track".to_string(),
    ];
    if let Some(extra) = extra_cmdline {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            args.push("--extra-cmdline".to_string());
            args.push(trimmed.to_string());
        }
    }
    args
}

/// Mandatory Stock `3.0.35` `ATAG_CMDLINE` source for [`build_stage2_boot_stock_args`], ensuring
/// at compile time that Stage 2 never boots Stock Mazda Connect with an empty `ATAG_CMDLINE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StockCmdlineSource<'a> {
    File(&'a Path),
    Inline(&'a str),
}

/// Sanitize the currently running Stock `3.0.35` `/proc/cmdline` as a fallback `ATAG_CMDLINE`
/// when `p3:/mzd-boot/factory/stock-cmdline` is absent: strips Stage 2 / PID-1 / bench tokens
/// (`rdinit=*`, `usbcore.authorized_default=*`, `mzd_boot.*`, `mzd.bench=*`, `gl_fh.*`) while
/// preserving Mazda's factory `console=`, `video=mxcfb0:...`, `gpumem`, `dmfc=3`, etc.
pub fn sanitize_stock_cmdline_fallback(raw_proc_cmdline: &str) -> Option<String> {
    let kept: Vec<&str> = raw_proc_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.is_empty()
                && tok.bytes().all(|b| (0x21..=0x7e).contains(&b))
                && !tok.starts_with("rdinit=")
                && !tok.starts_with("usbcore.authorized_default=")
                && !tok.starts_with("mzd_boot.")
                && !tok.starts_with("mzd.bench=")
                && !tok.starts_with("gl_fh.")
        })
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(" "))
    }
}

/// Build the `mzd-carrier wdog-reset` CLI argument list for triggering an instant `< 100 ms`
/// i.MX6Q `WDOG1` warm reset (`WDOG1_WCR @ 0x020bc000 = 0x0004`) via the isolated Layer-0
/// `/dev/mem` boundary in `mzd-carrier`.
pub fn build_stage2_wdog_reset_args() -> Vec<String> {
    vec![
        "wdog-reset".to_string(),
        "--confirm-wdog1-warm-reset".to_string(),
    ]
}

/// Build the `mzd-carrier kexec-stock --via-kexec-module` CLI argument list for booting factory
/// Stock Mazda Connect from verified Stage 2 factory backups (`p3:/mzd-boot/factory/`), always
/// supplying Stock's `ATAG_CMDLINE` (`--cmdline-file` or sanitized `--cmdline`).
pub fn build_stage2_boot_stock_args(
    stock_zimage: &Path,
    stock_initrd: &Path,
    kexec_module: &Path,
    cmdline: StockCmdlineSource<'_>,
) -> Vec<String> {
    let mut args = vec![
        "kexec-stock".to_string(),
        "--zimage".to_string(),
        stock_zimage.to_string_lossy().to_string(),
        "--initrd".to_string(),
        stock_initrd.to_string_lossy().to_string(),
        "--via-kexec-module".to_string(),
        kexec_module.to_string_lossy().to_string(),
    ];
    match cmdline {
        StockCmdlineSource::File(path) => {
            args.push("--cmdline-file".to_string());
            args.push(path.to_string_lossy().to_string());
        }
        StockCmdlineSource::Inline(raw) => {
            args.push("--cmdline".to_string());
            args.push(raw.to_string());
        }
    }
    args
}

/// Resolve an OS USB bundle's rootfs payload (`rootfs.tar` or `rootfs/` directory, rejecting
/// symlinks), checking `bundle_root`, its parent mount root when `bundle_root` ends with `boot/`
/// (standard `<usb>/boot/cmu-boot.toml` + `<usb>/rootfs.tar` layout), `bundle_root/boot/`, and an
/// optional secondary mount root fallback.
pub fn resolve_bundle_rootfs_source(
    bundle_root: &Path,
    bundle: &UsbBundleInfo,
    extra_fallback_root: Option<&Path>,
) -> Result<crate::path_a::RootfsSource, String> {
    let mut candidates: Vec<PathBuf> = vec![bundle_root.to_path_buf()];
    if bundle_root.file_name().and_then(|n| n.to_str()) == Some("boot")
        && let Some(parent) = bundle_root.parent()
        && !parent.as_os_str().is_empty()
    {
        candidates.push(parent.to_path_buf());
    }
    candidates.push(bundle_root.join("boot"));
    if let Some(extra) = extra_fallback_root {
        if !candidates.iter().any(|c| c == extra) {
            candidates.push(extra.to_path_buf());
        }
        let extra_boot = extra.join("boot");
        if !candidates.iter().any(|c| c == &extra_boot) {
            candidates.push(extra_boot);
        }
    }

    for dir in &candidates {
        let tar_cand = dir.join("rootfs.tar");
        if let Ok(m) = fs::symlink_metadata(&tar_cand)
            && !m.file_type().is_symlink()
            && m.file_type().is_file()
        {
            let sha = bundle
                .rootfs_tar_sha256
                .as_deref()
                .map(crate::sha256::Digest::from_hex)
                .transpose()
                .map_err(|e| format!("invalid rootfs.tar SHA-256: {e}"))?;
            return Ok(crate::path_a::RootfsSource::TarFile {
                path: tar_cand,
                expected_sha256: sha,
            });
        }
        let dir_cand = dir.join("rootfs");
        if let Ok(m) = fs::symlink_metadata(&dir_cand)
            && !m.file_type().is_symlink()
            && m.file_type().is_dir()
        {
            return Ok(crate::path_a::RootfsSource::Directory(dir_cand));
        }
    }
    Err(format!(
        "USB bundle {} missing rootfs.tar or rootfs/ directory",
        bundle_root.display()
    ))
}

#[cfg(target_os = "linux")]
pub mod linux_stage2 {
    use super::*;
    use crate::WriteSafetyAuth;
    use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind, FbProgressSpec};
    use crate::path_a::{
        OsInstallSpec, PathAInstallOptions, PathAProgressPhase, PathAUninstallOptions,
        ProgressEmitKind, ProgressEmitThrottle, SingleSlotUpdateOptions, TwoStagePayloadSpec,
        execute_path_a_install_or_resume, execute_path_a_uninstall_or_resume,
        execute_single_slot_update_with_progress, p3_stage2_overlay_matches_sha256,
    };
    use crate::pid1_helper::linux_sys::{
        MS_NOATIME, MS_RDONLY, MS_REMOUNT, Pid1PathAOps, VipKeepaliveGuard,
        blank_lvds_display_best_effort, is_mountpoint_active, mount_fs, sync_all_filesystems,
        sync_and_reboot_with_carrier, umount_path, wait_block_dev,
    };
    use crate::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind};
    use crate::sha256::Digest;
    use crate::tar_stream::measure_dir_tree;
    use mzd_boot_layout::os_meta::{OS_BOOT_DIR_REL_PATH, OS_DIR_REL_PATH};
    use mzd_boot_layout::recovery::{
        RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
    };
    use mzd_boot_layout::two_stage_mbr::{
        STAGE2_FACTORY_SECTOR0_REL, STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL,
        STAGE2_STOCK_ZIMAGE_REL, plan_two_stage_install,
    };
    use mzd_boot_layout::{
        DiskGeometry, SECTOR_SIZE as LAYOUT_SECTOR_SIZE, ShrinkPolicy, parse_factory_mbr_sector,
    };
    use mzd_boot_menu::fbdev::Fb0Display;
    use mzd_boot_menu::hw_linux::{
        MenuDisplayBackend, StandaloneMenuConfig, block_disk_name_from_dev_path,
        is_removable_disk_absent_or_empty, run_standalone_menu_with_fb0,
    };
    use std::process::Command;
    use std::time::Duration;
    use std::time::Instant;

    fn probe_emmc_total_sectors_linux(emmc_path: &Path) -> u64 {
        if let Some(name) = emmc_path.file_name().and_then(|n| n.to_str())
            && let Ok(raw) = fs::read_to_string(format!("/sys/block/{name}/size"))
            && let Ok(sectors) = raw.trim().parse::<u64>()
            && sectors > 0
        {
            return sectors;
        }
        crate::probe_block_device_size_bytes_ro(emmc_path)
            .ok()
            .map(|bytes| bytes / LAYOUT_SECTOR_SIZE)
            .unwrap_or(0)
    }

    /// Strictly read-only live Linux probe of `/dev/mmcblk0`, `/dev/mmcblk0boot1`, and
    /// `/dev/ffx00` for upfront Guard #3 classification (zero mounts, zero writes).
    pub fn probe_cmu_storage_linux(
        emmc_path: &Path,
        boot1_path: Option<&Path>,
        ffx00_path: &Path,
    ) -> CmuStorageState {
        let emmc_total_sectors = probe_emmc_total_sectors_linux(emmc_path);
        probe_cmu_storage_from_paths(
            emmc_path,
            emmc_total_sectors,
            boot1_path,
            ffx00_path,
            false,
            false,
        )
    }

    /// Runtime paths for live Stock `3.0.35` Stage 2 interactive menu execution.
    #[derive(Debug, Clone)]
    pub struct LinuxStage2Paths {
        pub ffx00_path: PathBuf,
        pub boot1_path: Option<PathBuf>,
        pub p1_dir: PathBuf,
        pub p3_dir: PathBuf,
        pub data_dir: PathBuf,
        pub carrier_bin: PathBuf,
        pub kexec_module: PathBuf,
        pub factory_sector0_fallback: Option<PathBuf>,
        pub expected_stock_sha256: Option<Digest>,
        pub auth: WriteSafetyAuth,
    }

    impl Default for LinuxStage2Paths {
        fn default() -> Self {
            let ffx00_path = PathBuf::from("/dev/ffx00");
            let confirmed_device_size = crate::probe_ffx00_size_bytes(&ffx00_path).ok();
            Self {
                ffx00_path,
                boot1_path: Some(PathBuf::from(crate::mzf1::DEFAULT_BOOT1_DEVICE)),
                p1_dir: PathBuf::from("/tmp/mnt/resources"),
                p3_dir: PathBuf::from("/tmp/mzd-p3"),
                data_dir: PathBuf::from("/tmp/mzd-data"),
                carrier_bin: PathBuf::from("/bin/mzd-carrier"),
                kexec_module: PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko"),
                factory_sector0_fallback: None,
                expected_stock_sha256: None,
                auth: WriteSafetyAuth {
                    allow_regular_file: false,
                    human_signoff_and_backup: true,
                    confirmed_device_size,
                },
            }
        }
    }

    /// Live Stock `3.0.35` `/dev/fb0` hardware driver implementing [`Stage2HardwareOps`].
    /// Holds ONE continuous `Fb0Display` handle across Menu <-> Progress <-> Complete/Error,
    /// and preserves any active RO USB mount across `TryUsb` / `execute_ab_update` while cleanly
    /// releasing it before single-stick RW `execute_first_time_install` (zero `-EBUSY`!).
    pub struct LinuxStage2Hardware {
        paths: LinuxStage2Paths,
        cfg: Stage2SessionConfig,
        fb0: Option<Fb0Display>,
        lvds_awake: bool,
        active_usb_guard: Option<mzd_boot_menu::hw_linux::StandaloneMenuOutcome>,
        cached_storage_state: Option<CmuStorageState>,
    }

    impl LinuxStage2Hardware {
        pub fn new(
            paths: LinuxStage2Paths,
            cfg: Stage2SessionConfig,
            initial_fb0: Option<Fb0Display>,
            lvds_awake: bool,
        ) -> Self {
            Self::new_with_storage_state(paths, cfg, initial_fb0, lvds_awake, None)
        }

        pub fn new_with_storage_state(
            paths: LinuxStage2Paths,
            cfg: Stage2SessionConfig,
            initial_fb0: Option<Fb0Display>,
            lvds_awake: bool,
            initial_storage_state: Option<CmuStorageState>,
        ) -> Self {
            Self {
                paths,
                cfg,
                fb0: initial_fb0,
                lvds_awake,
                active_usb_guard: None,
                cached_storage_state: initial_storage_state,
            }
        }

        pub fn carrier_bin_path(&self) -> &Path {
            &self.paths.carrier_bin
        }

        pub fn blank_display_before_reboot(&mut self) {
            if let Some(mut fb0) = self.fb0.take() {
                fb0.blank_black();
            }
            self.lvds_awake = false;
        }

        fn remap_under_mount(path: &Path, old_mount_root: &Path, new_mount_root: &Path) -> PathBuf {
            if let Ok(rel) = path.strip_prefix(old_mount_root) {
                new_mount_root.join(rel)
            } else {
                path.to_path_buf()
            }
        }

        fn ensure_fb0_presenter(&mut self) -> Fb0ProgressPresenter {
            let disp = self.fb0.take().unwrap_or_else(Fb0Display::open_best_effort);
            Fb0ProgressPresenter::from_display(disp)
        }

        fn reclaim_fb0_presenter(&mut self, presenter: Fb0ProgressPresenter) {
            self.fb0 = Some(presenter.into_display());
        }

        fn journal_writes_started(scratch_dir: &Path) -> bool {
            let jpath = scratch_dir
                .join(RECOVERY_DIR_NAME)
                .join(RECOVERY_JOURNAL_FILE);
            if !jpath.is_file() {
                return false;
            }
            load_recovery_journal(&jpath).is_ok_and(|j| {
                !matches!(
                    j.stage,
                    RecoveryStage::InstallBackupP1Started
                        | RecoveryStage::InstallBackupP1Verified
                        | RecoveryStage::UninstallBackupP1Started
                        | RecoveryStage::UninstallBackupP1Verified
                        | RecoveryStage::Completed
                )
            })
        }

        fn mount_scratch_rw(dev: &str, mnt: &str) -> Result<(), String> {
            match mount_fs(dev, mnt, "vfat", MS_NOATIME, "") {
                Ok(()) => Ok(()),
                Err(vfat_err) => match mount_fs(dev, mnt, "ext4", MS_NOATIME, "") {
                    Ok(()) => Ok(()),
                    Err(ext4_err) => Err(format!(
                        "failed to mount scratch device {dev} RW (vfat: {vfat_err}; ext4: {ext4_err})"
                    )),
                },
            }
        }

        fn remount_stage2_partitions_best_effort(&self, data_ro: bool) {
            let p3_str = self.paths.p3_dir.to_string_lossy().to_string();
            let data_str = self.paths.data_dir.to_string_lossy().to_string();
            let data_flags = if data_ro {
                MS_RDONLY | MS_NOATIME
            } else {
                MS_NOATIME
            };
            // Materialize newly partitioned `/dev/mmcblk0p{3,4}` nodes via sysfs on Stock 3.0.35
            // (`CONFIG_DEVTMPFS=n`) instead of bare `Path::exists()`.
            let has_p4 = wait_block_dev(
                Path::new("/dev/mmcblk0p4"),
                "/sys/block/mmcblk0/mmcblk0p4/dev",
                10,
                Duration::from_millis(20),
            );
            let has_p3 = wait_block_dev(
                Path::new("/dev/mmcblk0p3"),
                "/sys/block/mmcblk0/mmcblk0p3/dev",
                10,
                Duration::from_millis(20),
            );
            if self.paths.data_dir != self.paths.p3_dir && has_p4 {
                if let Err(e) = mount_fs("/dev/mmcblk0p4", &data_str, "ext4", data_flags, "") {
                    eprintln!("STAGE2_REMOUNT_WARN: /dev/mmcblk0p4 -> {data_str}: {e}");
                }
                if has_p3
                    && let Err(e) = mount_fs(
                        "/dev/mmcblk0p3",
                        &p3_str,
                        "ext4",
                        MS_RDONLY | MS_NOATIME,
                        "",
                    )
                {
                    eprintln!("STAGE2_REMOUNT_WARN: /dev/mmcblk0p3 -> {p3_str}: {e}");
                }
            } else if has_p3
                && let Err(e) = mount_fs("/dev/mmcblk0p3", &data_str, "ext4", data_flags, "")
            {
                eprintln!("STAGE2_REMOUNT_WARN: /dev/mmcblk0p3 -> {data_str}: {e}");
            }
        }

        fn run_carrier(
            &mut self,
            args: &[String],
            require_kexec_module: bool,
            ctx: &str,
        ) -> Result<(), String> {
            let bin_ok = fs::symlink_metadata(&self.paths.carrier_bin)
                .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                .unwrap_or(false);
            if !bin_ok {
                return Err(format!(
                    "{ctx}: non-symlink mzd-carrier binary missing at {}",
                    self.paths.carrier_bin.display()
                ));
            }
            if require_kexec_module {
                let kmod_ok = fs::symlink_metadata(&self.paths.kexec_module)
                    .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                    .unwrap_or(false);
                if !kmod_ok {
                    return Err(format!(
                        "{ctx}: non-symlink oc_kexec_jump.ko missing at {}",
                        self.paths.kexec_module.display()
                    ));
                }
            }
            // Blank immediately if LVDS/fb0 is still awake (zero 150 ms transient transition hold!):
            // clear `/dev/fb0` black + powerdown + PWM=0 + LVDS Sleep Mode 6 + LVDS Powerdown LOW
            // before flushing `mzd-boot.log` and invoking kexec.
            if self.lvds_awake || self.fb0.is_some() {
                self.blank_display_before_reboot();
                blank_lvds_display_best_effort();
            }
            mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_CARRIER_EXEC: ctx={ctx}"));
            let existing_ro = self.active_usb_guard.as_ref().and_then(|g| {
                let dev = g.usb_dev.as_deref()?.to_str()?;
                let mnt = g.usb_mount_dir()?;
                Some((dev, mnt))
            });
            mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(existing_ro);
            sync_all_filesystems();
            let out = Command::new(&self.paths.carrier_bin)
                .args(args)
                .output()
                .map_err(|e| format!("{ctx}: exec {}: {e}", self.paths.carrier_bin.display()))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                return Err(format!(
                    "{ctx}: mzd-carrier exited {}: {} {}",
                    out.status,
                    stdout.trim(),
                    stderr.trim()
                ));
            }
            Ok(())
        }
    }

    impl Stage2HardwareOps for LinuxStage2Hardware {
        fn classify_storage(&mut self) -> CmuStorageState {
            if let Some(ref cached) = self.cached_storage_state {
                return cached.clone();
            }
            let st = probe_cmu_storage_linux(
                Path::new("/dev/mmcblk0"),
                self.paths.boot1_path.as_deref(),
                &self.paths.ffx00_path,
            );
            self.cached_storage_state = Some(st.clone());
            st
        }

        fn run_menu_step(
            &mut self,
            state: &mut MenuState,
            initial_screen: InitialScreen,
            skip_initial_screen_override: bool,
            watch_removed_dev: Option<&Path>,
            store: &mut dyn BootControlStore,
        ) -> Result<Stage2MenuRunResult, String> {
            // Release any prior step's RO USB mount before scanning fresh hotplug devices.
            self.active_usb_guard = None;
            let menu_cfg = StandaloneMenuConfig {
                drm_device: None,
                probe_ms: 0,
                skip_hw_probe: false,
                initial_screen,
                usb_settle_ms: self.cfg.usb_settle_ms,
                stock_toob_fallback_dst: self.cfg.stock_toob_fallback_dst.clone(),
                bench_stdin: self.cfg.bench_stdin,
                watch_removed_dev: watch_removed_dev.map(Path::to_path_buf),
                skip_initial_screen_override,
                display_backend: MenuDisplayBackend::Fb0,
                lvds_already_awake: self.lvds_awake,
            };
            let existing_fb0 = self.fb0.take();
            let mut outcome = run_standalone_menu_with_fb0(state, &menu_cfg, existing_fb0, |c| {
                store.save_default_os(c)
            })?;
            self.fb0 = outcome.take_fb0_display();
            // Track whether `run_standalone_menu_with_fb0` already blanked `/dev/fb0` + LVDS dark
            // (instant blank on all exit/boot/restart actions) vs kept it awake for progress UI.
            self.lvds_awake = !outcome.lvds_blanked;
            let res = Stage2MenuRunResult {
                action: outcome.action.clone(),
                usb_dev: outcome.usb_dev.clone(),
                scratch_dev: outcome.scratch_dev.clone(),
                recovered_stock_toob: outcome.recovered_stock_toob.clone(),
                last_battery_mv: outcome.last_battery_mv,
            };
            // Keep RO USB mount alive across TryUsb / InstallUsb until consumed or dropped.
            if matches!(
                res.action,
                MenuAction::TryUsb(_) | MenuAction::InstallUsb(_)
            ) {
                self.active_usb_guard = Some(outcome);
            }
            Ok(res)
        }

        fn execute_first_time_install(
            &mut self,
            bundle: &UsbBundleInfo,
            usb_dev: Option<&Path>,
            scratch_dev: Option<&Path>,
            _recovered_stock_toob: Option<&Path>,
        ) -> Stage2ActionOutcome {
            let scratch_dev_path = match scratch_dev.or(usb_dev) {
                Some(d) => d.to_path_buf(),
                None => {
                    return Stage2ActionOutcome::Failed {
                        err: "no writable USB scratch block device available for install"
                            .to_string(),
                        recovery_in_progress: false,
                    };
                }
            };
            let Some(ref ts_bundle) = bundle.two_stage else {
                return Stage2ActionOutcome::Failed {
                    err: "USB OS bundle missing required Two-Stage bootloader payloads (stage1_bin + stage2_overlay)"
                        .to_string(),
                    recovery_in_progress: false,
                };
            };

            let single_stick = usb_dev.is_some_and(|u| u == scratch_dev_path.as_path());
            // Find the RO mount root so single-stick installs can remap kernel/initramfs onto RW mount.
            let old_ro_root =
                if bundle.bundle_dir.file_name().and_then(|n| n.to_str()) == Some("boot") {
                    bundle
                        .bundle_dir
                        .parent()
                        .unwrap_or(&bundle.bundle_dir)
                        .to_path_buf()
                } else {
                    bundle.bundle_dir.clone()
                };
            // Start VIP SPI keepalive BEFORE upfront RO p1 / boot1 checks and before releasing
            // `active_usb_guard` (belt-and-suspenders alongside `umount2_rcu_safe` so Renesas VIP
            // `0x0030` heartbeats stay continuous across single-stick RO -> RW remount handoff!).
            let vip_guard = match VipKeepaliveGuard::start() {
                Ok(g) => g,
                Err(e) => {
                    return Stage2ActionOutcome::Failed {
                        err: format!("failed to start VIP SPI keepalive before install: {e}"),
                        recovery_in_progress: false,
                    };
                }
            };

            let _ = fs::create_dir_all(&self.paths.p1_dir);
            let _ = fs::create_dir_all(&self.paths.p3_dir);
            let _ = fs::create_dir_all(&self.paths.data_dir);
            let p1_str = self.paths.p1_dir.to_string_lossy().to_string();
            let p3_str = self.paths.p3_dir.to_string_lossy().to_string();
            let data_str = self.paths.data_dir.to_string_lossy().to_string();

            // Guards #1 + #4A: Strictly BEFORE dropping the RO USB mount or mounting USB RW (and
            // BEFORE any MZD_RECOVERY/journal.toml can be created!), verify `boot1` clean canvas
            // and RO `p1` health + shrink plan on fresh / pre-MBR installs!
            let pre_mbr_upfront_check = if single_stick {
                let ro_jpath = old_ro_root
                    .join(RECOVERY_DIR_NAME)
                    .join(RECOVERY_JOURNAL_FILE);
                let ro_journal = if fs::symlink_metadata(&ro_jpath)
                    .map(|m| m.file_type().is_file())
                    .unwrap_or(false)
                {
                    load_recovery_journal(&ro_jpath).ok()
                } else {
                    None
                };
                ro_journal
                    .as_ref()
                    .is_none_or(|j| j.stage == RecoveryStage::InstallBackupP1Started)
            } else {
                !Path::new("/sys/block/mmcblk0/mmcblk0p3/dev").exists()
            };

            let mut p1_mounted_ro_upfront = false;
            if pre_mbr_upfront_check {
                if let Some(ref b1) = self.paths.boot1_path
                    && let Err(e) = crate::preflight::verify_boot1_clean_canvas(
                        b1,
                        true,
                        crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS,
                    )
                {
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: e.to_string(),
                        recovery_in_progress: false,
                    };
                }
                if !wait_block_dev(
                    Path::new("/dev/mmcblk0p1"),
                    "/sys/block/mmcblk0/mmcblk0p1/dev",
                    20,
                    Duration::from_millis(50),
                ) {
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: "block device /dev/mmcblk0p1 not found".to_string(),
                        recovery_in_progress: false,
                    };
                }
                if let Err(e) = mount_fs(
                    "/dev/mmcblk0p1",
                    &p1_str,
                    "relfs",
                    MS_RDONLY | MS_NOATIME,
                    "",
                ) {
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("upfront RO /dev/mmcblk0p1 mount failed: {e}"),
                        recovery_in_progress: false,
                    };
                }
                p1_mounted_ro_upfront = true;

                let upfront_p1_plan_res: Result<(), String> = (|| {
                    let raw_mbr = read_prefix_512_nofollow(Path::new("/dev/mmcblk0"))
                        .ok_or_else(|| "failed to read /dev/mmcblk0 MBR".to_string())?;
                    let emmc_sectors = probe_emmc_total_sectors_linux(Path::new("/dev/mmcblk0"));
                    let geom = if emmc_sectors > 0 {
                        DiskGeometry {
                            sector_size: LAYOUT_SECTOR_SIZE,
                            total_sectors: emmc_sectors,
                        }
                    } else {
                        DiskGeometry::hardware_mmc04g()
                    };
                    let factory_mbr =
                        parse_factory_mbr_sector(&raw_mbr, geom).map_err(|e| e.to_string())?;
                    let (_files, used_p1_bytes) =
                        measure_dir_tree(&self.paths.p1_dir).map_err(|e| e.to_string())?;
                    let policy = ShrinkPolicy::default();
                    plan_two_stage_install(&factory_mbr, used_p1_bytes.max(4096), &policy)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })();
                if let Err(err) = upfront_p1_plan_res {
                    umount_path(&p1_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("upfront RO p1 health/plan check refused install: {err}"),
                        recovery_in_progress: false,
                    };
                }
            }

            if single_stick {
                // Release RO mount FIRST so RW mount of the same partition never hits -EBUSY!
                self.active_usb_guard = None;
            }

            let scratch_mnt = PathBuf::from("/mnt/stage2-scratch");
            let _ = fs::create_dir_all(&scratch_mnt);
            let scratch_str = scratch_mnt.to_string_lossy().to_string();
            let dev_str = scratch_dev_path.to_string_lossy().to_string();
            if let Err(err) = Self::mount_scratch_rw(&dev_str, &scratch_str) {
                if p1_mounted_ro_upfront {
                    umount_path(&p1_str);
                }
                let _ = vip_guard.stop_and_join();
                return Stage2ActionOutcome::Failed {
                    err,
                    recovery_in_progress: false,
                };
            }

            let remap = |p: &Path| -> PathBuf {
                if single_stick {
                    Self::remap_under_mount(p, &old_ro_root, &scratch_mnt)
                } else {
                    p.to_path_buf()
                }
            };
            let effective_bundle_root = remap(&bundle.bundle_dir);
            let kernel_path = remap(&bundle.kernel_path);
            let dtb_path = remap(&bundle.dtb_path);

            let s1_sha = match Digest::from_hex(&ts_bundle.stage1_bin_sha256) {
                Ok(d) => Some(d),
                Err(e) => {
                    if p1_mounted_ro_upfront {
                        umount_path(&p1_str);
                    }
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("invalid stage1_bin SHA-256: {e}"),
                        recovery_in_progress: false,
                    };
                }
            };
            let ov_sha = match Digest::from_hex(&ts_bundle.stage2_overlay_sha256) {
                Ok(d) => Some(d),
                Err(e) => {
                    if p1_mounted_ro_upfront {
                        umount_path(&p1_str);
                    }
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("invalid stage2_overlay SHA-256: {e}"),
                        recovery_in_progress: false,
                    };
                }
            };
            let slot_ir = ts_bundle
                .slot_initramfs_path
                .as_deref()
                .or(bundle.initramfs_path.as_deref())
                .map(&remap);
            let two_stage_spec = TwoStagePayloadSpec {
                stage1_bin_path: remap(&ts_bundle.stage1_bin_path),
                expected_stage1_sha256: s1_sha,
                stage2_overlay_path: remap(&ts_bundle.stage2_overlay_path),
                expected_stage2_overlay_sha256: ov_sha,
                slot_kernel_path: kernel_path,
                slot_dtb_path: dtb_path,
                slot_initramfs_path: slot_ir,
                slot_cmdline: bundle.cmdline.clone(),
                expected_stock_sha256: self.paths.expected_stock_sha256,
            };

            let rootfs_source = match resolve_bundle_rootfs_source(
                &effective_bundle_root,
                bundle,
                Some(&scratch_mnt),
            ) {
                Ok(s) => s,
                Err(e) => {
                    if p1_mounted_ro_upfront {
                        umount_path(&p1_str);
                    }
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: e,
                        recovery_in_progress: false,
                    };
                }
            };

            let jpath = scratch_mnt
                .join(RECOVERY_DIR_NAME)
                .join(RECOVERY_JOURNAL_FILE);
            let journal_opt = if fs::symlink_metadata(&jpath)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
            {
                load_recovery_journal(&jpath).ok()
            } else {
                None
            };
            let need_p1_ro = journal_opt
                .as_ref()
                .map(|j| j.stage == RecoveryStage::InstallBackupP1Started)
                .unwrap_or(true);
            if need_p1_ro && !p1_mounted_ro_upfront {
                if !wait_block_dev(
                    Path::new("/dev/mmcblk0p1"),
                    "/sys/block/mmcblk0/mmcblk0p1/dev",
                    20,
                    Duration::from_millis(50),
                ) {
                    let rec = Self::journal_writes_started(&scratch_mnt);
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: "block device /dev/mmcblk0p1 not found".to_string(),
                        recovery_in_progress: rec,
                    };
                }
                if let Err(e) = mount_fs(
                    "/dev/mmcblk0p1",
                    &p1_str,
                    "relfs",
                    MS_RDONLY | MS_NOATIME,
                    "",
                ) {
                    let rec = Self::journal_writes_started(&scratch_mnt);
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("mount RO /dev/mmcblk0p1: {e}"),
                        recovery_in_progress: rec,
                    };
                }
            } else if !need_p1_ro && p1_mounted_ro_upfront {
                umount_path(&p1_str);
            }
            let need_ext4_rw = journal_opt.as_ref().is_some_and(|j| {
                matches!(
                    j.stage,
                    RecoveryStage::InstallP3Populated | RecoveryStage::InstallMzdBootFlashed
                )
            });
            if need_ext4_rw {
                if !wait_block_dev(
                    Path::new("/dev/mmcblk0p3"),
                    "/sys/block/mmcblk0/mmcblk0p3/dev",
                    30,
                    Duration::from_millis(100),
                ) {
                    umount_path(&p1_str);
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: "resume install failed: /dev/mmcblk0p3 block device not found"
                            .to_string(),
                        recovery_in_progress: true,
                    };
                }
                let p3_flags = if is_mountpoint_active(&p3_str) {
                    MS_REMOUNT | MS_NOATIME
                } else {
                    MS_NOATIME
                };
                if let Err(e) = mount_fs("/dev/mmcblk0p3", &p3_str, "ext4", p3_flags, "") {
                    eprintln!("STAGE2_RESUME_MOUNT_FAIL: /dev/mmcblk0p3 -> {p3_str}: {e}");
                    umount_path(&p1_str);
                    umount_path(&scratch_str);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("resume install failed: mount RW /dev/mmcblk0p3: {e}"),
                        recovery_in_progress: true,
                    };
                }
                if self.paths.data_dir != self.paths.p3_dir {
                    if !wait_block_dev(
                        Path::new("/dev/mmcblk0p4"),
                        "/sys/block/mmcblk0/mmcblk0p4/dev",
                        30,
                        Duration::from_millis(100),
                    ) {
                        umount_path(&p3_str);
                        umount_path(&p1_str);
                        umount_path(&scratch_str);
                        let _ = vip_guard.stop_and_join();
                        return Stage2ActionOutcome::Failed {
                            err: "resume install failed: /dev/mmcblk0p4 block device not found"
                                .to_string(),
                            recovery_in_progress: true,
                        };
                    }
                    let p4_flags = if is_mountpoint_active(&data_str) {
                        MS_REMOUNT | MS_NOATIME
                    } else {
                        MS_NOATIME
                    };
                    if let Err(e) = mount_fs("/dev/mmcblk0p4", &data_str, "ext4", p4_flags, "") {
                        eprintln!("STAGE2_RESUME_MOUNT_FAIL: /dev/mmcblk0p4 -> {data_str}: {e}");
                        umount_path(&p3_str);
                        umount_path(&p1_str);
                        umount_path(&scratch_str);
                        let _ = vip_guard.stop_and_join();
                        return Stage2ActionOutcome::Failed {
                            err: format!("resume install failed: mount RW /dev/mmcblk0p4: {e}"),
                            recovery_in_progress: true,
                        };
                    }
                }
            }

            let p4_mount_opt = Some(self.paths.data_dir.clone());
            let mut fb_prog = self.ensure_fb0_presenter();
            let mut ops = Pid1PathAOps::new(
                scratch_dev_path.clone(),
                self.paths.p1_dir.clone(),
                self.paths.p3_dir.clone(),
                p4_mount_opt,
                self.paths.ffx00_path.clone(),
                self.paths.boot1_path.clone(),
                self.paths.auth,
                &mut fb_prog,
                FbProgressKind::Installing,
                mzd_boot_menu::state::format_os_label(
                    Some(&bundle.name),
                    bundle.version.as_deref(),
                ),
                bundle.install_tips.clone(),
            );
            let opts = PathAInstallOptions {
                scratch_dir: scratch_mnt.clone(),
                scratch_kind: ScratchMediaKind::UsbDrive,
                min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
                policy: ShrinkPolicy::default(),
                os_spec: OsInstallSpec {
                    os_id: bundle.id.clone(),
                    os_name: bundle.name.clone(),
                    os_version: bundle.version.clone(),
                    rootfs_source,
                    cmdline: bundle.cmdline.clone(),
                },
                two_stage: two_stage_spec,
                stop_after_stage_for_test: None,
            };

            let res = execute_path_a_install_or_resume(&mut ops, &opts);
            let rec_in_prog = Self::journal_writes_started(&scratch_mnt);
            let _ = crate::pid1_helper::sync_scratch_media_device(Some(&scratch_dev_path));
            drop(ops);
            self.reclaim_fb0_presenter(fb_prog);
            if self.paths.data_dir != self.paths.p3_dir {
                umount_path(&data_str);
            }
            umount_path(&p3_str);
            umount_path(&p1_str);
            umount_path(&scratch_str);
            self.active_usb_guard = None;
            // On success (`ActionComplete`), remount `p4`/`p3` strictly READ-ONLY so
            // `refresh_menu_state_from_store` can read `os/meta.toml` while leaving ext4
            // 100% clean (`EXT4_VALID_FS=1`, zero dirty journal!) if the user power-cycles before
            // pressing Restart. On pre-write failure returning to MainMenu, remount RW so
            // interactive `★` default / Update actions remain usable.
            if res.is_ok() {
                self.remount_stage2_partitions_best_effort(true);
            } else if !rec_in_prog {
                self.remount_stage2_partitions_best_effort(false);
            }
            let _ = vip_guard.stop_and_join();

            match res {
                Ok(_) => Stage2ActionOutcome::Succeeded {
                    watched_dev: Some(scratch_dev_path),
                },
                Err(e) => Stage2ActionOutcome::Failed {
                    err: e.to_string(),
                    recovery_in_progress: rec_in_prog,
                },
            }
        }

        fn execute_os_update(
            &mut self,
            bundle: &UsbBundleInfo,
            usb_dev: Option<&Path>,
            store: &mut dyn BootControlStore,
        ) -> Stage2ActionOutcome {
            let rootfs_source = match resolve_bundle_rootfs_source(&bundle.bundle_dir, bundle, None)
            {
                Ok(s) => s,
                Err(e) => {
                    return Stage2ActionOutcome::Failed {
                        err: e,
                        recovery_in_progress: false,
                    };
                }
            };

            let vip_guard = match VipKeepaliveGuard::start() {
                Ok(g) => g,
                Err(e) => {
                    return Stage2ActionOutcome::Failed {
                        err: format!("failed to start VIP SPI keepalive before OS update: {e}"),
                        recovery_in_progress: false,
                    };
                }
            };

            let installed_meta = store.load().ok().flatten().and_then(|snap| snap.os_meta);
            let (fb_kind, progress_transition) =
                resolve_os_update_progress(installed_meta.as_ref(), bundle);
            let os_label = mzd_boot_menu::state::format_os_label(
                Some(&bundle.name),
                bundle.version.as_deref(),
            );
            let mut fb_prog = self.ensure_fb0_presenter();
            let mut throttle =
                ProgressEmitThrottle::with_visual_interval(Duration::from_millis(250));
            let emit_update_progress = |fb_prog: &mut Fb0ProgressPresenter,
                                        throttle: &mut ProgressEmitThrottle,
                                        phase: PathAProgressPhase,
                                        pct: u8| {
                let eta_label = if matches!(phase, PathAProgressPhase::Done) || pct == 0 {
                    None
                } else {
                    Some("Less than 1 min remaining")
                };
                let step_label = update_phase_label(fb_kind, phase);
                let (kind, mono_pct) =
                    throttle.classify_monotonic(phase, pct, eta_label, false, Instant::now());
                match kind {
                    ProgressEmitKind::Skip => {}
                    ProgressEmitKind::SerialHeartbeatOnly => {
                        mzd_boot_menu::diag_log::log_stdout(&format!(
                            "GL_FLASH_HELPER_PROGRESS: phase=\"{step_label}\" pct={mono_pct}% (heartbeat)",
                        ));
                    }
                    ProgressEmitKind::FullUiAndSerial => {
                        mzd_boot_menu::diag_log::log_stdout(&format!(
                            "GL_FLASH_HELPER_PROGRESS: phase=\"{step_label}\" pct={mono_pct}%",
                        ));
                        fb_prog.present_detailed(&FbProgressSpec {
                            kind: fb_kind,
                            os_name: &os_label,
                            transition: progress_transition
                                .as_ref()
                                .map(|(a, b)| (a.as_str(), b.as_str())),
                            pct: mono_pct,
                            step_label,
                            eta_label,
                            multi_minute_p1_copy: false,
                            done: matches!(phase, PathAProgressPhase::Done),
                            tip: None,
                        });
                    }
                }
            };
            // Paint 0% immediately so OS Update glides smoothly from 0% -> 100% (never jumping
            // straight from 35% to 100%!).
            emit_update_progress(
                &mut fb_prog,
                &mut throttle,
                PathAProgressPhase::Preparing,
                0,
            );
            let os_spec = OsInstallSpec {
                os_id: bundle.id.clone(),
                os_name: bundle.name.clone(),
                os_version: bundle.version.clone(),
                rootfs_source,
                cmdline: bundle.cmdline.clone(),
            };

            if !store.has_valid_or_legacy_v1_mzb1() {
                self.reclaim_fb0_presenter(fb_prog);
                self.active_usb_guard = None;
                let _ = vip_guard.stop_and_join();
                return Stage2ActionOutcome::Failed {
                    err: "Single-slot OS update requires valid MZB1 v2 (or upgradeable v1) state on /dev/mmcblk0boot1"
                        .to_string(),
                    recovery_in_progress: false,
                };
            }
            let Some(ref boot1_path) = self.paths.boot1_path else {
                self.reclaim_fb0_presenter(fb_prog);
                self.active_usb_guard = None;
                let _ = vip_guard.stop_and_join();
                return Stage2ActionOutcome::Failed {
                    err: "Single-slot OS update requires /dev/mmcblk0boot1".to_string(),
                    recovery_in_progress: false,
                };
            };
            let (s1_path, s1_sha, ov_path, ov_sha, slot_ir) = match bundle.two_stage {
                Some(ref ts) => {
                    let s1_d = match Digest::from_hex(&ts.stage1_bin_sha256) {
                        Ok(d) => Some(d),
                        Err(e) => {
                            self.reclaim_fb0_presenter(fb_prog);
                            self.active_usb_guard = None;
                            let _ = vip_guard.stop_and_join();
                            return Stage2ActionOutcome::Failed {
                                err: format!("invalid stage1_bin SHA-256: {e}"),
                                recovery_in_progress: false,
                            };
                        }
                    };
                    let ov_d = match Digest::from_hex(&ts.stage2_overlay_sha256) {
                        Ok(d) => Some(d),
                        Err(e) => {
                            self.reclaim_fb0_presenter(fb_prog);
                            self.active_usb_guard = None;
                            let _ = vip_guard.stop_and_join();
                            return Stage2ActionOutcome::Failed {
                                err: format!("invalid stage2_overlay SHA-256: {e}"),
                                recovery_in_progress: false,
                            };
                        }
                    };
                    (
                        Some(ts.stage1_bin_path.clone()),
                        s1_d,
                        Some(ts.stage2_overlay_path.clone()),
                        ov_d,
                        ts.slot_initramfs_path
                            .clone()
                            .or_else(|| bundle.initramfs_path.clone()),
                    )
                }
                None => (None, None, None, None, bundle.initramfs_path.clone()),
            };

            // Remount/mount p3 RW ONLY when a new stage2-overlay actually differs from on-disk
            // p3; FAIL LOUDLY if p3 cannot be made writable before flashing Stage 1 or MZB1!
            #[derive(Copy, Clone, PartialEq, Eq)]
            enum P3RwCleanup {
                None,
                RemountRo,
                Umount,
            }
            let p3_str = self.paths.p3_dir.to_string_lossy().to_string();
            let need_p3_rw = ov_sha.is_some_and(|d| {
                self.paths.p3_dir != self.paths.data_dir
                    && !p3_stage2_overlay_matches_sha256(&self.paths.p3_dir, d)
            });
            let mut p3_cleanup = P3RwCleanup::None;
            if need_p3_rw {
                let was_mounted = is_mountpoint_active(&p3_str);
                if !was_mounted {
                    let _ = fs::create_dir_all(&self.paths.p3_dir);
                    if !wait_block_dev(
                        Path::new("/dev/mmcblk0p3"),
                        "/sys/block/mmcblk0/mmcblk0p3/dev",
                        10,
                        Duration::from_millis(20),
                    ) {
                        self.reclaim_fb0_presenter(fb_prog);
                        self.active_usb_guard = None;
                        let _ = vip_guard.stop_and_join();
                        return Stage2ActionOutcome::Failed {
                            err: "failed to materialize /dev/mmcblk0p3 for stage2-overlay refresh"
                                .to_string(),
                            recovery_in_progress: false,
                        };
                    }
                }
                let flags = if was_mounted {
                    MS_REMOUNT | MS_NOATIME
                } else {
                    MS_NOATIME
                };
                if let Err(e) = mount_fs("/dev/mmcblk0p3", &p3_str, "ext4", flags, "") {
                    self.reclaim_fb0_presenter(fb_prog);
                    self.active_usb_guard = None;
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!(
                            "failed to mount /dev/mmcblk0p3 RW for stage2-overlay refresh: {e}"
                        ),
                        recovery_in_progress: false,
                    };
                }
                p3_cleanup = if was_mounted {
                    P3RwCleanup::RemountRo
                } else {
                    P3RwCleanup::Umount
                };
            }

            let res = execute_single_slot_update_with_progress(
                &SingleSlotUpdateOptions {
                    p4_dir: self.paths.data_dir.clone(),
                    p3_dir: self.paths.p3_dir.clone(),
                    ffx00_path: self.paths.ffx00_path.clone(),
                    boot1_path: boot1_path.clone(),
                    auth: self.paths.auth,
                    os_spec,
                    slot_kernel_path: bundle.kernel_path.clone(),
                    slot_dtb_path: bundle.dtb_path.clone(),
                    slot_initramfs_path: slot_ir,
                    slot_cmdline: bundle.cmdline.clone(),
                    stage1_bin_path: s1_path,
                    expected_stage1_sha256: s1_sha,
                    stage2_overlay_path: ov_path,
                    expected_stage2_overlay_sha256: ov_sha,
                    expected_stock_sha256: self.paths.expected_stock_sha256,
                    allow_p3_overlay_refresh: p3_cleanup != P3RwCleanup::None
                        || self.paths.p3_dir == self.paths.data_dir,
                },
                |phase, pct| {
                    // Hold 100% Done until post-update p3/p4 RO remount completes below!
                    let capped_pct = if matches!(phase, PathAProgressPhase::Done) {
                        98
                    } else {
                        pct.min(98)
                    };
                    let eff_phase = if matches!(phase, PathAProgressPhase::Done) {
                        PathAProgressPhase::Finalizing
                    } else {
                        phase
                    };
                    emit_update_progress(&mut fb_prog, &mut throttle, eff_phase, capped_pct);
                },
            );

            match p3_cleanup {
                P3RwCleanup::RemountRo => {
                    sync_all_filesystems();
                    if let Err(e) = mount_fs(
                        "/dev/mmcblk0p3",
                        &p3_str,
                        "ext4",
                        MS_REMOUNT | MS_RDONLY | MS_NOATIME,
                        "",
                    ) {
                        eprintln!("STAGE2_P3_REMOUNT_RO_WARN: {e}");
                    }
                }
                P3RwCleanup::Umount => {
                    sync_all_filesystems();
                    umount_path(&p3_str);
                }
                P3RwCleanup::None => {}
            }
            sync_all_filesystems();
            if res.is_ok() {
                // Entering `ActionComplete`: remount OS data partition (`/dev/mmcblk0p4`) strictly
                // RO so ext4 clears `needs_recovery` (`EXT4_VALID_FS=1`) immediately before
                // post-Update reboot/power-off!
                let data_str = self.paths.data_dir.to_string_lossy().to_string();
                let data_dev = "/dev/mmcblk0p4";
                if is_mountpoint_active(&data_str)
                    && let Err(e) = mount_fs(
                        data_dev,
                        &data_str,
                        "ext4",
                        MS_REMOUNT | MS_RDONLY | MS_NOATIME,
                        "",
                    )
                {
                    eprintln!("STAGE2_ACTION_COMPLETE_DATA_RO_WARN: {data_dev} -> {data_str}: {e}");
                }
                emit_update_progress(&mut fb_prog, &mut throttle, PathAProgressPhase::Done, 100);
            }
            self.reclaim_fb0_presenter(fb_prog);
            self.active_usb_guard = None;
            let _ = vip_guard.stop_and_join();

            match res {
                Ok(_) => Stage2ActionOutcome::Succeeded {
                    watched_dev: usb_dev.map(Path::to_path_buf),
                },
                Err(e) => Stage2ActionOutcome::Failed {
                    err: e.to_string(),
                    recovery_in_progress: false,
                },
            }
        }

        fn execute_restore_factory(
            &mut self,
            os_name: &str,
            scratch_dev: Option<&Path>,
        ) -> Stage2ActionOutcome {
            let Some(scratch_dev_path) = scratch_dev.map(Path::to_path_buf) else {
                return Stage2ActionOutcome::Failed {
                    err: "no writable USB/SD scratch drive (>= 3 GiB free) detected".to_string(),
                    recovery_in_progress: false,
                };
            };

            let vip_guard = match VipKeepaliveGuard::start() {
                Ok(g) => g,
                Err(e) => {
                    return Stage2ActionOutcome::Failed {
                        err: format!("failed to start VIP SPI keepalive before restore: {e}"),
                        recovery_in_progress: false,
                    };
                }
            };

            let scratch_mnt = PathBuf::from("/mnt/stage2-scratch");
            let _ = fs::create_dir_all(&scratch_mnt);
            let scratch_str = scratch_mnt.to_string_lossy().to_string();
            let dev_str = scratch_dev_path.to_string_lossy().to_string();
            if let Err(err) = Self::mount_scratch_rw(&dev_str, &scratch_str) {
                let _ = vip_guard.stop_and_join();
                return Stage2ActionOutcome::Failed {
                    err,
                    recovery_in_progress: false,
                };
            }

            let _ = fs::create_dir_all(&self.paths.p1_dir);
            let _ = fs::create_dir_all(&self.paths.p3_dir);
            let p1_str = self.paths.p1_dir.to_string_lossy().to_string();
            let p3_str = self.paths.p3_dir.to_string_lossy().to_string();
            let data_str = self.paths.data_dir.to_string_lossy().to_string();
            // Unmount data_dir (p4 if 4-part) before MBR revert so BLKPG_DEL_PARTITION(p4) succeeds!
            if self.paths.data_dir != self.paths.p3_dir {
                sync_all_filesystems();
                umount_path(&data_str);
            }
            let jpath = scratch_mnt
                .join(RECOVERY_DIR_NAME)
                .join(RECOVERY_JOURNAL_FILE);
            let journal_opt = if fs::symlink_metadata(&jpath)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
            {
                load_recovery_journal(&jpath).ok()
            } else {
                None
            };
            let need_p1_ro = journal_opt
                .as_ref()
                .map(|j| j.stage == RecoveryStage::UninstallBackupP1Started)
                .unwrap_or(true);
            if need_p1_ro {
                if !wait_block_dev(
                    Path::new("/dev/mmcblk0p1"),
                    "/sys/block/mmcblk0/mmcblk0p1/dev",
                    20,
                    Duration::from_millis(50),
                ) {
                    let rec = Self::journal_writes_started(&scratch_mnt);
                    umount_path(&scratch_str);
                    self.remount_stage2_partitions_best_effort(false);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: "block device /dev/mmcblk0p1 not found".to_string(),
                        recovery_in_progress: rec,
                    };
                }
                if let Err(e) = mount_fs(
                    "/dev/mmcblk0p1",
                    &p1_str,
                    "relfs",
                    MS_RDONLY | MS_NOATIME,
                    "",
                ) {
                    let rec = Self::journal_writes_started(&scratch_mnt);
                    umount_path(&scratch_str);
                    self.remount_stage2_partitions_best_effort(false);
                    let _ = vip_guard.stop_and_join();
                    return Stage2ActionOutcome::Failed {
                        err: format!("mount RO /dev/mmcblk0p1: {e}"),
                        recovery_in_progress: rec,
                    };
                }
            }
            if wait_block_dev(
                Path::new("/dev/mmcblk0p3"),
                "/sys/block/mmcblk0/mmcblk0p3/dev",
                20,
                Duration::from_millis(50),
            ) && let Err(e) = mount_fs(
                "/dev/mmcblk0p3",
                &p3_str,
                "ext4",
                MS_RDONLY | MS_NOATIME,
                "",
            ) {
                // Harmless if already mounted RO/RW; log loudly on any unexpected failure.
                eprintln!("STAGE2_RESTORE_P3_MOUNT_NOTE: {e}");
            }

            let s0_fallback = self.paths.factory_sector0_fallback.clone().or_else(|| {
                let p = self.paths.p3_dir.join(STAGE2_FACTORY_SECTOR0_REL);
                p.is_file().then_some(p)
            });

            let mut fb_prog = self.ensure_fb0_presenter();
            let mut ops = Pid1PathAOps::new(
                scratch_dev_path.clone(),
                self.paths.p1_dir.clone(),
                self.paths.p3_dir.clone(),
                None,
                self.paths.ffx00_path.clone(),
                self.paths.boot1_path.clone(),
                self.paths.auth,
                &mut fb_prog,
                FbProgressKind::Uninstalling,
                os_name.to_string(),
                Vec::new(),
            );
            let opts = PathAUninstallOptions {
                scratch_dir: scratch_mnt.clone(),
                scratch_kind: ScratchMediaKind::UsbDrive,
                min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
                os_name: os_name.to_string(),
                expected_stock_sha256: self.paths.expected_stock_sha256,
                stock_toob_fallback: s0_fallback,
                stop_after_stage_for_test: None,
            };

            let res = execute_path_a_uninstall_or_resume(&mut ops, &opts);
            let rec_in_prog = Self::journal_writes_started(&scratch_mnt);
            let _ = crate::pid1_helper::sync_scratch_media_device(Some(&scratch_dev_path));
            drop(ops);
            self.reclaim_fb0_presenter(fb_prog);
            umount_path(&p3_str);
            umount_path(&p1_str);
            umount_path(&scratch_str);
            if res.is_err() && !rec_in_prog {
                // Pre-write failure returns to MainMenu: restore Stage 2 mounts so Boot/★/Update stay usable!
                self.remount_stage2_partitions_best_effort(false);
            }
            let _ = vip_guard.stop_and_join();

            match res {
                Ok(_) => Stage2ActionOutcome::Succeeded {
                    watched_dev: Some(scratch_dev_path),
                },
                Err(e) => Stage2ActionOutcome::Failed {
                    err: e.to_string(),
                    recovery_in_progress: rec_in_prog,
                },
            }
        }

        fn boot_installed_os(
            &mut self,
            _meta: &OsMeta,
            store: &mut dyn BootControlStore,
        ) -> Result<(), String> {
            // Two-Stage #38 Stage 1 cold-boot handoff: when valid MZB1 v2 exists and the canonical
            // single-slot boot directory (`p4:/mzd-boot/os/boot/`) has zImage + board.dtb, arm
            // MZB1 BootCustomOnce (with boot_attempts = 0 so Recovery Retry works cleanly) and
            // cold-reboot into Stage 1!
            let stage1_boot_dir = self.paths.data_dir.join(OS_BOOT_DIR_REL_PATH);
            let has_stage1_os_boot = stage1_boot_dir.join("zImage").is_file()
                && stage1_boot_dir.join("board.dtb").is_file();
            if store.has_valid_mzb1() && has_stage1_os_boot && store.prepare_stage1_boot_custom()? {
                return self.reboot_system();
            }

            let os_dir = self.paths.data_dir.join(OS_DIR_REL_PATH);
            let boot_dir = if os_dir.join("cmu-boot.toml").is_file() {
                os_dir
            } else {
                stage1_boot_dir
            };
            if !boot_dir.join("cmu-boot.toml").is_file() {
                return Err(format!(
                    "installed OS missing boot payload under {}",
                    boot_dir.display()
                ));
            }
            let args = build_stage2_boot_installed_args(&boot_dir, None);
            self.run_carrier(&args, false, "stage2-boot-installed")
        }

        fn boot_stock_mazda_connect(
            &mut self,
            store: &mut dyn BootControlStore,
        ) -> Result<(), String> {
            // When Stage 1 MZB1 is active, prefer clean 150 ms Stage 1 cold-boot into Stock!
            if store.prepare_stage1_boot_stock()? {
                return self.reboot_system();
            }

            let zimg = self.paths.p3_dir.join(STAGE2_STOCK_ZIMAGE_REL);
            let initrd = self.paths.p3_dir.join(STAGE2_STOCK_INITRD_REL);
            if !zimg.is_file() || !initrd.is_file() {
                // On a Bone-Stock car (first-time ConfirmInstall Cancel before any partitions exist),
                // `/dev/ffx00` still holds untouched factory Stock Mazda Connect -> clean reboot!
                // Check live kernel sysfs (not `/dev/` tmpfs, which can hold stale nodes under
                // Stock 3.0.35 `CONFIG_DEVTMPFS=n`).
                if !Path::new("/sys/block/mmcblk0/mmcblk0p3/dev").exists()
                    && !Path::new("/sys/block/mmcblk0/mmcblk0p4/dev").exists()
                {
                    return self.reboot_system();
                }
                return Err(format!(
                    "Stage 2 factory Stock images missing ({}, {})",
                    zimg.display(),
                    initrd.display()
                ));
            }
            let cmdline_file = self.paths.p3_dir.join(STAGE2_STOCK_CMDLINE_REL);
            let cmdline_file_ok = fs::symlink_metadata(&cmdline_file)
                .map(|m| !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0)
                .unwrap_or(false);
            let args = if cmdline_file_ok {
                build_stage2_boot_stock_args(
                    &zimg,
                    &initrd,
                    &self.paths.kexec_module,
                    StockCmdlineSource::File(&cmdline_file),
                )
            } else {
                let raw = fs::read_to_string("/proc/cmdline").map_err(|e| {
                    format!(
                        "Stage 2 factory Stock cmdline missing at {} and failed to read /proc/cmdline: {e}",
                        cmdline_file.display()
                    )
                })?;
                let sanitized = sanitize_stock_cmdline_fallback(&raw).ok_or_else(|| {
                    format!(
                        "Stage 2 factory Stock cmdline missing at {} and sanitized /proc/cmdline is empty",
                        cmdline_file.display()
                    )
                })?;
                build_stage2_boot_stock_args(
                    &zimg,
                    &initrd,
                    &self.paths.kexec_module,
                    StockCmdlineSource::Inline(&sanitized),
                )
            };
            self.run_carrier(&args, true, "stage2-boot-stock")
        }

        fn try_usb_bundle(
            &mut self,
            bundle: &UsbBundleInfo,
            _usb_dev: Option<&Path>,
        ) -> Result<(), String> {
            let args = build_stage2_try_usb_args(&bundle.bundle_dir, None);
            self.run_carrier(&args, false, "stage2-try-usb")
        }

        fn is_media_removed(&self, dev: &Path) -> bool {
            block_disk_name_from_dev_path(dev)
                .map(|disk| is_removable_disk_absent_or_empty(&disk))
                .unwrap_or(true)
        }

        fn reboot_system(&mut self) -> Result<(), String> {
            // Blank immediately if LVDS/fb0 is still awake (on `Restart` / `BootStock`,
            // `hw_linux.rs` already blanked dark immediately before returning!).
            if self.lvds_awake || self.fb0.is_some() {
                self.blank_display_before_reboot();
                blank_lvds_display_best_effort();
            }
            mzd_boot_menu::diag_log::log_stdout(
                "STAGE2_REBOOT: unmounting filesystems and flushing diag log",
            );
            self.active_usb_guard = None;
            umount_path(&self.paths.data_dir.to_string_lossy());
            if self.paths.p3_dir != self.paths.data_dir {
                umount_path(&self.paths.p3_dir.to_string_lossy());
            }
            mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
            sync_all_filesystems();
            sync_and_reboot_with_carrier(Some(&self.paths.carrier_bin));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_layout::os_meta::save_os_meta_atomic;
    use mzd_boot_menu::state::MenuInput;
    use std::collections::VecDeque;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mzd-stage2-test-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_installed_snapshot(name: &str, ver: &str, attempts: u8) -> Stage2BootSnapshot {
        Stage2BootSnapshot {
            os_meta: Some(OsMeta {
                id: Some("greenlight".to_string()),
                name: name.to_string(),
                version: Some(ver.to_string()),
                rootfs_tar_sha256: Some("b".repeat(64)),
                mzd_boot_version: Some("2.0.0".to_string()),
            }),
            default_os: DefaultOs::Custom,
            trial_pending: attempts > 0,
            boot_attempts: attempts,
            max_attempts: 3,
            mzd_boot_sha256: Some("a".repeat(64)),
            has_legacy_v1_mzb1: false,
        }
    }

    fn sample_usb_bundle(name: &str, ver: &str) -> UsbBundleInfo {
        UsbBundleInfo {
            bundle_dir: PathBuf::from("/run/mzd-boot/usb"),
            id: Some("greenlight".to_string()),
            name: name.to_string(),
            version: Some(ver.to_string()),
            kernel_path: PathBuf::from("/run/mzd-boot/usb/zImage"),
            kernel_sha256: "b".repeat(64),
            dtb_path: PathBuf::from("/run/mzd-boot/usb/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "c".repeat(64),
            initramfs_path: Some(PathBuf::from("/run/mzd-boot/usb/initramfs.cpio")),
            initramfs_sha256: Some("d".repeat(64)),
            two_stage: None,
            rootfs_tar_sha256: Some("e".repeat(64)),
            cmdline: Some("console=ttymxc1,115200".to_string()),
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        }
    }

    struct InMemoryBootControlStore {
        state: Option<Stage2BootSnapshot>,
        next_action: Option<Stage2BootIntent>,
        fail_save_default: bool,
        saved_defaults: Vec<DefaultOsChoice>,
    }

    impl InMemoryBootControlStore {
        fn empty() -> Self {
            Self {
                state: None,
                next_action: None,
                fail_save_default: false,
                saved_defaults: Vec::new(),
            }
        }

        fn with_state(st: Stage2BootSnapshot) -> Self {
            Self {
                state: Some(st),
                next_action: None,
                fail_save_default: false,
                saved_defaults: Vec::new(),
            }
        }
    }

    impl BootControlStore for InMemoryBootControlStore {
        fn load(&self) -> Result<Option<Stage2BootSnapshot>, String> {
            Ok(self.state.clone())
        }

        fn save_default_os(&mut self, choice: DefaultOsChoice) -> Result<(), String> {
            if self.fail_save_default {
                return Err("simulated write error".to_string());
            }
            if let Some(ref mut st) = self.state {
                st.default_os = choice_to_default_os(choice);
                self.saved_defaults.push(choice);
                Ok(())
            } else {
                Err("no boot state".to_string())
            }
        }

        fn consume_next_action(&mut self) -> Option<Stage2BootIntent> {
            self.next_action.take()
        }
    }

    type ScriptedMenuStep =
        Box<dyn FnMut(&mut MenuState, &mut dyn BootControlStore) -> Stage2MenuRunResult>;

    struct ScriptedStage2Hw {
        storage_state: CmuStorageState,
        steps: VecDeque<ScriptedMenuStep>,
        screens_seen: Vec<Screen>,
        first_install_outcome: Option<Stage2ActionOutcome>,
        ab_update_outcome: Option<Stage2ActionOutcome>,
        restore_outcome: Option<Stage2ActionOutcome>,
        try_usb_result: Result<(), String>,
        boot_installed_result: Result<(), String>,
        boot_stock_result: Result<(), String>,
        rebooted: bool,
        actions_log: Vec<String>,
    }

    impl ScriptedStage2Hw {
        fn new() -> Self {
            Self {
                storage_state: CmuStorageState::BoneStockClean,
                steps: VecDeque::new(),
                screens_seen: Vec::new(),
                first_install_outcome: Some(Stage2ActionOutcome::Succeeded {
                    watched_dev: Some(PathBuf::from("/dev/sda1")),
                }),
                ab_update_outcome: Some(Stage2ActionOutcome::Succeeded {
                    watched_dev: Some(PathBuf::from("/dev/sda1")),
                }),
                restore_outcome: Some(Stage2ActionOutcome::Succeeded {
                    watched_dev: Some(PathBuf::from("/dev/sda1")),
                }),
                try_usb_result: Ok(()),
                boot_installed_result: Ok(()),
                boot_stock_result: Ok(()),
                rebooted: false,
                actions_log: Vec::new(),
            }
        }

        fn push_inputs(
            &mut self,
            inputs: Vec<MenuInput>,
            usb_dev: Option<&str>,
            scratch_dev: Option<&str>,
        ) {
            self.push_inputs_with_battery(inputs, usb_dev, scratch_dev, None);
        }

        fn push_inputs_with_battery(
            &mut self,
            inputs: Vec<MenuInput>,
            usb_dev: Option<&str>,
            scratch_dev: Option<&str>,
            last_battery_mv: Option<u16>,
        ) {
            let usb_dev = usb_dev.map(PathBuf::from);
            let scratch_dev = scratch_dev.map(PathBuf::from);
            self.steps.push_back(Box::new(move |state, store| {
                for ev in &inputs {
                    let prev = state.default_os;
                    let act = state.handle_input(ev.clone());
                    if let MenuAction::PersistDefaultOs(choice) = act {
                        if store.save_default_os(choice).is_err() {
                            state.default_os = prev;
                            state.status_notice = Some("Could not save default.".to_string());
                        } else {
                            state.status_notice = None;
                        }
                        continue;
                    }
                    if act != MenuAction::None {
                        return Stage2MenuRunResult {
                            action: act,
                            usb_dev: usb_dev.clone(),
                            scratch_dev: scratch_dev.clone(),
                            recovered_stock_toob: None,
                            last_battery_mv,
                        };
                    }
                }
                Stage2MenuRunResult {
                    action: MenuAction::Preempted,
                    usb_dev: None,
                    scratch_dev: None,
                    recovered_stock_toob: None,
                    last_battery_mv,
                }
            }));
        }
    }

    impl Stage2HardwareOps for ScriptedStage2Hw {
        fn classify_storage(&mut self) -> CmuStorageState {
            self.storage_state.clone()
        }

        fn run_menu_step(
            &mut self,
            state: &mut MenuState,
            initial_screen: InitialScreen,
            skip_initial_screen_override: bool,
            _watch_removed_dev: Option<&Path>,
            store: &mut dyn BootControlStore,
        ) -> Result<Stage2MenuRunResult, String> {
            if !skip_initial_screen_override {
                state.apply_initial_screen(initial_screen);
            }
            self.screens_seen.push(state.screen);
            let mut step = self.steps.pop_front().ok_or("no scripted step remaining")?;
            Ok(step(state, store))
        }

        fn execute_first_time_install(
            &mut self,
            bundle: &UsbBundleInfo,
            _usb_dev: Option<&Path>,
            _scratch_dev: Option<&Path>,
            _recovered_stock_toob: Option<&Path>,
        ) -> Stage2ActionOutcome {
            self.actions_log
                .push(format!("first_install:{}", bundle.name));
            self.first_install_outcome.take().unwrap()
        }

        fn execute_os_update(
            &mut self,
            bundle: &UsbBundleInfo,
            _usb_dev: Option<&Path>,
            _store: &mut dyn BootControlStore,
        ) -> Stage2ActionOutcome {
            self.actions_log.push(format!("os_update:{}", bundle.name));
            self.ab_update_outcome.take().unwrap()
        }

        fn execute_restore_factory(
            &mut self,
            os_name: &str,
            _scratch_dev: Option<&Path>,
        ) -> Stage2ActionOutcome {
            self.actions_log.push(format!("restore_factory:{os_name}"));
            self.restore_outcome.take().unwrap()
        }

        fn boot_installed_os(
            &mut self,
            meta: &OsMeta,
            _store: &mut dyn BootControlStore,
        ) -> Result<(), String> {
            self.actions_log
                .push(format!("boot_installed:{}", meta.name));
            self.boot_installed_result.clone()
        }

        fn boot_stock_mazda_connect(
            &mut self,
            _store: &mut dyn BootControlStore,
        ) -> Result<(), String> {
            self.actions_log.push("boot_stock".to_string());
            self.boot_stock_result.clone()
        }

        fn try_usb_bundle(
            &mut self,
            bundle: &UsbBundleInfo,
            _usb_dev: Option<&Path>,
        ) -> Result<(), String> {
            self.actions_log.push(format!("try_usb:{}", bundle.name));
            self.try_usb_result.clone()
        }

        fn is_media_removed(&self, _dev: &Path) -> bool {
            false
        }

        fn reboot_system(&mut self) -> Result<(), String> {
            self.rebooted = true;
            self.actions_log.push("reboot".to_string());
            Ok(())
        }
    }

    #[test]
    fn stage2_confirm_install_runs_first_time_install_to_complete_and_restart() {
        let mut store = InMemoryBootControlStore::empty();
        let mut hw = ScriptedStage2Hw::new();
        let bundle = sample_usb_bundle("Greenlight", "2.0.0");

        // Step 1: USB plugged -> enters MainWithUsb -> select Install -> ConfirmInstall -> Rotate to Install -> OK!
        hw.push_inputs(
            vec![
                MenuInput::UsbInserted(Box::new(bundle)),
                MenuInput::RotateCw, // focus=1 ("Install Greenlight 2.0.0")
                MenuInput::OkPress,  // enters ConfirmInstall (focus=0 Cancel)
                MenuInput::RotateCw, // focus=1 ("Install Greenlight 2.0.0")
                MenuInput::OkPress,  // triggers MenuAction::InstallUsb!
            ],
            Some("/dev/sda1"),
            Some("/dev/sda1"),
        );
        // Step 2: ActionComplete(Install) auto-restarts in 3 s (or immediate OK) WITHOUT requiring
        // physical USB unplug (MZB1_ACTION_INSTALL_COMPLETE boots straight into custom OS)!
        hw.push_inputs(
            vec![MenuInput::Tick1s, MenuInput::Tick1s, MenuInput::Tick1s],
            None,
            None,
        );

        let cfg = Stage2SessionConfig::default();
        let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("session ok");
        assert_eq!(exit, Stage2ExitReason::RestartRequested);
        assert!(hw.rebooted);
        assert_eq!(hw.actions_log, vec!["first_install:Greenlight", "reboot"]);
        assert!(matches!(
            hw.screens_seen.last(),
            Some(Screen::ActionComplete {
                kind: CompleteKind::Install,
                media_removed: true,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            })
        ));
    }

    #[test]
    fn stage2_main_menu_favorites_star_toggle_ab_update_try_and_restore_factory() {
        // 1. ★ Favorites toggle persists via BootControlStore, then live USB Single-Slot Update ->
        //    Update Complete (3s auto-restart / immediate OK, no forced USB unplug) -> Restart!
        let mut store = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "1.0.0",
            0,
        ));
        let mut hw = ScriptedStage2Hw::new();
        let update_usb = sample_usb_bundle("Greenlight", "2.1.0");
        hw.push_inputs(
            vec![
                MenuInput::RotateCw, // focus=1 (Boot Mazda Connect)
                MenuInput::Favorite, // toggles ★ default -> Stock!
                // UsbInserted preserves cursor on Boot Mazda Connect (focus=1 -> focus=3 = 1+2)!
                MenuInput::UsbInserted(Box::new(update_usb)),
                MenuInput::RotateCcw, // focus=2 (Boot Greenlight)
                MenuInput::RotateCcw, // focus=1 (Install Greenlight 2.1.0)
                MenuInput::OkPress,   // ConfirmInstall
                MenuInput::RotateCw,  // focus=1 (Install)
                MenuInput::OkPress,   // triggers single-slot OS update
            ],
            Some("/dev/sda1"),
            None,
        );
        // Immediate OK on ActionComplete(Update) restarts cleanly even while USB stays plugged in!
        hw.push_inputs(vec![MenuInput::OkPress], None, None);

        let exit =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw).unwrap();
        assert_eq!(exit, Stage2ExitReason::RestartRequested);
        assert_eq!(store.saved_defaults, vec![DefaultOsChoice::Stock]);
        assert_eq!(hw.actions_log, vec!["os_update:Greenlight", "reboot"]);
        assert!(matches!(
            hw.screens_seen.last(),
            Some(Screen::ActionComplete {
                kind: CompleteKind::Update,
                media_removed: true,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            })
        ));

        // 2. Try <OS> via oc_kexec_jump.ko
        let mut store_try = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "1.0.0",
            0,
        ));
        let mut hw_try = ScriptedStage2Hw::new();
        hw_try.push_inputs(
            vec![
                MenuInput::UsbInserted(Box::new(sample_usb_bundle("DemoOS", "0.9.0"))),
                MenuInput::OkPress, // focus=0 -> Try DemoOS 0.9.0
            ],
            Some("/dev/sda1"),
            None,
        );
        let exit_try =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store_try, &mut hw_try)
                .unwrap();
        assert_eq!(
            exit_try,
            Stage2ExitReason::TriedUsb {
                os_name: "DemoOS".to_string()
            }
        );

        // 3. Restore Factory gated on 3 GB scratch media -> Restore Complete -> Restart
        let mut store_rst = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "1.0.0",
            0,
        ));
        let mut hw_rst = ScriptedStage2Hw::new();
        hw_rst.push_inputs(
            vec![
                MenuInput::ScratchMediaChanged(Some(mzd_boot_menu::state::ScratchMedia::UsbDrive)),
                MenuInput::RotateCw,
                MenuInput::RotateCw, // focus=2 ("Restore Factory")
                MenuInput::OkPress,  // ConfirmUninstall (focus=0 Cancel)
                MenuInput::RotateCw, // focus=1 ("Restore Factory")
                MenuInput::OkPress,  // UninstallStock!
            ],
            None,
            Some("/dev/sda1"),
        );
        hw_rst.push_inputs(
            vec![
                MenuInput::OkPress, // ignored while USB still plugged!
                MenuInput::WatchedMediaRemoved,
                MenuInput::OkPress, // unlocked after pull!
            ],
            None,
            None,
        );
        let exit_rst =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store_rst, &mut hw_rst)
                .unwrap();
        assert_eq!(exit_rst, Stage2ExitReason::RestartRequested);
        assert_eq!(
            hw_rst.actions_log,
            vec!["restore_factory:Greenlight", "reboot"]
        );
        assert!(matches!(
            hw_rst.screens_seen.last(),
            Some(Screen::ActionComplete {
                kind: CompleteKind::Restore,
                ..
            })
        ));
    }

    #[test]
    fn stage2_recovery_and_error_screens_recover_cleanly_and_toml_store_is_atomic() {
        // 1. 3x failed boots automatically enter Recovery screen; OK boots Stock Mazda Connect!
        let mut store_rec = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "1.0.0",
            3,
        ));
        let mut hw_rec = ScriptedStage2Hw::new();
        hw_rec.push_inputs(vec![MenuInput::OkPress], None, None);
        let exit_rec =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store_rec, &mut hw_rec)
                .unwrap();
        assert_eq!(exit_rec, Stage2ExitReason::BootedStock);
        assert!(matches!(hw_rec.screens_seen[0], Screen::Recovery { .. }));

        // 2. Pre-write failure shows calm Error(can_return_to_menu=true) -> OK returns to Main -> Boot Stock!
        let mut store_err = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "1.0.0",
            0,
        ));
        let mut hw_err = ScriptedStage2Hw::new();
        hw_err.boot_installed_result = Err("corrupt OS kernel".to_string());
        hw_err.push_inputs(vec![MenuInput::OkPress], None, None); // BootInstalled fails -> Error screen
        hw_err.push_inputs(
            vec![
                MenuInput::OkPress,  // Error(can_return_to_menu=true) -> returns to Main!
                MenuInput::RotateCw, // focus=1 Boot Mazda Connect
                MenuInput::OkPress,  // BootStock succeeds!
            ],
            None,
            None,
        );
        let exit_err =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store_err, &mut hw_err)
                .unwrap();
        assert_eq!(exit_err, Stage2ExitReason::BootedStock);
        assert!(matches!(
            hw_err.screens_seen[1],
            Screen::Error {
                can_return_to_menu: true,
                ..
            }
        ));

        // 3. Mzb1BootControlStore empty load & one-shot next-action consumption
        let tmp = TempDir::new("mzb1-empty-store");
        let mut empty_store = Mzb1BootControlStore::new(tmp.path(), None, None, true, false);
        assert!(empty_store.load().unwrap().is_none());
        assert!(empty_store.save_default_os(DefaultOsChoice::Stock).is_err());

        fs::create_dir_all(tmp.path().join("mzd-boot")).unwrap();
        let na_path = empty_store.next_action_path();
        fs::write(&na_path, "confirm-restore\n").unwrap();
        assert_eq!(
            empty_store.consume_next_action(),
            Some(Stage2BootIntent::ConfirmRestore)
        );
        assert!(
            !na_path.exists(),
            "next-action must be unlinked immediately"
        );
        assert_eq!(empty_store.consume_next_action(), None);

        // Helper contracts (Two-Stage p4-only; legacy 3-part p3-as-OS-data is retired!)
        assert_eq!(select_stage2_os_data_dev(true), Some("/dev/mmcblk0p4"));
        assert_eq!(select_stage2_os_data_dev(false), None);

        let try_args = build_stage2_try_usb_args(Path::new("/run/mzd-boot/usb"), None);
        assert_eq!(try_args[0], "boot");
        assert!(try_args.contains(&"mzd_boot.live_usb=1".to_string()));
        assert!(try_args.contains(&"--no-bootloop-track".to_string()));
        assert!(!try_args.contains(&"--kexec-module".to_string()));

        let boot_args =
            build_stage2_boot_installed_args(Path::new("/tmp/mzd-data/mzd-boot/os/boot"), None);
        assert_eq!(boot_args[0], "boot");
        assert!(boot_args.contains(&"--no-bootloop-track".to_string()));
        assert!(!boot_args.contains(&"--kexec-module".to_string()));

        let stock_file_args = build_stage2_boot_stock_args(
            Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
            Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
            Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
            StockCmdlineSource::File(Path::new("/tmp/p3/mzd-boot/factory/stock-cmdline")),
        );
        assert_eq!(stock_file_args[0], "kexec-stock");
        assert!(stock_file_args.contains(&"--via-kexec-module".to_string()));
        assert!(stock_file_args.contains(&"--cmdline-file".to_string()));

        let sanitized = sanitize_stock_cmdline_fallback(
            "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA rdinit=/mzd-boot usbcore.authorized_default=1 mzd_boot.stock_pid1=1 mzd.bench=1 gl_fh.x=1 dmfc=3",
        )
        .expect("sanitized fallback cmdline");
        assert_eq!(
            sanitized,
            "console=ttymxc1,115200 video=mxcfb0:dev=ldb,LDB-WVGA dmfc=3"
        );
        assert_eq!(
            sanitize_stock_cmdline_fallback("rdinit=/mzd-boot mzd.bench=1"),
            None
        );

        let stock_inline_args = build_stage2_boot_stock_args(
            Path::new("/tmp/p3/mzd-boot/factory/stock-zimage"),
            Path::new("/tmp/p3/mzd-boot/factory/stock-initrd"),
            Path::new("/lib/mzd-boot/oc_kexec_jump.ko"),
            StockCmdlineSource::Inline(&sanitized),
        );
        assert!(stock_inline_args.contains(&"--cmdline".to_string()));
        assert!(stock_inline_args.contains(&sanitized));

        // P1-4: root-level `rootfs.tar` alongside `boot/cmu-boot.toml` resolves cleanly!
        let usb_tmp = TempDir::new("ab-root-tar");
        let usb_boot = usb_tmp.path().join("boot");
        fs::create_dir_all(&usb_boot).unwrap();
        let root_tar = usb_tmp.path().join("rootfs.tar");
        fs::write(&root_tar, b"tar-bytes").unwrap();
        let mut usb_bundle = sample_usb_bundle("Greenlight", "2.2.0");
        usb_bundle.bundle_dir = usb_boot.clone();
        match resolve_bundle_rootfs_source(&usb_boot, &usb_bundle, None)
            .expect("resolve root-level rootfs.tar from boot/ bundle_dir")
        {
            crate::path_a::RootfsSource::TarFile { path, .. } => assert_eq!(path, root_tar),
            other => panic!("expected root-level TarFile, got {other:?}"),
        }

        // PID-1 action.env parser accepts GL_FH_ACTION=stage2-menu & options
        let parsed = crate::pid1_helper::parse_action_env(
            "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CARRIER_BIN=/bin/mzd-carrier\nGL_FH_KEXEC_MODULE=/lib/mzd-boot/oc_kexec_jump.ko\nGL_FH_BENCH_STDIN=1\n",
        )
        .expect("parse stage2-menu action.env");
        assert!(crate::pid1_helper::needs_mmc_modules(&parsed));
        assert!(crate::pid1_helper::requires_vip_keepalive(&parsed));
        match parsed {
            crate::pid1_helper::FlashHelperConfig::Stage2Menu {
                initial_screen,
                carrier_bin_path,
                kexec_module_path,
                bench_stdin,
                cancel_exits_to_stock,
                ..
            } => {
                assert_eq!(initial_screen, Stage2InitialScreen::ConfirmInstall);
                assert_eq!(carrier_bin_path, Some(PathBuf::from("/bin/mzd-carrier")));
                assert_eq!(
                    kexec_module_path,
                    Some(PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko"))
                );
                assert!(bench_stdin);
                assert!(cancel_exits_to_stock);
            }
            other => panic!("unexpected parsed variant: {other:?}"),
        }

        // Explicit GL_FH_CANCEL_EXITS_TO_STOCK=0 overrides confirm-install default, and wdog-reset
        // CLI args match mzd-carrier's confirmed warm-reset contract.
        let parsed_override = crate::pid1_helper::parse_action_env(
            "GL_FH_ACTION=stage2-menu\nGL_FH_INITIAL_SCREEN=confirm-install\nGL_FH_CANCEL_EXITS_TO_STOCK=0\n",
        )
        .expect("parse stage2-menu with explicit cancel_exits_to_stock=0");
        match parsed_override {
            crate::pid1_helper::FlashHelperConfig::Stage2Menu {
                cancel_exits_to_stock,
                ..
            } => assert!(!cancel_exits_to_stock),
            other => panic!("unexpected parsed variant: {other:?}"),
        }
        assert_eq!(
            build_stage2_wdog_reset_args(),
            vec![
                "wdog-reset".to_string(),
                "--confirm-wdog1-warm-reset".to_string()
            ]
        );

        // Already-installed car launched from Stock Mazda Connect (`cancel_exits_to_stock = true`)
        // with `--initial-screen confirm-install`: pressing Exit/Cancel returns to Mazda Connect!
        let mut installed_store = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "2.0.0",
            0,
        ));
        let mut hw_cancel_stock = ScriptedStage2Hw::new();
        let usb_bundle_for_cancel = sample_usb_bundle("Greenlight", "2.1.0");
        hw_cancel_stock
            .steps
            .push_back(Box::new(move |state, _store| {
                // Simulate bounded USB settle before first paint on ConfirmInstall
                state.usb = Some(usb_bundle_for_cancel.clone());
                state.apply_initial_screen(InitialScreen::ConfirmInstall);
                assert_eq!(
                    state.screen,
                    Screen::ConfirmInstall {
                        focus: 0,
                        return_to: mzd_boot_menu::state::ReturnScreen::ExitToCaller,
                    }
                );
                let act = state.handle_input(MenuInput::OkPress); // focus 0 = Exit
                Stage2MenuRunResult {
                    action: act,
                    usb_dev: Some(PathBuf::from("/dev/sdb1")),
                    scratch_dev: None,
                    recovered_stock_toob: None,
                    last_battery_mv: None,
                }
            }));
        let cfg_stock_cancel = Stage2SessionConfig {
            initial_screen: Stage2InitialScreen::ConfirmInstall,
            cancel_exits_to_stock: true,
            ..Stage2SessionConfig::default()
        };
        let exit_reason = run_stage2_session(
            &cfg_stock_cancel,
            &mut installed_store,
            &mut hw_cancel_stock,
        )
        .expect("stock-launched ConfirmInstall Cancel on installed car");
        assert_eq!(exit_reason, Stage2ExitReason::BootedStock);
        assert_eq!(hw_cancel_stock.actions_log, vec!["boot_stock"]);
    }

    #[test]
    fn mzb1_boot_control_store_alternates_boot1_sectors_and_bridges_stage1_intents() {
        let tmp = TempDir::new("mzb1-store");
        let data_root = tmp.path().join("p4");
        fs::create_dir_all(&data_root).unwrap();
        let boot1 = tmp.path().join("boot1.img");
        fs::write(&boot1, vec![0u8; 4 * 1024 * 1024]).unwrap();

        // Seed immutable p4:/mzd-boot/os/meta.toml + MZB1 v2 on boot1
        let meta = OsMeta {
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.3.0".to_string()),
            rootfs_tar_sha256: Some("b".repeat(64)),
            mzd_boot_version: Some("2.0.0".to_string()),
        };
        save_os_meta_atomic(&data_root.join(OS_META_REL_PATH), &meta).unwrap();

        let mut store =
            Mzb1BootControlStore::new(&data_root, Some(boot1.clone()), None, true, false);
        assert!(!store.has_valid_mzb1());

        let mzb_init = Mzb1ControlBlock {
            seq: 1,
            trial_pending: false,
            default_os: DefaultOs::Custom,
            next_action: Mzb1NextAction::BootMenu,
            boot_attempts: 0,
            max_attempts: 3,
            stage2_part_num: 3,
            os_part_num: 4,
            p3_start_lba: 2_500_000,
            p3_sectors: 32_768,
            p4_start_lba: 2_532_768,
            p4_sectors: 4_000_000,
            ..Mzb1ControlBlock::default()
        };
        store
            .write_mzb1_block(&mzb_init)
            .expect("write initial MZB1 v2");
        assert!(store.has_valid_mzb1());

        // ★ toggle persists atomically to opposite boot1 sector!
        store
            .save_default_os(DefaultOsChoice::Stock)
            .expect("save ★ default Stock");
        let arb = store.read_mzb1().unwrap().unwrap();
        assert_eq!(arb.block.default_os, DefaultOs::Stock);
        assert_eq!(arb.block.seq, 2);
        assert_eq!(store.load().unwrap().unwrap().default_os, DefaultOs::Stock);

        // When both MZB1=BootMenu and p4/mzd-boot/next-action=confirm-install exist,
        // consume_next_action returns ConfirmInstall AND clears both!
        fs::create_dir_all(data_root.join("mzd-boot")).unwrap();
        fs::write(data_root.join(NEXT_ACTION_REL_PATH), "confirm-install\n").unwrap();
        assert_eq!(
            store.consume_next_action(),
            Some(Stage2BootIntent::ConfirmInstall)
        );
        assert!(!data_root.join(NEXT_ACTION_REL_PATH).exists());
        assert_eq!(
            store.read_mzb1().unwrap().unwrap().block.next_action,
            Mzb1NextAction::None
        );

        // prepare_stage1_boot_custom clears boot_attempts=0, preserves trial_pending, & sets BootCustomOnce
        let mzb_trial = Mzb1ControlBlock {
            trial_pending: true,
            boot_attempts: 2,
            max_attempts: 3,
            next_action: Mzb1NextAction::BootMenu,
            ..store.read_mzb1().unwrap().unwrap().block
        };
        store
            .write_mzb1_block(&mzb_trial)
            .expect("write unsettled trial MZB1 v2");
        let loaded_trial = store.load().unwrap().unwrap();
        assert!(loaded_trial.trial_pending);
        assert_eq!(loaded_trial.boot_attempts, 2);

        assert!(store.prepare_stage1_boot_custom().unwrap());
        let arb_keep_trial = store.read_mzb1().unwrap().unwrap();
        assert!(arb_keep_trial.block.trial_pending);
        assert_eq!(arb_keep_trial.block.boot_attempts, 0);
        assert_eq!(
            arb_keep_trial.block.next_action,
            Mzb1NextAction::BootCustomOnce
        );

        // prepare_stage1_boot_stock sets BootStock
        assert!(store.prepare_stage1_boot_stock().unwrap());
        assert_eq!(
            store.read_mzb1().unwrap().unwrap().block.next_action,
            Mzb1NextAction::BootStock
        );

        // parse_stage1_cmdline_rc detects strike exhaustion (rc=2) and OS load error (rc=3)
        assert_eq!(
            parse_stage1_cmdline_rc("console=ttymxc1,115200 mzd_boot.stage1_rc=2"),
            Some(2)
        );
        assert!(cmdline_indicates_stage1_recovery(
            "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=2"
        ));
        assert!(cmdline_indicates_stage1_recovery(
            "rdinit=/mzd-boot mzd_boot.stage1_ver=2.0.0 mzd_boot.stage1_rc=3"
        ));
        assert!(!cmdline_indicates_stage1_recovery(
            "rdinit=/mzd-boot mzd_boot.stage1_rc=0"
        ));
    }

    #[test]
    fn stage2_upfront_storage_classifier_refuses_unsupported_before_install_and_zero_store_writes()
    {
        use mzd_boot_layout::classifier::UnsupportedReason;

        let mut store = InMemoryBootControlStore::empty();
        store.next_action = Some(Stage2BootIntent::ConfirmInstall);
        let mut hw = ScriptedStage2Hw::new();
        hw.storage_state =
            CmuStorageState::UnsupportedStorage(UnsupportedReason::Boot1UnknownData {
                first4: [0xDE, 0xAD, 0xBE, 0xEF],
            });
        // Pressing OK on the calm UnsupportedStorage refusal screen exits cleanly -> reboot!
        hw.push_inputs(vec![MenuInput::OkPress], None, None);

        let cfg = Stage2SessionConfig {
            initial_screen: Stage2InitialScreen::ConfirmInstall,
            ..Stage2SessionConfig::default()
        };
        let exit = run_stage2_session(&cfg, &mut store, &mut hw).expect("refusal exit ok");
        assert_eq!(
            exit,
            Stage2ExitReason::UnsupportedStorageRefused { code: "CMU-B1-01" }
        );
        assert!(hw.rebooted);
        assert_eq!(hw.actions_log, vec!["reboot"]);
        // Zero mutations to BootControlStore (next_action was NOT even consumed!).
        assert_eq!(store.next_action, Some(Stage2BootIntent::ConfirmInstall));
        assert_eq!(
            hw.screens_seen,
            vec![Screen::Error {
                kind: ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
                can_return_to_menu: false,
            }]
        );

        // Legacy 3-partition Split-TOOB layout MUST ALSO be refused upfront with calm CMU-LEG-01!
        let mut legacy_store = InMemoryBootControlStore::empty();
        legacy_store.next_action = Some(Stage2BootIntent::ConfirmInstall);
        let mut legacy_hw = ScriptedStage2Hw::new();
        legacy_hw.storage_state = CmuStorageState::LegacyThreePartInstalled;
        legacy_hw.push_inputs(vec![MenuInput::OkPress], None, None);
        let legacy_exit = run_stage2_session(&cfg, &mut legacy_store, &mut legacy_hw)
            .expect("legacy 3-part refusal ok");
        assert_eq!(
            legacy_exit,
            Stage2ExitReason::UnsupportedStorageRefused { code: "CMU-LEG-01" }
        );
        assert!(legacy_hw.rebooted);
        assert_eq!(legacy_hw.actions_log, vec!["reboot"]);
        assert_eq!(
            legacy_store.next_action,
            Some(Stage2BootIntent::ConfirmInstall)
        );
        assert_eq!(
            legacy_hw.screens_seen,
            vec![Screen::Error {
                kind: ErrorScreenKind::UnsupportedStorage { code: "CMU-LEG-01" },
                can_return_to_menu: false,
            }]
        );
    }

    #[test]
    fn stage2_low_battery_guard_refuses_below_11v_and_allows_at_or_above_11v() {
        assert_eq!(check_stage2_battery_mv(Some(10_999)), Err(10_999));
        assert_eq!(check_stage2_battery_mv(Some(11_000)), Ok(()));
        assert_eq!(check_stage2_battery_mv(Some(14_200)), Ok(()));
        assert_eq!(check_stage2_battery_mv(None), Ok(()));

        // 1. First-time Install with 10,800 mV refuses BEFORE execute_first_time_install!
        let mut store = InMemoryBootControlStore::empty();
        let mut hw = ScriptedStage2Hw::new();
        let bundle = sample_usb_bundle("Greenlight", "2.0.0");
        hw.push_inputs_with_battery(
            vec![
                MenuInput::UsbInserted(Box::new(bundle)),
                MenuInput::RotateCw,
                MenuInput::OkPress,
                MenuInput::RotateCw,
                MenuInput::OkPress,
            ],
            Some("/dev/sda1"),
            Some("/dev/sda1"),
            Some(10_800),
        );
        hw.push_inputs(vec![MenuInput::OkPress], None, None); // Restart from LowBatteryPreWrite
        let exit = run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw)
            .expect("low battery session");
        assert_eq!(exit, Stage2ExitReason::RestartRequested);
        assert_eq!(hw.actions_log, vec!["reboot"]); // execute_first_time_install NEVER ran!
        assert_eq!(
            hw.screens_seen.last(),
            Some(&Screen::Error {
                kind: ErrorScreenKind::LowBatteryPreWrite,
                can_return_to_menu: false,
            })
        );

        // 2. Installed car Restore Factory with 10,999 mV refuses -> Back to Menu -> Boot Stock!
        let mut store_rst = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "2.0.0",
            0,
        ));
        let mut hw_rst = ScriptedStage2Hw::new();
        hw_rst.push_inputs_with_battery(
            vec![
                MenuInput::ScratchMediaChanged(Some(mzd_boot_menu::state::ScratchMedia::UsbDrive)),
                MenuInput::RotateCw,
                MenuInput::RotateCw,
                MenuInput::OkPress,
                MenuInput::RotateCw,
                MenuInput::OkPress,
            ],
            None,
            Some("/dev/sda1"),
            Some(10_999),
        );
        hw_rst.push_inputs(
            vec![
                MenuInput::OkPress,  // Back to Menu (can_return_to_menu = true!)
                MenuInput::RotateCw, // focus=1 Boot Mazda Connect
                MenuInput::OkPress,
            ],
            None,
            None,
        );
        let exit_rst =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store_rst, &mut hw_rst)
                .expect("low battery restore refusal");
        assert_eq!(exit_rst, Stage2ExitReason::BootedStock);
        assert_eq!(hw_rst.actions_log, vec!["boot_stock"]);
        assert_eq!(
            hw_rst.screens_seen[1],
            Screen::Error {
                kind: ErrorScreenKind::LowBatteryPreWrite,
                can_return_to_menu: true,
            }
        );
    }

    #[test]
    fn probe_cmu_storage_from_paths_classifies_real_files_bone_stock_two_stage_and_dirty_boot1() {
        use mzd_boot_layout::two_stage_mbr::{patch_two_stage_mbr_sector, plan_two_stage_install};
        use mzd_boot_layout::{
            FactoryMbrLayout, HARDWARE_EMMC_TOTAL_SECTORS, MBR_ENTRY_SIZE, MBR_SIG_OFFSET,
            MBR_SIGNATURE, MBR_TABLE_OFFSET, RegionProfile, ShrinkPolicy,
        };

        let tmp = TempDir::new("storage-probe");
        let emmc = tmp.path().join("emmc.img");
        let boot1 = tmp.path().join("boot1.img");
        let ffx00 = tmp.path().join("ffx00.img");

        // Factory MBR
        let factory = FactoryMbrLayout::hardware_factory();
        let mut mbr = [0u8; 512];
        for (idx, part) in [factory.p1, factory.p2].iter().enumerate() {
            let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
            mbr[off + 4] = part.partition_type;
            mbr[off + 8..off + 12].copy_from_slice(&(part.start_sector as u32).to_le_bytes());
            mbr[off + 12..off + 16].copy_from_slice(&(part.sector_count as u32).to_le_bytes());
        }
        mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
        fs::write(&emmc, mbr).unwrap();

        // Clean blank boot1 (1 MiB all 0x00)
        fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();

        // Factory Stock /dev/ffx00 image (44,744 sectors)
        let mut ffx = vec![0xfeu8; crate::FFX00_TOTAL_BYTES as usize];
        ffx[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
        ffx[4..8].copy_from_slice(&3u32.to_le_bytes());
        for (idx, (k, pbytes, start, nsec)) in [
            (0u32, 2_404_776u32, 1u32, 4_697u32),
            (2u32, 125u32, 4_698u32, 1u32),
            (1u32, 1_579_277u32, 4_699u32, 3_085u32),
        ]
        .iter()
        .enumerate()
        {
            let off = 0x40 + idx * 20;
            ffx[off..off + 4].copy_from_slice(&k.to_le_bytes());
            ffx[off + 4..off + 8].copy_from_slice(&20u32.to_le_bytes());
            ffx[off + 8..off + 12].copy_from_slice(&pbytes.to_le_bytes());
            ffx[off + 12..off + 16].copy_from_slice(&start.to_le_bytes());
            ffx[off + 16..off + 20].copy_from_slice(&nsec.to_le_bytes());
        }
        fs::write(&ffx00, &ffx).unwrap();

        assert_eq!(
            probe_cmu_storage_from_paths(
                &emmc,
                HARDWARE_EMMC_TOTAL_SECTORS,
                Some(&boot1),
                &ffx00,
                true,
                false,
            ),
            CmuStorageState::BoneStockClean
        );

        // Out-of-range /dev/ffx00 geometry (e.g. 1 MiB = 2,048 sectors < 8 MiB floor) MUST
        // preserve exact CMU-FFX-02 (Ffx00Geometry) rather than masking as CMU-FFX-01!
        let tiny_ffx = tmp.path().join("ffx00-tiny.img");
        fs::write(&tiny_ffx, &ffx[..1024 * 1024]).unwrap();
        match probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &tiny_ffx,
            true,
            false,
        ) {
            CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-FFX-02"),
            other => panic!("expected CMU-FFX-02 on 1 MiB ffx00, got {other:?}"),
        }

        // Dirty unknown byte on boot1 -> refused with CMU-B1-01
        let mut dirty_b1 = vec![0u8; 1024 * 1024];
        dirty_b1[0..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        fs::write(&boot1, &dirty_b1).unwrap();
        match probe_cmu_storage_from_paths(
            &emmc,
            HARDWARE_EMMC_TOTAL_SECTORS,
            Some(&boot1),
            &ffx00,
            true,
            false,
        ) {
            CmuStorageState::UnsupportedStorage(r) => assert_eq!(r.code(), "CMU-B1-01"),
            other => panic!("expected CMU-B1-01 on dirty boot1, got {other:?}"),
        }

        // TwoStageInstalled (4-part MBR + valid MZB1 + Stage 1 2-entry TOOB)
        let policy = ShrinkPolicy::default();
        let plan = plan_two_stage_install(
            &factory,
            RegionProfile::Na.typical_resources_used_bytes(),
            &policy,
        )
        .unwrap();
        let ts_mbr = patch_two_stage_mbr_sector(&mbr, &plan, &policy).unwrap();
        fs::write(&emmc, ts_mbr).unwrap();
        fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
        write_mzb1_atomic_to_boot1(
            &boot1,
            &Mzb1ControlBlock {
                seq: 1,
                p3_start_lba: plan.installed.p3.start_sector,
                p3_sectors: plan.installed.p3.sector_count,
                p4_start_lba: plan.installed.p4.start_sector,
                p4_sectors: plan.installed.p4.sector_count,
                ..Mzb1ControlBlock::default()
            },
            true,
        )
        .unwrap();
        let s1_s0 = crate::build_option_a2_toob_sector(78_548, 154, 23).unwrap();
        ffx[..512].copy_from_slice(&s1_s0);
        fs::write(&ffx00, &ffx).unwrap();

        assert_eq!(
            probe_cmu_storage_from_paths(
                &emmc,
                HARDWARE_EMMC_TOTAL_SECTORS,
                Some(&boot1),
                &ffx00,
                true,
                false,
            ),
            CmuStorageState::TwoStageInstalled
        );
    }

    #[test]
    fn stage2_menu_populates_installed_id_sha_and_resolves_upgrade_progress() {
        let sha_old = format!("fe329cde{}", "0".repeat(56));
        let sha_new = format!("aab38211{}", "1".repeat(56));

        let installed = OsMeta {
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.0.0".to_string()),
            rootfs_tar_sha256: Some(sha_old.clone()),
            mzd_boot_version: Some("2.0.0".to_string()),
        };

        // 1. build_initial_menu_state & refresh_menu_state_from_store carry installed_id + rootfs_tar_sha256
        let mut snap = sample_installed_snapshot("Greenlight", "2.0.0", 0);
        snap.os_meta = Some(installed.clone());
        let mut store = InMemoryBootControlStore::with_state(snap);
        let cfg = Stage2SessionConfig::default();
        let mut state = build_initial_menu_state(&store, &cfg);
        assert_eq!(state.installed_id.as_deref(), Some("greenlight"));
        assert_eq!(
            state.installed_rootfs_sha256.as_deref(),
            Some(sha_old.as_str())
        );

        let upgraded = OsMeta {
            rootfs_tar_sha256: Some(sha_new.clone()),
            ..installed.clone()
        };
        store.state.as_mut().unwrap().os_meta = Some(upgraded);
        refresh_menu_state_from_store(&mut state, &store);
        assert_eq!(state.installed_id.as_deref(), Some("greenlight"));
        assert_eq!(
            state.installed_rootfs_sha256.as_deref(),
            Some(sha_new.as_str())
        );

        // 2. resolve_os_update_progress covers all 4 cases
        let mut usb_dev = sample_usb_bundle("Greenlight", "2.0.0");
        usb_dev.id = Some("greenlight".to_string());
        usb_dev.rootfs_tar_sha256 = Some(sha_new.clone());

        // No installed meta (legacy v1) -> Installing, no transition
        assert_eq!(
            resolve_os_update_progress(None, &usb_dev),
            (FbProgressKind::Installing, None)
        );
        // Same-OS non-release dev upgrade -> Upgrading + (fe329cde, aab38211)
        assert_eq!(
            resolve_os_update_progress(Some(&installed), &usb_dev),
            (
                FbProgressKind::Upgrading,
                Some(("fe329cde".to_string(), "aab38211".to_string()))
            )
        );
        // Same-OS release upgrade (2.0.0 -> 2.1.0) -> Upgrading, no SHA transition
        let mut usb_rel = usb_dev.clone();
        usb_rel.version = Some("2.1.0".to_string());
        assert_eq!(
            resolve_os_update_progress(Some(&installed), &usb_rel),
            (FbProgressKind::Upgrading, None)
        );
        // Different OS swap (Greenlight -> OtherOS) -> Installing, no SHA transition
        let mut usb_other = sample_usb_bundle("OtherOS", "1.0.0");
        usb_other.id = Some("otheros".to_string());
        usb_other.rootfs_tar_sha256 = Some(sha_new);
        assert_eq!(
            resolve_os_update_progress(Some(&installed), &usb_other),
            (FbProgressKind::Installing, None)
        );

        // 3. update_phase_label swaps InstallingOs -> "Upgrading" strictly on FbProgressKind::Upgrading
        assert_eq!(
            update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::InstallingOs),
            "Upgrading"
        );
        assert_eq!(
            update_phase_label(FbProgressKind::Installing, PathAProgressPhase::InstallingOs),
            "Installing"
        );
        assert_eq!(
            update_phase_label(FbProgressKind::Upgrading, PathAProgressPhase::Verifying),
            "Verifying"
        );
    }

    #[test]
    fn stage2_os_swap_uses_install_complete_not_update_complete() {
        let mut store = InMemoryBootControlStore::with_state(sample_installed_snapshot(
            "Greenlight",
            "2.0.0",
            0,
        ));
        let mut hw = ScriptedStage2Hw::new();
        let mut other_usb = sample_usb_bundle("OtherOS", "1.0.0");
        other_usb.id = Some("otheros".to_string());
        hw.push_inputs(
            vec![
                MenuInput::UsbInserted(Box::new(other_usb)),
                MenuInput::RotateCw, // focus=1 (Install OtherOS 1.0.0)
                MenuInput::OkPress,  // ConfirmInstall (Install button)
                MenuInput::RotateCw, // focus=1 (Install)
                MenuInput::OkPress,  // triggers single-slot OS swap
            ],
            Some("/dev/sda1"),
            None,
        );
        hw.push_inputs(vec![MenuInput::OkPress], None, None);

        let exit =
            run_stage2_session(&Stage2SessionConfig::default(), &mut store, &mut hw).unwrap();
        assert_eq!(exit, Stage2ExitReason::RestartRequested);
        assert_eq!(hw.actions_log, vec!["os_update:OtherOS", "reboot"]);
        assert!(matches!(
            hw.screens_seen.last(),
            Some(Screen::ActionComplete {
                kind: CompleteKind::Install,
                media_removed: true,
                auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
            })
        ));
    }
}
