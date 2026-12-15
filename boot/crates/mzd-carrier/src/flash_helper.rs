// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room `~4 s` Stock-3.0.35 Flash-Helper Initrd Builder (`#53`, Phase 2B).
//!
//! Enables zero-USB / zero-SD 1-Tap **Uninstall Greenlight** and 1-Tap **Stage-0 Safe USB
//! Update** directly from Kodo Settings without booting Stock JCI / Opera / systemd and with
//! **zero proprietary Mazda binaries in git**:
//!
//! 1. Reads the user's own `/lib/stock/ffx00-stock.bin` (`3,985,408 B`, sectors `0..=7,783`):
//!    - `factory_sector0` (`[0..512]`): verified Stock 3.0.35 `TOOB`.
//!    - Stock 3.0.35 `zImage` (`type=0`) and Stock 3.0.35 `initrd` (`type=1`, gzip-compressed
//!      SVR4 `newc` CPIO carrying the user's own `ffxos.ko`, `flashfx.ko`, and `ffxblk.ko`).
//!      *(Empirically verified on `74.00.324A`: Stock's initrd has NO `/bin/sh` or BusyBox;
//!      therefore `/gl-flash-helper` MUST be a self-contained static ARMv7 musl ELF binary!)*
//! 2. Builds a deterministic, 4-byte-aligned SVR4 `newc` (`070701`) CPIO overlay with zero path
//!    collisions against Stock's 55 initrd entries:
//!    - `/gl-flash-helper` (`0755` static ARMv7 musl `option-a2-ffx00` ELF running as PID 1)
//!    - `/gl-fh` (`0755` directory)
//!    - `/gl-fh/factory-sector0.bin` (`0444`, `512 B`)
//!    - `/gl-fh/action.env` (`0444`, strictly validated `KEY=VALUE` parsed in Rust without a shell)
//!    - (For `Update` only:) pre-SHA-256-verified `/gl-fh/kernel.dtb` and optional
//!      `/gl-fh/initramfs.bin` (staged into RAM so unplugging USB mid-update cannot fail!)
//! 3. Prepends `overlay_cpio || zero_pad(0..3) || stock_initrd`:
//!    - Linux `3.0.35` `init/initramfs.c` (`unpack_to_rootfs`) unpacks the uncompressed `newc`
//!      overlay first until `TRAILER!!!`, resets cleanly, and hands the unmodified gzip-compressed
//!      `stock_initrd` to `gunzip` with **zero trailing bytes** after the gzip stream!
//!    - Patches Stock's `ATAG_CMDLINE` with `rdinit=/gl-flash-helper` so Stock 3.0.35 executes
//!      `/gl-flash-helper` directly as PID 1, loads `ffxos.ko -> flashfx.ko -> ffxblk.ko`, runs
//!      `revert` or Stage-0 `install` in-process, verifies SHA-256 readback, syncs, and reboots
//!      in `~3–4 s`!

use crate::kexec_stock::{KexecStockError, MAX_STOCK_INITRD_BYTES};
use crate::sha256::{Digest, Sha256};

