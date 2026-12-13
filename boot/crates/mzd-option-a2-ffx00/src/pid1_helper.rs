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
use crate::FFX00_TOTAL_BYTES;
#[cfg(target_os = "linux")]
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::mzf1::{
    DEFAULT_BOOT1_DEVICE, DEFAULT_STOCK_TOOB_FALLBACK, resolve_factory_sector0_with_fallback,
};
use crate::sha256::Digest;
use crate::{
    DEFAULT_LINUX7_CMDLINE, InstallOptions, OptionA2Error, RevertOptions, SplitInstallOptions,
    WriteSafetyAuth, install_option_a2, install_split_toob, revert_to_factory,
    revert_to_factory_from_bytes,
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

/// Strictly parse `action.env` text into a [`FlashHelperConfig`] without invoking any shell.
pub fn parse_action_env(raw: &str) -> Result<FlashHelperConfig, OptionA2Error> {
    let mut action: Option<String> = None;
    let mut factory_sector0: PathBuf = PathBuf::from(DEFAULT_FACTORY_SECTOR0_PATH);
    let mut restore_erased_fill = false;
    let mut scrub_boot1 = false;
    let mut scrub_boot1_explicit = false;
    let mut boot1_path: Option<PathBuf> = None;
    let mut os_name = DEFAULT_OS_DISPLAY_NAME.to_string();
    let mut expected_stock_sha256: Option<Digest> = None;
    let mut kernel_path: Option<PathBuf> = None;
    let mut expected_kernel_sha256: Option<Digest> = None;
    let mut initramfs_path: Option<PathBuf> = None;
    let mut expected_initramfs_sha256: Option<Digest> = None;
    let mut cmdline = DEFAULT_LINUX7_CMDLINE.to_string();
    let mut embed_stock_cpio = true;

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
            "GL_FH_OS_NAME" => {
                os_name = sanitize_os_display_name(val);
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
        Some(other) => Err(OptionA2Error::InvalidInput(format!(
            "unsupported GL_FH_ACTION `{other}` (expected uninstall or update)"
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
    }
}

/// Return `true` iff this process was invoked directly as Stock 3.0.35 PID 1 via
/// `rdinit=/gl-flash-helper` (basename `gl-flash-helper` AND Linux `getpid() == 1`).
pub fn should_auto_run_pid1(argv0: Option<&str>) -> bool {
    let Some(a0) = argv0 else {
        return false;
    };
    let base = Path::new(a0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base != "gl-flash-helper" {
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

/// Strictly permitted VIP MCU SPI bus node (`ecspi2 @ 0x0200c000`). `spidev0.*` (SPI NOR) is
/// unconditionally rejected by [`validate_vip_spi_dev`].
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
/// Renesas VIP SPI bus clock (`4 MHz`).
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
/// Renesas VIP SPI mode (`SPI_MODE_3`: `CPOL=1 | CPHA=1`).
pub const VIP_SPI_MODE: u8 = 3;
/// Renesas VIP SPI IRQ GPIO (`GPIO2_IO10`, falling-edge).
pub const VIP_IRQ_GPIO: u32 = 42;
/// External hardware watchdog kick GPIO (`GPIO3_IO20`, `DO_WDI`: `1 -> 300 us -> 0`).
pub const HW_WDI_GPIO: u32 = 84;
/// External hardware watchdog disable GPIO (`GPIO3_IO23`, `DO_WDI_DISABLE`: `1 = disabled`).
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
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
        FlashHelperConfig::Update { .. } => true,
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
            VipRxFrame::Data { msg_id, .. } => {
                self.rx_valid = self.rx_valid.saturating_add(1);
                self.tx_ctrl_kind = 1;
                if msg_id == VIP_MSG_HB_REQ {
                    self.enqueue_heartbeat();
                } else if msg_id == VIP_MSG_SYS_HELLO {
                    self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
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
    let cfg = match load_action_env(Path::new(DEFAULT_ACTION_ENV_PATH)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            linux_sys::sync_and_reboot();
        }
    };

    let (fb_kind, fb_os_name) = match &cfg {
        FlashHelperConfig::Uninstall { os_name, .. } => {
            (FbProgressKind::Uninstalling, os_name.as_str())
        }
        FlashHelperConfig::Update { os_name, .. } => (FbProgressKind::Installing, os_name.as_str()),
    };

    // Match Stock `/init` (`0x8c1c`): trigger deferred platform device init before loading FlashFX.
    let _ = std::fs::write("/proc/deferred_init", b"1");

    // Best-effort calm proportional-Inter `/dev/fb0` progress (step 0: Verifying 25%).
    let mut fb_prog = Fb0ProgressPresenter::open_best_effort();
    fb_prog.present(fb_kind, fb_os_name, 0);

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
            eprintln!("GL_FLASH_HELPER_FAIL: insmod {}: {e}", mpath.display());
            linux_sys::sync_and_reboot();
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
        eprintln!("GL_FLASH_HELPER_FAIL: /dev/ffx00 did not appear within 5 s");
        linux_sys::sync_and_reboot();
    }

    // Load user's own spidev.ko via strictly read-only relfs mount -> immediate umount BEFORE any
    // /dev/ffx00 write, then start background Renesas VIP SPI + DO_WDI keepalive thread (#56)!
    let need_vip = requires_vip_keepalive(&cfg);
    let vip_guard = match linux_sys::load_stock_spidev_from_ro_relfs(&release)
        .and_then(|()| linux_sys::VipKeepaliveGuard::start())
    {
        Ok(g) => {
            println!("GL_FLASH_HELPER_VIP_STARTED: dev={VIP_SPI_DEV} required={need_vip}");
            Some(g)
        }
        Err(e) => {
            if need_vip {
                eprintln!(
                    "GL_FLASH_HELPER_FAIL: VIP SPI keepalive required for long flash (>20s WDT): {e}"
                );
                linux_sys::sync_and_reboot();
            }
            eprintln!("GL_FLASH_HELPER_VIP_WARN: {e} (proceeding with fast 512 B Sector-0 revert)");
            None
        }
    };

    // Keep VIP SPI 0x0030 + DO_WDI watchdogs fed continuously throughout multi-minute
    // p1 copies / NAND writes: Step 1 (Verifying/Backing up) -> Step 2 (Flashing/Restoring)
    // -> Step 3 (Done / Restarting) with calm proportional-Inter /dev/fb0 progress!
    fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
        kind: fb_kind,
        os_name: fb_os_name,
        pct: 48,
        step_label: match fb_kind {
            FbProgressKind::Installing => "Installing",
            FbProgressKind::Uninstalling => "Uninstalling",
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
    });

    let auth = WriteSafetyAuth {
        allow_regular_file: false,
        human_signoff_and_backup: true,
        confirmed_device_size: Some(FFX00_TOTAL_BYTES),
    };

    match execute_flash_helper_action(&cfg, ffx_path, auth) {
        Ok(rep) => {
            // Calm `/dev/fb0` progress (step 2: Done. / Restarting 100%).
            fb_prog.present(fb_kind, fb_os_name, 2);
            println!("GL_FLASH_HELPER_OK: action={} {}", rep.action, rep.detail);
        }
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
        }
    }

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

    linux_sys::sync_and_reboot();
}

#[cfg(target_os = "linux")]
mod linux_sys {
    use super::{
        HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, VIP_FRAME_LEN, VIP_IRQ_GPIO, VIP_SPI_DEV, VIP_SPI_MODE,
        VIP_SPI_SPEED_HZ, VipKeepaliveStats, VipLinkMini, resolve_relfs_module_paths,
        resolve_spidev_module_path, validate_vip_spi_dev,
    };
    use std::ffi::{CString, c_char, c_int, c_long, c_ulong, c_void};
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const O_RDWR: c_int = 2;
    const S_IFCHR: u32 = 0o020_000;
    const S_IFBLK: u32 = 0o060_000;
    const AT_FDCWD: c_int = -100;
    const EEXIST: i32 = 17;
    const LINUX_REBOOT_CMD_RESTART: c_int = 0x0123_4567;
    const MS_RDONLY: c_ulong = 0x0001;
    const MS_NOATIME: c_ulong = 0x0400;
    const MNT_DETACH: c_int = 2;
    const POLLPRI: i16 = 0x0002;
    const POLLERR: i16 = 0x0008;

    const SPI_IOC_WR_MODE: usize = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: usize = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: usize = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: usize = 0x4020_6b00;

    #[cfg(target_arch = "arm")]
    const SYS_INIT_MODULE: c_long = 128;
    #[cfg(target_arch = "x86_64")]
    const SYS_INIT_MODULE: c_long = 175;
    #[cfg(target_arch = "aarch64")]
    const SYS_INIT_MODULE: c_long = 105;

    #[cfg(target_arch = "arm")]
    const SYS_MKNODAT: c_long = 324;
    #[cfg(target_arch = "x86_64")]
    const SYS_MKNODAT: c_long = 259;
    #[cfg(target_arch = "aarch64")]
    const SYS_MKNODAT: c_long = 33;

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
        fn umount2(target: *const c_char, flags: c_int) -> c_int;
        fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn ioctl(fd: c_int, request: usize, ...) -> c_int;
        fn sync();
        fn reboot(cmd: c_int) -> c_int;
        fn syscall(num: c_long, ...) -> c_long;
    }

    #[inline]
    fn encode_linux_dev(major: u32, minor: u32) -> c_ulong {
        let v = (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12);
        v as c_ulong
    }

    pub(super) fn mount_fs(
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

    fn umount_path(target: &str) {
        let Ok(c_tgt) = CString::new(target) else {
            return;
        };
        // SAFETY: Valid NUL-terminated mountpoint path.
        unsafe {
            if umount2(c_tgt.as_ptr(), 0) != 0 {
                let _ = umount2(c_tgt.as_ptr(), MNT_DETACH);
            }
        }
    }

    fn mknod_dev(path: &CString, dev_kind: u32, major: u32, minor: u32) {
        let mode: c_ulong = (dev_kind | 0o600) as c_ulong;
        let dev = encode_linux_dev(major, minor);
        // SAFETY: Valid AT_FDCWD + NUL-terminated path + kernel-encoded dev_t.
        unsafe {
            let _ = syscall(SYS_MKNODAT, AT_FDCWD as c_long, path.as_ptr(), mode, dev);
        }
    }

    fn parse_sysfs_dev(sysfs_dev_path: &str) -> Option<(u32, u32)> {
        let dev_txt = std::fs::read_to_string(sysfs_dev_path).ok()?;
        let (maj_s, min_s) = dev_txt.trim().split_once(':')?;
        Some((maj_s.parse::<u32>().ok()?, min_s.parse::<u32>().ok()?))
    }

    pub(super) fn wait_block_dev(
        dev_path: &Path,
        sysfs_dev_path: &str,
        attempts: usize,
        delay: Duration,
    ) -> bool {
        let cpath = dev_path.to_str().and_then(|s| CString::new(s).ok());
        for _ in 0..attempts {
            if let Ok(m) = std::fs::symlink_metadata(dev_path) {
                if m.file_type().is_symlink() {
                    return false;
                }
                if m.file_type().is_block_device() {
                    return true;
                }
            }
            if let (Some(cp), Some((maj, min))) = (&cpath, parse_sysfs_dev(sysfs_dev_path)) {
                mknod_dev(cp, S_IFBLK, maj, min);
            }
            std::thread::sleep(delay);
        }
        false
    }

    fn wait_char_dev(
        dev_path: &Path,
        sysfs_dev_path: &str,
        attempts: usize,
        delay: Duration,
    ) -> bool {
        let cpath = dev_path.to_str().and_then(|s| CString::new(s).ok());
        for _ in 0..attempts {
            if let Ok(m) = std::fs::symlink_metadata(dev_path) {
                if m.file_type().is_symlink() {
                    return false;
                }
                if m.file_type().is_char_device() {
                    return true;
                }
            }
            if let (Some(cp), Some((maj, min))) = (&cpath, parse_sysfs_dev(sysfs_dev_path)) {
                mknod_dev(cp, S_IFCHR, maj, min);
            }
            std::thread::sleep(delay);
        }
        false
    }

    /// Load Stock's own `spidev.ko` by loading `relos/reliance/relfs` from Stock's initrd,
    /// strictly read-only mounting `/dev/ffx01p1` on `/newroot` (`MS_RDONLY | MS_NOATIME`),
    /// calling `SYS_init_module` on `spidev.ko`, and unconditionally unmounting `/newroot`
    /// BEFORE any write to `/dev/ffx00`!
    pub(super) fn load_stock_spidev_from_ro_relfs(release: &str) -> Result<(), String> {
        let spi_path = Path::new(VIP_SPI_DEV);
        if let Ok(m) = std::fs::symlink_metadata(spi_path)
            && m.file_type().is_char_device()
        {
            return Ok(());
        }

        let relfs_mods = resolve_relfs_module_paths(Path::new("/lib/modules"), release);
        for mpath in &relfs_mods {
            insmod_file(mpath).map_err(|e| format!("insmod {}: {e}", mpath.display()))?;
            println!("GL_FLASH_HELPER_INSMOD_OK: {}", mpath.display());
        }

        let root_dev = Path::new("/dev/ffx01p1");
        if !wait_block_dev(
            root_dev,
            "/sys/block/ffx01/ffx01p1/dev",
            30,
            Duration::from_millis(100),
        ) {
            return Err("/dev/ffx01p1 did not appear within 3 s".to_string());
        }

        let newroot = Path::new("/newroot");
        if let Ok(m) = std::fs::symlink_metadata(newroot)
            && m.file_type().is_symlink()
        {
            return Err("refusing symlink /newroot".to_string());
        }
        let _ = std::fs::create_dir_all(newroot);

        // Strictly read-only mount matching Stock `/init` flags `0x0401` (`MS_RDONLY | MS_NOATIME`).
        mount_fs(
            "/dev/ffx01p1",
            "/newroot",
            "relfs",
            MS_RDONLY | MS_NOATIME,
            "",
        )?;

        let insmod_res = match resolve_spidev_module_path(newroot, release) {
            Some(ko) => insmod_file(&ko)
                .map(|()| println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()))
                .map_err(|e| format!("insmod {}: {e}", ko.display())),
            None => Err(format!(
                "spidev.ko not found under /newroot/lib/modules/{{{release},3.0.35,*}}"
            )),
        };

        // ALWAYS unmount /newroot immediately before returning or writing to /dev/ffx00!
        umount_path("/newroot");
        insmod_res?;

        if !wait_char_dev(
            spi_path,
            "/sys/class/spidev/spidev1.0/dev",
            20,
            Duration::from_millis(100),
        ) {
            return Err(format!(
                "{VIP_SPI_DEV} did not appear within 2 s after spidev.ko"
            ));
        }
        Ok(())
    }

    fn setup_sysfs_gpio_out(gpio: u32, high: bool) -> std::io::Result<()> {
        let _ = std::fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        let base = format!("/sys/class/gpio/gpio{gpio}");
        std::fs::write(
            format!("{base}/direction"),
            if high { "high\n" } else { "low\n" },
        )
    }

    fn kick_hw_wdi(gpio: u32) -> std::io::Result<()> {
        let val_path = format!("/sys/class/gpio/gpio{gpio}/value");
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
    pub(super) struct VipKeepaliveGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<VipKeepaliveStats>>,
    }

    impl VipKeepaliveGuard {
        pub(super) fn start() -> Result<Self, String> {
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

            // Belt-and-suspenders HW WDI safety: keep DO_WDI_DISABLE (gpio87) HIGH and pulse
            // DO_WDI (gpio84) every 400 ms alongside VIP SPI 0x0030 heartbeats.
            let _ = setup_sysfs_gpio_out(HW_WDI_DISABLE_GPIO, true);
            let _ = setup_sysfs_gpio_out(HW_WDI_GPIO, false);
            let mut irq_gpio = setup_sysfs_gpio_falling_irq(VIP_IRQ_GPIO).ok();

            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);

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

                    while !stop_bg.load(Ordering::Acquire) {
                        let now = Instant::now();
                        let wdi_due = match last_wdi {
                            None => true,
                            Some(prev) => {
                                now.saturating_duration_since(prev) >= Duration::from_millis(400)
                            }
                        };
                        if wdi_due {
                            if kick_hw_wdi(HW_WDI_GPIO).is_ok() {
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
                handle: Some(handle),
            })
        }

        pub(super) fn stop_and_join(mut self) -> VipKeepaliveStats {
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
        // SAFETY: NUL-terminated path, creates /dev/console (5,1) only if absent.
        unsafe {
            let mut fd = open(c_console.as_ptr(), O_RDWR);
            if fd < 0 {
                mknod_dev(&c_console, S_IFCHR, 5, 1);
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

    pub(super) fn sync_and_reboot() -> ! {
        // SAFETY: Standard Linux sync() + reboot(LINUX_REBOOT_CMD_RESTART) as PID 1.
        unsafe {
            sync();
            sync();
        }
        std::thread::sleep(Duration::from_millis(250));
        unsafe {
            let _ = reboot(LINUX_REBOOT_CMD_RESTART);
        }
        let _ = std::fs::write("/proc/sysrq-trigger", b"b");
        loop {
            std::thread::sleep(Duration::from_secs(10));
        }
    }
}
