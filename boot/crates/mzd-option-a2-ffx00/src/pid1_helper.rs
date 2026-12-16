// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room `~4 s` Stock-3.0.35 PID-1 Flash-Helper Engine (`#53`, Phase 2B).
//!
//! When `mzd-carrier kexec-stock --flash-helper-action uninstall|update` boots the user's own
//! Stock `3.0.35` `zImage` with `rdinit=/gl-flash-helper`, this static ARMv7 musl binary runs
//! directly as **PID 1** with **zero `/bin/sh`, zero BusyBox, zero external CLI binaries, and
//! zero proprietary Mazda files in git**:
//!
//! 1. Mounts `proc` (`/proc`), `sysfs` (`/sys`), and `devtmpfs` (`/dev`, `size=8M`) and redirects
//!    stdin/stdout/stderr to `/dev/console` (`ttymxc1`).
//! 2. Triggers `/proc/deferred_init` (`"1"`, matching Stock `/init` `0x8c1c`) and loads the
//!    user's own FlashFX block driver stack from Stock's initrd in exact verified dependency order
//!    via `SYS_init_module`:
//!    - `/lib/modules/<release>/kernel/datalight/ffxos/ffxos.ko`
//!    - `/lib/modules/<release>/kernel/datalight/flashfx/flashfx.ko`
//!    - `/lib/modules/<release>/kernel/datalight/ffxblk/ffxblk.ko`
//! 3. Waits up to 5 s for `/dev/ffx00` (with `SYS_mknodat` fallback from `/sys/block/ffx00/dev`).
//! 4. Parses strictly validated `/gl-fh/action.env` (`KEY=VALUE`, `<= 8 KiB`, `O_NOFOLLOW`, zero
//!    shell evaluation!) and executes in-process `revert_to_factory`, `install_split_toob`, or
//!    `install_option_a2` with full Stage-0 safety and SHA-256 readback verification.
//! 5. Emits `GL_FLASH_HELPER_OK` / `GL_FLASH_HELPER_FAIL`, calls `sync(); sync();`, and invokes
//!    `reboot(LINUX_REBOOT_CMD_RESTART)` (`~3–4 s` round-trip, skipping Stock JCI/Opera!).

#[cfg(target_os = "linux")]
use crate::blkpg;
#[cfg(target_os = "linux")]
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::mzf1::{
    DEFAULT_BOOT1_DEVICE, DEFAULT_STOCK_TOOB_FALLBACK, resolve_factory_sector0_with_fallback,
};
#[cfg(target_os = "linux")]
use crate::path_a::{
    MzdBootPayloadSpec, PathAInstallOptions, PathAOps, PathAProgressPhase, PathAUninstallOptions,
    ProgressEmitKind, ProgressEmitThrottle, RootfsSource, SlotOsInstallSpec,
    execute_path_a_install_or_resume, execute_path_a_uninstall_or_resume,
};
#[cfg(target_os = "linux")]
use crate::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind, probe_scratch_directory};
use crate::sha256::Digest;
use crate::{
    DEFAULT_LINUX7_CMDLINE, InstallOptions, OptionA2Error, RevertOptions, SplitInstallOptions,
    WriteSafetyAuth, install_option_a2, install_split_toob, revert_to_factory,
    revert_to_factory_from_bytes,
};
#[cfg(target_os = "linux")]
use mzd_boot_layout::boot_state::SlotBootMode;
#[cfg(target_os = "linux")]
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, RecoveryStage,
    load_recovery_journal,
};
#[cfg(target_os = "linux")]
use mzd_boot_layout::{
    DiskGeometry, RELFS_BULK_RESTORE_MOUNT_OPTS, ShrinkPolicy, build_fsck_relfs_args,
    build_mkfs_relfs_args, validate_relfs_mount_opts,
};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Default PID-1 action config path inside the clean-room initrd overlay.
pub const DEFAULT_ACTION_ENV_PATH: &str = "/gl-fh/action.env";
/// Default factory Sector 0 backup path inside the clean-room initrd overlay.
pub const DEFAULT_FACTORY_SECTOR0_PATH: &str = "/gl-fh/factory-sector0.bin";
/// Maximum bounded size of `action.env` (`8 KiB`).
pub const MAX_ACTION_ENV_BYTES: u64 = 8 * 1024;

/// Default OS display label when `GL_FH_OS_NAME` is omitted.
pub const DEFAULT_OS_DISPLAY_NAME: &str = "<unnamed>";

/// Sanitize a display OS name for calm progress headers (printable ASCII, <= 40 chars).
pub fn sanitize_os_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(40)
        .collect();
    if cleaned.is_empty() {
        DEFAULT_OS_DISPLAY_NAME.to_string()
    } else {
        cleaned
    }
}

/// Parsed, strictly validated action specification from `/gl-fh/action.env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlashHelperConfig {
    Uninstall {
        factory_sector0_path: PathBuf,
        restore_erased_fill: bool,
        scrub_boot1: bool,
        boot1_path: Option<PathBuf>,
        os_name: String,
        expected_stock_sha256: Option<Digest>,
    },
    Update {
        factory_sector0_path: PathBuf,
        kernel_path: PathBuf,
        expected_kernel_sha256: Digest,
        initramfs_path: Option<PathBuf>,
        expected_initramfs_sha256: Option<Digest>,
        cmdline: String,
        embed_stock_cpio: bool,
        boot1_path: Option<PathBuf>,
        os_name: String,
        expected_stock_sha256: Option<Digest>,
    },
    /// Path A first-time `mmcblk0p1` shrink + `mmcblk0p3` creation + Slot A install + standalone
    /// `mzd-boot` flash (or automatic `MZD_RECOVERY/` resume), strictly inside Stock 3.0.35 PID 1.
    PathAInstall {
        factory_sector0_path: PathBuf,
        kernel_path: PathBuf,
        expected_kernel_sha256: Digest,
        initramfs_path: PathBuf,
        expected_initramfs_sha256: Digest,
        cmdline: String,
        rootfs_rel: String,
        expected_rootfs_sha256: Option<Digest>,
        os_id: Option<String>,
        os_name: String,
        os_version: Option<String>,
        scratch_dev: Option<String>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<Digest>,
    },
    /// Option 2A full Uninstall (or `MZD_RECOVERY/` resume) back to 0-byte-diff factory Stock
    /// (Sector 0 first -> tail `0xFE` -> exact 512 B MBR -> full `p1` restore -> `boot1` scrub),
    /// strictly inside Stock 3.0.35 PID 1.
    PathAUninstall {
        factory_sector0_path: PathBuf,
        os_name: String,
        scratch_dev: Option<String>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<Digest>,
    },
    /// Pure-Stock-3.0.35 Stage 2 interactive `mzd-boot` menu session on `/dev/fb0` (`#37`).
    Stage2Menu {
        initial_screen: crate::stage2_menu::Stage2InitialScreen,
        factory_sector0_path: Option<PathBuf>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<Digest>,
        carrier_bin_path: Option<PathBuf>,
        kexec_module_path: Option<PathBuf>,
        bench_stdin: bool,
        cancel_exits_to_stock: bool,
    },
}

/// Outcome summary returned by [`execute_flash_helper_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashHelperExecReport {
    pub action: &'static str,
    pub detail: String,
}

fn strip_optional_single_quotes(raw: &str) -> &str {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn parse_bool01(val: &str, key: &str) -> Result<bool, OptionA2Error> {
    match val {
        "0" | "false" => Ok(false),
        "1" | "true" => Ok(true),
        _ => Err(OptionA2Error::InvalidInput(format!(
            "invalid boolean `{val}` for {key} (expected 0/1)"
        ))),
    }
}

fn validate_action_rel_dir(raw: &str, key: &str) -> Result<String, OptionA2Error> {
    if raw.is_empty()
        || raw.len() > 128
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.bytes().any(|b| !(0x20..=0x7e).contains(&b))
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid {key} `{raw}` (must be a clean relative path)"
        )));
    }
    Ok(raw.to_string())
}

fn validate_action_scratch_dev(raw: &str) -> Result<String, OptionA2Error> {
    let valid = raw.starts_with("/dev/sd")
        && raw.len() >= 8
        && raw.len() <= 9
        && matches!(raw.as_bytes()[7], b'a'..=b'd')
        && (raw.len() == 8 || matches!(raw.as_bytes()[8], b'1'..=b'4'));
    if !valid {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid GL_FH_SCRATCH_DEV `{raw}` (expected /dev/sd[a-d] or /dev/sd[a-d][1-4])"
        )));
    }
    Ok(raw.to_string())
}

/// Strictly parse `action.env` text into a [`FlashHelperConfig`] without invoking any shell.
pub fn parse_action_env(raw: &str) -> Result<FlashHelperConfig, OptionA2Error> {
    let mut action: Option<String> = None;
    let mut factory_sector0: PathBuf = PathBuf::from(DEFAULT_FACTORY_SECTOR0_PATH);
    let mut restore_erased_fill = false;
    let mut scrub_boot1 = false;
    let mut scrub_boot1_explicit = false;
    let mut boot1_path: Option<PathBuf> = None;
    let mut os_id: Option<String> = None;
    let mut os_name = DEFAULT_OS_DISPLAY_NAME.to_string();
    let mut os_version: Option<String> = None;
    let mut rootfs_rel: Option<String> = None;
    let mut expected_rootfs_sha256: Option<Digest> = None;
    let mut scratch_dev: Option<String> = None;
    let mut expected_stock_sha256: Option<Digest> = None;
    let mut kernel_path: Option<PathBuf> = None;
    let mut expected_kernel_sha256: Option<Digest> = None;
    let mut initramfs_path: Option<PathBuf> = None;
    let mut expected_initramfs_sha256: Option<Digest> = None;
    let mut cmdline = DEFAULT_LINUX7_CMDLINE.to_string();
    let mut embed_stock_cpio = true;
    let mut initial_screen = crate::stage2_menu::Stage2InitialScreen::Menu;
    let mut carrier_bin_path: Option<PathBuf> = None;
    let mut kexec_module_path: Option<PathBuf> = None;
    let mut bench_stdin = false;
    let mut cancel_exits_to_stock: Option<bool> = None;
    let mut factory_sector0_explicit = false;

    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val_raw)) = line.split_once('=') else {
            return Err(OptionA2Error::InvalidInput(format!(
                "action.env line {} missing '='",
                line_idx + 1
            )));
        };
        let key = key.trim();
        let val = strip_optional_single_quotes(val_raw.trim());
        match key {
            "GL_FH_ACTION" => action = Some(val.to_string()),
            "GL_FH_FACTORY_SECTOR0" => {
                if val.is_empty() {
                    return Err(OptionA2Error::InvalidInput(
                        "GL_FH_FACTORY_SECTOR0 must not be empty".to_string(),
                    ));
                }
                factory_sector0 = PathBuf::from(val);
                factory_sector0_explicit = true;
            }
            "GL_FH_RESTORE_ERASED_FILL" => {
                restore_erased_fill = parse_bool01(val, key)?;
            }
            "GL_FH_SCRUB_BOOT1" => {
                scrub_boot1 = parse_bool01(val, key)?;
                scrub_boot1_explicit = true;
            }
            "GL_FH_BOOT1_PATH" => {
                if !val.is_empty() {
                    boot1_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_OS_ID" => {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    if !mzd_boot_layout::boot_state::is_valid_os_id(trimmed) {
                        return Err(OptionA2Error::InvalidInput(format!(
                            "invalid GL_FH_OS_ID `{trimmed}`"
                        )));
                    }
                    os_id = Some(trimmed.to_string());
                }
            }
            "GL_FH_OS_NAME" => {
                os_name = sanitize_os_display_name(val);
            }
            "GL_FH_OS_VERSION" => {
                let cleaned: String = val
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
                    .take(24)
                    .collect();
                if !cleaned.is_empty() {
                    os_version = Some(cleaned);
                }
            }
            "GL_FH_ROOTFS_REL" => {
                if !val.is_empty() {
                    rootfs_rel = Some(validate_action_rel_dir(val, key)?);
                }
            }
            "GL_FH_ROOTFS_SHA256" => {
                if !val.is_empty() {
                    expected_rootfs_sha256 =
                        Some(Digest::from_hex(val).map_err(OptionA2Error::InvalidInput)?);
                }
            }
            "GL_FH_SCRATCH_DEV" => {
                if !val.is_empty() {
                    scratch_dev = Some(validate_action_scratch_dev(val)?);
                }
            }
            "GL_FH_EXPECTED_STOCK_SHA256" => {
                if !val.is_empty() {
                    expected_stock_sha256 =
                        Some(Digest::from_hex(val).map_err(OptionA2Error::InvalidInput)?);
                }
            }
            "GL_FH_KERNEL_PATH" => {
                if !val.is_empty() {
                    kernel_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_KERNEL_SHA256" => {
                if !val.is_empty() {
                    expected_kernel_sha256 =
                        Some(Digest::from_hex(val).map_err(OptionA2Error::InvalidInput)?);
                }
            }
            "GL_FH_INITRAMFS_PATH" => {
                if !val.is_empty() {
                    initramfs_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_INITRAMFS_SHA256" => {
                if !val.is_empty() {
                    expected_initramfs_sha256 =
                        Some(Digest::from_hex(val).map_err(OptionA2Error::InvalidInput)?);
                }
            }
            "GL_FH_CMDLINE" => {
                if val.is_empty() {
                    return Err(OptionA2Error::InvalidInput(
                        "GL_FH_CMDLINE must not be empty".to_string(),
                    ));
                }
                cmdline = val.to_string();
            }
            "GL_FH_EMBED_STOCK" => {
                embed_stock_cpio = parse_bool01(val, key)?;
                if !embed_stock_cpio {
                    return Err(OptionA2Error::SafetyInterlock(
                        "GL_FH_EMBED_STOCK=0 is forbidden: Split-TOOB updates MUST preserve embedded Stock 3.0.35".to_string(),
                    ));
                }
            }
            "GL_FH_INITIAL_SCREEN" => {
                initial_screen =
                    crate::stage2_menu::Stage2InitialScreen::parse(val).ok_or_else(|| {
                        OptionA2Error::InvalidInput(format!(
                            "invalid GL_FH_INITIAL_SCREEN `{val}` (expected menu, confirm-install, confirm-restore, or recovery)"
                        ))
                    })?;
            }
            "GL_FH_CARRIER_BIN" => {
                if !val.is_empty() {
                    carrier_bin_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_KEXEC_MODULE" => {
                if !val.is_empty() {
                    kexec_module_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_BENCH_STDIN" => {
                bench_stdin = parse_bool01(val, key)?;
            }
            "GL_FH_CANCEL_EXITS_TO_STOCK" => {
                cancel_exits_to_stock = Some(parse_bool01(val, key)?);
            }
            other => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "unknown key `{other}` in action.env line {}",
                    line_idx + 1
                )));
            }
        }
    }

    match action.as_deref() {
        Some("uninstall") => Ok(FlashHelperConfig::Uninstall {
            factory_sector0_path: factory_sector0,
            restore_erased_fill,
            scrub_boot1: if scrub_boot1_explicit {
                scrub_boot1
            } else {
                restore_erased_fill
            },
            boot1_path,
            os_name,
            expected_stock_sha256,
        }),
        Some("update") => {
            let kpath = kernel_path.ok_or_else(|| {
                OptionA2Error::InvalidInput("update action missing GL_FH_KERNEL_PATH".to_string())
            })?;
            let ksha = expected_kernel_sha256.ok_or_else(|| {
                OptionA2Error::InvalidInput("update action missing GL_FH_KERNEL_SHA256".to_string())
            })?;
            if initramfs_path.is_some() && expected_initramfs_sha256.is_none() {
                return Err(OptionA2Error::InvalidInput(
                    "update action with GL_FH_INITRAMFS_PATH requires GL_FH_INITRAMFS_SHA256"
                        .to_string(),
                ));
            }
            if initramfs_path.is_none() && expected_initramfs_sha256.is_some() {
                return Err(OptionA2Error::InvalidInput(
                    "GL_FH_INITRAMFS_SHA256 supplied without GL_FH_INITRAMFS_PATH".to_string(),
                ));
            }
            Ok(FlashHelperConfig::Update {
                factory_sector0_path: factory_sector0,
                kernel_path: kpath,
                expected_kernel_sha256: ksha,
                initramfs_path,
                expected_initramfs_sha256,
                cmdline,
                embed_stock_cpio,
                boot1_path,
                os_name,
                expected_stock_sha256,
            })
        }
        Some("path-a-install") => {
            let kpath = kernel_path.ok_or_else(|| {
                OptionA2Error::InvalidInput(
                    "path-a-install action missing GL_FH_KERNEL_PATH".to_string(),
                )
            })?;
            let ksha = expected_kernel_sha256.ok_or_else(|| {
                OptionA2Error::InvalidInput(
                    "path-a-install action missing GL_FH_KERNEL_SHA256".to_string(),
                )
            })?;
            let irpath = initramfs_path.ok_or_else(|| {
                OptionA2Error::InvalidInput(
                    "path-a-install action missing GL_FH_INITRAMFS_PATH".to_string(),
                )
            })?;
            let irsha = expected_initramfs_sha256.ok_or_else(|| {
                OptionA2Error::InvalidInput(
                    "path-a-install action missing GL_FH_INITRAMFS_SHA256".to_string(),
                )
            })?;
            let rf_rel = rootfs_rel.ok_or_else(|| {
                OptionA2Error::InvalidInput(
                    "path-a-install action missing GL_FH_ROOTFS_REL".to_string(),
                )
            })?;
            Ok(FlashHelperConfig::PathAInstall {
                factory_sector0_path: factory_sector0,
                kernel_path: kpath,
                expected_kernel_sha256: ksha,
                initramfs_path: irpath,
                expected_initramfs_sha256: irsha,
                cmdline,
                rootfs_rel: rf_rel,
                expected_rootfs_sha256,
                os_id,
                os_name,
                os_version,
                scratch_dev,
                boot1_path,
                expected_stock_sha256,
            })
        }
        Some("path-a-uninstall") => Ok(FlashHelperConfig::PathAUninstall {
            factory_sector0_path: factory_sector0,
            os_name,
            scratch_dev,
            boot1_path,
            expected_stock_sha256,
        }),
        Some("stage2-menu") => Ok(FlashHelperConfig::Stage2Menu {
            initial_screen,
            factory_sector0_path: factory_sector0_explicit.then_some(factory_sector0),
            boot1_path,
            expected_stock_sha256,
            carrier_bin_path,
            kexec_module_path,
            bench_stdin,
            // `/gl-fh/action.env` is strictly written by Stock Mazda Connect's `mzd-oem-prompt.sh`
            // direct Stage 2 launch, so `ConfirmInstall` Exit/Cancel defaults to returning to Stock
            // Mazda Connect even when a previous install already exists on `p4`.
            cancel_exits_to_stock: cancel_exits_to_stock.unwrap_or(
                initial_screen == crate::stage2_menu::Stage2InitialScreen::ConfirmInstall,
            ),
        }),
        Some(other) => Err(OptionA2Error::InvalidInput(format!(
            "unsupported GL_FH_ACTION `{other}` (expected uninstall, update, path-a-install, path-a-uninstall, or stage2-menu)"
        ))),
        None => Err(OptionA2Error::InvalidInput(
            "action.env missing GL_FH_ACTION".to_string(),
        )),
    }
}