/// Default path to the static ARMv7 musl `option-a2-ffx00` binary inside Phase 2B initramfs.
pub const DEFAULT_OPTION_A2_BIN_PATH: &str = "/bin/option-a2-ffx00";
/// Default embedded Stock 3.0.35 `0..=7,783` backup path unpacked by Split-TOOB.
pub const DEFAULT_EMBEDDED_STOCK_PATH: &str = "/lib/stock/ffx00-stock.bin";
/// Default Linux 7 `type=2` cmdline written during Stage-0 Safe Updates.
pub const DEFAULT_UPDATE_CMDLINE: &str = "greenlight.direct_ibc=1";
/// PID-1 executable path invoked via `rdinit=/gl-flash-helper`.
pub const FLASH_HELPER_INIT_PATH: &str = "/gl-flash-helper";
/// Stage 2 interactive PID-1 executable path inside `stage2-overlay.cpio[.gz]`.
pub const STAGE2_INIT_PATH: &str = "/mzd-boot";
/// Dedicated overlay directory (disjoint from all 55 entries in Stock 3.0.35's initrd).
pub const FLASH_HELPER_DATA_DIR: &str = "/gl-fh";
/// Maximum bounded size for `/bin/option-a2-ffx00` (`4 MiB`).
pub const MAX_OPTION_A2_BIN_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum bounded size for `stage2-overlay.cpio[.gz]` (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;
/// Maximum bounded size for an update kernel payload (`18 MiB`).
pub const MAX_UPDATE_KERNEL_BYTES: u64 = 18 * 1024 * 1024;
/// Maximum bounded size for an update initramfs payload (`16 MiB`).
pub const MAX_UPDATE_INITRAMFS_BYTES: u64 = 16 * 1024 * 1024;

const CPIO_NEWC_HDR_LEN: usize = 110;
const CPIO_MODE_DIR: u32 = 0o040_755;
const CPIO_MODE_REG_RO: u32 = 0o100_444;
const CPIO_MODE_REG_EXEC: u32 = 0o100_755;

/// Requested flash-helper operation inside the `~4 s` Stock 3.0.35 PID-1 helper environment.
#[derive(Debug, Clone)]
pub enum FlashHelperAction {
    /// Restore factory Stock 3.0.35 sector 0 (optionally refilling `8,192..44,680` with `0xfe`
    /// and scrubbing `mmcblk0boot1` back to its recorded factory fill byte).
    Uninstall {
        restore_erased_fill: bool,
        scrub_boot1: bool,
        os_name: Option<String>,
    },
    /// Execute Stage-0 Safe Update (`--allow-upgrade`: revert Sector 0 -> Stock, write new
    /// Single-TOOB or Split-TOOB payloads from RAM, verify SHA-256 readback, flip Sector 0).
    Update {
        kernel: Vec<u8>,
        initramfs: Option<Vec<u8>>,
        target_cmdline: String,
        expected_kernel_sha256: Digest,
        expected_initramfs_sha256: Option<Digest>,
        embed_stock_cpio: bool,
        os_name: Option<String>,
    },
    /// Execute Path A first-time `mmcblk0p1` shrink + `mmcblk0p3` creation + Slot A install +
    /// standalone `mzd-boot` flash (or automatic `MZD_RECOVERY/` resume) strictly as Stock 3.0.35
    /// PID 1 (zero JCI/`sm`/`gracenote_server` contention, continuous VIP `0x0030` + `DO_WDI`).
    PathAInstall {
        kernel: Vec<u8>,
        initramfs: Vec<u8>,
        target_cmdline: String,
        expected_kernel_sha256: Digest,
        expected_initramfs_sha256: Digest,
        rootfs_rel: String,
        expected_rootfs_sha256: Option<Digest>,
        os_id: Option<String>,
        os_name: Option<String>,
        os_version: Option<String>,
        scratch_dev: Option<String>,
    },
    /// Execute Option 2A full Uninstall (or `MZD_RECOVERY/` resume) back to 0-byte-diff factory
    /// Stock (Sector 0 first -> tail `0xFE` -> exact 512 B MBR -> full `p1` restore -> `boot1`
    /// scrub) strictly as Stock 3.0.35 PID 1.
    PathAUninstall {
        os_name: Option<String>,
        scratch_dev: Option<String>,
    },
}

/// Inputs to [`build_flash_helper_initrd`].
#[derive(Debug)]
pub struct FlashHelperBuildInputs<'a> {
    pub stock_initrd: &'a [u8],
    pub factory_sector0: &'a [u8; 512],
    pub option_a2_bin: &'a [u8],
    pub action: FlashHelperAction,
    pub expected_stock_sha256: Option<Digest>,
}

/// Verified flash-helper initrd + metadata ready for `plan_stock_kexec`.
#[derive(Debug, Clone)]
pub struct FlashHelperBuildResult {
    pub initrd: Vec<u8>,
    pub overlay_bytes: usize,
    pub total_bytes: usize,
    pub initrd_sha256: Digest,
    pub factory_sector0_sha256: Digest,
    pub option_a2_sha256: Digest,
}

const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Normalize a target `/dev/ffx00` `type=2` cmdline for internal Fast-Boot (P1-2 Trap B):
/// - Strips transient Live-USB / one-shot handoff flags (`mzd_boot.live_usb=1`,
///   `mzd_boot.stock_pid1=1`, `mzd_boot.skip_p3=1`) so internal cold boots never inherit them.
/// - Guarantees either `mzd.direct_ibc=1` or `greenlight.direct_ibc=1` is present (appending
///   `mzd.direct_ibc=1` if neither is set, or falling back to [`DEFAULT_UPDATE_CMDLINE`] when
///   empty) so internal Fast-Boot keeps 0 ms USB polling overhead.
pub fn ensure_internal_fastboot_cmdline(raw: Option<&str>) -> String {
    let mut tokens: Vec<&str> = raw
        .unwrap_or("")
        .split_whitespace()
        .filter(|t| {
            !matches!(
                *t,
                "mzd_boot.live_usb=1"
                    | "mzd_boot.stock_pid1=1"
                    | "mzd_boot.skip_p3=1"
                    | "mzd_boot.confirm_install=1"
            )
        })
        .collect();
    if tokens.is_empty() {
        return DEFAULT_UPDATE_CMDLINE.to_string();
    }
    let has_direct_ibc = tokens
        .iter()
        .any(|t| matches!(*t, "mzd.direct_ibc=1" | "greenlight.direct_ibc=1"));
    if !has_direct_ibc {
        tokens.push("mzd.direct_ibc=1");
    }
    tokens.join(" ")
}

fn validate_printable_cmdline(s: &str, label: &str) -> Result<(), KexecStockError> {
    if s.is_empty() || s.len() >= 512 {
        return Err(KexecStockError::InvalidInput(format!(
            "{label} length {} outside [1, 511]",
            s.len()
        )));
    }
    if s.bytes().any(|b| {
        !(0x20..=0x7e).contains(&b)
            || matches!(b, b'\'' | b'"' | b'`' | b'$' | b'\\' | b';' | b'|' | b'&')
    }) {
        return Err(KexecStockError::InvalidInput(format!(
            "{label} contains unsafe or non-printable characters"
        )));
    }
    Ok(())
}

fn validate_safe_rel_dir(raw: &str, label: &str) -> Result<(), KexecStockError> {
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
        return Err(KexecStockError::InvalidInput(format!(
            "invalid {label} `{raw}` (must be a clean relative path)"
        )));
    }
    Ok(())
}

fn validate_os_id_hint(raw: &str) -> Result<String, KexecStockError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 48
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_');
    if !valid {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid --os-id `{trimmed}` (expected [a-z0-9][a-z0-9_-]{{0,47}})"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_scratch_dev_hint(raw: &str) -> Result<(), KexecStockError> {
    let valid = raw.starts_with("/dev/sd")
        && raw.len() >= 8
        && raw.len() <= 9
        && matches!(raw.as_bytes()[7], b'a'..=b'd')
        && (raw.len() == 8 || matches!(raw.as_bytes()[8], b'1'..=b'4'));
    if !valid {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid --scratch-dev `{raw}` (expected /dev/sd[a-d] or /dev/sd[a-d][1-4])"
        )));
    }
    Ok(())
}

/// Validate a 512-byte factory Stock 3.0.35 sector-0 `TOOB` (all entries strictly in `1..=7,788`).
pub fn validate_factory_sector0_for_helper(sector0: &[u8; 512]) -> Result<(), KexecStockError> {
    let magic = u32::from_le_bytes(sector0[0..4].try_into().unwrap());
    if magic != 0x424f_4f54 {
        return Err(KexecStockError::InvalidInput(format!(
            "factory sector 0 missing TOOB magic (got 0x{magic:08x})"
        )));
    }
    let count = u32::from_le_bytes(sector0[4..8].try_into().unwrap()) as usize;
    if count == 0 || count > 22 {
        return Err(KexecStockError::InvalidInput(format!(
            "factory sector 0 invalid entry count {count}"
        )));
    }
    let mut has_kernel = false;
    for i in 0..count {
        let off = 0x40 + i * 20;
        let kind = u32::from_le_bytes(sector0[off..off + 4].try_into().unwrap());
        let esz = u32::from_le_bytes(sector0[off + 4..off + 8].try_into().unwrap());
        let start = u32::from_le_bytes(sector0[off + 12..off + 16].try_into().unwrap());
        let nsec = u32::from_le_bytes(sector0[off + 16..off + 20].try_into().unwrap());
        let end = start.checked_add(nsec).ok_or_else(|| {
            KexecStockError::InvalidInput("factory sector 0 overflow".to_string())
        })?;
        if esz != 20 || start < 1 || nsec == 0 || end > 7_789 {
            return Err(KexecStockError::InvalidInput(format!(
                "factory sector 0 entry[{i}] range [{start}..{end}) outside Stock 1..=7,788"
            )));
        }
        if kind == 0 {
            has_kernel = true;
        }
    }
    if !has_kernel {
        return Err(KexecStockError::InvalidInput(
            "factory sector 0 missing type=0 kernel entry".to_string(),
        ));
    }
    Ok(())
}

/// Patch Stock 3.0.35's `ATAG_CMDLINE` to launch `/gl-flash-helper` directly as PID 1,
/// stripping any existing `rdinit=`, `init=`, or `usbcore.authorized_default=` tokens (Stock
/// 74.00.324A factory `TOOB` sets `usbcore.authorized_default=0`, which blocks USB scratch
/// drives in PID-1 without `usbmgr`/`udev`) while preserving `console=` / `lpj=` / etc.
pub fn patch_cmdline_for_flash_helper(stock_cmdline: &str) -> String {
    let mut tokens: Vec<&str> = stock_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.starts_with("rdinit=")
                && !tok.starts_with("init=")
                && !tok.starts_with("usbcore.authorized_default=")
        })
        .collect();
    if !tokens.iter().any(|t| t.starts_with("console=")) {
        tokens.push("console=ttymxc1,115200");
    }
    tokens.push("usbcore.authorized_default=1");
    tokens.push("rdinit=/gl-flash-helper");
    tokens.join(" ")
}