/// Read and parse a bounded regular `action.env` file (`O_NOFOLLOW | O_CLOEXEC`).
pub fn load_action_env(path: &Path) -> Result<FlashHelperConfig, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing symlink action.env: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() || meta.len() > MAX_ACTION_ENV_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "action.env {} must be a regular file <= {MAX_ACTION_ENV_BYTES} bytes",
            path.display()
        )));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ACTION_ENV_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
    if buf.len() as u64 > MAX_ACTION_ENV_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "action.env {} grew beyond {MAX_ACTION_ENV_BYTES} bytes",
            path.display()
        )));
    }
    let text = std::str::from_utf8(&buf)
        .map_err(|e| OptionA2Error::InvalidInput(format!("non-UTF-8 action.env: {e}")))?;
    parse_action_env(text)
}

/// Execute a validated [`FlashHelperConfig`] directly in-process against `target`.
pub fn execute_flash_helper_action(
    cfg: &FlashHelperConfig,
    target: &Path,
    auth: WriteSafetyAuth,
) -> Result<FlashHelperExecReport, OptionA2Error> {
    match cfg {
        FlashHelperConfig::Uninstall {
            factory_sector0_path,
            restore_erased_fill,
            scrub_boot1,
            boot1_path,
            os_name: _,
            expected_stock_sha256,
        } => {
            let effective_boot1 = boot1_path.clone().or_else(|| {
                if !auth.allow_regular_file && Path::new(DEFAULT_BOOT1_DEVICE).exists() {
                    Some(PathBuf::from(DEFAULT_BOOT1_DEVICE))
                } else {
                    None
                }
            });
            let revert_opts = RevertOptions {
                expected_stock_sha256: *expected_stock_sha256,
                restore_erased_fill: *restore_erased_fill,
                boot1_path: effective_boot1.clone(),
                scrub_boot1: *scrub_boot1 && effective_boot1.is_some(),
                dry_run: false,
                auth,
            };
            let rep = if factory_sector0_path.exists() {
                revert_to_factory(target, factory_sector0_path, &revert_opts)?
            } else {
                let resolved = resolve_factory_sector0_with_fallback(
                    effective_boot1.as_deref(),
                    Some(Path::new(DEFAULT_STOCK_TOOB_FALLBACK)),
                )?;
                revert_to_factory_from_bytes(target, &resolved.factory_sector0, &revert_opts)?
            };
            Ok(FlashHelperExecReport {
                action: "uninstall",
                detail: format!(
                    "factory_sector0_sha256={} stock_1_7788_sha256={} restored_erased_fill={} boot1_scrubbed={}",
                    rep.factory_sector0_sha256,
                    rep.stock_protected_sha256,
                    usize::from(rep.restored_erased_fill),
                    usize::from(rep.boot1_scrub.is_some()),
                ),
            })
        }
        FlashHelperConfig::Update {
            factory_sector0_path,
            kernel_path,
            expected_kernel_sha256,
            initramfs_path,
            expected_initramfs_sha256,
            cmdline,
            embed_stock_cpio,
            boot1_path,
            os_name: _,
            expected_stock_sha256,
        } => {
            let effective_boot1 = boot1_path.clone().or_else(|| {
                if !auth.allow_regular_file && Path::new(DEFAULT_BOOT1_DEVICE).exists() {
                    Some(PathBuf::from(DEFAULT_BOOT1_DEVICE))
                } else {
                    None
                }
            });
            if let Some(ir_path) = initramfs_path {
                let rep = install_split_toob(
                    target,
                    kernel_path,
                    ir_path,
                    factory_sector0_path,
                    &SplitInstallOptions {
                        cmdline: cmdline.clone(),
                        expected_stock_sha256: *expected_stock_sha256,
                        expected_kernel_sha256: Some(*expected_kernel_sha256),
                        expected_initramfs_sha256: *expected_initramfs_sha256,
                        embed_stock_cpio: *embed_stock_cpio,
                        backup_stock_out: None,
                        boot1_path: effective_boot1,
                        allow_upgrade_from_option_a2: true,
                        require_clean_canvas: true,
                        stage_a_only: false,
                        dry_run: false,
                        auth,
                    },
                )?;
                Ok(FlashHelperExecReport {
                    action: "update",
                    detail: format!(
                        "layout=split-toob kernel_sha256={} initrd_sha256={} new_sector0_sha256={} stock_1_7788_sha256={} embedded_stock={} mzf1={}",
                        rep.kernel_sha256,
                        rep.initrd_total_sha256,
                        rep.new_sector0_sha256,
                        rep.stock_protected_sha256,
                        usize::from(rep.embedded_stock_cpio),
                        usize::from(rep.mzf1_outcome.is_some()),
                    ),
                })
            } else {
                let rep = install_option_a2(
                    target,
                    kernel_path,
                    factory_sector0_path,
                    &InstallOptions {
                        cmdline: cmdline.clone(),
                        expected_stock_sha256: *expected_stock_sha256,
                        expected_zimage_sha256: Some(*expected_kernel_sha256),
                        allow_upgrade_from_option_a2: true,
                        stage_a_only: false,
                        dry_run: false,
                        auth,
                    },
                )?;
                Ok(FlashHelperExecReport {
                    action: "update",
                    detail: format!(
                        "layout=single-toob zimage_sha256={} new_sector0_sha256={} stock_1_7788_sha256={}",
                        rep.zimage_sha256, rep.new_sector0_sha256, rep.stock_protected_sha256,
                    ),
                })
            }
        }
        FlashHelperConfig::PathAInstall { .. }
        | FlashHelperConfig::PathAUninstall { .. }
        | FlashHelperConfig::Stage2Menu { .. } => {
            Err(OptionA2Error::SafetyInterlock(
                "Path A and Stage 2 menu actions must execute via PID-1 flash-helper or `option-a2-ffx00 {path-a-install,path-a-uninstall,stage2-menu}`".to_string(),
            ))
        }
    }
}

/// Return `true` iff this process was invoked directly as Stock 3.0.35 PID 1 via
/// `rdinit=/gl-flash-helper` or `rdinit=/mzd-boot` (Linux `getpid() == 1`).
pub fn should_auto_run_pid1(argv0: Option<&str>) -> bool {
    let Some(a0) = argv0 else {
        return false;
    };
    let base = Path::new(a0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base != "gl-flash-helper" && base != "mzd-boot" {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: POSIX `getpid()` has no preconditions and always succeeds.
        unsafe { linux_sys::getpid() == 1 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Relative paths of Stock Mazda Connect's FlashFX block modules in exact dependency order:
/// `ffxos.ko` (`depends=`) -> `flashfx.ko` (`depends=ffxos`) -> `ffxblk.ko` (`depends=flashfx`).
pub const FLASHFX_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/datalight/ffxos/ffxos.ko",
    "kernel/datalight/flashfx/flashfx.ko",
    "kernel/datalight/ffxblk/ffxblk.ko",
];

/// Relative paths of Stock Mazda Connect's `relfs` modules (already shipped inside Stock's
/// `type=1` initrd) used read-only to load the user's own `spidev.ko` from `/dev/ffx01p1`:
/// `relos.ko` -> `reliance.ko` -> `relfs.ko`.
pub const RELFS_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/datalight/relos/relos.ko",
    "kernel/datalight/reliance/reliance.ko",
    "kernel/datalight/relfs/relfs.ko",
];

/// Relative path of `spidev.ko` inside the user's Stock rootfs `/lib/modules/<release>/`.
pub const SPIDEV_MODULE_REL_PATH: &str = "kernel/drivers/spi/spidev.ko";

/// Relative paths of Stock Mazda Connect's eMMC/SDHCI modules in exact `modules.dep`
/// dependency order: `mmc_core.ko` -> `sdhci.ko` -> `sdhci-platform.ko` -> `mmc_block.ko`.
/// Stock 3.0.35 builds eMMC as loadable modules on RO `/dev/ffx01p1` (NOT built into zImage).
pub const MMC_MODULE_REL_PATHS: [&str; 4] = [
    "kernel/drivers/mmc/core/mmc_core.ko",
    "kernel/drivers/mmc/host/sdhci.ko",
    "kernel/drivers/mmc/host/sdhci-platform.ko",
    "kernel/drivers/mmc/card/mmc_block.ko",
];

/// Relative paths of Stock Mazda Connect's `ext4` modules in exact dependency order (P0-3):
/// `mbcache.ko` -> `jbd2/jbd2.ko` -> `ext4/ext4.ko` (Stock 3.0.35 ships ext4 as modules).
pub const EXT4_MODULE_REL_PATHS: [&str; 3] = [
    "kernel/fs/mbcache.ko",
    "kernel/fs/jbd2/jbd2.ko",
    "kernel/fs/ext4/ext4.ko",
];

/// Optional Stock `vfat` + NLS modules (best-effort; skipped cleanly if built into zImage).
pub const VFAT_OPTIONAL_MODULE_REL_PATHS: [&str; 4] = [
    "kernel/fs/nls/nls_cp437.ko",
    "kernel/fs/nls/nls_iso8859-1.ko",
    "kernel/fs/fat/fat.ko",
    "kernel/fs/fat/vfat.ko",
];

/// Optional Stock USB mass-storage modules (best-effort; skipped cleanly if built into zImage).
pub const USB_STORAGE_OPTIONAL_MODULE_REL_PATHS: [&str; 5] = [
    "kernel/drivers/scsi/scsi_mod.ko",
    "kernel/drivers/scsi/sd_mod.ko",
    "kernel/drivers/usb/core/usbcore.ko",
    "kernel/drivers/usb/host/ehci-hcd.ko",
    "kernel/drivers/usb/storage/usb-storage.ko",
];

/// Build fail-closed `mkfs.ext4` argument list for Path A `/dev/mmcblk0p3` or Two-Stage
/// `/dev/mmcblk0p4`.
///
/// Disables `huge_file` (`-O ^huge_file`) because Stock Mazda Connect Linux `3.0.35` is compiled
/// with `CONFIG_LBDAF=n` and rejects RW mounts of default `/etc/mke2fs.conf` `huge_file` ext4
/// filesystems with `EINVAL` (`Filesystem with huge files cannot be mounted RDWR without CONFIG_LBDAF`).
/// On `/dev/mmcblk0p4` (~2 GiB writable OS/persist sandbox), trims the ext4 JBD2 journal to 4 MiB
/// (`-J size=4`, instead of default 32–64 MiB) so post-power-cut journal replay finishes in < 100 ms!
pub fn build_mkfs_ext4_args(dev: &str) -> Result<Vec<String>, OptionA2Error> {
    let (label, small_journal) = match dev {
        "/dev/mmcblk0p3" => ("MZD_BOOT", false),
        "/dev/mmcblk0p4" => ("MZD_OS", true),
        _ => {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing mkfs.ext4 target outside /dev/mmcblk0p3 or /dev/mmcblk0p4 (got {dev})"
            )));
        }
    };
    let mut args = vec![
        "-t".to_string(),
        "ext4".to_string(),
        "-O".to_string(),
        "^huge_file".to_string(),
    ];
    if small_journal {
        args.push("-J".to_string());
        args.push("size=4".to_string());
    }
    args.push("-F".to_string());
    args.push("-L".to_string());
    args.push(label.to_string());
    args.push(dev.to_string());
    Ok(args)
}

/// Resolve `target_path` inside an alternate root directory `root` (such as RO `/newroot`
/// mounted in Stock 3.0.35 PID-1 initramfs), following relative, absolute, and multi-hop symlinks
/// strictly inside `root` (max 8 hops) while rejecting any `..` escape above `root`, symlink
/// loops, or non-regular targets.
pub fn resolve_under_root(root: &Path, target_path: &str) -> Option<PathBuf> {
    const MAX_HOPS: usize = 8;

    fn normalize_components(
        base: &[String],
        raw: &str,
        reset_to_root: bool,
    ) -> Option<Vec<String>> {
        let mut parts: Vec<String> = if reset_to_root {
            Vec::new()
        } else {
            base.to_vec()
        };
        for comp in raw.split('/') {
            match comp {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                seg => {
                    if seg.contains('\\') || seg.bytes().any(|b| b == 0) {
                        return None;
                    }
                    parts.push(seg.to_string());
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts)
    }

    let mut cur_parts = normalize_components(&[], target_path, true)?;

    for _hop in 0..=MAX_HOPS {
        // Walk prefixes so symlinks on parent directories (e.g. /sbin -> /usr/sbin) are resolved
        // inside `root` too!
        let mut resolved_step: Option<Vec<String>> = None;
        for idx in 0..cur_parts.len() {
            let mut prefix_path = root.to_path_buf();
            for seg in &cur_parts[..=idx] {
                prefix_path.push(seg);
            }
            let meta = std::fs::symlink_metadata(&prefix_path).ok()?;
            if meta.file_type().is_symlink() {
                let link_target = std::fs::read_link(&prefix_path).ok()?;
                let link_str = link_target.to_str()?;
                let parent_parts = &cur_parts[..idx];
                let mut next =
                    normalize_components(parent_parts, link_str, link_target.is_absolute())?;
                next.extend_from_slice(&cur_parts[idx + 1..]);
                resolved_step = Some(next);
                break;
            }
            if idx + 1 == cur_parts.len() {
                if meta.file_type().is_file() {
                    return Some(prefix_path);
                }
                return None;
            }
        }
        cur_parts = resolved_step?;
    }
    None
}

/// Parse the `PT_INTERP` dynamic linker path from a 32-bit little-endian ARM ELF binary (or
/// return `None` for static ELFs). Used by PID-1 Flash-Helper to invoke Stock's dynamically linked
/// `/sbin/mkfs.relfs`, `/sbin/fsck.relfs`, and `/sbin/mkfs.ext4` from RO `/newroot` without chroot.
pub fn parse_elf_pt_interp(elf_bytes: &[u8]) -> Option<String> {
    if elf_bytes.len() < 52
        || &elf_bytes[0..4] != b"\x7fELF"
        || elf_bytes[4] != 1
        || elf_bytes[5] != 1
    {
        return None;
    }
    let e_phoff = u32::from_le_bytes(elf_bytes[28..32].try_into().ok()?) as usize;
    let e_phentsize = u16::from_le_bytes(elf_bytes[42..44].try_into().ok()?) as usize;
    let e_phnum = u16::from_le_bytes(elf_bytes[44..46].try_into().ok()?) as usize;
    if e_phentsize < 32 || e_phnum > 64 {
        return None;
    }
    for idx in 0..e_phnum {
        let off = e_phoff.checked_add(idx.checked_mul(e_phentsize)?)?;
        let end = off.checked_add(32)?;
        if end > elf_bytes.len() {
            break;
        }
        let p_type = u32::from_le_bytes(elf_bytes[off..off + 4].try_into().ok()?);
        if p_type == 3 {
            let p_offset =
                u32::from_le_bytes(elf_bytes[off + 4..off + 8].try_into().ok()?) as usize;
            let p_filesz =
                u32::from_le_bytes(elf_bytes[off + 16..off + 20].try_into().ok()?) as usize;
            let seg_end = p_offset.checked_add(p_filesz)?;
            if p_filesz == 0 || p_filesz > 256 || seg_end > elf_bytes.len() {
                return None;
            }
            let raw = &elf_bytes[p_offset..seg_end];
            let nul_end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let interp = std::str::from_utf8(&raw[..nul_end]).ok()?.trim();
            if interp.starts_with('/')
                && !interp.contains("..")
                && !interp.contains('\\')
                && interp.bytes().all(|b| (0x20..=0x7e).contains(&b))
            {
                return Some(interp.to_string());
            }
            return None;
        }
    }
    None
}

/// Strictly permitted VIP MCU SPI bus node (`ecspi2 @ 0x0200c000`). `spidev0.*` (SPI NOR) is
/// unconditionally rejected by [`validate_vip_spi_dev`].
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
/// Renesas VIP SPI bus clock (`4 MHz`).
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
/// Renesas VIP SPI mode (`SPI_MODE_3`: `CPOL=1 | CPHA=1`).
pub const VIP_SPI_MODE: u8 = 3;
/// Renesas VIP SPI IRQ GPIO (`GPIO2_IO10`, falling-edge).
pub const VIP_IRQ_GPIO: u32 = 42;
/// Single-source Mazda Gen-1 Stock `3.0.35` / Linux `7.x` board GPIO definitions, post-export
/// alias resolver, and silicon-proven `100 ms` GMSL lock settle constant (all owned by
/// `mzd-boot-menu::hw_linux`).
pub use mzd_boot_menu::hw_linux::{
    HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES, HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, LVDS_GMSL_SETTLE_MS,
    LVDS_PWRDWN_ALIASES, LVDS_PWRDWN_GPIO, USB_HOST1_PWR_ALIASES, USB_HOST1_PWR_GPIO,
    USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO, find_exported_sysfs_gpio_dir, set_lvds_pwrdwn_gpio,
    set_sysfs_gpio_output, set_sysfs_gpio_output_at,
};
/// Stock `3.0.35` pre-exported sysfs GPIO link name for `HW_WDI_GPIO` (`gpio84`).
pub const HW_WDI_ALIAS: &str = HW_WDI_ALIASES[0];
/// Stock `3.0.35` pre-exported sysfs GPIO link name for `HW_WDI_DISABLE_GPIO` (`gpio87`).
pub const HW_WDI_DISABLE_ALIAS: &str = HW_WDI_DISABLE_ALIASES[0];
/// Stock `3.0.35` USB Host1 hub VBUS enable alias (`gpio95`).
pub const USB_HOST1_PWR_ALIAS: &str = USB_HOST1_PWR_ALIASES[0];
/// Stock `3.0.35` USB OTG hub VBUS enable alias (`gpio111`).
pub const USB_OTG_PWR_ALIAS: &str = USB_OTG_PWR_ALIASES[0];
/// Primary Stock `3.0.35` sysfs GPIO link name created when `148` is written to
/// `/sys/class/gpio/export` (with a space; verified from `/jci/lvds/lvds_service`).
pub const LVDS_PWRDWN_ALIAS: &str = LVDS_PWRDWN_ALIASES[0];
/// Verified 37-byte write-only Mazda Gen-1 LVDS cold-wake + ~45% safe brightness sequence
/// (strictly TX-only on `/dev/ttymxc0`, `230400 8E1`, `CREAD=0`; zero touch RX!).
pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];
pub const LVDS_BRIGHTNESS_WAKE_SAFE: u16 = 4_500;
/// Inter-frame delay between individual UART frames on `/dev/ttymxc0` (`230400 8E1`).
pub const LVDS_FRAME_GAP_MS: u64 = 10;
/// Retry delay between Pass 1 and Pass 2 of the HDCP-off wake sequence (matches `mzd-boot`'s
/// silicon-proven `150 ms` retry so direct `mzd_boot.stock_pid1=1` Resume from warm Stock
/// `74.00.324A` (`HdcpModeStatus = 1`) never exhibits MAX9259 HDCP confetti snow).
pub const LVDS_WAKE_RETRY_DELAY_MS: u64 = 150;
/// Minimum `DO_LVDS_PWRDWN` (`gpio148` = MAX9259 `PWDNB`) LOW reset pulse duration (ms) used when
/// `wake_lvds_display_best_effort()` was not preceded by `blank_lvds_display_best_effort()`,
/// ensuring MAX9259 hardware-resets cleanly out of Stock `74.00.324A`'s latched HDCP cipher state.
pub const LVDS_PWRDWN_RESET_PULSE_MS: u64 = 30;
/// Number of complete 37-byte LVDS wake passes sent after `DO_LVDS_PWRDWN` release.
pub const LVDS_WAKE_PASSES: usize = 2;

/// Return `true` iff `wanted` appears as an exact whitespace-delimited token in
/// `/sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors`.
pub fn cpufreq_governor_supported(available_raw: &str, wanted: &str) -> bool {
    available_raw.split_whitespace().any(|tok| tok == wanted)
}

/// Encode the 11-byte Mazda Gen-1 write-only LVDS brightness frame (`0..=10_000`).
pub fn encode_lvds_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(10_000);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

/// Execute the silicon-proven two-pass write-only MAX9259/MAX9260 LVDS HDCP-off + brightness
/// wake sequence (`100 ms` GMSL lock settle -> Pass 1 `37 B` -> `150 ms` retry delay -> Pass 2
/// `37 B`). Pure cross-platform helper so unit tests can assert exact bytes and timing.
pub fn run_lvds_wake_passes<W, S>(brightness: u16, mut write_frame: W, mut sleep_ms: S) -> bool
where
    W: FnMut(&[u8]) -> bool,
    S: FnMut(u64),
{
    let bright = encode_lvds_brightness_cmd(brightness);
    let frames: [&[u8]; 5] = [
        &LVDS_SER_HDCP_OFF_CMD,
        &LVDS_DESER_HDCP_OFF_CMD,
        &LVDS_DESER_AUTO_RESET_CMD,
        &LVDS_NORMAL_MODE_CMD,
        &bright,
    ];
    sleep_ms(LVDS_GMSL_SETTLE_MS);
    for pass in 0..LVDS_WAKE_PASSES {
        if pass > 0 {
            sleep_ms(LVDS_WAKE_RETRY_DELAY_MS);
        }
        for frame in frames {
            if !write_frame(frame) {
                return false;
            }
            sleep_ms(LVDS_FRAME_GAP_MS);
        }
    }
    true
}

/// Return `true` when `cfg` needs `/dev/mmcblk0*` eMMC block devices in PID-1 (`PathAInstall`,
/// `PathAUninstall`, `Update` for `MZF1` `boot1` anchor, or `Uninstall` with `scrub_boot1=true`).
pub fn needs_mmc_modules(cfg: &FlashHelperConfig) -> bool {
    match cfg {
        FlashHelperConfig::PathAInstall { .. }
        | FlashHelperConfig::PathAUninstall { .. }
        | FlashHelperConfig::Update { .. }
        | FlashHelperConfig::Stage2Menu { .. } => true,
        FlashHelperConfig::Uninstall { scrub_boot1, .. } => *scrub_boot1,
    }
}

/// Resolve Stock's 4 eMMC/SDHCI `.ko` module paths (`mmc_core -> sdhci -> sdhci-platform ->
/// mmc_block`) inside `<rootfs_root>/lib/modules/` in exact dependency order.
pub fn resolve_mmc_module_paths(rootfs_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(
        &rootfs_root.join("lib/modules"),
        osrelease,
        &MMC_MODULE_REL_PATHS,
    )
}
/// Fixed Renesas VIP SPI full-duplex frame length (bytes).
pub const VIP_FRAME_LEN: usize = 20;

/// Renesas VIP SPI control frames (byte 19 is `0x00`, NOT checksummed).
pub const VIP_FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const VIP_FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const VIP_FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Verified Renesas VIP SPI keepalive MsgIDs (`10-bit` on RX, LE `u16` on wire).
pub const VIP_MSG_SYS_HELLO: u16 = 0x0002;
pub const VIP_MSG_HB_RESP: u16 = 0x0030;
pub const VIP_MSG_HB_REQ: u16 = 0x0031;
pub const VIP_MSG_POWER_HOLD: u16 = 0x0043;
pub const VIP_MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const VIP_MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const VIP_MSG_ALL_BUTTONS_RELEASED: u16 = 0x008a;
pub const VIP_MSG_CMD_PUSH_ALT: u16 = 0x009e;
pub const VIP_MSG_CMD_PUSH: u16 = 0x00ab;
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;

/// Enforce that VIP keepalive ONLY ever opens `/dev/spidev1.0` (`ecspi2`), never `spidev0.*` (SPI NOR).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), OptionA2Error> {
    if path != VIP_SPI_DEV {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-VIP SPI device `{path}` (only `{VIP_SPI_DEV}` is permitted; SPI NOR forbidden)"
        )));
    }
    Ok(())
}