fn append_newc_entry(out: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let filesize = data.len();
    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0u32,
        0u32,
        nlink,
        0u32,
        filesize as u32,
        0u32,
        0u32,
        0u32,
        0u32,
        namesize as u32,
        0u32,
    );
    debug_assert_eq!(hdr.len(), CPIO_NEWC_HDR_LEN);
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
    out.resize(out.len() + hdr_pad, 0);
    out.extend_from_slice(data);
    let data_pad = align4(filesize) - filesize;
    out.resize(out.len() + data_pad, 0);
}

/// Build the clean-room `~4 s` Stock 3.0.35 flash-helper initrd (`overlay_cpio || pad || stock_initrd`).
///
/// Placing the uncompressed `newc` CPIO overlay **before** Stock's gzipped CPIO ensures Linux
/// `3.0.35` `init/initramfs.c` unpacks `/gl-flash-helper` and `/gl-fh/*`, hits `TRAILER!!!`,
/// resets cleanly, and hands the exact gzipped `stock_initrd` to `gunzip` with zero trailing bytes.
pub fn build_flash_helper_initrd(
    inputs: &FlashHelperBuildInputs<'_>,
) -> Result<FlashHelperBuildResult, KexecStockError> {
    if inputs.stock_initrd.len() < 16 {
        return Err(KexecStockError::InvalidInput(
            "stock_initrd is empty or too small for flash-helper overlay".to_string(),
        ));
    }
    validate_factory_sector0_for_helper(inputs.factory_sector0)?;

    if inputs.option_a2_bin.len() < 64
        || inputs.option_a2_bin.len() as u64 > MAX_OPTION_A2_BIN_BYTES
        || !inputs.option_a2_bin.starts_with(b"\x7fELF")
    {
        return Err(KexecStockError::InvalidInput(
            "option-a2-ffx00 binary must be a valid ELF <= 4 MiB".to_string(),
        ));
    }
    let factory_sector0_sha256 = Sha256::hash_bytes(inputs.factory_sector0);
    let option_a2_sha256 = Sha256::hash_bytes(inputs.option_a2_bin);

    let mut env_lines = vec![format!(
        "GL_FH_FACTORY_SECTOR0={FLASH_HELPER_DATA_DIR}/factory-sector0.bin"
    )];
    if let Some(stock_sha) = inputs.expected_stock_sha256 {
        env_lines.push(format!("GL_FH_EXPECTED_STOCK_SHA256={stock_sha}"));
    }

    let sanitize_os_name = |raw: &Option<String>| -> Option<String> {
        raw.as_deref().and_then(|s| {
            let cleaned: String = s
                .trim()
                .chars()
                .filter(|c| {
                    c.is_ascii()
                        && (0x20..=0x7e).contains(&(*c as u32))
                        && !matches!(c, '\'' | '"' | '`' | '$' | '\\' | ';' | '|' | '&')
                })
                .take(40)
                .collect();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        })
    };

    let update_payloads: Option<(&[u8], Option<&[u8]>)> = match &inputs.action {
        FlashHelperAction::Uninstall {
            restore_erased_fill,
            scrub_boot1,
            os_name,
        } => {
            env_lines.push("GL_FH_ACTION=uninstall".to_string());
            env_lines.push(format!(
                "GL_FH_RESTORE_ERASED_FILL={}",
                usize::from(*restore_erased_fill)
            ));
            env_lines.push(format!("GL_FH_SCRUB_BOOT1={}", usize::from(*scrub_boot1)));
            if let Some(name) = sanitize_os_name(os_name) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            None
        }
        FlashHelperAction::Update {
            kernel,
            initramfs,
            target_cmdline,
            expected_kernel_sha256,
            expected_initramfs_sha256,
            embed_stock_cpio,
            os_name,
        } => {
            if !*embed_stock_cpio {
                return Err(KexecStockError::InvalidInput(
                    "embed_stock_cpio = true is mandatory so Zero-USB Uninstall stays intact"
                        .to_string(),
                ));
            }
            if kernel.is_empty() || kernel.len() as u64 > MAX_UPDATE_KERNEL_BYTES {
                return Err(KexecStockError::InvalidInput(format!(
                    "update kernel size {} outside [1, {MAX_UPDATE_KERNEL_BYTES}]",
                    kernel.len()
                )));
            }
            validate_printable_cmdline(target_cmdline, "update target cmdline")?;
            let effective_cmdline = ensure_internal_fastboot_cmdline(Some(target_cmdline));
            validate_printable_cmdline(&effective_cmdline, "update effective cmdline")?;
            let actual_k = Sha256::hash_bytes(kernel);
            if actual_k != *expected_kernel_sha256 {
                return Err(KexecStockError::IntegrityMismatch(format!(
                    "update kernel SHA-256 mismatch (got {actual_k}, expected {expected_kernel_sha256})"
                )));
            }
            if let Some(ir) = initramfs {
                if ir.is_empty() || ir.len() as u64 > MAX_UPDATE_INITRAMFS_BYTES {
                    return Err(KexecStockError::InvalidInput(format!(
                        "update initramfs size {} outside [1, {MAX_UPDATE_INITRAMFS_BYTES}]",
                        ir.len()
                    )));
                }
                let exp_i = expected_initramfs_sha256.ok_or_else(|| {
                    KexecStockError::InvalidInput(
                        "update with initramfs requires --expected-initramfs-sha256".to_string(),
                    )
                })?;
                let actual_i = Sha256::hash_bytes(ir);
                if actual_i != exp_i {
                    return Err(KexecStockError::IntegrityMismatch(format!(
                        "update initramfs SHA-256 mismatch (got {actual_i}, expected {exp_i})"
                    )));
                }
            } else if expected_initramfs_sha256.is_some() {
                return Err(KexecStockError::InvalidInput(
                    "--expected-initramfs-sha256 provided without --initramfs".to_string(),
                ));
            }
            env_lines.push("GL_FH_ACTION=update".to_string());
            env_lines.push(format!("GL_FH_CMDLINE={effective_cmdline}"));
            env_lines.push(format!(
                "GL_FH_KERNEL_PATH={FLASH_HELPER_DATA_DIR}/kernel.dtb"
            ));
            env_lines.push(format!("GL_FH_KERNEL_SHA256={expected_kernel_sha256}"));
            env_lines.push("GL_FH_EMBED_STOCK=1".to_string());
            if let Some(name) = sanitize_os_name(os_name) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            if let (Some(_), Some(exp_i)) = (initramfs, expected_initramfs_sha256) {
                env_lines.push(format!(
                    "GL_FH_INITRAMFS_PATH={FLASH_HELPER_DATA_DIR}/initramfs.bin"
                ));
                env_lines.push(format!("GL_FH_INITRAMFS_SHA256={exp_i}"));
            }
            Some((kernel.as_slice(), initramfs.as_deref()))
        }
        FlashHelperAction::PathAInstall {
            kernel,
            initramfs,
            target_cmdline,
            expected_kernel_sha256,
            expected_initramfs_sha256,
            rootfs_rel,
            expected_rootfs_sha256,
            os_id,
            os_name,
            os_version,
            scratch_dev,
        } => {
            validate_safe_rel_dir(rootfs_rel, "rootfs_rel")?;
            if expected_rootfs_sha256.is_some() && !rootfs_rel.ends_with(".tar") {
                return Err(KexecStockError::InvalidInput(
                    "expected_rootfs_sha256 requires a .tar rootfs_rel path".to_string(),
                ));
            }
            if let Some(dev) = scratch_dev {
                validate_scratch_dev_hint(dev)?;
            }
            if kernel.is_empty() || kernel.len() as u64 > MAX_UPDATE_KERNEL_BYTES {
                return Err(KexecStockError::InvalidInput(format!(
                    "path-a-install kernel size {} outside [1, {MAX_UPDATE_KERNEL_BYTES}]",
                    kernel.len()
                )));
            }
            if initramfs.is_empty() || initramfs.len() as u64 > MAX_UPDATE_INITRAMFS_BYTES {
                return Err(KexecStockError::InvalidInput(format!(
                    "path-a-install initramfs size {} outside [1, {MAX_UPDATE_INITRAMFS_BYTES}]",
                    initramfs.len()
                )));
            }
            validate_printable_cmdline(target_cmdline, "path-a-install target cmdline")?;
            let effective_cmdline = ensure_internal_fastboot_cmdline(Some(target_cmdline));
            validate_printable_cmdline(&effective_cmdline, "path-a-install effective cmdline")?;
            let actual_k = Sha256::hash_bytes(kernel);
            if actual_k != *expected_kernel_sha256 {
                return Err(KexecStockError::IntegrityMismatch(format!(
                    "path-a-install kernel SHA-256 mismatch (got {actual_k}, expected {expected_kernel_sha256})"
                )));
            }
            let actual_i = Sha256::hash_bytes(initramfs);
            if actual_i != *expected_initramfs_sha256 {
                return Err(KexecStockError::IntegrityMismatch(format!(
                    "path-a-install initramfs SHA-256 mismatch (got {actual_i}, expected {expected_initramfs_sha256})"
                )));
            }
            env_lines.push("GL_FH_ACTION=path-a-install".to_string());
            env_lines.push(format!("GL_FH_CMDLINE={effective_cmdline}"));
            env_lines.push(format!(
                "GL_FH_KERNEL_PATH={FLASH_HELPER_DATA_DIR}/kernel.dtb"
            ));
            env_lines.push(format!("GL_FH_KERNEL_SHA256={expected_kernel_sha256}"));
            env_lines.push(format!(
                "GL_FH_INITRAMFS_PATH={FLASH_HELPER_DATA_DIR}/initramfs.bin"
            ));
            env_lines.push(format!(
                "GL_FH_INITRAMFS_SHA256={expected_initramfs_sha256}"
            ));
            env_lines.push("GL_FH_EMBED_STOCK=1".to_string());
            env_lines.push(format!("GL_FH_ROOTFS_REL={rootfs_rel}"));
            if let Some(rf_sha) = expected_rootfs_sha256 {
                env_lines.push(format!("GL_FH_ROOTFS_SHA256={rf_sha}"));
            }
            if let Some(raw_id) = os_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let valid_id = validate_os_id_hint(raw_id)?;
                env_lines.push(format!("GL_FH_OS_ID={valid_id}"));
            }
            if let Some(name) = sanitize_os_name(os_name) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            if let Some(ver) = sanitize_os_name(os_version) {
                let capped: String = ver.chars().take(24).collect();
                env_lines.push(format!("GL_FH_OS_VERSION={capped}"));
            }
            if let Some(dev) = scratch_dev {
                env_lines.push(format!("GL_FH_SCRATCH_DEV={dev}"));
            }
            Some((kernel.as_slice(), Some(initramfs.as_slice())))
        }
        FlashHelperAction::PathAUninstall {
            os_name,
            scratch_dev,
        } => {
            if let Some(dev) = scratch_dev {
                validate_scratch_dev_hint(dev)?;
            }
            env_lines.push("GL_FH_ACTION=path-a-uninstall".to_string());
            if let Some(name) = sanitize_os_name(os_name) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            if let Some(dev) = scratch_dev {
                env_lines.push(format!("GL_FH_SCRATCH_DEV={dev}"));
            }
            None
        }
    };
    let action_env = format!("{}\n", env_lines.join("\n"));

    let extra_cap = update_payloads
        .map(|(k, i)| k.len() + i.map_or(0, |x| x.len()))
        .unwrap_or(0);
    let mut overlay = Vec::with_capacity(inputs.option_a2_bin.len() + extra_cap + 4096);
    let mut ino = 1u32;
    let mut add = |mode: u32, nlink: u32, name: &str, data: &[u8]| {
        append_newc_entry(&mut overlay, ino, mode, nlink, name, data);
        ino = ino.wrapping_add(1);
    };

    // Static ARMv7 musl `option-a2-ffx00` binary runs directly as PID 1 (`rdinit=/gl-flash-helper`).
    add(
        CPIO_MODE_REG_EXEC,
        1,
        "gl-flash-helper",
        inputs.option_a2_bin,
    );
    add(CPIO_MODE_DIR, 2, "gl-fh", &[]);
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/factory-sector0.bin",
        inputs.factory_sector0,
    );
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/action.env",
        action_env.as_bytes(),
    );

    if let Some((kern_bytes, initrd_opt)) = update_payloads {
        add(CPIO_MODE_REG_RO, 1, "gl-fh/kernel.dtb", kern_bytes);
        if let Some(ir_bytes) = initrd_opt {
            add(CPIO_MODE_REG_RO, 1, "gl-fh/initramfs.bin", ir_bytes);
        }
    }
    append_newc_entry(&mut overlay, 0, 0, 1, "TRAILER!!!", &[]);

    let pad_len = align4(overlay.len()) - overlay.len();
    let total_bytes = overlay.len() + pad_len + inputs.stock_initrd.len();
    if total_bytes > MAX_STOCK_INITRD_BYTES {
        return Err(KexecStockError::InvalidInput(format!(
            "flash-helper initrd {total_bytes} bytes exceeds max {MAX_STOCK_INITRD_BYTES}"
        )));
    }

    let mut initrd = Vec::with_capacity(total_bytes);
    initrd.extend_from_slice(&overlay);
    initrd.resize(initrd.len() + pad_len, 0);
    initrd.extend_from_slice(inputs.stock_initrd);

    let initrd_sha256 = Sha256::hash_bytes(&initrd);
    Ok(FlashHelperBuildResult {
        initrd,
        overlay_bytes: overlay.len(),
        total_bytes,
        initrd_sha256,
        factory_sector0_sha256,
        option_a2_sha256,
    })
}

/// Requested direct Pure-Stock-`3.0.35` Stage 2 overlay action (`#37 + #38`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2OverlayAction {
    /// Launch interactive `/mzd-boot` Stage 2 UI on Stock `3.0.35` `/dev/fb0`.
    Menu {
        initial_screen: String,
        bench_stdin: bool,
    },
    /// Directly resume/execute `path-a-uninstall` via `/mzd-boot` inside Stock `3.0.35` PID 1.
    PathAUninstall {
        os_name: Option<String>,
        scratch_dev: Option<String>,
    },
}

/// Inputs to [`build_stage2_overlay_initrd`].
#[derive(Debug)]
pub struct Stage2OverlayBuildInputs<'a> {
    pub stock_initrd: &'a [u8],
    pub factory_sector0: &'a [u8; 512],
    pub stage2_overlay: &'a [u8],
    pub action: Stage2OverlayAction,
    pub expected_stock_sha256: Option<Digest>,
}

/// Verified direct Stage 2 initrd + metadata ready for `plan_stock_kexec` + `oc_kexec_jump.ko`.
#[derive(Debug, Clone)]
pub struct Stage2OverlayBuildResult {
    pub initrd: Vec<u8>,
    pub action_overlay_bytes: usize,
    pub stage2_overlay_bytes: usize,
    pub total_bytes: usize,
    pub initrd_sha256: Digest,
    pub stage2_overlay_sha256: Digest,
    pub factory_sector0_sha256: Digest,
}