/// Return `true` when `cfg` performs a long FlashFX NAND write (`> 20 s` Renesas VIP MCU WDT):
/// `action=update` (`~28 s`) and `action=uninstall --restore-erased-fill` (`~23 s`) MUST have
/// active VIP SPI keepalive (fail-closed if unavailable), while fast 512 B Sector-0 `uninstall`
/// (`~3.3 s`) can still succeed as an emergency undo if `spidev.ko` is absent.
pub fn requires_vip_keepalive(cfg: &FlashHelperConfig) -> bool {
    match cfg {
        FlashHelperConfig::Update { .. }
        | FlashHelperConfig::PathAInstall { .. }
        | FlashHelperConfig::PathAUninstall { .. }
        | FlashHelperConfig::Stage2Menu { .. } => true,
        FlashHelperConfig::Uninstall {
            restore_erased_fill,
            ..
        } => *restore_erased_fill,
    }
}

/// 8-bit wrapping sum checksum over bytes `0..19` of a Renesas VIP SPI data frame.
pub fn vip_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Encode a 20-byte Renesas VIP SPI data frame (`[id_lo, id_hi, len, payload.., 0.., sum]`).
pub fn encode_vip_frame(msg_id: u16, payload: &[u8]) -> [u8; VIP_FRAME_LEN] {
    let mut frame = [0u8; VIP_FRAME_LEN];
    let id = msg_id.to_le_bytes();
    frame[0] = id[0];
    frame[1] = id[1];
    let len = payload.len().min(16);
    frame[2] = len as u8;
    frame[3..3 + len].copy_from_slice(&payload[..len]);
    frame[19] = vip_checksum(&frame[..19]);
    frame
}

/// Decoded 20-byte Renesas VIP SPI RX frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipRxFrame {
    Idle,
    Ack,
    Nack,
    Data { msg_id: u16, len: u8 },
    BadChecksum,
}

/// Decode a 20-byte Renesas VIP SPI RX frame (matching `greenlight-hal-mazda-gen1::vip::decode_rx`).
pub fn decode_vip_rx(raw: &[u8; VIP_FRAME_LEN]) -> VipRxFrame {
    if raw[0] == 0x00 && raw[1] == 0x00 {
        return VipRxFrame::Idle;
    }
    if raw[0] == 0xc1 && raw[1] == 0x03 {
        return VipRxFrame::Ack;
    }
    if raw[0] == 0xc2 && raw[1] == 0x03 {
        return VipRxFrame::Nack;
    }
    if raw[19] != vip_checksum(&raw[..19]) {
        return VipRxFrame::BadChecksum;
    }
    let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
    let len = raw[2].min(16);
    VipRxFrame::Data { msg_id, len }
}

/// Minimal, zero-dependency Renesas VIP SPI stop-and-wait keepalive state machine (`#56`).
#[derive(Debug, Default)]
pub struct VipLinkMini {
    tx_queue: std::collections::VecDeque<[u8; VIP_FRAME_LEN]>,
    in_flight: Option<[u8; VIP_FRAME_LEN]>,
    awaiting_ack: bool,
    send_count: u8,
    tx_ctrl_kind: u8, // 0=none, 1=ACK, 2=NACK
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub rx_bad_csum: u64,
    pub hb_queued: u64,
    pub transfers: u64,
    pub cs_change: u8,
    cs_fallback_done: bool,
    ok_held: bool,
    pub ok_presses: u64,
}