fn sanitize_stage2_os_name(raw: Option<&str>) -> Option<String> {
    raw.and_then(|s| {
        let cleaned: String = s
            .trim()
            .chars()
            .filter(|c| {
                c.is_ascii()
                    && (0x20..=0x7e).contains(&(*c as u32))
                    && !matches!(c, '\'' | '"' | '`' | '$' | '\\' | ';' | '|' | '&')
            })
            .take(40)
            .collect();
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    })
}

/// Patch Stock `3.0.35`'s `ATAG_CMDLINE` to launch `/mzd-boot` directly as PID 1, stripping any
/// existing `rdinit=`, `init=`, or `usbcore.authorized_default=` tokens and appending
/// `usbcore.authorized_default=1 rdinit=/mzd-boot` (plus `mzd.bench=1` strictly when explicit
/// `bench_stdin` is requested for bench HIL).
pub fn patch_cmdline_for_stage2_menu(stock_cmdline: &str, bench_stdin: bool) -> String {
    let mut tokens: Vec<&str> = stock_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.starts_with("rdinit=")
                && !tok.starts_with("init=")
                && !tok.starts_with("usbcore.authorized_default=")
        })
        .collect();
    if !tokens.iter().any(|t| t.starts_with("console=")) {
        tokens.push("console=ttymxc1,115200");
    }
    tokens.push("usbcore.authorized_default=1");
    tokens.push("rdinit=/mzd-boot");
    if bench_stdin && !tokens.contains(&"mzd.bench=1") {
        tokens.push("mzd.bench=1");
    }
    tokens.join(" ")
}

/// Build the direct Bone-Stock `74.00.324A` -> Pure-Stock-`3.0.35` Stage 2 initrd combining:
/// 1. Tiny uncompressed `newc` action overlay (`/gl-fh/factory-sector0.bin` + `/gl-fh/action.env`)
/// 2. Verified Stock `3.0.35` `stock_initrd` (carrying the vehicle's own FlashFX modules)
/// 3. Verified `stage2-overlay.cpio[.gz]` (carrying `/mzd-boot`, `/bin/mzd-carrier`, and
///    `/lib/mzd-boot/oc_kexec_jump.ko`)
///
/// Ordering honors Linux `3.0.35` `init/initramfs.c::unpack_to_rootfs`: uncompressed `newc`
/// segments precede gzip streams whenever possible, and gzipped `stage2-overlay.cpio.gz` follows
/// `stock_initrd` with 4-byte zero padding (matching `#38` Stage 1's exact concatenation order).
pub fn build_stage2_overlay_initrd(
    inputs: &Stage2OverlayBuildInputs<'_>,
) -> Result<Stage2OverlayBuildResult, KexecStockError> {
    if inputs.stock_initrd.len() < 16 {
        return Err(KexecStockError::InvalidInput(
            "stock_initrd is empty or too small for Stage 2 overlay".to_string(),
        ));
    }
    validate_factory_sector0_for_helper(inputs.factory_sector0)?;

    if inputs.stage2_overlay.len() < 16
        || inputs.stage2_overlay.len() as u64 > MAX_STAGE2_OVERLAY_BYTES
    {
        return Err(KexecStockError::InvalidInput(format!(
            "stage2_overlay size {} outside [16, {MAX_STAGE2_OVERLAY_BYTES}]",
            inputs.stage2_overlay.len()
        )));
    }
    let overlay_is_newc = inputs.stage2_overlay.starts_with(b"070701")
        || inputs.stage2_overlay.starts_with(b"070702");
    let overlay_is_gzip = inputs.stage2_overlay.starts_with(&[0x1f, 0x8b]);
    if !overlay_is_newc && !overlay_is_gzip {
        return Err(KexecStockError::InvalidInput(
            "stage2_overlay must be a gzipped or uncompressed SVR4 newc CPIO archive".to_string(),
        ));
    }

    let factory_sector0_sha256 = Sha256::hash_bytes(inputs.factory_sector0);
    let stage2_overlay_sha256 = Sha256::hash_bytes(inputs.stage2_overlay);

    let mut env_lines = vec![format!(
        "GL_FH_FACTORY_SECTOR0={FLASH_HELPER_DATA_DIR}/factory-sector0.bin"
    )];
    if let Some(stock_sha) = inputs.expected_stock_sha256 {
        env_lines.push(format!("GL_FH_EXPECTED_STOCK_SHA256={stock_sha}"));
    }
    match &inputs.action {
        Stage2OverlayAction::Menu {
            initial_screen,
            bench_stdin,
        } => {
            if !matches!(
                initial_screen.as_str(),
                "menu" | "confirm-install" | "confirm-restore" | "recovery"
            ) {
                return Err(KexecStockError::InvalidInput(format!(
                    "invalid --initial-screen `{initial_screen}` (expected menu, confirm-install, confirm-restore, or recovery)"
                )));
            }
            env_lines.push("GL_FH_ACTION=stage2-menu".to_string());
            env_lines.push(format!("GL_FH_INITIAL_SCREEN={initial_screen}"));
            if initial_screen == "confirm-install" {
                env_lines.push("GL_FH_CANCEL_EXITS_TO_STOCK=1".to_string());
            }
            if *bench_stdin {
                env_lines.push("GL_FH_BENCH_STDIN=1".to_string());
            }
        }
        Stage2OverlayAction::PathAUninstall {
            os_name,
            scratch_dev,
        } => {
            if let Some(dev) = scratch_dev {
                validate_scratch_dev_hint(dev)?;
            }
            env_lines.push("GL_FH_ACTION=path-a-uninstall".to_string());
            if let Some(name) = sanitize_stage2_os_name(os_name.as_deref()) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            if let Some(dev) = scratch_dev {
                env_lines.push(format!("GL_FH_SCRATCH_DEV={dev}"));
            }
        }
    }
    let action_env = format!("{}\n", env_lines.join("\n"));

    let mut action_overlay = Vec::with_capacity(2048);
    let mut ino = 1u32;
    let mut add = |mode: u32, nlink: u32, name: &str, data: &[u8]| {
        append_newc_entry(&mut action_overlay, ino, mode, nlink, name, data);
        ino = ino.wrapping_add(1);
    };
    add(CPIO_MODE_DIR, 2, "gl-fh", &[]);
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/factory-sector0.bin",
        inputs.factory_sector0,
    );
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/action.env",
        action_env.as_bytes(),
    );
    append_newc_entry(&mut action_overlay, 0, 0, 1, "TRAILER!!!", &[]);

    let pad1 = align4(action_overlay.len()) - action_overlay.len();
    let (second, third) = if overlay_is_newc {
        (inputs.stage2_overlay, inputs.stock_initrd)
    } else {
        (inputs.stock_initrd, inputs.stage2_overlay)
    };
    let pad2 = align4(second.len()) - second.len();
    let total_bytes = action_overlay
        .len()
        .checked_add(pad1)
        .and_then(|n| n.checked_add(second.len()))
        .and_then(|n| n.checked_add(pad2))
        .and_then(|n| n.checked_add(third.len()))
        .ok_or_else(|| {
            KexecStockError::InvalidInput("Stage 2 overlay initrd size overflow".to_string())
        })?;
    if total_bytes > MAX_STOCK_INITRD_BYTES {
        return Err(KexecStockError::InvalidInput(format!(
            "Stage 2 overlay initrd {total_bytes} bytes exceeds max {MAX_STOCK_INITRD_BYTES}"
        )));
    }

    let mut initrd = Vec::with_capacity(total_bytes);
    initrd.extend_from_slice(&action_overlay);
    initrd.resize(initrd.len() + pad1, 0);
    initrd.extend_from_slice(second);
    initrd.resize(initrd.len() + pad2, 0);
    initrd.extend_from_slice(third);

    let initrd_sha256 = Sha256::hash_bytes(&initrd);
    Ok(Stage2OverlayBuildResult {
        initrd,
        action_overlay_bytes: action_overlay.len(),
        stage2_overlay_bytes: inputs.stage2_overlay.len(),
        total_bytes,
        initrd_sha256,
        stage2_overlay_sha256,
        factory_sector0_sha256,
    })
}