impl VipLinkMini {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue_frame(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    /// Queue the exact 6-frame Renesas VIP startup handshake (`0x0030` HB_RESP first!).
    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue_heartbeat();
        self.enqueue_frame(encode_vip_frame(VIP_MSG_POWER_HOLD, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.enqueue_frame(encode_vip_frame(VIP_MSG_HB_RESP, &[]));
        self.hb_queued = self.hb_queued.saturating_add(1);
    }

    /// Select the next 20-byte TX frame and whether it is a data frame expecting ACK.
    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (VIP_FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (VIP_FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none()
                && let Some(frame) = self.tx_queue.pop_front()
            {
                self.in_flight = Some(frame);
                self.send_count = 0;
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    /// Process a 20-byte RX frame from `SPI_IOC_MESSAGE(1)`, updating ACK/HB state and
    /// triggering automatic `cs_change = 0 -> 1` fallback if Stock `3.0.35` `spi_imx` produces
    /// zero ACKs/valid frames across the first 12 transfers.
    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipRxFrame {
        self.transfers = self.transfers.saturating_add(1);
        let decoded = decode_vip_rx(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipRxFrame::Ack) || self.send_count > 1);

        match decoded {
            VipRxFrame::Idle => self.tx_ctrl_kind = 0,
            VipRxFrame::Ack => {
                self.rx_acks = self.rx_acks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::Nack => {
                self.rx_nacks = self.rx_nacks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::BadChecksum => {
                self.rx_bad_csum = self.rx_bad_csum.saturating_add(1);
                self.tx_ctrl_kind = 2;
            }
            VipRxFrame::Data { msg_id, len } => {
                self.rx_valid = self.rx_valid.saturating_add(1);
                self.tx_ctrl_kind = 1;
                if msg_id == VIP_MSG_HB_REQ {
                    self.enqueue_heartbeat();
                } else if msg_id == VIP_MSG_SYS_HELLO {
                    self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
                } else if msg_id == VIP_MSG_ALL_BUTTONS_RELEASED {
                    self.ok_held = false;
                } else if msg_id == VIP_MSG_CMD_PUSH || msg_id == VIP_MSG_CMD_PUSH_ALT {
                    let pressed = if len > 0 { raw[3] != 0 } else { true };
                    if pressed {
                        if !self.ok_held {
                            self.ok_held = true;
                            self.ok_presses = self.ok_presses.saturating_add(1);
                        }
                    } else {
                        self.ok_held = false;
                    }
                }
            }
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }
        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        // Adaptive Stock 3.0.35 spi_imx fallback: if 12 transfers return 0 ACKs and 0 valid
        // frames under cs_change=0, flip to cs_change=1 (matching Stock vim_app) and re-handshake!
        if !self.cs_fallback_done && self.transfers >= 12 && self.rx_acks == 0 && self.rx_valid == 0
        {
            self.cs_fallback_done = true;
            self.cs_change = 1;
            self.in_flight = None;
            self.awaiting_ack = false;
            self.send_count = 0;
            self.tx_queue.clear();
            self.enqueue_startup_handshake();
        }

        decoded
    }
}

/// Summary counters logged when `VipKeepaliveGuard` joins cleanly before PID-1 reboot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VipKeepaliveStats {
    pub transfers: u64,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub hb_queued: u64,
    pub wdi_kicks: u64,
    pub cs_change: u8,
}

fn resolve_module_set(modules_root: &Path, osrelease: &str, rel_paths: &[&str]) -> Vec<PathBuf> {
    let has_all_mods = |base: &Path| -> Option<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(rel_paths.len());
        for rel in rel_paths {
            let p = base.join(rel);
            let meta = std::fs::symlink_metadata(&p).ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            paths.push(p);
        }
        Some(paths)
    };

    let primary = modules_root.join(osrelease);
    if let Some(found) = has_all_mods(&primary) {
        return found;
    }
    if osrelease != "3.0.35" {
        let fallback_3035 = modules_root.join("3.0.35");
        if let Some(found) = has_all_mods(&fallback_3035) {
            return found;
        }
    }
    if let Ok(rd) = std::fs::read_dir(modules_root) {
        let mut entries: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .collect();
        entries.sort();
        for dir in entries {
            if let Some(found) = has_all_mods(&dir) {
                return found;
            }
        }
    }
    rel_paths.iter().map(|rel| primary.join(rel)).collect()
}

/// Resolve Stock's 3 FlashFX `.ko` module paths under `modules_root` (`/lib/modules`), checking:
/// 1. `<modules_root>/<osrelease>/kernel/datalight/...`
/// 2. `<modules_root>/3.0.35/kernel/datalight/...` (handles `-localversion` kernel suffixes)
/// 3. Deterministic sorted scan of `<modules_root>/*` for any firmware revision directory that
///    contains all 3 non-symlink regular `.ko` files.
pub fn resolve_flashfx_module_paths(modules_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(modules_root, osrelease, &FLASHFX_MODULE_REL_PATHS)
}

/// Resolve Stock's 3 `relfs` `.ko` module paths (`relos.ko`, `reliance.ko`, `relfs.ko`).
pub fn resolve_relfs_module_paths(modules_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(modules_root, osrelease, &RELFS_MODULE_REL_PATHS)
}

/// Resolve Stock's 3 `ext4` `.ko` module paths (`mbcache.ko`, `jbd2/jbd2.ko`, `ext4/ext4.ko`)
/// inside `<rootfs_root>/lib/modules/` in exact dependency order (P0-3).
pub fn resolve_ext4_module_paths(rootfs_root: &Path, osrelease: &str) -> Vec<PathBuf> {
    resolve_module_set(
        &rootfs_root.join("lib/modules"),
        osrelease,
        &EXT4_MODULE_REL_PATHS,
    )
}

/// Resolve a kernel module and its transitive dependencies in `insmod` order (dependencies first,
/// target last) by parsing Stock's `/lib/modules/<release>/modules.dep`. Rejects `..`, absolute
/// paths, and symlinks; returns empty when `modules.dep` or `target_ko_name` is absent.
pub fn resolve_modules_dep_chain(
    rootfs_root: &Path,
    osrelease: &str,
    target_ko_name: &str,
) -> Vec<PathBuf> {
    let modules_root = rootfs_root.join("lib/modules");
    let mut dirs: Vec<PathBuf> = vec![modules_root.join(osrelease)];
    if osrelease != "3.0.35" {
        dirs.push(modules_root.join("3.0.35"));
    }
    if let Ok(rd) = std::fs::read_dir(&modules_root) {
        let mut extra: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .filter(|p| !dirs.contains(p))
            .collect();
        extra.sort();
        dirs.extend(extra);
    }

    let safe_rel = |s: &str| -> Option<String> {
        let trimmed = s.trim();
        let rel = trimmed.strip_prefix('/').unwrap_or(trimmed);
        // Reject traversal or non-relative module entries outside `kernel/`.
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || rel.contains("..")
            || rel.contains('\\')
            || !rel.ends_with(".ko")
        {
            return None;
        }
        Some(rel.to_string())
    };

    for dir in dirs {
        let dep_path = dir.join("modules.dep");
        let Ok(dep_meta) = std::fs::symlink_metadata(&dep_path) else {
            continue;
        };
        if !dep_meta.file_type().is_file() || dep_meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(txt) = std::fs::read_to_string(&dep_path) else {
            continue;
        };
        let mut dep_map: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        let mut target_key: Option<String> = None;
        for line in txt.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((lhs, rhs)) = line.split_once(':') else {
                continue;
            };
            let Some(mod_rel) = safe_rel(lhs) else {
                continue;
            };
            let deps: Vec<String> = rhs.split_whitespace().filter_map(safe_rel).collect();
            if target_key.is_none()
                && Path::new(&mod_rel).file_name().and_then(|n| n.to_str()) == Some(target_ko_name)
            {
                target_key = Some(mod_rel.clone());
            }
            dep_map.insert(mod_rel, deps);
        }

        let Some(root_key) = target_key else {
            continue;
        };

        // Post-order DFS (dependencies first, target last) with cycle protection.
        fn visit(
            key: &str,
            map: &std::collections::BTreeMap<String, Vec<String>>,
            visiting: &mut std::collections::BTreeSet<String>,
            visited: &mut std::collections::BTreeSet<String>,
            order: &mut Vec<String>,
        ) {
            if visited.contains(key) || !visiting.insert(key.to_string()) {
                return;
            }
            if let Some(deps) = map.get(key) {
                for d in deps {
                    visit(d, map, visiting, visited, order);
                }
            }
            visiting.remove(key);
            if visited.insert(key.to_string()) {
                order.push(key.to_string());
            }
        }

        let mut visiting = std::collections::BTreeSet::new();
        let mut visited = std::collections::BTreeSet::new();
        let mut order = Vec::new();
        visit(&root_key, &dep_map, &mut visiting, &mut visited, &mut order);

        let mut resolved = Vec::with_capacity(order.len());
        let mut all_regular = !order.is_empty();
        for rel in order {
            let full = dir.join(&rel);
            match std::fs::symlink_metadata(&full) {
                Ok(m) if m.file_type().is_file() => resolved.push(full),
                _ => {
                    all_regular = false;
                    break;
                }
            }
        }
        if all_regular {
            return resolved;
        }
    }
    Vec::new()
}

/// Resolve the user's own `spidev.ko` inside a read-only mounted Stock rootfs (`<root>/lib/modules/`),
/// checking `<osrelease>`, `"3.0.35"`, and a deterministic sorted scan of `<root>/lib/modules/*`.
/// Rejects symlinks and returns `None` when absent.
pub fn resolve_spidev_module_path(rootfs_root: &Path, osrelease: &str) -> Option<PathBuf> {
    let modules_root = rootfs_root.join("lib/modules");
    let check_dir = |base: &Path| -> Option<PathBuf> {
        let p = base.join(SPIDEV_MODULE_REL_PATH);
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if meta.file_type().is_file() {
            Some(p)
        } else {
            None
        }
    };
    if let Some(p) = check_dir(&modules_root.join(osrelease)) {
        return Some(p);
    }
    if osrelease != "3.0.35"
        && let Some(p) = check_dir(&modules_root.join("3.0.35"))
    {
        return Some(p);
    }
    if let Ok(rd) = std::fs::read_dir(&modules_root) {
        let mut entries: Vec<PathBuf> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().ok().is_some_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .collect();
        entries.sort();
        for dir in entries {
            if let Some(p) = check_dir(&dir) {
                return Some(p);
            }
        }
    }
    None
}

/// Synchronously flush kernel VFS/FAT32 metadata caches (`sync(2)` on Linux) and, when a scratch
/// block device path is known, open it `O_RDONLY | O_NOFOLLOW | O_CLOEXEC` and execute `fsync(fd)`
/// (`blkdev_fsync` -> `blkdev_issue_flush` / USB SCSI `SYNCHRONIZE CACHE`).
///
/// Mandatory on Stock Linux `3.0.35` `vfat`: `fsync(dir_fd)` does NOT flush renamed FAT32
/// directory entries, FAT allocation tables, or USB SCSI write caches within `vm.dirty_expire_centisecs`
/// (30 s). Failing to flush before mutating eMMC MBR or `/dev/ffx00` allows a hard power cut to
/// commit eMMC while rolling `MZD_RECOVERY/journal.toml` backward on USB.
pub fn sync_scratch_media_device(scratch_dev: Option<&Path>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    linux_sys::sync_all_filesystems();

    let Some(dev) = scratch_dev else {
        return Ok(());
    };
    let meta = std::fs::symlink_metadata(dev).map_err(|e| {
        let msg = format!("lstat scratch device {}: {e}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        msg
    })?;
    if meta.file_type().is_symlink() {
        let msg = format!("refusing symlinked scratch device {}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        return Err(msg);
    }
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(dev)
        .map_err(|e| {
            let msg = format!("open scratch device {} O_RDONLY: {e}", dev.display());
            eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
            msg
        })?;
    if let Err(e) = f.sync_all() {
        // EINVAL (22) or EOPNOTSUPP (95 on Linux, 45 on macOS) means the underlying device does
        // not support explicit flush ioctls; log loudly while preserving `sync()`'s flush. Real
        // I/O or disconnect errors (EIO, ENODEV, ENXIO, EROFS, etc.) MUST fail closed!
        let raw = e.raw_os_error();
        let unsupported = if cfg!(target_os = "linux") {
            matches!(raw, Some(22) | Some(95))
        } else {
            matches!(raw, Some(22) | Some(45))
        };
        if unsupported {
            eprintln!(
                "GL_SCRATCH_SYNC_WARN: fsync({}) unsupported (errno={:?}): {e} (kernel sync() completed)",
                dev.display(),
                raw
            );
            return Ok(());
        }
        let msg = format!("fsync scratch device {}: {e}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        return Err(msg);
    }
    Ok(())
}

/// Execute the full Stock 3.0.35 PID-1 clean-room Flash-Helper sequence on Linux.
#[cfg(target_os = "linux")]
pub fn run_as_pid1() -> ! {
    use std::time::Duration;

    let _ = std::fs::create_dir_all("/proc");
    let _ = std::fs::create_dir_all("/sys");
    let _ = std::fs::create_dir_all("/dev");

    let _ = linux_sys::mount_fs("none", "/proc", "proc", 0, "");
    let _ = linux_sys::mount_fs("none", "/sys", "sysfs", 0, "");
    let _ = linux_sys::mount_fs("none", "/dev", "devtmpfs", 0, "size=8M");
    linux_sys::attach_console();

    println!("GL_FLASH_HELPER_START: pid=1");

    // Parse and validate action.env up front before mounting/loading extra modules.
    // When invoked as `rdinit=/mzd-boot` without `/gl-fh/action.env`, enter interactive Pure-Stock
    // Stage 2 `mzd-boot` menu directly!
    let action_env_path = Path::new(DEFAULT_ACTION_ENV_PATH);
    let cfg = if action_env_path.exists() {
        match load_action_env(action_env_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("GL_FLASH_HELPER_FAIL: {e}");
                linux_sys::sync_and_reboot();
            }
        }
    } else {
        FlashHelperConfig::Stage2Menu {
            initial_screen: crate::stage2_menu::Stage2InitialScreen::Menu,
            factory_sector0_path: None,
            boot1_path: None,
            expected_stock_sha256: None,
            carrier_bin_path: None,
            kexec_module_path: None,
            bench_stdin: false,
            cancel_exits_to_stock: false,
        }
    };

    let is_stage2_menu = matches!(&cfg, FlashHelperConfig::Stage2Menu { .. });
    let (fb_kind, fb_os_name) = match &cfg {
        FlashHelperConfig::Uninstall { os_name, .. }
        | FlashHelperConfig::PathAUninstall { os_name, .. } => {
            (FbProgressKind::Uninstalling, os_name.as_str())
        }
        FlashHelperConfig::Update { os_name, .. }
        | FlashHelperConfig::PathAInstall { os_name, .. } => {
            (FbProgressKind::Installing, os_name.as_str())
        }
        FlashHelperConfig::Stage2Menu { .. } => (FbProgressKind::Installing, "mzd-boot"),
    };
    let is_path_a = matches!(
        &cfg,
        FlashHelperConfig::PathAInstall { .. } | FlashHelperConfig::PathAUninstall { .. }
    );
    let need_storage_mods = is_path_a || is_stage2_menu;
    let need_mmc = needs_mmc_modules(&cfg);

    // Match Stock `/init` (`0x8c1c`): trigger deferred platform device init before loading FlashFX.
    let _ = std::fs::write("/proc/deferred_init", b"1");

    // Request `performance` cpufreq governor (996 MHz vs 396 MHz) early if exposed by Stock 3.0.35.
    linux_sys::set_cpu_performance_governor_best_effort();

    // Raise Stock 3.0.35 USB hub VBUS power rails early when Path A or Stage 2 menu needs USB media
    // (`kexec_stock_shim.S` / `oc_kexec_jump_tramp.S` drops DO_HOST1_PWR/DO_OTG_PWR=0 to reset hubs).
    if need_storage_mods {
        linux_sys::enable_usb_hub_power_best_effort();
    }

    // Blank MAX9259 LVDS backlight (PWM=0) BEFORE opening/unblanking `/dev/fb0` so warm kexec
    // from Stock 74.00.324A (`HdcpModeStatus=1` + 50% backlight) transitions cleanly
    // `Stock -> solid black -> crisp Stage 2 UI` with 0 ms of HDCP confetti snow!
    linux_sys::blank_lvds_display_best_effort();

    // Open, zero-fill black, and unblank `/dev/fb0`. For batch flash-helper actions, immediately
    // blit 0% "Preparing" and wake MAX9259 LVDS; for interactive Stage 2 Menu, keep LVDS dark
    // until the menu paints its exact first screen (MainMenu / ConfirmInstall / Recovery) so the
    // driver sees zero intermediate flash or HDCP snow!
    let _ = linux_sys::wait_char_dev(
        Path::new("/dev/fb0"),
        "/sys/class/graphics/fb0/dev",
        10,
        Duration::from_millis(50),
    );
    let mut fb_prog = Fb0ProgressPresenter::open_best_effort();
    println!(
        "GL_FLASH_HELPER_FB0: {}",
        if fb_prog.is_active() { "ok" } else { "none" }
    );
    if !is_stage2_menu {
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: fb_kind,
            os_name: fb_os_name,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: is_path_a,
            done: false,
            tip: None,
        });
        if fb_prog.is_active() {
            std::thread::sleep(Duration::from_millis(120));
        }
        linux_sys::wake_lvds_display_best_effort();
    }

    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "3.0.35".to_string());

    // Exact verified dependency order from Stock 74.00.324A initrd `/init`:
    // ffxos.ko (depends=) -> flashfx.ko (depends=ffxos) -> ffxblk.ko (depends=flashfx).
    let mods = resolve_flashfx_module_paths(Path::new("/lib/modules"), &release);
    for mpath in &mods {
        if let Err(e) = linux_sys::insmod_file(mpath) {
            let err_msg = format!("insmod {}: {e}", mpath.display());
            eprintln!("GL_FLASH_HELPER_FAIL: {err_msg}");
            let copy = crate::fb_progress::classify_pid1_error(fb_kind, &err_msg, false);
            linux_sys::wait_error_and_reboot(&mut fb_prog, None, &copy, is_stage2_menu);
        }
        println!("GL_FLASH_HELPER_INSMOD_OK: {}", mpath.display());
    }

    // Wait up to 5 s for `/dev/ffx00` (with SYS_mknodat fallback from `/sys/block/ffx00/dev`).
    let ffx_path = Path::new("/dev/ffx00");
    if !linux_sys::wait_block_dev(
        ffx_path,
        "/sys/block/ffx00/dev",
        50,
        Duration::from_millis(100),
    ) {
        let err_msg = "/dev/ffx00 did not appear within 5 s";
        eprintln!("GL_FLASH_HELPER_FAIL: {err_msg}");
        let copy = crate::fb_progress::classify_pid1_error(fb_kind, err_msg, false);
        linux_sys::wait_error_and_reboot(&mut fb_prog, None, &copy, is_stage2_menu);
    }

    // Two-phase Stock module bring-up via strictly read-only `/dev/ffx01p1` relfs mount:
    //   Phase A: load ONLY `spidev.ko` -> IMMEDIATELY start background Renesas VIP SPI 0x0030 +
    //            DO_WDI keepalive thread so slow eMMC/USB driver probes can NEVER race the 20 s
    //            VIP watchdog (Phase 5 P1)!
    //   Phase B: with VIP keepalive already running, load `mmc`/`ext4`/`vfat`/`usb-storage` and
    //            unconditionally unmount `/newroot` BEFORE any `/dev/ffx00` write!
    let need_vip = requires_vip_keepalive(&cfg);
    let vip_guard = match linux_sys::load_stock_modules_and_start_vip(
        &release,
        need_mmc,
        need_storage_mods,
        need_vip,
    ) {
        Ok(g) => g,
        Err((maybe_guard, e)) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            let copy = crate::fb_progress::classify_pid1_error(fb_kind, &e, false);
            linux_sys::wait_error_and_reboot(&mut fb_prog, maybe_guard, &copy, is_stage2_menu);
        }
    };

    if let FlashHelperConfig::Stage2Menu {
        initial_screen,
        factory_sector0_path,
        boot1_path,
        expected_stock_sha256,
        carrier_bin_path,
        kexec_module_path,
        bench_stdin,
        cancel_exits_to_stock,
    } = cfg
    {
        linux_sys::run_pid1_stage2_menu(
            fb_prog,
            vip_guard,
            initial_screen,
            factory_sector0_path,
            boot1_path,
            expected_stock_sha256,
            carrier_bin_path,
            kexec_module_path,
            bench_stdin,
            cancel_exits_to_stock,
        );
    }

    let auth = WriteSafetyAuth {
        allow_regular_file: false,
        human_signoff_and_backup: true,
        confirmed_device_size: crate::probe_ffx00_size_bytes(ffx_path).ok(),
    };

    let (run_res, scratch_dev_used, recovery_in_progress) = if is_path_a {
        linux_sys::execute_pid1_path_a(&cfg, ffx_path, auth, &mut fb_prog, fb_kind)
    } else {
        if need_mmc {
            let _ = linux_sys::wait_block_dev(
                Path::new(DEFAULT_BOOT1_DEVICE),
                "/sys/block/mmcblk0boot1/dev",
                20,
                Duration::from_millis(100),
            );
        }
        // Keep VIP SPI 0x0030 + DO_WDI watchdogs fed continuously throughout multi-minute
        // p1 copies / NAND writes: calm proportional-Inter /dev/fb0 progress!
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: fb_kind,
            os_name: fb_os_name,
            pct: 48,
            step_label: match fb_kind {
                FbProgressKind::Installing => "Installing",
                FbProgressKind::Uninstalling => "Restoring",
            },
            eta_label: None,
            multi_minute_p1_copy: matches!(
                &cfg,
                FlashHelperConfig::Uninstall {
                    restore_erased_fill: true,
                    ..
                }
            ),
            done: false,
            tip: None,
        });
        (
            execute_flash_helper_action(&cfg, ffx_path, auth),
            None,
            false,
        )
    };

    match run_res {
        Ok(rep) => {
            println!("GL_FLASH_HELPER_OK: action={} {}", rep.action, rep.detail);
            linux_sys::wait_complete_and_reboot(
                &mut fb_prog,
                vip_guard,
                fb_kind,
                scratch_dev_used.as_deref(),
            );
        }
        Err(e) => {
            let err_str = e.to_string();
            eprintln!("GL_FLASH_HELPER_FAIL: {err_str}");
            let copy =
                crate::fb_progress::classify_pid1_error(fb_kind, &err_str, recovery_in_progress);
            linux_sys::wait_error_and_reboot(&mut fb_prog, vip_guard, &copy, false);
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux_sys {
    use super::{
        DEFAULT_BOOT1_DEVICE, DiskGeometry, Fb0ProgressPresenter, FbProgressKind,
        FlashHelperConfig, FlashHelperExecReport, HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES,
        HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, LVDS_BRIGHTNESS_WAKE_SAFE, LVDS_PWRDWN_RESET_PULSE_MS,
        LVDS_WAKE_PASSES, MIN_SCRATCH_FREE_BYTES, MzdBootPayloadSpec, OptionA2Error,
        PathAInstallOptions, PathAOps, PathAProgressPhase, PathAUninstallOptions, ProgressEmitKind,
        ProgressEmitThrottle, RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE,
        RELFS_BULK_RESTORE_MOUNT_OPTS, RecoveryOperation, RecoveryStage, RootfsSource,
        ScratchMediaKind, ShrinkPolicy, SlotBootMode, SlotOsInstallSpec, USB_HOST1_PWR_ALIASES,
        USB_HOST1_PWR_GPIO, USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO,
        USB_STORAGE_OPTIONAL_MODULE_REL_PATHS, VFAT_OPTIONAL_MODULE_REL_PATHS, VIP_FRAME_LEN,
        VIP_IRQ_GPIO, VIP_SPI_DEV, VIP_SPI_MODE, VIP_SPI_SPEED_HZ, VipKeepaliveStats, VipLinkMini,
        WriteSafetyAuth, blkpg, build_fsck_relfs_args, build_mkfs_ext4_args, build_mkfs_relfs_args,
        cpufreq_governor_supported, encode_lvds_brightness_cmd, execute_path_a_install_or_resume,
        execute_path_a_uninstall_or_resume, find_exported_sysfs_gpio_dir, load_recovery_journal,
        parse_elf_pt_interp, probe_scratch_directory, resolve_ext4_module_paths,
        resolve_mmc_module_paths, resolve_modules_dep_chain, resolve_relfs_module_paths,
        resolve_spidev_module_path, resolve_under_root, run_lvds_wake_passes, set_lvds_pwrdwn_gpio,
        set_sysfs_gpio_output, validate_relfs_mount_opts, validate_vip_spi_dev,
    };
    use mzd_boot_menu::hw_linux::{
        SysfsDevKind, ensure_dev_node_major_minor, wait_dev_node_from_sysfs,
    };
    use std::ffi::{CString, c_char, c_int, c_long, c_ulong, c_void};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    const O_RDWR: c_int = 2;
    const O_NOCTTY: c_int = 0o400;
    const EEXIST: i32 = 17;
    const LINUX_REBOOT_CMD_RESTART: c_int = 0x0123_4567;
    pub(crate) const MS_RDONLY: c_ulong = 0x0001;
    pub(crate) const MS_REMOUNT: c_ulong = 0x0020;
    pub(crate) const MS_NOATIME: c_ulong = 0x0400;
    const ENOENT_ERRNO: i32 = 2;
    const EINVAL_ERRNO: i32 = 22;
    const POLLPRI: i16 = 0x0002;
    const POLLERR: i16 = 0x0008;

    const SPI_IOC_WR_MODE: usize = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: usize = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: usize = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: usize = 0x4020_6b00;

    // Linux kernel UAPI termios ioctls & flags (verified via arm-linux-gnueabihf-gcc
    // <asm/termbits.h> & <asm/ioctls.h> — identical across glibc and musl!).
    const TCGETS: usize = 0x5401;
    const TCSETS: usize = 0x5402;
    const B230400: u32 = 0o010003;
    const CBAUD: u32 = 0o010017;
    const CSIZE: u32 = 0o000060;
    const CS8: u32 = 0o000060;
    const PARENB: u32 = 0o000400;
    const PARODD: u32 = 0o001000;
    const CSTOPB: u32 = 0o000100;
    const CLOCAL: u32 = 0o004000;
    const CREAD: u32 = 0o000200;
    const CRTSCTS: u32 = 0o20000000000;

    #[repr(C)]
    struct KernelTermios {
        c_iflag: u32,
        c_oflag: u32,
        c_cflag: u32,
        c_lflag: u32,
        c_line: u8,
        c_cc: [u8; 19],
    }

    const _: () = assert!(std::mem::size_of::<KernelTermios>() == 36);

    #[cfg(target_arch = "arm")]
    const SYS_INIT_MODULE: c_long = 128;
    #[cfg(target_arch = "x86_64")]
    const SYS_INIT_MODULE: c_long = 175;
    #[cfg(target_arch = "aarch64")]
    const SYS_INIT_MODULE: c_long = 105;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: i16,
        revents: i16,
    }

    #[repr(C)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        pad: [u8; 4],
    }

    const _: () = assert!(std::mem::size_of::<SpiIocTransfer>() == 32);

    unsafe extern "C" {
        pub(super) fn getpid() -> c_int;
        fn mount(
            source: *const c_char,
            target: *const c_char,
            fstype: *const c_char,
            flags: c_ulong,
            data: *const c_void,
        ) -> c_int;
        fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn ioctl(fd: c_int, request: usize, ...) -> c_int;
        fn sync();
        fn reboot(cmd: c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn syscall(num: c_long, ...) -> c_long;
    }

    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;
    const O_NONBLOCK: c_int = 0o4000;

    pub(crate) fn mount_fs(
        source: &str,
        target: &str,
        fstype: &str,
        flags: c_ulong,
        data: &str,
    ) -> Result<(), String> {
        let c_src = CString::new(source).map_err(|_| "invalid mount source".to_string())?;
        let c_tgt = CString::new(target).map_err(|_| "invalid mount target".to_string())?;
        let c_fs = CString::new(fstype).map_err(|_| "invalid mount fstype".to_string())?;
        let c_data = CString::new(data).map_err(|_| "invalid mount data".to_string())?;
        // SAFETY: All pointers are valid NUL-terminated CStrings for the duration of the call.
        let rc = unsafe {
            mount(
                c_src.as_ptr(),
                c_tgt.as_ptr(),
                c_fs.as_ptr(),
                flags,
                if data.is_empty() {
                    std::ptr::null()
                } else {
                    c_data.as_ptr().cast::<c_void>()
                },
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!(
                "mount({source}, {target}, {fstype}) failed: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    pub(crate) fn umount_path(target: &str) {
        let path = Path::new(target);
        if let Err(err) = mzd_boot_menu::hw_linux::umount2_rcu_safe(path, 0)
            && !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO))
            && let Err(det_err) =
                mzd_boot_menu::hw_linux::umount2_rcu_safe(path, mzd_boot_menu::hw_linux::MNT_DETACH)
            && !matches!(det_err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO))
        {
            eprintln!(
                "GL_FLASH_HELPER_UMOUNT_WARN: umount({target}) failed: {err}; MNT_DETACH failed: {det_err}"
            );
        }
    }

    pub(crate) fn wait_block_dev(
        dev_path: &Path,
        sysfs_dev_path: &str,
        attempts: usize,
        delay: Duration,
    ) -> bool {
        match wait_dev_node_from_sysfs(
            dev_path,
            Path::new(sysfs_dev_path),
            SysfsDevKind::Block,
            attempts,
            delay,
        ) {
            Ok(ready) => ready,
            Err(e) => {
                eprintln!("GL_FLASH_HELPER_DEV_ERR: {}: {e}", dev_path.display());
                false
            }
        }
    }

    pub(super) fn wait_char_dev(
        dev_path: &Path,
        sysfs_dev_path: &str,
        attempts: usize,
        delay: Duration,
    ) -> bool {
        match wait_dev_node_from_sysfs(
            dev_path,
            Path::new(sysfs_dev_path),
            SysfsDevKind::Char,
            attempts,
            delay,
        ) {
            Ok(ready) => ready,
            Err(e) => {
                eprintln!("GL_FLASH_HELPER_DEV_ERR: {}: {e}", dev_path.display());
                false
            }
        }
    }

    fn is_fs_registered(fstype: &str) -> bool {
        let Ok(txt) = std::fs::read_to_string("/proc/filesystems") else {
            return false;
        };
        txt.lines()
            .any(|line| line.split_whitespace().last() == Some(fstype))
    }

    pub(crate) fn is_mountpoint_active(target: &str) -> bool {
        let Ok(txt) = std::fs::read_to_string("/proc/mounts") else {
            return false;
        };
        let norm = target.trim_end_matches('/');
        txt.lines().any(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|mp| mp.trim_end_matches('/') == norm)
        })
    }

    fn umount_strict(target: &str, ctx: &str) -> Result<(), OptionA2Error> {
        if !is_mountpoint_active(target) {
            return Ok(());
        }
        mzd_boot_menu::hw_linux::umount2_rcu_safe(Path::new(target), 0)
            .map_err(|e| OptionA2Error::Io(format!("{ctx}: umount({target}) failed: {e}")))?;
        if is_mountpoint_active(target) {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "{ctx}: {target} remained mounted after umount"
            )));
        }
        Ok(())
    }

    fn try_insmod_optional_set(rootfs_root: &Path, release: &str, rels: &[&str]) {
        let mods_root = rootfs_root.join("lib/modules");
        for rel in rels {
            for cand_dir in [mods_root.join(release), mods_root.join("3.0.35")] {
                let p = cand_dir.join(rel);
                if let Ok(m) = std::fs::symlink_metadata(&p)
                    && m.file_type().is_file()
                {
                    match insmod_file(&p) {
                        Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", p.display()),
                        Err(e) => eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", p.display()),
                    }
                    break;
                }
            }
        }
    }

    /// Two-phase Stock module bring-up via strictly read-only `/dev/ffx01p1` relfs mount
    /// (`MS_RDONLY | MS_NOATIME`):
    /// 1. **Phase A (fast VIP bring-up):** Load `spidev.ko`, wait for `/dev/spidev1.0`, and
    ///    IMMEDIATELY start [`VipKeepaliveGuard`] so Renesas VIP SPI `0x0030` + `DO_WDI` is
    ///    already feeding the 20 s hardware watchdog BEFORE any slow eMMC/USB driver probes.
    /// 2. **Phase B (storage modules under live VIP protection):** Load eMMC (`mmc_core -> sdhci ->
    ///    sdhci-platform -> mmc_block`) and Path A (`mbcache -> jbd2 -> ext4`, optional `vfat`,
    ///    `usb-storage`) modules, then unconditionally unmount `/newroot` via [`RoStockRootGuard`]
    ///    BEFORE returning (guaranteeing `/newroot` is NEVER mounted during `/dev/ffx00` writes!).
    pub(super) fn load_stock_modules_and_start_vip(
        release: &str,
        need_mmc_mods: bool,
        need_path_a_mods: bool,
        need_vip: bool,
    ) -> Result<Option<VipKeepaliveGuard>, (Option<VipKeepaliveGuard>, String)> {
        let spi_path = Path::new(VIP_SPI_DEV);
        let spi_ready = std::fs::symlink_metadata(spi_path)
            .map(|m| m.file_type().is_char_device())
            .unwrap_or(false);

        if spi_ready && !need_mmc_mods && !need_path_a_mods {
            return match VipKeepaliveGuard::start() {
                Ok(g) => {
                    println!("GL_FLASH_HELPER_VIP_STARTED: dev={VIP_SPI_DEV} required={need_vip}");
                    Ok(Some(g))
                }
                Err(e) if need_vip => Err((
                    None,
                    format!("VIP SPI keepalive required for long flash (>20s WDT): {e}"),
                )),
                Err(e) => {
                    eprintln!(
                        "GL_FLASH_HELPER_VIP_WARN: {e} (proceeding with fast 512 B Sector-0 revert)"
                    );
                    Ok(None)
                }
            };
        }

        if !is_fs_registered("relfs") {
            let relfs_mods = resolve_relfs_module_paths(Path::new("/lib/modules"), release);
            for mpath in &relfs_mods {
                insmod_file(mpath)
                    .map_err(|e| (None, format!("insmod {}: {e}", mpath.display())))?;
                println!("GL_FLASH_HELPER_INSMOD_OK: {}", mpath.display());
            }
        }

        let root_dev = Path::new("/dev/ffx01p1");
        if !wait_block_dev(
            root_dev,
            "/sys/block/ffx01/ffx01p1/dev",
            30,
            Duration::from_millis(100),
        ) {
            return Err((None, "/dev/ffx01p1 did not appear within 3 s".to_string()));
        }

        let newroot = Path::new("/newroot");
        if let Ok(m) = std::fs::symlink_metadata(newroot)
            && m.file_type().is_symlink()
        {
            return Err((None, "refusing symlink /newroot".to_string()));
        }

        // RAII read-only mount (`MS_RDONLY | MS_NOATIME`): guarantees `/newroot` is ALWAYS
        // unmounted on every exit path before any `/dev/ffx00` write or reboot!
        let ro_root = RoStockRootGuard::mount().map_err(|e| (None, e.to_string()))?;

        // --- Phase A: load spidev.ko FIRST and start VIP SPI + DO_WDI immediately! ---
        let spidev_res: Result<(), String> = if spi_ready {
            Ok(())
        } else {
            match resolve_spidev_module_path(newroot, release) {
                Some(ko) => insmod_file(&ko)
                    .map(|()| println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()))
                    .map_err(|e| format!("insmod {}: {e}", ko.display()))
                    .and_then(|()| {
                        if wait_char_dev(
                            spi_path,
                            "/sys/class/spidev/spidev1.0/dev",
                            20,
                            Duration::from_millis(100),
                        ) {
                            Ok(())
                        } else {
                            Err(format!(
                                "{VIP_SPI_DEV} did not appear within 2 s after spidev.ko"
                            ))
                        }
                    }),
                None => Err(format!(
                    "spidev.ko not found under /newroot/lib/modules/{{{release},3.0.35,*}}"
                )),
            }
        };

        let vip_guard = match spidev_res.and_then(|()| VipKeepaliveGuard::start()) {
            Ok(g) => {
                println!("GL_FLASH_HELPER_VIP_STARTED: dev={VIP_SPI_DEV} required={need_vip}");
                Some(g)
            }
            Err(e) if need_vip => {
                drop(ro_root);
                return Err((
                    None,
                    format!("VIP SPI keepalive required for long flash (>20s WDT): {e}"),
                ));
            }
            Err(e) => {
                eprintln!(
                    "GL_FLASH_HELPER_VIP_WARN: {e} (proceeding with fast 512 B Sector-0 revert)"
                );
                None
            }
        };

        // --- Phase B: load eMMC & Path A storage modules while VIP keepalive is active ---
        let mut storage_res: Result<(), String> = Ok(());

        // Load Stock 3.0.35 eMMC stack (`mmc_core -> sdhci -> sdhci-platform -> mmc_block`)
        // whenever Path A or eMMC `boot1` (`MZF1` anchor / scrub) needs `/dev/mmcblk0*`.
        if need_mmc_mods {
            let mmc_mods = resolve_mmc_module_paths(newroot, release);
            for ko in &mmc_mods {
                match insmod_file(ko) {
                    Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()),
                    Err(e) => {
                        if need_path_a_mods {
                            storage_res = Err(format!("insmod mmc dep {}: {e}", ko.display()));
                            break;
                        }
                        eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", ko.display());
                    }
                }
            }
        }

        // P0-3: Stock 3.0.35 ships ext4 as loadable modules (`mbcache -> jbd2 -> ext4`).
        if storage_res.is_ok() && need_path_a_mods {
            if !is_fs_registered("ext4") {
                let ext4_mods = resolve_ext4_module_paths(newroot, release);
                for ko in &ext4_mods {
                    if let Err(e) = insmod_file(ko) {
                        storage_res = Err(format!("insmod ext4 dep {}: {e}", ko.display()));
                        break;
                    }
                    println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display());
                }
                if storage_res.is_ok() && !is_fs_registered("ext4") {
                    storage_res =
                        Err("ext4 still absent from /proc/filesystems after insmod".to_string());
                }
            }
            if storage_res.is_ok() && !is_fs_registered("vfat") {
                try_insmod_optional_set(newroot, release, &VFAT_OPTIONAL_MODULE_REL_PATHS);
            }
            if storage_res.is_ok() {
                // Stock 3.0.35 compiles ehci/usbcore/scsi/sd_mod/vfat built-in, while
                // usb-storage.ko is a loadable module on RO /dev/ffx01p1. Prefer exact
                // modules.dep dependency chain resolution, falling back to canonical paths.
                let usb_chain = resolve_modules_dep_chain(newroot, release, "usb-storage.ko");
                if !usb_chain.is_empty() {
                    for ko in &usb_chain {
                        match insmod_file(ko) {
                            Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()),
                            Err(e) => {
                                eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", ko.display())
                            }
                        }
                    }
                } else {
                    try_insmod_optional_set(
                        newroot,
                        release,
                        &USB_STORAGE_OPTIONAL_MODULE_REL_PATHS,
                    );
                }
            }
        }

        // ALWAYS unmount /newroot immediately before returning or writing to /dev/ffx00!
        drop(ro_root);
        if let Err(e) = storage_res {
            return Err((vip_guard, e));
        }
        Ok(vip_guard)
    }

    /// RAII guard mounting `/dev/ffx01p1` strictly read-only on `/newroot` ONLY for the duration
    /// of a Stock userspace tool invocation (`mkfs.relfs`, `fsck.relfs`, `mkfs.ext4`), guaranteeing
    /// `/newroot` is NEVER mounted during any `/dev/ffx00` NAND write!
    struct RoStockRootGuard;

    impl RoStockRootGuard {
        fn mount() -> Result<Self, OptionA2Error> {
            let newroot = Path::new("/newroot");
            let _ = std::fs::create_dir_all(newroot);
            if !is_mountpoint_active("/newroot") {
                mount_fs(
                    "/dev/ffx01p1",
                    "/newroot",
                    "relfs",
                    MS_RDONLY | MS_NOATIME,
                    "",
                )
                .map_err(OptionA2Error::Io)?;
            }
            Ok(Self)
        }

        fn run_tool(
            &self,
            tool_candidates: &[&str],
            args: &[String],
            ctx: &str,
        ) -> Result<(), OptionA2Error> {
            let mut found: Option<PathBuf> = None;
            for rel in tool_candidates {
                if let Some(p) = resolve_under_root(Path::new("/newroot"), rel) {
                    found = Some(p);
                    break;
                }
            }
            let tool_path = found.ok_or_else(|| {
                OptionA2Error::Io(format!(
                    "{ctx}: tool not found under RO /newroot ({tool_candidates:?})"
                ))
            })?;

            // Read first 4 KiB to detect dynamic ELF PT_INTERP and invoke via Stock's own ld.so.
            let mut hdr_buf = vec![0u8; 4096];
            let n = File::open(&tool_path)
                .and_then(|mut f| f.read(&mut hdr_buf))
                .map_err(|e| {
                    OptionA2Error::Io(format!("{ctx}: read {}: {e}", tool_path.display()))
                })?;
            hdr_buf.truncate(n);

            let mut cmd = if let Some(interp) = parse_elf_pt_interp(&hdr_buf) {
                let ld_path =
                    resolve_under_root(Path::new("/newroot"), &interp).ok_or_else(|| {
                        OptionA2Error::Io(format!(
                            "{ctx}: dynamic linker `{interp}` not found under RO /newroot"
                        ))
                    })?;
                let mut c = Command::new(&ld_path);
                c.arg("--library-path")
                    .arg("/newroot/lib:/newroot/usr/lib:/newroot/lib/arm-linux-gnueabihf:/newroot/usr/lib/arm-linux-gnueabihf")
                    .arg(&tool_path);
                c
            } else {
                Command::new(&tool_path)
            };
            // Honor Stock's own `/etc/mke2fs.conf` when running `mkfs.ext4` without chroot so
            // `mke2fs 1.42.6` formats Stock-3.0.35-compatible ext4 features (journal + extents).
            if let Some(mke2fs_conf) = resolve_under_root(Path::new("/newroot"), "/etc/mke2fs.conf")
            {
                cmd.env("MKE2FS_CONFIG", mke2fs_conf);
            }
            cmd.args(args);
            let out = cmd.output().map_err(|e| {
                OptionA2Error::Io(format!("{ctx}: exec {}: {e}", tool_path.display()))
            })?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                return Err(OptionA2Error::Io(format!(
                    "{ctx}: `{}` exited {}: {} {}",
                    tool_path.display(),
                    out.status,
                    stdout.trim(),
                    stderr.trim()
                )));
            }
            Ok(())
        }
    }

    impl Drop for RoStockRootGuard {
        fn drop(&mut self) {
            umount_path("/newroot");
        }
    }

    /// RAII guard for the removable USB/SD scratch medium mounted RW at `/mnt/scratch`.
    struct MountedScratchGuard {
        mount_dir: PathBuf,
        dev_path: String,
    }

    impl Drop for MountedScratchGuard {
        fn drop(&mut self) {
            // SAFETY: Flush all dirty scratch buffers before detaching removable USB/SD.
            unsafe {
                sync();
            }
            umount_path(&self.mount_dir.to_string_lossy());
        }
    }

    fn list_pid1_removable_candidates(hint_dev: Option<&str>) -> Vec<String> {
        let mut cands: Vec<String> = Vec::new();
        if let Some(h) = hint_dev {
            cands.push(h.to_string());
        }
        if let Ok(rd) = std::fs::read_dir("/sys/block") {
            let mut disks: Vec<String> = rd
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("sd") && n.len() <= 4)
                .collect();
            disks.sort();
            for disk in disks {
                let ro = std::fs::read_to_string(format!("/sys/block/{disk}/ro"))
                    .map(|s| s.trim() == "1")
                    .unwrap_or(true);
                if ro {
                    continue;
                }
                let mut found_part = false;
                for p in 1..=4u8 {
                    let sys_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                    if Path::new(&sys_dev).exists() {
                        let dev = format!("/dev/{disk}{p}");
                        if !cands.contains(&dev) {
                            cands.push(dev);
                        }
                        found_part = true;
                    }
                }
                if !found_part && Path::new(&format!("/sys/block/{disk}/dev")).exists() {
                    let dev = format!("/dev/{disk}");
                    if !cands.contains(&dev) {
                        cands.push(dev);
                    }
                }
            }
        }
        cands
    }

    fn ensure_sd_block_node(dev: &str) -> bool {
        let p = Path::new(dev);
        let Some(name) = dev.strip_prefix("/dev/") else {
            return false;
        };
        let disk: String = name.chars().take_while(|c| !c.is_ascii_digit()).collect();
        let sys_path = if disk == name {
            format!("/sys/block/{disk}/dev")
        } else {
            format!("/sys/block/{disk}/{name}/dev")
        };
        wait_block_dev(p, &sys_path, 5, Duration::from_millis(20))
    }

    /// Best-effort authorize USB hosts & devices under `/sys/bus/usb/devices` in case Stock
    /// 3.0.35 booted with `usbcore.authorized_default=0` or a hub enumerated un-authorized.
    fn authorize_usb_devices_best_effort() {
        let Ok(rd) = std::fs::read_dir("/sys/bus/usb/devices") else {
            return;
        };
        for entry in rd.flatten() {
            let dir = entry.path();
            for fname in ["authorized_default", "authorized"] {
                let p = dir.join(fname);
                if p.exists()
                    && std::fs::read_to_string(&p)
                        .map(|s| s.trim() != "1")
                        .unwrap_or(true)
                    && let Err(e) = std::fs::write(&p, "1\n")
                {
                    eprintln!("GL_FLASH_HELPER_USB_AUTH_WARN: {}: {e}", p.display());
                }
            }
        }
    }

    /// Tracks whether `blank_lvds_display_best_effort()` already drove `DO_LVDS_PWRDWN` (`gpio148`)
    /// LOW so `wake_lvds_display_best_effort()` only inserts an extra 30 ms reset pulse when needed.
    static LVDS_PWRDWN_HELD_LOW: AtomicBool = AtomicBool::new(false);

    /// Best-effort switch i.MX6Q cpufreq to `performance` (996 MHz vs 396 MHz) early in
    /// Stock `3.0.35` PID 1 so SHA-256 verification and RelFS backup/restore run at full clock.
    pub(super) fn set_cpu_performance_governor_best_effort() {
        const AVAIL_PATH: &str = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors";
        const GOV_PATH: &str = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor";
        if let Ok(avail) = std::fs::read_to_string(AVAIL_PATH)
            && !cpufreq_governor_supported(&avail, "performance")
        {
            println!(
                "GL_FLASH_HELPER_CPUFREQ: none (unsupported; available={})",
                avail.trim()
            );
            return;
        }
        match std::fs::write(GOV_PATH, b"performance\n") {
            Ok(()) => println!("GL_FLASH_HELPER_CPUFREQ: performance"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("GL_FLASH_HELPER_CPUFREQ: none");
            }
            Err(e) => {
                println!("GL_FLASH_HELPER_CPUFREQ: warn={e}");
            }
        }
    }

    pub(super) fn enable_usb_hub_power_best_effort() {
        let fmt_res = |res: Result<PathBuf, String>, fallback: &str| match res {
            Ok(dir) => {
                let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or(fallback);
                format!("ok({name})")
            }
            Err(e) => format!("warn({e})"),
        };
        let h1 = fmt_res(
            set_sysfs_gpio_output(USB_HOST1_PWR_GPIO, &USB_HOST1_PWR_ALIASES, true),
            "gpio95",
        );
        let otg = fmt_res(
            set_sysfs_gpio_output(USB_OTG_PWR_GPIO, &USB_OTG_PWR_ALIASES, true),
            "gpio111",
        );
        authorize_usb_devices_best_effort();
        println!("GL_FLASH_HELPER_USB_PWR: host1={h1} otg={otg}");
    }

    /// Best-effort MAX9259 LVDS wake (`gpio148` / `LVDS Powerdown` clean LOW->HIGH hardware reset
    /// edge + `100 ms` GMSL lock settle + two-pass verified 37-byte write-only HDCP-off &
    /// brightness sequence separated by `150 ms` on `/dev/ttymxc0` `230400 8E1`, `CREAD=0`, zero
    /// touch RX!). Mirrors `mzd-boot`'s silicon-proven warm-kexec settle + retry so direct
    /// `mzd_boot.stock_pid1=1` / Stage 2 from running Stock `74.00.324A` (`HdcpModeStatus = 1`)
    /// hardware-resets MAX9259 out of Stock's HDCP cipher latch and never exhibits HDCP snow.
    pub(super) fn wake_lvds_display_best_effort() {
        let was_held_low = LVDS_PWRDWN_HELD_LOW.swap(false, Ordering::Relaxed);
        if !was_held_low {
            if let Err(e) = set_lvds_pwrdwn_gpio(false) {
                println!("GL_FLASH_HELPER_LVDS_WAKE: pwrdwn_low_warn={e}");
            }
            std::thread::sleep(Duration::from_millis(LVDS_PWRDWN_RESET_PULSE_MS));
        }
        match set_lvds_pwrdwn_gpio(true) {
            Ok(dir) => {
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("gpio148");
                println!("GL_FLASH_HELPER_LVDS_PWRDWN: high({name})");
            }
            Err(e) => {
                println!("GL_FLASH_HELPER_LVDS_WAKE: pwrdwn_high_warn={e}");
            }
        }
        let _ = wait_char_dev(
            Path::new("/dev/ttymxc0"),
            "/sys/class/tty/ttymxc0/dev",
            5,
            Duration::from_millis(20),
        );

        let mut tty = match OpenOptions::new()
            .write(true)
            .custom_flags(O_NOCTTY | crate::os_o_nofollow() | crate::os_o_cloexec())
            .open("/dev/ttymxc0")
        {
            Ok(f) => f,
            Err(e) => {
                println!("GL_FLASH_HELPER_LVDS_WAKE: warn=open_ttymxc0({e})");
                return;
            }
        };
        let fd = tty.as_raw_fd();
        // SAFETY: Zeroed 36-byte Linux kernel `struct termios` matches ARM32/AArch64/x86_64 UAPI.
        let mut tio: KernelTermios = unsafe { std::mem::zeroed() };
        // SAFETY: Valid TTY fd and 36-byte KernelTermios pointer for TCGETS/TCSETS.
        if unsafe { ioctl(fd, TCGETS, &mut tio) } == 0 {
            tio.c_iflag = 0;
            tio.c_oflag = 0;
            tio.c_lflag = 0;
            tio.c_cflag = (tio.c_cflag & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
                | CS8
                | PARENB
                | CLOCAL
                | B230400;
            let _ = unsafe { ioctl(fd, TCSETS, &tio) };
        }
        let ok = run_lvds_wake_passes(
            LVDS_BRIGHTNESS_WAKE_SAFE,
            |frame| tty.write_all(frame).is_ok(),
            |ms| std::thread::sleep(Duration::from_millis(ms)),
        );
        if ok {
            println!("GL_FLASH_HELPER_LVDS_WAKE: ok (passes={LVDS_WAKE_PASSES})");
        } else {
            println!("GL_FLASH_HELPER_LVDS_WAKE: warn=write");
        }
    }

    /// Fade LVDS backlight cleanly to PWM=0 and drive `DO_LVDS_PWRDWN` (`gpio148` = MAX9259
    /// `PWDNB`) LOW (at PID-1 entry before `/dev/fb0` open, and before rebooting) so MAX9259
    /// hardware-resets cleanly out of warm-Stock `HdcpModeStatus = 1` cipher state while dark!
    /// Materializes `/dev/ttymxc0` via `wait_char_dev` first so this works at PID-1 start on
    /// Stock `3.0.35` (`CONFIG_DEVTMPFS=n`).
    pub(crate) fn blank_lvds_display_best_effort() {
        let _ = wait_char_dev(
            Path::new("/dev/ttymxc0"),
            "/sys/class/tty/ttymxc0/dev",
            5,
            Duration::from_millis(20),
        );
        let tty_status = match OpenOptions::new()
            .write(true)
            .custom_flags(O_NOCTTY | crate::os_o_nofollow() | crate::os_o_cloexec())
            .open("/dev/ttymxc0")
        {
            Ok(mut tty) => {
                let fd = tty.as_raw_fd();
                let mut tio: KernelTermios = unsafe { std::mem::zeroed() };
                if unsafe { ioctl(fd, TCGETS, &mut tio) } == 0 {
                    tio.c_iflag = 0;
                    tio.c_oflag = 0;
                    tio.c_lflag = 0;
                    tio.c_cflag = (tio.c_cflag
                        & !(CSIZE | PARODD | CSTOPB | CRTSCTS | CBAUD | CREAD))
                        | CS8
                        | PARENB
                        | CLOCAL
                        | B230400;
                    let _ = unsafe { ioctl(fd, TCSETS, &tio) };
                }
                let blank = encode_lvds_brightness_cmd(0);
                let mut write_res = Ok(());
                for _pass in 0..2 {
                    if let Err(e) = tty.write_all(&blank) {
                        write_res = Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                match write_res {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("warn=write({e})"),
                }
            }
            Err(e) => format!("warn=open_ttymxc0({e})"),
        };
        // Drive `LVDS Powerdown` (`gpio148` = MAX9259 PWDNB) LOW while backlight is dark so
        // MAX9259 exits warm-Stock's latched HDCP encryption state before `/dev/fb0` modeset &
        // wake!
        let pwrdwn_status = match set_lvds_pwrdwn_gpio(false) {
            Ok(dir) => {
                LVDS_PWRDWN_HELD_LOW.store(true, Ordering::Relaxed);
                let name = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("gpio148");
                format!("low({name})")
            }
            Err(e) => format!("warn({e})"),
        };
        println!("GL_FLASH_HELPER_LVDS_BLANK: {tty_status} pwrdwn={pwrdwn_status}");
    }

    fn is_bench_cmdline() -> bool {
        std::fs::read_to_string("/proc/cmdline")
            .ok()
            .is_some_and(|raw| raw.split_whitespace().any(|t| t == "mzd.bench=1"))
    }

    fn enable_bench_stdin_nonblock() -> bool {
        if !is_bench_cmdline() {
            return false;
        }
        unsafe {
            let flags = fcntl(0, F_GETFL);
            flags >= 0 && ((flags & O_NONBLOCK) != 0 || fcntl(0, F_SETFL, flags | O_NONBLOCK) == 0)
        }
    }

    fn poll_bench_stdin_enter() -> bool {
        let mut buf = [0u8; 32];
        loop {
            let n = unsafe { read(0, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if n <= 0 {
                return false;
            }
            if buf[..n as usize]
                .iter()
                .any(|&b| b == b'\r' || b == b'\n' || b == b'p' || b == b'P')
            {
                return true;
            }
        }
    }

    fn scratch_disk_sysfs_path(dev_path: &str) -> Option<PathBuf> {
        let name = dev_path.strip_prefix("/dev/")?;
        let disk: String = name.chars().take_while(|c| !c.is_ascii_digit()).collect();
        if disk.starts_with("sd") && disk.len() <= 4 {
            Some(PathBuf::from(format!("/sys/block/{disk}")))
        } else {
            None
        }
    }

    fn stop_vip_and_log(vip_guard: Option<VipKeepaliveGuard>) {
        if let Some(guard) = vip_guard {
            let stats = guard.stop_and_join();
            println!(
                "GL_FLASH_HELPER_VIP: transfers={} acks={} valid={} nacks={} hb={} wdi={} cs_change={}",
                stats.transfers,
                stats.rx_acks,
                stats.rx_valid,
                stats.rx_nacks,
                stats.hb_queued,
                stats.wdi_kicks,
                stats.cs_change
            );
        }
    }

    /// Best-effort fallback for `FlashHelperConfig::Update` (when `scratch_dev` is `None`):
    /// locate the first currently-inserted removable USB flash drive (`/sys/block/sd*`, skipping
    /// empty `size == 0` slots and dash SD readers like `Generic Ultra HS-COMBO`) so pulling the
    /// install USB stick updates `"Remove the USB drive..."` -> `"Drive removed."` live!
    fn find_present_removable_usb_sysfs_path() -> Option<PathBuf> {
        let rd = std::fs::read_dir("/sys/block").ok()?;
        let mut disks: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("sd") && n.len() <= 4)
            .collect();
        disks.sort();
        for disk in disks {
            let base = PathBuf::from(format!("/sys/block/{disk}"));
            let rem = std::fs::read_to_string(base.join("removable"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if !rem {
                continue;
            }
            let sz = std::fs::read_to_string(base.join("size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if sz == 0 {
                continue;
            }
            let vendor = std::fs::read_to_string(base.join("device/vendor")).unwrap_or_default();
            let model = std::fs::read_to_string(base.join("device/model")).unwrap_or_default();
            if crate::scratch::classify_removable_sd_kind(&vendor, &model)
                == crate::scratch::ScratchMediaKind::UsbDrive
            {
                return Some(base);
            }
        }
        None
    }

    pub(super) fn wait_complete_and_reboot(
        fb_prog: &mut Fb0ProgressPresenter,
        vip_guard: Option<VipKeepaliveGuard>,
        kind: FbProgressKind,
        scratch_dev: Option<&str>,
    ) -> ! {
        let disk_sys = scratch_dev
            .and_then(scratch_disk_sysfs_path)
            .or_else(find_present_removable_usb_sysfs_path);
        // No-deadlock fallback: if no removable sysfs disk handle exists (or SD card ejected from
        // Mazda's permanent HS-COMBO reader leaving size == 0), unlock Restart immediately.
        let mut media_removed = disk_sys
            .as_ref()
            .is_none_or(|p| mzd_boot_menu::hw_linux::is_removable_disk_sysfs_absent_or_empty(p));
        fb_prog.present_complete(&crate::fb_progress::FbCompleteSpec {
            kind,
            media_removed,
        });
        println!("GL_FLASH_HELPER_WAIT_CONFIRM: kind=complete");

        let bench_stdin = enable_bench_stdin_nonblock();
        if let Some(ref guard) = vip_guard {
            let mut baseline = guard.ok_press_count();
            loop {
                if !media_removed {
                    // Hard USB/SD-removal gate: ignore OK presses while the media is still
                    // inserted and advance baseline so buffered clicks never auto-fire on pull.
                    baseline = guard.ok_press_count();
                    if let Some(ref p) = disk_sys
                        && mzd_boot_menu::hw_linux::is_removable_disk_sysfs_absent_or_empty(p)
                    {
                        media_removed = true;
                        fb_prog.present_complete(&crate::fb_progress::FbCompleteSpec {
                            kind,
                            media_removed: true,
                        });
                    }
                } else if guard.ok_press_count() > baseline
                    || (bench_stdin && poll_bench_stdin_enter())
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        } else {
            // No VIP keepalive thread (legacy fast single-sector path): keep readable briefly,
            // well inside the 20 s cold-boot VIP watchdog window.
            let started = Instant::now();
            while Instant::now().saturating_duration_since(started) < Duration::from_secs(4) {
                if bench_stdin && poll_bench_stdin_enter() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        fb_prog.blank_black();
        blank_lvds_display_best_effort();
        stop_vip_and_log(vip_guard);
        sync_and_reboot();
    }

    pub(super) fn wait_error_and_reboot(
        fb_prog: &mut Fb0ProgressPresenter,
        vip_guard: Option<VipKeepaliveGuard>,
        copy: &crate::fb_progress::FbErrorCopy,
        wake_lvds_after_blit: bool,
    ) -> ! {
        // Always blit the error frame BEFORE waking MAX9259 LVDS (with 120 ms IPU1/LDB clock
        // settle) so Stage 2 early errors never flash unblitted framebuffer garbage or HDCP snow!
        fb_prog.present_error(copy);
        if wake_lvds_after_blit {
            if fb_prog.is_active() {
                std::thread::sleep(Duration::from_millis(120));
            }
            wake_lvds_display_best_effort();
        }
        println!(
            "GL_FLASH_HELPER_WAIT_CONFIRM: kind=error title=\"{}\"",
            copy.title
        );

        let bench_stdin = enable_bench_stdin_nonblock();
        if let Some(ref guard) = vip_guard {
            let baseline = guard.ok_press_count();
            loop {
                if guard.ok_press_count() > baseline || (bench_stdin && poll_bench_stdin_enter()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        } else {
            // Failure happened before spidev/VIP started: show error screen for 8 s (safe inside
            // 20 s cold-boot VIP WDT) so the driver can read it before restarting.
            let started = Instant::now();
            while Instant::now().saturating_duration_since(started) < Duration::from_secs(8) {
                if bench_stdin && poll_bench_stdin_enter() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        fb_prog.blank_black();
        blank_lvds_display_best_effort();
        stop_vip_and_log(vip_guard);
        sync_and_reboot();
    }

    fn mount_pid1_scratch_media(
        hint_dev: Option<&str>,
        require_rootfs_rel: Option<&str>,
        prefer_uninstall_journal: bool,
    ) -> Result<MountedScratchGuard, OptionA2Error> {
        let mount_dir = PathBuf::from("/mnt/scratch");
        let _ = std::fs::create_dir_all(&mount_dir);
        let mount_str = mount_dir.to_string_lossy().to_string();

        for _attempt in 0..150 {
            authorize_usb_devices_best_effort();
            let cands = list_pid1_removable_candidates(hint_dev);
            let mut fallback_dev: Option<String> = None;
            for dev in cands {
                if !ensure_sd_block_node(&dev) {
                    continue;
                }
                let mounted_ok = mount_fs(&dev, &mount_str, "vfat", MS_NOATIME, "").is_ok()
                    || mount_fs(&dev, &mount_str, "ext4", MS_NOATIME, "").is_ok();
                if !mounted_ok {
                    continue;
                }
                if let Some(rf_rel) = require_rootfs_rel {
                    let rf_path = mount_dir.join(rf_rel);
                    let rf_is_tar = rf_rel.ends_with(".tar");
                    let rf_ok = std::fs::symlink_metadata(&rf_path)
                        .map(|m| {
                            !m.file_type().is_symlink()
                                && if rf_is_tar {
                                    m.file_type().is_file()
                                } else {
                                    m.file_type().is_dir()
                                }
                        })
                        .unwrap_or(false);
                    if rf_ok {
                        println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev} rootfs={rf_rel}");
                        return Ok(MountedScratchGuard {
                            mount_dir,
                            dev_path: dev,
                        });
                    }
                    umount_path(&mount_str);
                    continue;
                }

                let jpath = mount_dir
                    .join(RECOVERY_DIR_NAME)
                    .join(RECOVERY_JOURNAL_FILE);
                if prefer_uninstall_journal
                    && jpath.is_file()
                    && load_recovery_journal(&jpath)
                        .is_ok_and(|j| j.operation == RecoveryOperation::Uninstall)
                {
                    println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev} resume_uninstall=1");
                    return Ok(MountedScratchGuard {
                        mount_dir,
                        dev_path: dev,
                    });
                }

                if probe_scratch_directory(
                    &mount_dir,
                    ScratchMediaKind::UsbDrive,
                    None,
                    MIN_SCRATCH_FREE_BYTES,
                )
                .is_ok()
                    && fallback_dev.is_none()
                {
                    fallback_dev = Some(dev);
                }
                umount_path(&mount_str);
            }

            if let Some(dev) = fallback_dev
                && (mount_fs(&dev, &mount_str, "vfat", MS_NOATIME, "").is_ok()
                    || mount_fs(&dev, &mount_str, "ext4", MS_NOATIME, "").is_ok())
            {
                println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev}");
                return Ok(MountedScratchGuard {
                    mount_dir,
                    dev_path: dev,
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(OptionA2Error::SafetyInterlock(
            "no writable removable USB/SD scratch drive (>= 3 GiB free) found within 15 s"
                .to_string(),
        ))
    }

    pub(crate) fn sync_all_filesystems() {
        // SAFETY: POSIX `sync(2)` takes no arguments and synchronously flushes all dirty kernel
        // VFS superblocks, FAT32 directory/FAT tables, and block-layer buffers.
        unsafe {
            sync();
        }
    }

    pub(crate) struct Pid1PathAOps<'a> {
        scratch_dev: PathBuf,
        p1_dir: PathBuf,
        p3_dir: PathBuf,
        p4_dir: Option<PathBuf>,
        ffx00_path: PathBuf,
        boot1_path: Option<PathBuf>,
        auth: WriteSafetyAuth,
        fb_prog: &'a mut Fb0ProgressPresenter,
        fb_kind: FbProgressKind,
        os_name: String,
        install_tips: Vec<String>,
        progress_throttle: ProgressEmitThrottle,
        started_at: Instant,
        last_tip_idx: Option<usize>,
    }

    impl<'a> Pid1PathAOps<'a> {
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn new(
            scratch_dev: PathBuf,
            p1_dir: PathBuf,
            p3_dir: PathBuf,
            p4_dir: Option<PathBuf>,
            ffx00_path: PathBuf,
            boot1_path: Option<PathBuf>,
            auth: WriteSafetyAuth,
            fb_prog: &'a mut Fb0ProgressPresenter,
            fb_kind: FbProgressKind,
            os_name: String,
            install_tips: Vec<String>,
        ) -> Self {
            Self {
                scratch_dev,
                p1_dir,
                p3_dir,
                p4_dir,
                ffx00_path,
                boot1_path,
                auth,
                fb_prog,
                fb_kind,
                os_name,
                install_tips,
                progress_throttle: ProgressEmitThrottle::new(),
                started_at: Instant::now(),
                last_tip_idx: None,
            }
        }
    }

    impl PathAOps for Pid1PathAOps<'_> {
        fn disk_geometry(&self) -> DiskGeometry {
            if let Ok(raw) = std::fs::read_to_string("/sys/block/mmcblk0/size")
                && let Ok(total_sectors) = raw.trim().parse::<u64>()
                && total_sectors > 0
            {
                return DiskGeometry {
                    sector_size: mzd_boot_layout::SECTOR_SIZE,
                    total_sectors,
                };
            }
            DiskGeometry::hardware_mmc04g()
        }

        fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
            let f = OpenOptions::new()
                .read(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open("/dev/mmcblk0")
                .map_err(|e| OptionA2Error::Io(format!("open MBR /dev/mmcblk0: {e}")))?;
            let mut buf = [0u8; 512];
            f.read_exact_at(&mut buf, 0)
                .map_err(|e| OptionA2Error::Io(format!("read MBR /dev/mmcblk0: {e}")))?;
            Ok(buf)
        }

        fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
            let p1_str = self.p1_dir.to_string_lossy().to_string();
            let p3_str = self.p3_dir.to_string_lossy().to_string();
            umount_strict(&p1_str, "pid1-pre-mbr-p1")?;
            umount_strict(&p3_str, "pid1-pre-mbr-p3")?;
            umount_strict("/tmp/mzd-data", "pid1-pre-mbr-data")?;
            umount_strict("/tmp/mzd-p4", "pid1-pre-mbr-p4")?;

            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open("/dev/mmcblk0")
                .map_err(|e| OptionA2Error::Io(format!("open RW /dev/mmcblk0: {e}")))?;
            f.write_all_at(mbr, 0)
                .map_err(|e| OptionA2Error::Io(format!("write MBR /dev/mmcblk0: {e}")))?;
            f.sync_all()
                .map_err(|e| OptionA2Error::Io(format!("fsync MBR /dev/mmcblk0: {e}")))?;
            let mut rb = [0u8; 512];
            f.read_exact_at(&mut rb, 0)
                .map_err(|e| OptionA2Error::Io(format!("readback MBR /dev/mmcblk0: {e}")))?;
            if rb != *mbr {
                return Err(OptionA2Error::IntegrityMismatch(
                    "512-byte MBR readback mismatch after PID-1 write".to_string(),
                ));
            }
            let (_p1_sec, p3_sec, p4_sec) = blkpg::sync_p1_p3_p4_from_mbr(&f, mbr)?;
            drop(f);

            if !wait_block_dev(
                Path::new("/dev/mmcblk0p1"),
                "/sys/block/mmcblk0/mmcblk0p1/dev",
                30,
                Duration::from_millis(100),
            ) {
                return Err(OptionA2Error::Io(
                    "/dev/mmcblk0p1 did not reappear after BLKPG sync".to_string(),
                ));
            }
            if p3_sec > 0
                && !wait_block_dev(
                    Path::new("/dev/mmcblk0p3"),
                    "/sys/block/mmcblk0/mmcblk0p3/dev",
                    30,
                    Duration::from_millis(100),
                )
            {
                return Err(OptionA2Error::Io(
                    "/dev/mmcblk0p3 did not appear after BLKPG sync".to_string(),
                ));
            }
            if p4_sec > 0
                && !wait_block_dev(
                    Path::new("/dev/mmcblk0p4"),
                    "/sys/block/mmcblk0/mmcblk0p4/dev",
                    30,
                    Duration::from_millis(100),
                )
            {
                return Err(OptionA2Error::Io(
                    "/dev/mmcblk0p4 did not appear after BLKPG sync".to_string(),
                ));
            }
            Ok(())
        }

        fn p1_dir(&self) -> &Path {
            &self.p1_dir
        }

        fn p3_dir(&self) -> &Path {
            &self.p3_dir
        }

        fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
            let p1_str = self.p1_dir.to_string_lossy().to_string();
            umount_strict(&p1_str, "pid1-format-p1-umount")?;
            let mkfs_args = build_mkfs_relfs_args("/dev/mmcblk0p1")
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
            {
                let tools = RoStockRootGuard::mount()?;
                tools.run_tool(&["/sbin/mkfs.relfs"], &mkfs_args, "pid1-mkfs.relfs")?;
            }
            let _ = std::fs::create_dir_all(&self.p1_dir);
            validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS)
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
            mount_fs(
                "/dev/mmcblk0p1",
                &p1_str,
                "relfs",
                MS_NOATIME,
                RELFS_BULK_RESTORE_MOUNT_OPTS,
            )
            .map_err(OptionA2Error::Io)
        }

        fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
            // SAFETY: Flush all extracted RelFS data before unmounting for fsck.relfs.
            unsafe {
                sync();
            }
            let p1_str = self.p1_dir.to_string_lossy().to_string();
            umount_strict(&p1_str, "pid1-fsck-p1-umount")?;
            let fsck_args = build_fsck_relfs_args("/dev/mmcblk0p1", false)
                .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
            {
                let tools = RoStockRootGuard::mount()?;
                tools.run_tool(&["/sbin/fsck.relfs"], &fsck_args, "pid1-fsck.relfs")?;
            }
            mount_fs(
                "/dev/mmcblk0p1",
                &p1_str,
                "relfs",
                MS_RDONLY | MS_NOATIME,
                "",
            )
            .map_err(OptionA2Error::Io)
        }

        fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
            let p3_str = self.p3_dir.to_string_lossy().to_string();
            umount_strict(&p3_str, "pid1-format-p3-umount")?;
            let mkfs_args = build_mkfs_ext4_args("/dev/mmcblk0p3")?;
            {
                let tools = RoStockRootGuard::mount()?;
                tools.run_tool(
                    &[
                        "/sbin/mkfs.ext4",
                        "/sbin/mkfs.ext4.e2fsprogs",
                        "/usr/sbin/mkfs.ext4",
                        "/sbin/mke2fs",
                        "/sbin/mke2fs.e2fsprogs",
                    ],
                    &mkfs_args,
                    "pid1-mkfs.ext4",
                )?;
            }
            let _ = std::fs::create_dir_all(&self.p3_dir);
            mount_fs("/dev/mmcblk0p3", &p3_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
        }

        fn p4_dir(&self) -> Option<&Path> {
            self.p4_dir.as_deref()
        }

        fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
            let p4_dir = self.p4_dir.clone().ok_or_else(|| {
                OptionA2Error::InvalidInput("Pid1PathAOps missing p4_dir".to_string())
            })?;
            let p4_str = p4_dir.to_string_lossy().to_string();
            umount_strict(&p4_str, "pid1-format-p4-umount")?;
            let mkfs_args = build_mkfs_ext4_args("/dev/mmcblk0p4")?;
            {
                let tools = RoStockRootGuard::mount()?;
                tools.run_tool(
                    &[
                        "/sbin/mkfs.ext4",
                        "/sbin/mkfs.ext4.e2fsprogs",
                        "/usr/sbin/mkfs.ext4",
                        "/sbin/mke2fs",
                        "/sbin/mke2fs.e2fsprogs",
                    ],
                    &mkfs_args,
                    "pid1-mkfs.ext4-p4",
                )?;
            }
            let _ = std::fs::create_dir_all(&p4_dir);
            mount_fs("/dev/mmcblk0p4", &p4_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
        }

        fn mount_existing_p4_rw(&mut self) -> Result<(), OptionA2Error> {
            let Some(ref p4_dir) = self.p4_dir else {
                return Ok(());
            };
            let p4_str = p4_dir.to_string_lossy().to_string();
            if is_mountpoint_active(&p4_str) {
                return Ok(());
            }
            let _ = wait_block_dev(
                Path::new("/dev/mmcblk0p4"),
                "/sys/block/mmcblk0/mmcblk0p4/dev",
                30,
                Duration::from_millis(100),
            );
            let _ = std::fs::create_dir_all(p4_dir);
            mount_fs("/dev/mmcblk0p4", &p4_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
        }

        fn ffx00_path(&self) -> &Path {
            &self.ffx00_path
        }

        fn boot1_path(&self) -> Option<&Path> {
            self.boot1_path.as_deref()
        }

        fn write_auth(&self) -> WriteSafetyAuth {
            self.auth
        }

        fn sync_scratch_media(&mut self) -> Result<(), String> {
            super::sync_scratch_media_device(Some(&self.scratch_dev))
        }

        fn on_progress(
            &mut self,
            phase: PathAProgressPhase,
            pct: u8,
            eta: Option<&str>,
            multi_minute_p1_copy: bool,
        ) {
            let now = Instant::now();
            let done = matches!(phase, PathAProgressPhase::Done);
            let (tip_idx, tip_str) =
                if self.fb_kind == FbProgressKind::Installing && multi_minute_p1_copy && !done {
                    let elapsed_s = now.saturating_duration_since(self.started_at).as_secs();
                    match mzd_boot_menu::render::select_install_progress_tip(
                        &self.install_tips,
                        elapsed_s,
                    ) {
                        Some((idx, tip)) => (Some(idx), Some(tip)),
                        None => (None, None),
                    }
                } else {
                    (None, None)
                };
            let tip_changed = tip_idx != self.last_tip_idx;
            let (kind, mono_pct) = self.progress_throttle.classify_monotonic(
                phase,
                pct,
                eta,
                multi_minute_p1_copy,
                now,
            );
            let emit_ui = matches!(kind, ProgressEmitKind::FullUiAndSerial) || tip_changed;
            if !emit_ui && matches!(kind, ProgressEmitKind::Skip) {
                return;
            }
            println!(
                "GL_FLASH_HELPER_PROGRESS: phase={} pct={} eta={}",
                phase.label(),
                mono_pct,
                eta.unwrap_or("")
            );
            if emit_ui {
                self.last_tip_idx = tip_idx;
                self.fb_prog
                    .present_detailed(&crate::fb_progress::FbProgressSpec {
                        kind: self.fb_kind,
                        os_name: &self.os_name,
                        pct: mono_pct,
                        step_label: phase.label(),
                        eta_label: eta,
                        multi_minute_p1_copy,
                        done,
                        tip: tip_str,
                    });
            }
        }
    }

    fn journal_indicates_car_writes_started(jpath: &Path) -> bool {
        if !jpath.is_file() {
            return false;
        }
        load_recovery_journal(jpath).is_ok_and(|j| {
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

    pub(super) fn execute_pid1_path_a(
        cfg: &FlashHelperConfig,
        ffx_path: &Path,
        auth: WriteSafetyAuth,
        fb_prog: &mut Fb0ProgressPresenter,
        fb_kind: FbProgressKind,
    ) -> (
        Result<FlashHelperExecReport, OptionA2Error>,
        Option<String>,
        bool,
    ) {
        if !wait_block_dev(
            Path::new("/dev/mmcblk0"),
            "/sys/block/mmcblk0/dev",
            50,
            Duration::from_millis(100),
        ) {
            return (
                Err(OptionA2Error::Io(
                    "/dev/mmcblk0 did not appear within 5 s in PID-1 helper".to_string(),
                )),
                None,
                false,
            );
        }
        let _ = wait_block_dev(
            Path::new("/dev/mmcblk0p1"),
            "/sys/block/mmcblk0/mmcblk0p1/dev",
            30,
            Duration::from_millis(100),
        );
        let has_boot1 = wait_block_dev(
            Path::new(DEFAULT_BOOT1_DEVICE),
            "/sys/block/mmcblk0boot1/dev",
            20,
            Duration::from_millis(100),
        );

        let p1_dir = PathBuf::from("/tmp/mnt/resources");
        let p3_dir = PathBuf::from("/tmp/mzd-p3");
        let _ = std::fs::create_dir_all(&p1_dir);
        let _ = std::fs::create_dir_all(&p3_dir);
        let p1_str = p1_dir.to_string_lossy().to_string();
        let p3_str = p3_dir.to_string_lossy().to_string();

        match cfg {
            FlashHelperConfig::PathAInstall {
                kernel_path,
                expected_kernel_sha256,
                initramfs_path,
                expected_initramfs_sha256,
                cmdline,
                rootfs_rel,
                expected_rootfs_sha256,
                os_id,
                os_name,
                os_version,
                scratch_dev,
                boot1_path,
                expected_stock_sha256,
                ..
            } => {
                // Defense-in-depth: verify RAM-staged mzd-boot kernel + initramfs SHA-256 before
                // touching storage.
                let k_bytes = match std::fs::read(kernel_path) {
                    Ok(b) => b,
                    Err(e) => {
                        return (
                            Err(OptionA2Error::Io(format!(
                                "read {}: {e}",
                                kernel_path.display()
                            ))),
                            None,
                            false,
                        );
                    }
                };
                let got_k = crate::sha256::Sha256::hash_bytes(&k_bytes);
                if got_k != *expected_kernel_sha256 {
                    return (
                        Err(OptionA2Error::IntegrityMismatch(format!(
                            "PID-1 path-a-install kernel SHA-256 mismatch (got {got_k}, expected {expected_kernel_sha256})"
                        ))),
                        None,
                        false,
                    );
                }
                drop(k_bytes);
                let ir_bytes = match std::fs::read(initramfs_path) {
                    Ok(b) => b,
                    Err(e) => {
                        return (
                            Err(OptionA2Error::Io(format!(
                                "read {}: {e}",
                                initramfs_path.display()
                            ))),
                            None,
                            false,
                        );
                    }
                };
                let got_ir = crate::sha256::Sha256::hash_bytes(&ir_bytes);
                if got_ir != *expected_initramfs_sha256 {
                    return (
                        Err(OptionA2Error::IntegrityMismatch(format!(
                            "PID-1 path-a-install initramfs SHA-256 mismatch (got {got_ir}, expected {expected_initramfs_sha256})"
                        ))),
                        None,
                        false,
                    );
                }
                drop(ir_bytes);
                let scratch_guard =
                    match mount_pid1_scratch_media(scratch_dev.as_deref(), Some(rootfs_rel), false)
                    {
                        Ok(g) => g,
                        Err(e) => return (Err(e), None, false),
                    };
                let scratch_dev_used = scratch_guard.dev_path.clone();
                let jpath = scratch_guard
                    .mount_dir
                    .join(RECOVERY_DIR_NAME)
                    .join(RECOVERY_JOURNAL_FILE);
                let journal_opt = if jpath.is_file() {
                    load_recovery_journal(&jpath).ok()
                } else {
                    None
                };

                // Mount p1 RO when Stage 0 (`InstallBackupP1Started` or fresh install) needs to read it.
                let need_p1_ro = journal_opt
                    .as_ref()
                    .map(|j| j.stage == RecoveryStage::InstallBackupP1Started)
                    .unwrap_or(true);
                if need_p1_ro
                    && !is_mountpoint_active(&p1_str)
                    && let Err(e) = mount_fs(
                        "/dev/mmcblk0p1",
                        &p1_str,
                        "relfs",
                        MS_RDONLY | MS_NOATIME,
                        "",
                    )
                {
                    let rec = journal_indicates_car_writes_started(&jpath);
                    drop(scratch_guard);
                    return (Err(OptionA2Error::Io(e)), Some(scratch_dev_used), rec);
                }

                // Mount p3 RW when resuming after p3 was already formatted/populated.
                let need_p3_rw = journal_opt.as_ref().is_some_and(|j| {
                    matches!(
                        j.stage,
                        RecoveryStage::InstallP3Populated | RecoveryStage::InstallMzdBootFlashed
                    )
                });
                if need_p3_rw && !is_mountpoint_active(&p3_str) {
                    let _ = wait_block_dev(
                        Path::new("/dev/mmcblk0p3"),
                        "/sys/block/mmcblk0/mmcblk0p3/dev",
                        30,
                        Duration::from_millis(100),
                    );
                    if let Err(e) = mount_fs("/dev/mmcblk0p3", &p3_str, "ext4", MS_NOATIME, "") {
                        let rec = journal_indicates_car_writes_started(&jpath);
                        umount_path(&p1_str);
                        drop(scratch_guard);
                        return (Err(OptionA2Error::Io(e)), Some(scratch_dev_used), rec);
                    }
                }

                let effective_boot1 = boot1_path.clone().or_else(|| {
                    if has_boot1 {
                        Some(PathBuf::from(DEFAULT_BOOT1_DEVICE))
                    } else {
                        None
                    }
                });

                let mut ops = Pid1PathAOps::new(
                    PathBuf::from(&scratch_dev_used),
                    p1_dir.clone(),
                    p3_dir.clone(),
                    None,
                    ffx_path.to_path_buf(),
                    effective_boot1,
                    auth,
                    fb_prog,
                    fb_kind,
                    mzd_boot_menu::state::format_os_label(
                        Some(os_name.as_str()),
                        os_version.as_deref(),
                    ),
                    Vec::new(),
                );
                let rf_abs = scratch_guard.mount_dir.join(rootfs_rel);
                let rootfs_source = if rootfs_rel.ends_with(".tar") {
                    RootfsSource::TarFile {
                        path: rf_abs,
                        expected_sha256: *expected_rootfs_sha256,
                    }
                } else {
                    RootfsSource::Directory(rf_abs)
                };
                let opts = PathAInstallOptions {
                    scratch_dir: scratch_guard.mount_dir.clone(),
                    scratch_kind: ScratchMediaKind::UsbDrive,
                    min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
                    policy: ShrinkPolicy::default(),
                    os_spec: SlotOsInstallSpec {
                        os_id: os_id.clone(),
                        os_name: os_name.clone(),
                        os_version: os_version.clone(),
                        boot_mode: SlotBootMode::SwitchRoot,
                        rootfs_source,
                        kexec_kernel: None,
                        kexec_dtb: None,
                        kexec_initramfs: None,
                        cmdline: Some(cmdline.clone()),
                    },
                    mzd_boot_payload: MzdBootPayloadSpec {
                        kernel_zimage_dtb: kernel_path.clone(),
                        initramfs_cpio: initramfs_path.clone(),
                        cmdline: cmdline.clone(),
                        expected_stock_sha256: *expected_stock_sha256,
                    },
                    two_stage: None,
                    stop_after_stage_for_test: None,
                };

                let res = execute_path_a_install_or_resume(&mut ops, &opts);
                let rec_in_prog = journal_indicates_car_writes_started(&jpath);
                if let Err(sync_err) =
                    super::sync_scratch_media_device(Some(Path::new(&scratch_dev_used)))
                {
                    eprintln!("GL_FLASH_HELPER_FINAL_SYNC_WARN: {sync_err}");
                }
                umount_path(&p3_str);
                umount_path(&p1_str);
                drop(scratch_guard);

                match res {
                    Ok(rep) => (
                        Ok(FlashHelperExecReport {
                            action: "path-a-install",
                            detail: format!(
                                "scratch={} resumed={} slot={} p3_start={} p3_sectors={} p1_tree_sha256={} mzd_boot_sha256={} recovery_cleaned={}",
                                scratch_dev_used,
                                rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                                rep.slot_installed.as_str(),
                                rep.p3_start_sector,
                                rep.p3_sectors,
                                rep.p1_tree_sha256,
                                rep.mzd_boot_flash.mzd_boot_sha256,
                                usize::from(rep.recovery_cleaned),
                            ),
                        }),
                        Some(scratch_dev_used),
                        false,
                    ),
                    Err(e) => (Err(e), Some(scratch_dev_used), rec_in_prog),
                }
            }
            FlashHelperConfig::PathAUninstall {
                factory_sector0_path,
                os_name,
                scratch_dev,
                boot1_path,
                expected_stock_sha256,
            } => {
                let scratch_guard =
                    match mount_pid1_scratch_media(scratch_dev.as_deref(), None, true) {
                        Ok(g) => g,
                        Err(e) => return (Err(e), None, false),
                    };
                let scratch_dev_used = scratch_guard.dev_path.clone();
                let jpath = scratch_guard
                    .mount_dir
                    .join(RECOVERY_DIR_NAME)
                    .join(RECOVERY_JOURNAL_FILE);
                let need_stage0_mounts = if !jpath.is_file() {
                    true
                } else {
                    load_recovery_journal(&jpath).is_ok_and(|j| {
                        j.operation == RecoveryOperation::Uninstall
                            && j.stage == RecoveryStage::UninstallBackupP1Started
                    })
                };
                if need_stage0_mounts {
                    if !is_mountpoint_active(&p1_str)
                        && let Err(e) = mount_fs(
                            "/dev/mmcblk0p1",
                            &p1_str,
                            "relfs",
                            MS_RDONLY | MS_NOATIME,
                            "",
                        )
                    {
                        let rec = journal_indicates_car_writes_started(&jpath);
                        drop(scratch_guard);
                        return (Err(OptionA2Error::Io(e)), Some(scratch_dev_used), rec);
                    }
                    if !is_mountpoint_active(&p3_str)
                        && wait_block_dev(
                            Path::new("/dev/mmcblk0p3"),
                            "/sys/block/mmcblk0/mmcblk0p3/dev",
                            30,
                            Duration::from_millis(100),
                        )
                        && let Err(e) = mount_fs(
                            "/dev/mmcblk0p3",
                            &p3_str,
                            "ext4",
                            MS_RDONLY | MS_NOATIME,
                            "",
                        )
                    {
                        let rec = journal_indicates_car_writes_started(&jpath);
                        umount_path(&p1_str);
                        drop(scratch_guard);
                        return (Err(OptionA2Error::Io(e)), Some(scratch_dev_used), rec);
                    }
                }

                let effective_boot1 = boot1_path.clone().or_else(|| {
                    if has_boot1 {
                        Some(PathBuf::from(DEFAULT_BOOT1_DEVICE))
                    } else {
                        None
                    }
                });
                let mut ops = Pid1PathAOps::new(
                    PathBuf::from(&scratch_dev_used),
                    p1_dir.clone(),
                    p3_dir.clone(),
                    None,
                    ffx_path.to_path_buf(),
                    effective_boot1,
                    auth,
                    fb_prog,
                    fb_kind,
                    os_name.clone(),
                    Vec::new(),
                );
                let opts = PathAUninstallOptions {
                    scratch_dir: scratch_guard.mount_dir.clone(),
                    scratch_kind: ScratchMediaKind::UsbDrive,
                    min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
                    os_name: os_name.clone(),
                    expected_stock_sha256: *expected_stock_sha256,
                    stock_toob_fallback: if factory_sector0_path.exists() {
                        Some(factory_sector0_path.clone())
                    } else {
                        None
                    },
                    stop_after_stage_for_test: None,
                };

                let res = execute_path_a_uninstall_or_resume(&mut ops, &opts);
                let rec_in_prog = journal_indicates_car_writes_started(&jpath);
                if let Err(sync_err) =
                    super::sync_scratch_media_device(Some(Path::new(&scratch_dev_used)))
                {
                    eprintln!("GL_FLASH_HELPER_FINAL_SYNC_WARN: {sync_err}");
                }
                umount_path(&p3_str);
                umount_path(&p1_str);
                drop(scratch_guard);

                match res {
                    Ok(rep) => (
                        Ok(FlashHelperExecReport {
                            action: "path-a-uninstall",
                            detail: format!(
                                "scratch={} resumed={} p1_tree_sha256={} mbr_sha256={} sector0_sha256={} boot1_scrubbed={} recovery_cleaned={}",
                                scratch_dev_used,
                                rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                                rep.restored_p1_tree_sha256,
                                rep.restored_mbr_sha256,
                                rep.restored_sector0_sha256,
                                usize::from(rep.boot1_scrubbed),
                                usize::from(rep.recovery_cleaned),
                            ),
                        }),
                        Some(scratch_dev_used),
                        false,
                    ),
                    Err(e) => (Err(e), Some(scratch_dev_used), rec_in_prog),
                }
            }
            _ => unreachable!(),
        }
    }

    fn kick_hw_wdi_dir(wdi_dir: &Path) -> std::io::Result<()> {
        let val_path = wdi_dir.join("value");
        std::fs::write(&val_path, "1\n")?;
        std::thread::sleep(Duration::from_micros(300));
        std::fs::write(&val_path, "0\n")?;
        Ok(())
    }

    fn setup_sysfs_gpio_falling_irq(gpio: u32) -> std::io::Result<File> {
        let _ = std::fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        let base = format!("/sys/class/gpio/gpio{gpio}");
        std::fs::write(format!("{base}/direction"), "in\n")?;
        let _ = std::fs::write(format!("{base}/active_low"), "0\n");
        std::fs::write(format!("{base}/edge"), "falling\n")?;
        let mut f = File::open(format!("{base}/value"))?;
        let mut dummy = [0u8; 8];
        let _ = f.read(&mut dummy);
        Ok(f)
    }

    fn is_irq_low(irq_gpio: &mut Option<File>) -> bool {
        let Some(f) = irq_gpio.as_mut() else {
            return false;
        };
        let mut buf = [0u8; 8];
        let _ = f.seek(SeekFrom::Start(0));
        f.read(&mut buf)
            .ok()
            .is_some_and(|n| n > 0 && buf[0] == b'0')
    }

    fn wait_vip_irq(irq_gpio: &mut Option<File>, timeout_ms: c_int) -> bool {
        let Some(f) = irq_gpio.as_mut() else {
            std::thread::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
            return true; // fallback periodic poll when GPIO42 sysfs is unavailable
        };
        let mut pfd = PollFd {
            fd: f.as_raw_fd(),
            events: POLLPRI | POLLERR,
            revents: 0,
        };
        // SAFETY: Valid PollFd pointer for 1 open fd.
        let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            let mut buf = [0u8; 8];
            let _ = f.seek(SeekFrom::Start(0));
            let _ = f.read(&mut buf);
            return true;
        }
        if rc == 0 {
            return is_irq_low(irq_gpio);
        }
        false
    }

    fn spi_transfer_20(
        spi: &File,
        tx: &[u8; VIP_FRAME_LEN],
        cs_change: u8,
    ) -> Result<[u8; VIP_FRAME_LEN], String> {
        let mut rx = [0u8; VIP_FRAME_LEN];
        let mut xfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as usize as u64,
            rx_buf: rx.as_mut_ptr() as usize as u64,
            len: VIP_FRAME_LEN as u32,
            speed_hz: VIP_SPI_SPEED_HZ,
            delay_usecs: 0,
            bits_per_word: 8,
            cs_change,
            pad: [0u8; 4],
        };
        // SAFETY: Valid open spidev fd and 32-byte spi_ioc_transfer struct matching Linux ABI.
        let rc = unsafe { ioctl(spi.as_raw_fd(), SPI_IOC_MESSAGE_1, &mut xfer) };
        if rc < 0 {
            return Err(format!(
                "SPI_IOC_MESSAGE(1) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(rx)
    }

    /// Background Renesas VIP SPI + `DO_WDI` keepalive guard (joined cleanly before reboot).
    /// Also tracks Commander `OK` (`0x009e`/`0x00ab`) edge presses so post-install Complete and
    /// Error screens wait safely for user confirmation without starving the 20 s VIP watchdog.
    pub(crate) struct VipKeepaliveGuard {
        stop: Arc<AtomicBool>,
        ok_presses: Arc<AtomicU32>,
        handle: Option<std::thread::JoinHandle<VipKeepaliveStats>>,
    }

    impl VipKeepaliveGuard {
        pub(super) fn ok_press_count(&self) -> u32 {
            self.ok_presses.load(Ordering::Acquire)
        }

        pub(crate) fn start() -> Result<Self, String> {
            validate_vip_spi_dev(VIP_SPI_DEV).map_err(|e| e.to_string())?;
            let sym = std::fs::symlink_metadata(VIP_SPI_DEV)
                .map_err(|e| format!("lstat {VIP_SPI_DEV}: {e}"))?;
            if sym.file_type().is_symlink() || !sym.file_type().is_char_device() {
                return Err(format!("{VIP_SPI_DEV} is not a non-symlink char device"));
            }
            let spi = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open(VIP_SPI_DEV)
                .map_err(|e| format!("open {VIP_SPI_DEV}: {e}"))?;
            let fd_meta = spi
                .metadata()
                .map_err(|e| format!("fstat {VIP_SPI_DEV}: {e}"))?;
            if !fd_meta.file_type().is_char_device() {
                return Err(format!("{VIP_SPI_DEV} fd is not a char device"));
            }

            let fd = spi.as_raw_fd();
            let mode: u8 = VIP_SPI_MODE;
            let bpw: u8 = 8;
            let speed: u32 = VIP_SPI_SPEED_HZ;
            // SAFETY: Valid spidev fd and correctly sized ioctl pointers.
            unsafe {
                if ioctl(fd, SPI_IOC_WR_MODE, &mode) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MODE failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_BITS_PER_WORD, &bpw) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_BITS_PER_WORD failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ, &speed) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MAX_SPEED_HZ failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }

            // Belt-and-suspenders HW WDI safety: keep DO_WDI_DISABLE (`Watchdog Disable` / gpio87)
            // HIGH and pulse DO_WDI (`Watchdog Interrupt` / gpio84) every 400 ms alongside VIP SPI
            // 0x0030 heartbeats!
            if let Err(e) =
                set_sysfs_gpio_output(HW_WDI_DISABLE_GPIO, &HW_WDI_DISABLE_ALIASES, true)
            {
                eprintln!("GL_FLASH_HELPER_WDI_DISABLE_WARN: {e}");
            }
            let wdi_dir = set_sysfs_gpio_output(HW_WDI_GPIO, &HW_WDI_ALIASES, false)
                .unwrap_or_else(|e| {
                    eprintln!("GL_FLASH_HELPER_WDI_INIT_WARN: {e}");
                    find_exported_sysfs_gpio_dir(
                        Path::new("/sys/class/gpio"),
                        &HW_WDI_ALIASES,
                        HW_WDI_GPIO,
                    )
                    .unwrap_or_else(|| PathBuf::from(format!("/sys/class/gpio/gpio{HW_WDI_GPIO}")))
                });
            let mut irq_gpio = match setup_sysfs_gpio_falling_irq(VIP_IRQ_GPIO) {
                Ok(f) => Some(f),
                Err(e) => {
                    eprintln!("GL_FLASH_HELPER_VIP_IRQ_WARN: gpio{VIP_IRQ_GPIO}: {e}");
                    None
                }
            };

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let ok_presses = Arc::new(AtomicU32::new(0));
            let ok_presses_bg = Arc::clone(&ok_presses);

            let handle = std::thread::Builder::new()
                .name("gl-vip-hb".to_string())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let mut link = VipLinkMini::new();
                    link.enqueue_startup_handshake();
                    let mut last_hb = Instant::now();
                    let mut last_wdi: Option<Instant> = None;
                    let mut wdi_kicks: u64 = 0;
                    let mut initial_pending = is_irq_low(&mut irq_gpio);
                    let mut logged_cs_fallback = false;
                    let mut last_ok_seen: u64 = 0;

                    while !stop_bg.load(Ordering::Acquire) {
                        let now = Instant::now();
                        let wdi_due = match last_wdi {
                            None => true,
                            Some(prev) => {
                                now.saturating_duration_since(prev) >= Duration::from_millis(400)
                            }
                        };
                        if wdi_due {
                            if kick_hw_wdi_dir(&wdi_dir).is_ok() {
                                wdi_kicks = wdi_kicks.saturating_add(1);
                            }
                            last_wdi = Some(now);
                        }
                        if now.saturating_duration_since(last_hb) >= Duration::from_millis(900) {
                            link.enqueue_heartbeat();
                            last_hb = now;
                        }

                        let ready = if initial_pending {
                            initial_pending = false;
                            true
                        } else {
                            wait_vip_irq(&mut irq_gpio, 50)
                        };

                        if ready {
                            let (tx, sent_data) = link.next_tx_frame();
                            if let Ok(rx) = spi_transfer_20(&spi, &tx, link.cs_change) {
                                link.on_rx_frame(&rx, sent_data);
                                if link.ok_presses > last_ok_seen {
                                    last_ok_seen = link.ok_presses;
                                    ok_presses_bg.store(last_ok_seen as u32, Ordering::Release);
                                }
                                if link.cs_change == 1 && !logged_cs_fallback {
                                    logged_cs_fallback = true;
                                    println!(
                                        "GL_FLASH_HELPER_VIP_CS_FALLBACK: cs_change=1 after {} transfers",
                                        link.transfers
                                    );
                                }
                            }
                        }
                    }

                    VipKeepaliveStats {
                        transfers: link.transfers,
                        rx_acks: link.rx_acks,
                        rx_valid: link.rx_valid,
                        rx_nacks: link.rx_nacks,
                        hb_queued: link.hb_queued,
                        wdi_kicks,
                        cs_change: link.cs_change,
                    }
                })
                .map_err(|e| format!("spawn gl-vip-hb thread failed: {e}"))?;

            Ok(Self {
                stop,
                ok_presses,
                handle: Some(handle),
            })
        }

        pub(crate) fn stop_and_join(mut self) -> VipKeepaliveStats {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                h.join().unwrap_or_default()
            } else {
                VipKeepaliveStats::default()
            }
        }
    }

    impl Drop for VipKeepaliveGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    pub(super) fn attach_console() {
        let Ok(c_console) = CString::new("/dev/console") else {
            return;
        };
        // SAFETY: NUL-terminated path; materializes /dev/console (5,1) via shared helper if absent.
        unsafe {
            let mut fd = open(c_console.as_ptr(), O_RDWR);
            if fd < 0 {
                let _ = ensure_dev_node_major_minor(
                    Path::new("/dev/console"),
                    SysfsDevKind::Char,
                    5,
                    1,
                );
                fd = open(c_console.as_ptr(), O_RDWR);
            }
            if fd >= 0 {
                let _ = dup2(fd, 0);
                let _ = dup2(fd, 1);
                let _ = dup2(fd, 2);
                if fd > 2 {
                    let _ = close(fd);
                }
            }
        }
    }

    pub(super) fn insmod_file(path: &Path) -> Result<(), String> {
        const MAX_KO_BYTES: u64 = 2 * 1024 * 1024;
        let sym = std::fs::symlink_metadata(path).map_err(|e| format!("lstat failed: {e}"))?;
        if sym.file_type().is_symlink() {
            return Err("refusing symlink kernel module".to_string());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open(path)
            .map_err(|e| format!("open failed: {e}"))?;
        let meta = file.metadata().map_err(|e| format!("fstat failed: {e}"))?;
        if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_KO_BYTES {
            return Err(format!(
                "module must be a regular file in 1..={MAX_KO_BYTES} bytes"
            ));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_KO_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read failed: {e}"))?;
        if bytes.len() as u64 > MAX_KO_BYTES {
            return Err(format!("module grew beyond {MAX_KO_BYTES} bytes"));
        }
        let empty = CString::new("").unwrap();
        // SAFETY: `bytes` stays alive across `SYS_init_module` and `empty` is NUL-terminated.
        let rc = unsafe {
            syscall(
                SYS_INIT_MODULE,
                bytes.as_ptr(),
                bytes.len() as c_ulong,
                empty.as_ptr(),
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(EEXIST) {
            return Ok(());
        }
        Err(format!("SYS_init_module failed: {err}"))
    }

    pub(crate) fn sync_and_reboot_with_carrier(carrier_bin: Option<&Path>) -> ! {
        // SAFETY: Standard Linux sync(2) flushes dirty VFS/block buffers before reset.
        unsafe {
            sync();
        }
        std::thread::sleep(Duration::from_millis(100));

        // On Stock 3.0.35 PID 1 (`CONFIG_MAGIC_SYSRQ=n`, no JCI `sm`), `reboot(RESTART)` can
        // stall 15–21 s waiting on the VIP hardware watchdog. Invoke `mzd-carrier wdog-reset`
        // (isolated Layer-0 `/dev/mem` WDOG1_WCR @ 0x020bc000 = 0x0004 boundary) for an instant
        // `< 100 ms` i.MX6Q warm reset, falling back cleanly to `reboot(RESTART)` if unavailable.
        let carrier = carrier_bin.unwrap_or_else(|| Path::new("/bin/mzd-carrier"));
        let carrier_ok = std::fs::symlink_metadata(carrier)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .unwrap_or(false);
        if carrier_ok {
            let args = crate::stage2_menu::build_stage2_wdog_reset_args();
            match Command::new(carrier).args(&args).status() {
                Ok(st) => {
                    eprintln!(
                        "GL_FLASH_HELPER_REBOOT_WARN: {} wdog-reset returned ({st}); falling back to reboot(RESTART)",
                        carrier.display()
                    );
                }
                Err(e) => {
                    eprintln!(
                        "GL_FLASH_HELPER_REBOOT_WARN: exec {} wdog-reset failed ({e}); falling back to reboot(RESTART)",
                        carrier.display()
                    );
                }
            }
        }

        // SAFETY: Standard Linux reboot(LINUX_REBOOT_CMD_RESTART) fallback as PID 1.
        unsafe {
            let _ = reboot(LINUX_REBOOT_CMD_RESTART);
        }
        let _ = std::fs::write("/proc/sysrq-trigger", b"b");
        loop {
            std::thread::sleep(Duration::from_secs(10));
        }
    }

    pub(crate) fn sync_and_reboot() -> ! {
        sync_and_reboot_with_carrier(None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_pid1_stage2_menu(
        fb_prog: Fb0ProgressPresenter,
        vip_guard: Option<VipKeepaliveGuard>,
        initial_screen: crate::stage2_menu::Stage2InitialScreen,
        factory_sector0_path: Option<PathBuf>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<crate::sha256::Digest>,
        carrier_bin_path: Option<PathBuf>,
        kexec_module_path: Option<PathBuf>,
        bench_stdin_cfg: bool,
        cancel_exits_to_stock: bool,
    ) -> ! {
        use crate::stage2_menu::linux_stage2::{LinuxStage2Hardware, LinuxStage2Paths};
        use crate::stage2_menu::{
            Mzb1BootControlStore, Stage2InitialScreen, Stage2SessionConfig,
            cmdline_indicates_stage1_recovery, run_stage2_session, select_stage2_os_data_dev,
        };

        let _ = wait_block_dev(
            Path::new("/dev/mmcblk0"),
            "/sys/block/mmcblk0/dev",
            50,
            Duration::from_millis(100),
        );
        if !wait_block_dev(
            Path::new("/dev/mmcblk0p1"),
            "/sys/block/mmcblk0/mmcblk0p1/dev",
            20,
            Duration::from_millis(50),
        ) {
            eprintln!("STAGE2_MMC_P1_WARN: /dev/mmcblk0p1 did not appear via sysfs");
        }
        let has_p4 = wait_block_dev(
            Path::new("/dev/mmcblk0p4"),
            "/sys/block/mmcblk0/mmcblk0p4/dev",
            10,
            Duration::from_millis(50),
        );
        let has_p3 = wait_block_dev(
            Path::new("/dev/mmcblk0p3"),
            "/sys/block/mmcblk0/mmcblk0p3/dev",
            10,
            Duration::from_millis(50),
        );
        let has_boot1 = wait_block_dev(
            Path::new(DEFAULT_BOOT1_DEVICE),
            "/sys/block/mmcblk0boot1/dev",
            10,
            Duration::from_millis(50),
        );

        let p3_dir = PathBuf::from("/tmp/mzd-p3");
        let data_dir = PathBuf::from("/tmp/mzd-data");
        let _ = std::fs::create_dir_all(&p3_dir);
        let _ = std::fs::create_dir_all(&data_dir);

        let effective_boot1 =
            boot1_path.or_else(|| has_boot1.then(|| PathBuf::from(DEFAULT_BOOT1_DEVICE)));

        // Guard #3: Classify internal CMU storage strictly read-only (while VIP keepalive is still
        // running!) BEFORE mounting p3/p4 so an unsupported layout NEVER triggers an ext4 mount or
        // journal replay!
        let initial_storage_state = crate::stage2_menu::linux_stage2::probe_cmu_storage_linux(
            Path::new("/dev/mmcblk0"),
            effective_boot1.as_deref(),
            Path::new("/dev/ffx00"),
        );
        let storage_unsupported = matches!(
            initial_storage_state,
            mzd_boot_layout::classifier::CmuStorageState::UnsupportedStorage(_)
        );

        if !storage_unsupported && let Some(data_dev) = select_stage2_os_data_dev(has_p4, has_p3) {
            let data_str = data_dir.to_string_lossy().to_string();
            if let Err(e) = mount_fs(data_dev, &data_str, "ext4", MS_NOATIME, "") {
                eprintln!("STAGE2_MOUNT_DATA_WARN: mount {data_dev} -> {data_str}: {e}");
            }
            if has_p4 && has_p3 {
                let p3_str = p3_dir.to_string_lossy().to_string();
                if let Err(e) = mount_fs(
                    "/dev/mmcblk0p3",
                    &p3_str,
                    "ext4",
                    MS_RDONLY | MS_NOATIME,
                    "",
                ) {
                    eprintln!("STAGE2_MOUNT_P3_RO_WARN: {e}");
                }
            }
        }

        // Release initial bring-up VipKeepaliveGuard cleanly BEFORE handing `/dev/spidev1.0`
        // to the interactive Stage 2 `/dev/fb0` menu loop (so there is zero SPI contention!).
        stop_vip_and_log(vip_guard);

        let mut paths = LinuxStage2Paths {
            p3_dir: if has_p3 && !has_p4 {
                data_dir.clone()
            } else {
                p3_dir
            },
            data_dir: data_dir.clone(),
            boot1_path: effective_boot1.clone(),
            factory_sector0_fallback: factory_sector0_path,
            expected_stock_sha256,
            ..LinuxStage2Paths::default()
        };
        if let Some(cb) = carrier_bin_path {
            paths.carrier_bin = cb;
        }
        if let Some(km) = kexec_module_path {
            paths.kexec_module = km;
        }

        let effective_initial = if initial_screen == Stage2InitialScreen::Menu
            && std::fs::read_to_string("/proc/cmdline")
                .is_ok_and(|c| cmdline_indicates_stage1_recovery(&c))
        {
            Stage2InitialScreen::Recovery
        } else {
            initial_screen
        };

        let cfg = Stage2SessionConfig {
            initial_screen: effective_initial,
            bench_stdin: bench_stdin_cfg || is_bench_cmdline(),
            cancel_exits_to_stock,
            ..Stage2SessionConfig::default()
        };

        let mut store = Mzb1BootControlStore::new(
            &data_dir,
            effective_boot1,
            Some(paths.ffx00_path.clone()),
            false,
            true,
        );
        let mut hw = LinuxStage2Hardware::new_with_storage_state(
            paths,
            cfg.clone(),
            Some(fb_prog.into_display()),
            false,
            Some(initial_storage_state),
        );
        match run_stage2_session(&cfg, &mut store, &mut hw) {
            Ok(reason) => println!("STAGE2_MENU_EXIT: {reason:?}"),
            Err(e) => eprintln!("STAGE2_MENU_FAIL: {e}"),
        }

        let final_carrier = hw.carrier_bin_path().to_path_buf();
        hw.blank_display_before_reboot();
        umount_path("/tmp/mzd-p3");
        umount_path("/tmp/mzd-data");
        blank_lvds_display_best_effort();
        sync_and_reboot_with_carrier(Some(&final_carrier));
    }
}
