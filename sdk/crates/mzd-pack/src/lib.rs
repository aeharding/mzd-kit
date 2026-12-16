// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` — Zero-kernel-compile ~2-second guest overlay packer for `mzd-kit`.
//!
//! Combines a pinned `mzd-kit-base-<ver>.tar.zst` (verified against `mzd-kit.lock`) with a
//! compiled guest binary + assets described in `mzd-guest.toml`, producing a 4-byte-aligned
//! Linux `newc` CPIO guest overlay appended directly onto the base initramfs (`0x1C00_0000`).
//!
//! Emits BOTH:
//! - A ready-to-drop plain FAT32 Live-USB directory (`cmu-boot.toml` validated through
//!   `mzd_boot_kexec::manifest::parse_manifest`, `zImage`, DTB, separate guest `initramfs`,
//!   and `SHA256SUMS`)
//! - A Split-TOOB / update bundle (`zImage-dtb` + separate guest `initramfs` verified under the
//!   `17.808 MiB` safe IBC `/dev/ffx00` ceiling, `update-manifest.toml`, and `SHA256SUMS`).

#![forbid(unsafe_code)]

pub mod compat;
pub mod manifest;
pub mod tar;

use crate::compat::{
    BaseManifestMeta, CompatCheckInput, CompatWarning, check_compatibility,
    discover_cargo_sdk_deps, infer_kit_version_from_prefix, parse_base_manifest_json, tool_semver,
};
use crate::manifest::{
    GuestManifest, KitLock, LockedLayer, PackManifestError, format_kit_lock,
    parse_guest_manifest_with_options, parse_kit_lock, validate_guest_id,
};
use crate::tar::{TarError, TarFile, parse_base_tarball_bytes, parse_tarball_files_bytes};
use mzd_boot_kexec::manifest::{LiveUsbManifest, parse_manifest};
use mzd_boot_kexec::sha256::{Digest, Sha256};
use mzd_boot_layout::mzd1::{MZD1_MAX_BYTES, parse_and_verify_mzd1};
use option_a2_ffx00::cpio::{
    CPIO_MODE_REG_EXEC, CPIO_MODE_REG_RO, CpioEntry, build_newc_archive, concat_pad_len,
};
use option_a2_ffx00::tar_stream::{
    TarTreePolicy, archive_dir_to_tar_with_policy, validate_tar_file_header,
};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Safe IBC `/dev/ffx00` Split-TOOB combined ceiling (`36,472 * 512 = 18,673,664 B` = 17.808 MiB).
pub const SPLIT_TOOB_SAFE_IBC_CAP_BYTES: usize = 36_472 * 512;
/// Maximum type=0 `zImage+dtb` ceiling (`0x1080_0000 - 0x1000_8000 = 8,355,840 B`).
pub const SPLIT_TOOB_TYPE0_MAX_BYTES: usize = 8_355_840;
/// Maximum total guest overlay raw payload cap (32 MiB).
pub const MAX_GUEST_OVERLAY_BYTES: usize = 32 * 1024 * 1024;
/// Relative path of optional OS-sourced first-time install tips inside a Live-USB bundle.
pub const INSTALL_TIPS_REL_PATH: &str = "boot/install-tips.txt";
/// Maximum byte length of `boot/install-tips.txt` (8 lines × 72 bytes + newlines fits in <= 1 KiB;
/// capped strictly at 4 KiB to bound Stage 2 memory usage).
pub const MAX_INSTALL_TIPS_FILE_BYTES: usize = 4096;

/// Maximum number of asset files inside a single guest overlay.
pub const MAX_GUEST_ASSET_FILES: usize = 1024;
/// Maximum size of a Pure-Stock-`3.0.35` Stage 2 overlay CPIO archive (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: usize = 12 * 1024 * 1024;
/// Maximum size of an optional minimal Stage 1 `slot-initramfs` (`64 MiB`).
pub const MAX_SLOT_INITRAMFS_BYTES: usize = 64 * 1024 * 1024;

/// Output artifact format emitted by `mzd-pack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    LiveUsb,
    SplitToob,
    Both,
}

/// Packing options.
#[derive(Debug, Clone)]
pub struct PackOptions {
    pub guest_dir: PathBuf,
    pub guest_manifest_path: PathBuf,
    pub lock_path: PathBuf,
    pub binary_override: Option<PathBuf>,
    pub base_bundle_override: Option<PathBuf>,
    pub layer_overrides: BTreeMap<String, PathBuf>,
    pub out_dir: PathBuf,
    pub format: OutputFormat,
    /// Optional OS rootfs directory archived into `<live-usb>/rootfs.tar` (`TarTreePolicy::OsRootfs`)
    /// so a single plain FAT32 USB stick carries both Live-USB `Try` and Path A `Install` payloads.
    pub rootfs_dir: Option<PathBuf>,
    /// Optional prebuilt POSIX USTAR `rootfs.tar` staged directly into `<live-usb>/rootfs.tar`.
    /// Mutually exclusive with `rootfs_dir`.
    pub rootfs_tar: Option<PathBuf>,
    /// Optional slim standalone `mzd-boot` initramfs staged into `<live-usb>` as
    /// `mzd_boot_initramfs` (enforcing `zImage + dtb + mzd_boot_initramfs <= 17.808 MiB`) so a
    /// single USB stick can boot a larger `guest-initramfs` for Live-USB `Try` while flashing
    /// slim `mzd-boot` into `/dev/ffx00` for Path A `Install`. When omitted and `--rootfs-dir` or
    /// `--rootfs-tar` is set, the clean base `mzd-kit` initramfs (without guest/layer overlays)
    /// is automatically staged as `mzd_boot_initramfs`.
    pub mzd_boot_initramfs: Option<PathBuf>,
    /// Optional `#38` bare-metal Stage 1 bootloader (`mzd-stage1.bin`, `MZD1` header + CRC-32
    /// verified). Must be paired with `stage2_overlay` (or auto-discovered from the base tarball).
    pub stage1_bin: Option<PathBuf>,
    /// Optional `#37` Pure-Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio.gz` or `.cpio`).
    /// Must be paired with `stage1_bin` (or auto-discovered from the base tarball).
    pub stage2_overlay: Option<PathBuf>,
    /// Optional minimal Stage 1 slot initramfs (`slot-initramfs.cpio.zst` / `.gz` / `.cpio`)
    /// staged into `p4:/mzd-boot/slots/{a|b}/boot/` for fast `switch_root`.
    pub slot_initramfs: Option<PathBuf>,
    pub allow_host_binary: bool,
    pub allow_bench_cmdline: bool,
}

/// Summary returned after a successful pack run.
#[derive(Debug, Clone)]
pub struct PackReport {
    pub guest_id: String,
    pub kit_version: String,
    pub profile: String,
    pub format: OutputFormat,
    pub layers_applied: Vec<String>,
    pub layer_overlay_cpio_bytes: usize,
    pub guest_overlay_cpio_bytes: usize,
    pub final_initramfs_bytes: usize,
    pub mzd_boot_initramfs_bytes: Option<usize>,
    pub stage1_bin_bytes: Option<usize>,
    pub stage1_version: Option<String>,
    pub stage2_overlay_bytes: Option<usize>,
    pub slot_initramfs_bytes: Option<usize>,
    pub zimage_bytes: usize,
    pub dtb_bytes: usize,
    pub rootfs_tar_bytes: Option<u64>,
    pub rootfs_tar_sha256: Option<Digest>,
    pub elapsed: Duration,
    pub live_usb_dir: Option<PathBuf>,
    pub split_toob_dir: Option<PathBuf>,
    pub verified_manifest: Option<LiveUsbManifest>,
    pub compat_warnings: Vec<CompatWarning>,
}

/// Unified fail-closed error type for `mzd-pack`.
#[derive(Debug)]
pub enum PackError {
    Io(String),
    Manifest(PackManifestError),
    Tar(TarError),
    Integrity(String),
    Safety(String),
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(s) => write!(f, "I/O error: {s}"),
            Self::Manifest(e) => write!(f, "manifest error: {e}"),
            Self::Tar(e) => write!(f, "base bundle tar error: {e}"),
            Self::Integrity(s) => write!(f, "integrity error: {s}"),
            Self::Safety(s) => write!(f, "safety violation: {s}"),
        }
    }
}

impl std::error::Error for PackError {}

impl From<PackManifestError> for PackError {
    fn from(e: PackManifestError) -> Self {
        Self::Manifest(e)
    }
}

impl From<TarError> for PackError {
    fn from(e: TarError) -> Self {
        Self::Tar(e)
    }
}

fn read_regular_no_symlink(path: &Path, max_bytes: usize) -> Result<Vec<u8>, PackError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| PackError::Io(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(PackError::Safety(format!(
            "refusing non-regular or symlink path: {}",
            path.display()
        )));
    }
    if meta.len() as usize > max_bytes {
        return Err(PackError::Safety(format!(
            "file {} exceeds cap {} bytes ({} bytes)",
            path.display(),
            max_bytes,
            meta.len()
        )));
    }
    fs::read(path).map_err(|e| PackError::Io(format!("read {}: {e}", path.display())))
}

/// Verify that `bytes` is a 32-bit little-endian ARM ELF (`ELFCLASS32`, `ELFDATA2LSB`, `EM_ARM = 40`).
pub fn is_valid_arm32_elf(bytes: &[u8]) -> bool {
    if bytes.len() < 52 {
        return false;
    }
    if &bytes[0..4] != b"\x7fELF" || bytes[4] != 1 || bytes[5] != 1 {
        return false;
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    e_machine == 40
}

fn sha256_bytes(data: &[u8]) -> Digest {
    Sha256::hash_bytes(data)
}

struct ExtractedBase {
    zimage: Vec<u8>,
    dtb_name: String,
    dtb: Vec<u8>,
    initramfs_name: String,
    initramfs: Vec<u8>,
    kexec_ko: Option<(String, Vec<u8>)>,
    stage1_bin: Option<(String, Vec<u8>)>,
    stage2_overlay: Option<(String, Vec<u8>)>,
    slot_initramfs: Option<(String, Vec<u8>)>,
    base_meta: BaseManifestMeta,
}

fn extract_base_meta_from_raw_entries(entries: &BTreeMap<String, Vec<u8>>) -> BaseManifestMeta {
    let mut meta = BaseManifestMeta::default();
    let mut inferred_prefix_ver: Option<String> = None;

    for (raw_key, payload) in entries {
        let stripped = match raw_key.split_once('/') {
            Some((root, rest)) if !rest.is_empty() => {
                if inferred_prefix_ver.is_none() {
                    inferred_prefix_ver = infer_kit_version_from_prefix(root);
                }
                rest
            }
            _ => raw_key.as_str(),
        };
        if stripped == "manifest.json"
            && let Ok(text) = std::str::from_utf8(payload)
        {
            meta = parse_base_manifest_json(text);
        }
    }

    if meta.kit_version.is_none() {
        meta.kit_version = inferred_prefix_ver;
    }
    meta
}

fn extract_and_verify_base(bundle_path: &Path, lock: &KitLock) -> Result<ExtractedBase, PackError> {
    // Verify lock SHA-256 BEFORE decompressing or parsing a single untrusted byte (zero TOCTOU).
    let raw_bundle = read_regular_no_symlink(bundle_path, 128 * 1024 * 1024)?;
    let actual_sha = sha256_bytes(&raw_bundle);
    if actual_sha != lock.base_sha256 {
        return Err(PackError::Integrity(format!(
            "base bundle SHA-256 mismatch for {}: expected {}, got {}",
            bundle_path.display(),
            lock.base_sha256.to_hex(),
            actual_sha.to_hex()
        )));
    }
    let entries = parse_base_tarball_bytes(&raw_bundle)?;

    // Strip leading single root folder `mzd-kit-base-<ver>/` consistently.
    let mut normalized: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut inferred_prefix_ver: Option<String> = None;
    for (k, v) in entries {
        let stripped = match k.split_once('/') {
            Some((root, rest)) if !rest.is_empty() => {
                if inferred_prefix_ver.is_none() {
                    inferred_prefix_ver = infer_kit_version_from_prefix(root);
                }
                rest.to_string()
            }
            _ => k,
        };
        if normalized.insert(stripped.clone(), v).is_some() {
            return Err(PackError::Integrity(format!(
                "duplicate normalized base entry `{stripped}`"
            )));
        }
    }

    let mut base_meta = normalized
        .get("manifest.json")
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(parse_base_manifest_json)
        .unwrap_or_default();
    if base_meta.kit_version.is_none() {
        base_meta.kit_version = inferred_prefix_ver;
    }

    // Fail-closed verification of SHA256SUMS inside the base bundle.
    let sums_bytes = normalized
        .get("SHA256SUMS")
        .ok_or_else(|| PackError::Integrity("base bundle missing SHA256SUMS".to_string()))?;
    let sums_text = std::str::from_utf8(sums_bytes)
        .map_err(|_| PackError::Integrity("base bundle SHA256SUMS is not UTF-8".to_string()))?;
    let mut checked_entries = 0usize;
    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let (hex, rel) = line
            .split_once("  ")
            .ok_or_else(|| PackError::Integrity(format!("malformed SHA256SUMS line `{line}`")))?;
        let expected = Digest::from_hex(hex).map_err(|_| {
            PackError::Integrity(format!("invalid SHA-256 hex in SHA256SUMS: `{hex}`"))
        })?;
        let payload = normalized.get(rel).ok_or_else(|| {
            PackError::Integrity(format!("SHA256SUMS entry `{rel}` missing from base bundle"))
        })?;
        let got = sha256_bytes(payload);
        if got != expected {
            return Err(PackError::Integrity(format!(
                "base bundle component `{rel}` SHA-256 mismatch"
            )));
        }
        checked_entries += 1;
    }
    if checked_entries < 3 {
        return Err(PackError::Integrity(
            "base bundle SHA256SUMS verified fewer than 3 components".to_string(),
        ));
    }

    let zimage = normalized
        .remove("zImage")
        .ok_or_else(|| PackError::Integrity("base bundle missing zImage".to_string()))?;

    let dtb_key = normalized
        .keys()
        .find(|k| k.starts_with("dtb/") && k.ends_with(".dtb"))
        .cloned()
        .ok_or_else(|| PackError::Integrity("base bundle missing dtb/*.dtb".to_string()))?;
    let dtb_name = dtb_key
        .rsplit('/')
        .next()
        .unwrap_or("imx6q-mazda-cmu.dtb")
        .to_string();
    let dtb = normalized
        .remove(&dtb_key)
        .ok_or_else(|| PackError::Integrity("failed to extract dtb".to_string()))?;

    let initramfs_key = normalized
        .keys()
        .find(|k| k.starts_with("initramfs/"))
        .cloned()
        .ok_or_else(|| PackError::Integrity("base bundle missing initramfs/*".to_string()))?;
    let initramfs_name = initramfs_key
        .rsplit('/')
        .next()
        .unwrap_or("initramfs.cpio")
        .to_string();
    let initramfs = normalized
        .remove(&initramfs_key)
        .ok_or_else(|| PackError::Integrity("failed to extract initramfs".to_string()))?;

    let kexec_ko = if let Some(kexec_key) = normalized
        .keys()
        .find(|k| k.starts_with("kexec/") && k.ends_with(".ko"))
        .cloned()
    {
        let kexec_name = kexec_key
            .rsplit('/')
            .next()
            .unwrap_or("oc_kexec_jump.ko")
            .to_string();
        let bytes = normalized
            .remove(&kexec_key)
            .ok_or_else(|| PackError::Integrity("failed to extract kexec module".to_string()))?;
        Some((kexec_name, bytes))
    } else {
        None
    };

    let stage1_bin = if let Some(s1_key) = normalized
        .keys()
        .find(|k| k.starts_with("stage1/") && k.ends_with(".bin"))
        .cloned()
    {
        let name = s1_key
            .rsplit('/')
            .next()
            .unwrap_or("mzd-stage1.bin")
            .to_string();
        let bytes = normalized
            .remove(&s1_key)
            .ok_or_else(|| PackError::Integrity("failed to extract stage1_bin".to_string()))?;
        Some((name, bytes))
    } else {
        None
    };

    let stage2_overlay = if let Some(ov_key) = normalized
        .keys()
        .find(|k| {
            k.starts_with("stage2/")
                && (k.ends_with("stage2-overlay.cpio.gz") || k.ends_with("stage2-overlay.cpio"))
        })
        .cloned()
    {
        let name = ov_key
            .rsplit('/')
            .next()
            .unwrap_or("stage2-overlay.cpio.gz")
            .to_string();
        let bytes = normalized
            .remove(&ov_key)
            .ok_or_else(|| PackError::Integrity("failed to extract stage2_overlay".to_string()))?;
        Some((name, bytes))
    } else {
        None
    };

    let slot_initramfs = if let Some(si_key) = normalized
        .keys()
        .find(|k| k.starts_with("stage2/") && k.contains("slot-initramfs"))
        .cloned()
    {
        let name = si_key
            .rsplit('/')
            .next()
            .unwrap_or("slot-initramfs.cpio.zst")
            .to_string();
        let bytes = normalized
            .remove(&si_key)
            .ok_or_else(|| PackError::Integrity("failed to extract slot_initramfs".to_string()))?;
        Some((name, bytes))
    } else {
        None
    };

    Ok(ExtractedBase {
        zimage,
        dtb_name,
        dtb,
        initramfs_name,
        initramfs,
        kexec_ko,
        stage1_bin,
        stage2_overlay,
        slot_initramfs,
        base_meta,
    })
}

fn collect_asset_files(
    guest_root: &Path,
    rel: &Path,
    guest_id: &str,
    out: &mut BTreeMap<String, Vec<u8>>,
    total_bytes: &mut usize,
) -> Result<(), PackError> {
    let full = guest_root.join(rel);
    let meta = fs::symlink_metadata(&full)
        .map_err(|e| PackError::Io(format!("stat asset {}: {e}", full.display())))?;
    if meta.file_type().is_symlink() {
        return Err(PackError::Safety(format!(
            "refusing symlink in guest assets: {}",
            full.display()
        )));
    }
    if meta.is_file() {
        if out.len() >= MAX_GUEST_ASSET_FILES {
            return Err(PackError::Safety(format!(
                "guest assets exceed cap of {MAX_GUEST_ASSET_FILES} files"
            )));
        }
        let data = read_regular_no_symlink(&full, MAX_GUEST_OVERLAY_BYTES)?;
        *total_bytes = total_bytes.saturating_add(data.len());
        if *total_bytes > MAX_GUEST_OVERLAY_BYTES {
            return Err(PackError::Safety(format!(
                "guest overlay exceeds {} bytes cap",
                MAX_GUEST_OVERLAY_BYTES
            )));
        }
        let rel_str = rel
            .to_str()
            .ok_or_else(|| PackError::Safety("non-UTF-8 asset path".to_string()))?;
        let cpio_path = format!("usr/share/mzd/guest/{guest_id}/{rel_str}");
        out.insert(cpio_path, data);
        return Ok(());
    }
    if meta.is_dir() {
        let mut children: Vec<PathBuf> = fs::read_dir(&full)
            .map_err(|e| PackError::Io(format!("read_dir {}: {e}", full.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| PackError::Io(format!("read_dir entry {}: {e}", full.display())))?
            .into_iter()
            .map(|e| e.file_name().into())
            .collect();
        children.sort();
        for name in children {
            let child_rel = rel.join(&name);
            collect_asset_files(guest_root, &child_rel, guest_id, out, total_bytes)?;
        }
        return Ok(());
    }
    Err(PackError::Safety(format!(
        "unsupported special file in guest assets: {}",
        full.display()
    )))
}

/// Enforce Layer-1 zero-brick / init integrity: neither `[[layers]]` sidecars nor Guest `rootfs/`
/// overlays may overwrite Layer-1 core binaries, `/init`, init helpers, or hardware allowlists.
pub fn validate_overlay_target_path(cpio_path: &str) -> Result<(), PackError> {
    if cpio_path.is_empty()
        || cpio_path.starts_with('/')
        || cpio_path.contains('\\')
        || cpio_path.contains('\0')
        || cpio_path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(PackError::Safety(format!(
            "unsafe overlay target path rejected fail-closed: `{cpio_path}`"
        )));
    }
    let protected_exact = matches!(
        cpio_path,
        "init"
            | "bin/busybox"
            | "bin/sh"
            | "bin/ash"
            | "bin/["
            | "bin/mzdd"
            | "bin/mzd-boot"
            | "bin/mzd-carrier"
            | "bin/option-a2-ffx00"
            | "usr/bin/mzd-cam"
            | "usr/bin/mzd-vpu"
            | "usr/bin/mzd-persist"
            | "usr/bin/mzdctl"
            | "usr/bin/mzd-check"
            | "usr/bin/arecord"
            | "usr/sbin/bluetoothd"
            | "etc/mzd-sysroot"
            | "etc/mzd/atod-calibration.json"
            | "etc/mzd/mtd-allowlist.json"
            | "etc/mzd/guest-start.sh"
            | "etc/mzd/guest.toml"
            | "etc/mzd/mzdd-disabled"
    );
    if protected_exact || cpio_path == "etc/mzd/init" || cpio_path.starts_with("etc/mzd/init/") {
        return Err(PackError::Safety(format!(
            "overlay/layer may not overwrite protected Layer-1 core path `{cpio_path}`"
        )));
    }
    Ok(())
}

fn is_fhs_root_segment(seg: &str) -> bool {
    matches!(
        seg,
        "bin" | "sbin" | "usr" | "etc" | "lib" | "var" | "opt" | "run"
    )
}

fn normalize_layer_entries(
    raw: BTreeMap<String, TarFile>,
) -> Result<BTreeMap<String, TarFile>, PackError> {
    // If every entry shares a single non-FHS top-level wrapper folder (e.g. `cprxd-0.2.0/usr/...`),
    // strip that wrapper prefix cleanly; otherwise preserve exact FHS target paths.
    let mut single_prefix: Option<String> = None;
    let mut can_strip = !raw.is_empty();
    for k in raw.keys() {
        match k.split_once('/') {
            Some((first, rest)) if !rest.is_empty() && !is_fhs_root_segment(first) => {
                if let Some(ref existing) = single_prefix {
                    if existing != first {
                        can_strip = false;
                        break;
                    }
                } else {
                    single_prefix = Some(first.to_string());
                }
            }
            _ => {
                can_strip = false;
                break;
            }
        }
    }

    let mut out = BTreeMap::new();
    for (k, tf) in raw {
        let target = if can_strip {
            k.split_once('/')
                .map(|(_, rest)| rest.to_string())
                .unwrap_or(k)
        } else {
            k
        };
        if target == "SHA256SUMS" || target == "layer.toml" || target == "manifest.json" {
            continue;
        }
        validate_overlay_target_path(&target)?;
        if out.insert(target.clone(), tf).is_some() {
            return Err(PackError::Integrity(format!(
                "duplicate normalized layer entry `{target}`"
            )));
        }
    }
    Ok(out)
}

fn file_cpio_mode(meta: &fs::Metadata, cpio_path: &str) -> u32 {
    #[cfg(unix)]
    let host_exec = (meta.permissions().mode() & 0o111) != 0;
    #[cfg(not(unix))]
    let host_exec = false;

    if host_exec
        || cpio_path.starts_with("bin/")
        || cpio_path.starts_with("sbin/")
        || cpio_path.starts_with("usr/bin/")
        || cpio_path.starts_with("usr/sbin/")
        || cpio_path.starts_with("etc/mzd/services.d/")
    {
        CPIO_MODE_REG_EXEC
    } else {
        CPIO_MODE_REG_RO
    }
}

fn collect_rootfs_files(
    rootfs_root: &Path,
    rel: &Path,
    out: &mut BTreeMap<String, (u32, Vec<u8>)>,
    total_bytes: &mut usize,
) -> Result<(), PackError> {
    let full = if rel.as_os_str().is_empty() {
        rootfs_root.to_path_buf()
    } else {
        rootfs_root.join(rel)
    };
    let meta = fs::symlink_metadata(&full)
        .map_err(|e| PackError::Io(format!("stat rootfs {}: {e}", full.display())))?;
    if meta.file_type().is_symlink() {
        return Err(PackError::Safety(format!(
            "refusing symlink in guest rootfs: {}",
            full.display()
        )));
    }
    if meta.is_file() {
        if out.len() >= MAX_GUEST_ASSET_FILES {
            return Err(PackError::Safety(format!(
                "guest rootfs exceeds cap of {MAX_GUEST_ASSET_FILES} files"
            )));
        }
        let rel_str = rel
            .to_str()
            .ok_or_else(|| PackError::Safety("non-UTF-8 rootfs path".to_string()))?;
        validate_overlay_target_path(rel_str)?;
        let data = read_regular_no_symlink(&full, MAX_GUEST_OVERLAY_BYTES)?;
        *total_bytes = total_bytes.saturating_add(data.len());
        if *total_bytes > MAX_GUEST_OVERLAY_BYTES {
            return Err(PackError::Safety(format!(
                "guest overlay exceeds {} bytes cap",
                MAX_GUEST_OVERLAY_BYTES
            )));
        }
        let mode = file_cpio_mode(&meta, rel_str);
        out.insert(rel_str.to_string(), (mode, data));
        return Ok(());
    }
    if meta.is_dir() {
        let mut children: Vec<PathBuf> = fs::read_dir(&full)
            .map_err(|e| PackError::Io(format!("read_dir {}: {e}", full.display())))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| PackError::Io(format!("read_dir entry {}: {e}", full.display())))?
            .into_iter()
            .map(|e| e.file_name().into())
            .collect();
        children.sort();
        for name in children {
            let child_rel = if rel.as_os_str().is_empty() {
                name
            } else {
                rel.join(&name)
            };
            collect_rootfs_files(rootfs_root, &child_rel, out, total_bytes)?;
        }
        return Ok(());
    }
    Err(PackError::Safety(format!(
        "unsupported special file in guest rootfs: {}",
        full.display()
    )))
}

/// Extract, SHA-256-verify, and pack all declared `[[layers]]` sidecars into one deterministic CPIO.
pub fn build_layers_overlay_cpio(
    opts: &PackOptions,
    guest: &GuestManifest,
    lock: &KitLock,
) -> Result<(Vec<String>, Vec<u8>), PackError> {
    if guest.layers.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let lock_dir = opts.lock_path.parent().unwrap_or_else(|| Path::new("."));
    let mut merged: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    let mut total_bytes = 0usize;
    let mut applied = Vec::new();

    for spec in &guest.layers {
        let locked = lock.layers.iter().find(|l| l.id == spec.id);
        let Some(locked) = locked else {
            if spec.optional && !opts.layer_overrides.contains_key(&spec.id) {
                continue;
            }
            return Err(PackError::Integrity(format!(
                "layer `{}` declared in mzd-guest.toml is missing from mzd-kit.lock",
                spec.id
            )));
        };

        let archive_path = if let Some(ov) = opts.layer_overrides.get(&spec.id) {
            ov.clone()
        } else if let Some(ref p) = spec.path {
            opts.guest_dir.join(p)
        } else {
            lock_dir.join(&locked.bundle)
        };

        // Fail-closed SHA-256 verification BEFORE decompressing or parsing any untrusted byte!
        let raw = read_regular_no_symlink(&archive_path, tar::MAX_BASE_TAR_BYTES)?;
        let actual_sha = sha256_bytes(&raw);
        if actual_sha != locked.sha256 {
            return Err(PackError::Integrity(format!(
                "layer `{}` SHA-256 mismatch for {}: expected {}, got {}",
                spec.id,
                archive_path.display(),
                locked.sha256.to_hex(),
                actual_sha.to_hex()
            )));
        }

        let files = normalize_layer_entries(parse_tarball_files_bytes(&raw)?)?;
        if files.is_empty() {
            return Err(PackError::Integrity(format!(
                "layer `{}` archive {} contains zero installable files",
                spec.id,
                archive_path.display()
            )));
        }

        for (target, tf) in files {
            if !opts.allow_host_binary
                && tf.data.starts_with(b"\x7fELF")
                && !is_valid_arm32_elf(&tf.data)
            {
                return Err(PackError::Safety(format!(
                    "layer `{}` binary `{target}` is not a 32-bit little-endian ARM ELF",
                    spec.id
                )));
            }
            total_bytes = total_bytes.saturating_add(tf.data.len());
            if total_bytes > MAX_GUEST_OVERLAY_BYTES {
                return Err(PackError::Safety(format!(
                    "composed layers exceed {} bytes cap",
                    MAX_GUEST_OVERLAY_BYTES
                )));
            }
            let mode = if (tf.mode & 0o111) != 0
                || target.starts_with("etc/mzd/services.d/")
                || target.starts_with("usr/bin/")
                || target.starts_with("bin/")
            {
                CPIO_MODE_REG_EXEC
            } else {
                CPIO_MODE_REG_RO
            };
            merged.insert(target, (mode, tf.data));
        }
        applied.push(spec.id.clone());
    }

    if merged.is_empty() {
        return Ok((applied, Vec::new()));
    }

    let entries: Vec<CpioEntry<'_>> = merged
        .iter()
        .map(|(path, (mode, data))| CpioEntry {
            name: path.as_str(),
            mode: *mode,
            data: data.as_slice(),
        })
        .collect();

    let cpio = build_newc_archive(&entries)
        .map_err(|e| PackError::Safety(format!("layer CPIO build failed: {e}")))?;
    Ok((applied, cpio))
}

fn build_guest_launcher_script(guest: &GuestManifest, exec_target: &str) -> Vec<u8> {
    let mut quoted_cmd = format!("'{exec_target}'");
    for arg in &guest.args {
        quoted_cmd.push_str(" '");
        quoted_cmd.push_str(arg);
        quoted_cmd.push('\'');
    }

    let script = format!(
        "#!/bin/sh\n# Auto-generated by mzd-pack for guest `{}`\nexport MZD_GUEST_ID='{}'\nexport MZD_GUEST_DIR='/var/lib/mzd/guest/{}'\nexport MZD_GUEST_LOG_DIR=\"${{MZD_GUEST_LOG_DIR:-/tmp/mzd-guest-logs}}\"\nexport MZD_RUN_DIR='/run/mzd'\nmkdir -p \"$MZD_GUEST_DIR\" 2>/dev/null || true\n[ ! -L \"$MZD_GUEST_LOG_DIR\" ] && mkdir -p \"$MZD_GUEST_LOG_DIR\" 2>/dev/null || true\nexec {quoted_cmd}\n",
        guest.id, guest.id, guest.id
    );
    script.into_bytes()
}

/// Build the deterministic SVR4 `newc` CPIO overlay for a guest binary, optional `rootfs/`
/// overlay directory, manifest, launcher, and assets.
pub fn build_guest_overlay_cpio(
    guest_root: &Path,
    guest: &GuestManifest,
    guest_toml_raw: &[u8],
    allow_host_binary: bool,
) -> Result<Vec<u8>, PackError> {
    build_guest_overlay_cpio_with_binary(guest_root, guest, guest_toml_raw, None, allow_host_binary)
}

/// Build the deterministic SVR4 `newc` CPIO overlay with an optional explicit `--binary <PATH>`
/// override taking precedence over `[guest] binary`, `[guest] rootfs`, and default staging.
pub fn build_guest_overlay_cpio_with_binary(
    guest_root: &Path,
    guest: &GuestManifest,
    guest_toml_raw: &[u8],
    binary_override: Option<&Path>,
    allow_host_binary: bool,
) -> Result<Vec<u8>, PackError> {
    let guest_root = if guest_root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        guest_root
    };
    let resolved = guest
        .resolve_binary(guest_root, binary_override)
        .map_err(|e| PackError::Io(e.to_string()))?;
    let entry_path = resolved.host_path;
    let rootfs_exec_target = resolved.rootfs_exec_target;
    let bin_bytes = read_regular_no_symlink(&entry_path, MAX_GUEST_OVERLAY_BYTES)?;
    if bin_bytes.is_empty() {
        return Err(PackError::Safety(format!(
            "guest entrypoint binary is empty: {}",
            entry_path.display()
        )));
    }
    if !allow_host_binary && !is_valid_arm32_elf(&bin_bytes) {
        return Err(PackError::Safety(format!(
            "guest entrypoint {} is not a 32-bit little-endian ARM ELF (pass --allow-host-binary only for host tests)",
            entry_path.display()
        )));
    }

    const MZDD_DISABLED_MARKER: &[u8] = b"# [runtime] mzdd = false in mzd-guest.toml\n";
    let mut total_bytes = guest_toml_raw.len();
    if !guest.mzdd_enabled {
        total_bytes = total_bytes.saturating_add(MZDD_DISABLED_MARKER.len());
    }
    if rootfs_exec_target.is_none() {
        total_bytes = total_bytes.saturating_add(bin_bytes.len());
    }

    let mut rootfs_files: BTreeMap<String, (u32, Vec<u8>)> = BTreeMap::new();
    if let Some(ref rf_rel) = guest.rootfs {
        let rf_dir = guest_root.join(rf_rel);
        let rf_meta = fs::symlink_metadata(&rf_dir)
            .map_err(|e| PackError::Io(format!("stat guest rootfs {}: {e}", rf_dir.display())))?;
        if rf_meta.file_type().is_symlink() || !rf_meta.is_dir() {
            return Err(PackError::Safety(format!(
                "guest rootfs must be a non-symlink directory: {}",
                rf_dir.display()
            )));
        }
        collect_rootfs_files(&rf_dir, Path::new(""), &mut rootfs_files, &mut total_bytes)?;
        if rootfs_exec_target.is_none() {
            let ep_rel = guest
                .entrypoint
                .strip_prefix("/")
                .unwrap_or(&guest.entrypoint)
                .to_string_lossy();
            if rootfs_files.contains_key(ep_rel.as_ref()) {
                return Err(PackError::Safety(format!(
                    "guest rootfs already provides `{ep_rel}` which conflicts with explicit binary `{}`; remove the duplicate binary from `[guest] rootfs` or omit `[guest] binary` / `--binary`",
                    entry_path.display()
                )));
            }
        }
        if !allow_host_binary {
            for (target, (_, data)) in &rootfs_files {
                if data.starts_with(b"\x7fELF") && !is_valid_arm32_elf(data) {
                    return Err(PackError::Safety(format!(
                        "guest rootfs binary `{target}` is not a 32-bit little-endian ARM ELF"
                    )));
                }
            }
        }
    }

    let mut assets: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for rel in &guest.assets {
        collect_asset_files(guest_root, rel, &guest.id, &mut assets, &mut total_bytes)?;
    }

    let exec_target = rootfs_exec_target.as_deref().unwrap_or("/bin/mzd-guest");
    let launcher_bytes = build_guest_launcher_script(guest, exec_target);

    let mut entries: Vec<CpioEntry<'_>> = Vec::with_capacity(4 + rootfs_files.len() + assets.len());
    if rootfs_exec_target.is_none() {
        entries.push(CpioEntry {
            name: "bin/mzd-guest",
            mode: CPIO_MODE_REG_EXEC,
            data: &bin_bytes,
        });
    }
    entries.push(CpioEntry {
        name: "etc/mzd/guest-start.sh",
        mode: CPIO_MODE_REG_EXEC,
        data: &launcher_bytes,
    });
    entries.push(CpioEntry {
        name: "etc/mzd/guest.toml",
        mode: CPIO_MODE_REG_RO,
        data: guest_toml_raw,
    });
    if !guest.mzdd_enabled {
        entries.push(CpioEntry {
            name: "etc/mzd/mzdd-disabled",
            mode: CPIO_MODE_REG_RO,
            data: MZDD_DISABLED_MARKER,
        });
    }
    for (cpio_path, (mode, data)) in &rootfs_files {
        entries.push(CpioEntry {
            name: cpio_path.as_str(),
            mode: *mode,
            data: data.as_slice(),
        });
    }
    for (cpio_path, data) in &assets {
        entries.push(CpioEntry {
            name: cpio_path.as_str(),
            mode: CPIO_MODE_REG_RO,
            data: data.as_slice(),
        });
    }

    let mut seen_cpio: HashSet<&str> = HashSet::with_capacity(entries.len());
    for e in &entries {
        if !seen_cpio.insert(e.name) {
            return Err(PackError::Safety(format!(
                "duplicate CPIO entry path `{}` in guest overlay",
                e.name
            )));
        }
    }

    build_newc_archive(&entries).map_err(|e| PackError::Safety(format!("CPIO build failed: {e}")))
}

/// Concatenate a 4-byte-aligned Linux `newc` CPIO guest overlay directly behind `base_initramfs`.
pub fn append_overlay_to_initramfs(base_initramfs: &[u8], overlay_cpio: &[u8]) -> Vec<u8> {
    let pad = concat_pad_len(base_initramfs.len());
    let mut combined = Vec::with_capacity(base_initramfs.len() + pad + overlay_cpio.len());
    combined.extend_from_slice(base_initramfs);
    combined.resize(base_initramfs.len() + pad, 0u8);
    combined.extend_from_slice(overlay_cpio);
    combined
}

fn write_file_strict(path: &Path, bytes: &[u8]) -> Result<(), PackError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(PackError::Safety(format!(
            "refusing to overwrite symlink: {}",
            path.display()
        )));
    }
    fs::write(path, bytes).map_err(|e| PackError::Io(format!("write {}: {e}", path.display())))
}

fn write_sha256sums(dir: &Path, files: &[(&str, Digest)]) -> Result<(), PackError> {
    let mut lines = String::new();
    let mut sorted: Vec<(&str, Digest)> = files.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    for (name, digest) in sorted {
        lines.push_str(&format!("{}  {}\n", digest.to_hex(), name));
    }
    write_file_strict(&dir.join("SHA256SUMS"), lines.as_bytes())
}

fn stream_sha256_file(path: &Path) -> Result<(u64, Digest), PackError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| PackError::Io(format!("stat {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(PackError::Safety(format!(
            "refusing non-regular or symlink path: {}",
            path.display()
        )));
    }
    let mut src =
        fs::File::open(path).map_err(|e| PackError::Io(format!("open {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| PackError::Io(format!("read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((total, hasher.finalize()))
}

fn stream_copy_regular_hashed(
    src_path: &Path,
    dst_path: &Path,
) -> Result<(u64, Digest), PackError> {
    if matches!(fs::symlink_metadata(dst_path), Ok(meta) if meta.file_type().is_symlink()) {
        return Err(PackError::Safety(format!(
            "refusing to overwrite symlink: {}",
            dst_path.display()
        )));
    }
    let mut src = fs::File::open(src_path)
        .map_err(|e| PackError::Io(format!("open {}: {e}", src_path.display())))?;
    let tmp_path = dst_path.with_extension(format!("tar.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let mut dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| PackError::Io(format!("create {}: {e}", tmp_path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| PackError::Io(format!("read {}: {e}", src_path.display())))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            PackError::Io(format!("write {}: {e}", tmp_path.display()))
        })?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    dst.sync_all().map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        PackError::Io(format!("fsync {}: {e}", tmp_path.display()))
    })?;
    drop(dst);
    fs::rename(&tmp_path, dst_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        PackError::Io(format!("rename -> {}: {e}", dst_path.display()))
    })?;
    Ok((total, hasher.finalize()))
}

fn lookup_sha256sums_digest(dir: &Path, rel: &str) -> Result<Option<Digest>, PackError> {
    let sums_path = dir.join("SHA256SUMS");
    if !sums_path.exists() {
        return Ok(None);
    }
    let raw = read_regular_no_symlink(&sums_path, 64 * 1024)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| PackError::Integrity("SHA256SUMS is not UTF-8".to_string()))?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.trim_start_matches('*').trim_start_matches("./") == rel {
            let d = Digest::from_hex(hex).map_err(|e| {
                PackError::Integrity(format!("invalid SHA256SUMS entry for `{rel}`: {e}"))
            })?;
            return Ok(Some(d));
        }
    }
    Ok(None)
}

/// Execute the full zero-kernel-compile guest pack pipeline.
pub fn pack_guest(opts: &PackOptions) -> Result<PackReport, PackError> {
    let t0 = Instant::now();
    if opts.rootfs_dir.is_some() && opts.rootfs_tar.is_some() {
        return Err(PackError::Safety(
            "--rootfs-dir and --rootfs-tar are mutually exclusive".to_string(),
        ));
    }
    if (opts.rootfs_dir.is_some() || opts.rootfs_tar.is_some())
        && opts.format == OutputFormat::SplitToob
    {
        return Err(PackError::Safety(
            "--rootfs-dir / --rootfs-tar require --format live-usb or --format both".to_string(),
        ));
    }
    if opts.mzd_boot_initramfs.is_some() && opts.format == OutputFormat::SplitToob {
        return Err(PackError::Safety(
            "--mzd-boot-initramfs requires --format live-usb or --format both".to_string(),
        ));
    }
    let guest_raw = read_regular_no_symlink(&opts.guest_manifest_path, 64 * 1024)?;
    let guest_text = std::str::from_utf8(&guest_raw)
        .map_err(|_| PackError::Integrity("mzd-guest.toml is not valid UTF-8".to_string()))?;
    let guest = parse_guest_manifest_with_options(guest_text, opts.allow_bench_cmdline)?;

    let lock_raw = read_regular_no_symlink(&opts.lock_path, 64 * 1024)?;
    let lock_text = std::str::from_utf8(&lock_raw)
        .map_err(|_| PackError::Integrity("mzd-kit.lock is not valid UTF-8".to_string()))?;
    let lock = parse_kit_lock(lock_text)?;

    let bundle_path = match &opts.base_bundle_override {
        Some(p) => p.clone(),
        None => opts
            .lock_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(&lock.base_bundle),
    };
    let base = extract_and_verify_base(&bundle_path, &lock)?;
    let cargo_deps = discover_cargo_sdk_deps(&opts.guest_dir);
    let compat_warnings = check_compatibility(&CompatCheckInput {
        tool_version: tool_semver(),
        guest: Some(&guest),
        lock: Some(&lock),
        base_meta: Some(&base.base_meta),
        cargo_deps: if cargo_deps.is_empty() {
            None
        } else {
            Some(&cargo_deps)
        },
    });
    let (layers_applied, layers_cpio) = build_layers_overlay_cpio(opts, &guest, &lock)?;
    let overlay_cpio = build_guest_overlay_cpio_with_binary(
        &opts.guest_dir,
        &guest,
        &guest_raw,
        opts.binary_override.as_deref(),
        opts.allow_host_binary,
    )?;
    let final_initramfs = if layers_cpio.is_empty() {
        append_overlay_to_initramfs(&base.initramfs, &overlay_cpio)
    } else {
        let with_layers = append_overlay_to_initramfs(&base.initramfs, &layers_cpio);
        append_overlay_to_initramfs(&with_layers, &overlay_cpio)
    };

    let zimage_sha = sha256_bytes(&base.zimage);
    let dtb_sha = sha256_bytes(&base.dtb);
    let initramfs_sha = sha256_bytes(&final_initramfs);

    let mut live_usb_dir = None;
    let mut split_toob_dir = None;
    let mut verified_manifest = None;
    let mut mzd_boot_initramfs_bytes = None;
    let mut rootfs_tar_bytes = None;
    let mut rootfs_tar_sha256 = None;
    let mut stage1_bin_bytes = None;
    let mut stage1_version = None;
    let mut stage2_overlay_bytes = None;
    let mut slot_initramfs_bytes = None;

    // Fail loud on half-paired CLI Two-Stage options regardless of OutputFormat.
    if opts.stage1_bin.is_some() != opts.stage2_overlay.is_some()
        && (base.stage1_bin.is_none() || base.stage2_overlay.is_none())
    {
        return Err(PackError::Safety(
            "--stage1-bin and --stage2-overlay must be supplied together".to_string(),
        ));
    }

    if matches!(opts.format, OutputFormat::LiveUsb | OutputFormat::Both) {
        let usb_dir = if opts.format == OutputFormat::Both {
            opts.out_dir.join("live-usb")
        } else {
            opts.out_dir.clone()
        };
        fs::create_dir_all(&usb_dir)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", usb_dir.display())))?;

        let initramfs_out_name = format!("guest-{}", base.initramfs_name);
        write_file_strict(&usb_dir.join("zImage"), &base.zimage)?;
        write_file_strict(&usb_dir.join(&base.dtb_name), &base.dtb)?;
        write_file_strict(&usb_dir.join(&initramfs_out_name), &final_initramfs)?;

        let mzd_boot_ir_staged: Option<(String, Digest)> = if let Some(ref mb_path) =
            opts.mzd_boot_initramfs
        {
            let raw_name = mb_path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| {
                    !s.is_empty()
                        && *s != "."
                        && *s != ".."
                        && !s.contains('/')
                        && !s.contains('\\')
                        && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
                })
                .ok_or_else(|| {
                    PackError::Safety(format!(
                        "invalid --mzd-boot-initramfs filename: {}",
                        mb_path.display()
                    ))
                })?;
            let out_name = if raw_name.starts_with("mzd-boot-") {
                raw_name.to_string()
            } else {
                format!("mzd-boot-{raw_name}")
            };
            if out_name == initramfs_out_name
                || out_name == "zImage"
                || out_name == base.dtb_name
                || out_name == "cmu-boot.toml"
                || out_name == "SHA256SUMS"
                || out_name == "rootfs.tar"
            {
                return Err(PackError::Safety(format!(
                    "--mzd-boot-initramfs output name `{out_name}` collides with another bundle file"
                )));
            }
            let mb_bytes = read_regular_no_symlink(mb_path, SPLIT_TOOB_SAFE_IBC_CAP_BYTES)?;
            if mb_bytes.is_empty() {
                return Err(PackError::Safety(format!(
                    "--mzd-boot-initramfs {} is empty",
                    mb_path.display()
                )));
            }
            let type0_bytes = base.zimage.len().saturating_add(base.dtb.len());
            if type0_bytes > SPLIT_TOOB_TYPE0_MAX_BYTES {
                return Err(PackError::Safety(format!(
                    "Split-TOOB type=0 zImage+dtb ({type0_bytes} bytes) exceeds 0x10800000 boundary ({SPLIT_TOOB_TYPE0_MAX_BYTES} bytes)"
                )));
            }
            let combined = type0_bytes.saturating_add(mb_bytes.len());
            if combined > SPLIT_TOOB_SAFE_IBC_CAP_BYTES {
                return Err(PackError::Safety(format!(
                    "mzd_boot_initramfs combined zImage+dtb+mzd_boot_initramfs ({combined} bytes) exceeds safe IBC /dev/ffx00 cap ({SPLIT_TOOB_SAFE_IBC_CAP_BYTES} bytes)"
                )));
            }
            let mb_sha = sha256_bytes(&mb_bytes);
            write_file_strict(&usb_dir.join(&out_name), &mb_bytes)?;
            mzd_boot_initramfs_bytes = Some(mb_bytes.len());
            Some((out_name, mb_sha))
        } else if opts.rootfs_dir.is_some() || opts.rootfs_tar.is_some() {
            let out_name = format!("mzd-boot-{}", base.initramfs_name);
            let type0_bytes = base.zimage.len().saturating_add(base.dtb.len());
            if type0_bytes > SPLIT_TOOB_TYPE0_MAX_BYTES {
                return Err(PackError::Safety(format!(
                    "Split-TOOB type=0 zImage+dtb ({type0_bytes} bytes) exceeds 0x10800000 boundary ({SPLIT_TOOB_TYPE0_MAX_BYTES} bytes)"
                )));
            }
            let combined = type0_bytes.saturating_add(base.initramfs.len());
            if combined > SPLIT_TOOB_SAFE_IBC_CAP_BYTES {
                return Err(PackError::Safety(format!(
                    "base mzd_boot_initramfs combined zImage+dtb+base_initramfs ({combined} bytes) exceeds safe IBC /dev/ffx00 cap ({SPLIT_TOOB_SAFE_IBC_CAP_BYTES} bytes); pass a smaller --mzd-boot-initramfs"
                )));
            }
            let mb_sha = sha256_bytes(&base.initramfs);
            write_file_strict(&usb_dir.join(&out_name), &base.initramfs)?;
            mzd_boot_initramfs_bytes = Some(base.initramfs.len());
            Some((out_name, mb_sha))
        } else {
            None
        };

        let kexec_staged = if let Some((ref ko_name, ref ko_bytes)) = base.kexec_ko {
            write_file_strict(&usb_dir.join(ko_name), ko_bytes)?;
            Some((ko_name.as_str(), sha256_bytes(ko_bytes)))
        } else {
            None
        };

        // Resolve optional Two-Stage (`#37 + #38`) payloads: CLI overrides base tarball entries.
        let stage1_raw: Option<(String, Vec<u8>)> = if let Some(ref s1_path) = opts.stage1_bin {
            let bytes = read_regular_no_symlink(s1_path, MZD1_MAX_BYTES)?;
            Some(("mzd-stage1.bin".to_string(), bytes))
        } else {
            base.stage1_bin.clone()
        };
        let stage2_ov_raw: Option<(String, Vec<u8>)> =
            if let Some(ref ov_path) = opts.stage2_overlay {
                let bytes = read_regular_no_symlink(ov_path, MAX_STAGE2_OVERLAY_BYTES)?;
                let out_name = if bytes.starts_with(&[0x1f, 0x8b]) {
                    "stage2-overlay.cpio.gz".to_string()
                } else {
                    "stage2-overlay.cpio".to_string()
                };
                Some((out_name, bytes))
            } else {
                base.stage2_overlay.clone()
            };
        if stage1_raw.is_some() != stage2_ov_raw.is_some() {
            return Err(PackError::Safety(
                "stage1_bin and stage2_overlay must be supplied together (cannot pack only one half of Two-Stage mzd-boot)".to_string(),
            ));
        }

        let stage1_staged: Option<(String, Digest)> = if let Some((name, bytes)) = stage1_raw {
            let hdr = parse_and_verify_mzd1(&bytes).map_err(|e| {
                PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
            })?;
            let digest = sha256_bytes(&bytes);
            write_file_strict(&usb_dir.join(&name), &bytes)?;
            stage1_bin_bytes = Some(bytes.len());
            stage1_version = Some(hdr.semver_string());
            Some((name, digest))
        } else {
            None
        };

        let stage2_ov_staged: Option<(String, Digest)> = if let Some((name, bytes)) = stage2_ov_raw
        {
            if bytes.len() < 16 || bytes.len() > MAX_STAGE2_OVERLAY_BYTES {
                return Err(PackError::Safety(format!(
                    "stage2_overlay size {} outside [16, {MAX_STAGE2_OVERLAY_BYTES}]",
                    bytes.len()
                )));
            }
            let valid_magic = bytes.starts_with(&[0x1f, 0x8b])
                || bytes.starts_with(b"070701")
                || bytes.starts_with(b"070702");
            if !valid_magic {
                return Err(PackError::Safety(
                    "stage2_overlay must be a gzipped or uncompressed SVR4 newc CPIO archive"
                        .to_string(),
                ));
            }
            let digest = sha256_bytes(&bytes);
            write_file_strict(&usb_dir.join(&name), &bytes)?;
            stage2_overlay_bytes = Some(bytes.len());
            Some((name, digest))
        } else {
            None
        };

        let slot_ir_raw: Option<(String, Vec<u8>)> = if let Some(ref si_path) = opts.slot_initramfs
        {
            let bytes = read_regular_no_symlink(si_path, MAX_SLOT_INITRAMFS_BYTES)?;
            let out_name = if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                "slot-initramfs.cpio.zst".to_string()
            } else if bytes.starts_with(&[0x1f, 0x8b]) {
                "slot-initramfs.cpio.gz".to_string()
            } else {
                "slot-initramfs.cpio".to_string()
            };
            Some((out_name, bytes))
        } else {
            base.slot_initramfs.clone()
        };
        let slot_ir_staged: Option<(String, Digest)> = if let Some((name, bytes)) = slot_ir_raw {
            if bytes.len() < 16 || bytes.len() > MAX_SLOT_INITRAMFS_BYTES {
                return Err(PackError::Safety(format!(
                    "slot_initramfs size {} outside [16, {MAX_SLOT_INITRAMFS_BYTES}]",
                    bytes.len()
                )));
            }
            let valid_magic = bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
                || bytes.starts_with(&[0x1f, 0x8b])
                || bytes.starts_with(b"070701")
                || bytes.starts_with(b"070702");
            if !valid_magic {
                return Err(PackError::Safety(
                    "slot_initramfs must be a zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                        .to_string(),
                ));
            }
            let digest = sha256_bytes(&bytes);
            write_file_strict(&usb_dir.join(&name), &bytes)?;
            slot_initramfs_bytes = Some(bytes.len());
            Some((name, digest))
        } else {
            None
        };

        // Stage `rootfs.tar` BEFORE generating `cmu-boot.toml` so `[sha256].rootfs_tar` can be
        // embedded directly in the manifest for zero-unpack OS identity matching in `mzdd`.
        if let Some(ref rf_dir) = opts.rootfs_dir {
            let meta = fs::symlink_metadata(rf_dir)
                .map_err(|e| PackError::Io(format!("stat {}: {e}", rf_dir.display())))?;
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(PackError::Safety(format!(
                    "--rootfs-dir {} must be a real non-symlink directory",
                    rf_dir.display()
                )));
            }
            let dst_tar = usb_dir.join("rootfs.tar");
            let rep = archive_dir_to_tar_with_policy(
                rf_dir,
                &dst_tar,
                TarTreePolicy::OsRootfs,
                |_, _| {},
            )
            .map_err(|e| PackError::Safety(format!("archive rootfs.tar failed: {e}")))?;
            if rep.file_count == 0 {
                let _ = fs::remove_file(&dst_tar);
                return Err(PackError::Safety(format!(
                    "--rootfs-dir {} contains zero regular files",
                    rf_dir.display()
                )));
            }
            let rf_sha = Digest(rep.tar_sha256.0);
            rootfs_tar_bytes = Some(rep.tar_bytes);
            rootfs_tar_sha256 = Some(rf_sha);
        } else if let Some(ref rf_tar) = opts.rootfs_tar {
            validate_tar_file_header(rf_tar)
                .map_err(|e| PackError::Safety(format!("invalid --rootfs-tar: {e}")))?;
            let dst_tar = usb_dir.join("rootfs.tar");
            let (sz, rf_sha) = stream_copy_regular_hashed(rf_tar, &dst_tar)?;
            rootfs_tar_bytes = Some(sz);
            rootfs_tar_sha256 = Some(rf_sha);
        }

        let cmu_board = if guest.board == "mazda-gen1" {
            "mazda-gen1-imx6q"
        } else {
            guest.board.as_str()
        };
        let mut toml = format!(
            "schema = 1\nid = \"{}\"\nname = \"{}\"\n",
            guest.id, guest.name
        );
        if let Some(ref ver) = guest.version {
            let v = ver.trim();
            if !v.is_empty() && v.is_ascii() && v.len() <= 24 {
                toml.push_str(&format!("version = \"{}\"\n", v));
            }
        }
        toml.push_str(&format!("board = \"{}\"\n", cmu_board));
        if let Some((ko_name, _)) = kexec_staged {
            toml.push_str(&format!("kexec_module = \"{}\"\n", ko_name));
        }
        toml.push_str(&format!(
            "kernel = \"zImage\"\ndtb = \"{}\"\ninitramfs = \"{}\"\n",
            base.dtb_name, initramfs_out_name
        ));
        if let Some((ref mb_name, _)) = mzd_boot_ir_staged {
            toml.push_str(&format!("mzd_boot_initramfs = \"{}\"\n", mb_name));
        }
        if let Some((ref s1_name, _)) = stage1_staged {
            toml.push_str(&format!("stage1_bin = \"{}\"\n", s1_name));
        }
        if let Some((ref ov_name, _)) = stage2_ov_staged {
            toml.push_str(&format!("stage2_overlay = \"{}\"\n", ov_name));
        }
        if let Some((ref si_name, _)) = slot_ir_staged {
            toml.push_str(&format!("slot_initramfs = \"{}\"\n", si_name));
        }
        if let Some(ref s1_ver) = stage1_version {
            toml.push_str(&format!("mzd_boot_version = \"{}\"\n", s1_ver));
        }
        if let Some(ref extra) = guest.cmdline_extra {
            toml.push_str(&format!("cmdline = \"{}\"\n", extra));
        }
        toml.push_str("\n[sha256]\n");
        if let Some((_, ko_sha)) = kexec_staged {
            toml.push_str(&format!("kexec_module = \"{}\"\n", ko_sha.to_hex()));
        }
        toml.push_str(&format!(
            "kernel = \"{}\"\ndtb = \"{}\"\ninitramfs = \"{}\"\n",
            zimage_sha.to_hex(),
            dtb_sha.to_hex(),
            initramfs_sha.to_hex()
        ));
        if let Some((_, mb_sha)) = mzd_boot_ir_staged {
            toml.push_str(&format!("mzd_boot_initramfs = \"{}\"\n", mb_sha.to_hex()));
        }
        if let Some((_, s1_sha)) = stage1_staged {
            toml.push_str(&format!("stage1_bin = \"{}\"\n", s1_sha.to_hex()));
        }
        if let Some((_, ov_sha)) = stage2_ov_staged {
            toml.push_str(&format!("stage2_overlay = \"{}\"\n", ov_sha.to_hex()));
        }
        if let Some((_, si_sha)) = slot_ir_staged {
            toml.push_str(&format!("slot_initramfs = \"{}\"\n", si_sha.to_hex()));
        }
        if let Some(rf_sha) = rootfs_tar_sha256 {
            toml.push_str(&format!("rootfs_tar = \"{}\"\n", rf_sha.to_hex()));
        }
        toml.push_str(
            "\n[safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n",
        );

        // Fail-closed round-trip verification via `mzd-boot-kexec`'s exact manifest parser!
        let parsed = parse_manifest(&toml).map_err(|e| {
            PackError::Integrity(format!(
                "generated cmu-boot.toml failed mzd-boot-kexec manifest verification: {e}"
            ))
        })?;
        let toml_sha = sha256_bytes(toml.as_bytes());
        write_file_strict(&usb_dir.join("cmu-boot.toml"), toml.as_bytes())?;
        let mut sum_entries = vec![
            ("zImage", zimage_sha),
            (base.dtb_name.as_str(), dtb_sha),
            (initramfs_out_name.as_str(), initramfs_sha),
            ("cmu-boot.toml", toml_sha),
        ];
        if let Some((ref mb_name, mb_sha)) = mzd_boot_ir_staged {
            sum_entries.push((mb_name.as_str(), mb_sha));
        }
        if let Some((ref s1_name, s1_sha)) = stage1_staged {
            sum_entries.push((s1_name.as_str(), s1_sha));
        }
        if let Some((ref ov_name, ov_sha)) = stage2_ov_staged {
            sum_entries.push((ov_name.as_str(), ov_sha));
        }
        if let Some((ref si_name, si_sha)) = slot_ir_staged {
            sum_entries.push((si_name.as_str(), si_sha));
        }
        if let Some((ko_name, ko_sha)) = kexec_staged {
            sum_entries.push((ko_name, ko_sha));
        }
        if let Some(rf_sha) = rootfs_tar_sha256 {
            sum_entries.push(("rootfs.tar", rf_sha));
        }
        if !guest.install_tips.is_empty() {
            let boot_sub = usb_dir.join("boot");
            if let Ok(m) = fs::symlink_metadata(&boot_sub) {
                if m.file_type().is_symlink() || !m.file_type().is_dir() {
                    return Err(PackError::Safety(format!(
                        "{} must be a real non-symlink directory",
                        boot_sub.display()
                    )));
                }
            } else {
                fs::create_dir_all(&boot_sub)
                    .map_err(|e| PackError::Io(format!("mkdir {}: {e}", boot_sub.display())))?;
            }
            let mut tips_body = String::new();
            for tip in &guest.install_tips {
                tips_body.push_str(tip);
                tips_body.push('\n');
            }
            let tips_sha = sha256_bytes(tips_body.as_bytes());
            write_file_strict(&usb_dir.join(INSTALL_TIPS_REL_PATH), tips_body.as_bytes())?;
            sum_entries.push((INSTALL_TIPS_REL_PATH, tips_sha));
        }
        write_sha256sums(&usb_dir, &sum_entries)?;
        live_usb_dir = Some(usb_dir);
        verified_manifest = Some(parsed);
    }

    if matches!(opts.format, OutputFormat::SplitToob | OutputFormat::Both) {
        let toob_dir = if opts.format == OutputFormat::Both {
            opts.out_dir.join("split-toob")
        } else {
            opts.out_dir.clone()
        };
        fs::create_dir_all(&toob_dir)
            .map_err(|e| PackError::Io(format!("mkdir {}: {e}", toob_dir.display())))?;

        let mut zimage_dtb = Vec::with_capacity(base.zimage.len() + base.dtb.len());
        zimage_dtb.extend_from_slice(&base.zimage);
        zimage_dtb.extend_from_slice(&base.dtb);

        if zimage_dtb.len() > SPLIT_TOOB_TYPE0_MAX_BYTES {
            return Err(PackError::Safety(format!(
                "Split-TOOB type=0 zImage+dtb ({} bytes) exceeds 0x10800000 boundary ({} bytes)",
                zimage_dtb.len(),
                SPLIT_TOOB_TYPE0_MAX_BYTES
            )));
        }
        let combined = zimage_dtb.len() + final_initramfs.len();
        if combined > SPLIT_TOOB_SAFE_IBC_CAP_BYTES {
            return Err(PackError::Safety(format!(
                "Split-TOOB combined image ({combined} bytes) exceeds safe IBC /dev/ffx00 cap ({SPLIT_TOOB_SAFE_IBC_CAP_BYTES} bytes)"
            )));
        }

        let zimg_dtb_sha = sha256_bytes(&zimage_dtb);
        let initrd_name = format!("guest-{}", base.initramfs_name);
        write_file_strict(&toob_dir.join("zImage-dtb"), &zimage_dtb)?;
        write_file_strict(&toob_dir.join(&initrd_name), &final_initramfs)?;

        let update_toml = format!(
            "schema = 1\nlayout = \"split-toob\"\nguest_id = \"{}\"\nkit_version = \"{}\"\nprofile = \"{}\"\ntype0_kernel_dtb = \"zImage-dtb\"\ntype1_initrd = \"{}\"\ninitrd_load_addr = \"0x1C000000\"\ntype0_bytes = {}\ntype1_bytes = {}\n\n[sha256]\ntype0_kernel_dtb = \"{}\"\ntype1_initrd = \"{}\"\n",
            guest.id,
            lock.kit_version,
            lock.profile,
            initrd_name,
            zimage_dtb.len(),
            final_initramfs.len(),
            zimg_dtb_sha.to_hex(),
            initramfs_sha.to_hex()
        );
        let update_sha = sha256_bytes(update_toml.as_bytes());
        write_file_strict(
            &toob_dir.join("update-manifest.toml"),
            update_toml.as_bytes(),
        )?;
        write_sha256sums(
            &toob_dir,
            &[
                ("zImage-dtb", zimg_dtb_sha),
                (initrd_name.as_str(), initramfs_sha),
                ("update-manifest.toml", update_sha),
            ],
        )?;
        split_toob_dir = Some(toob_dir);
    }

    Ok(PackReport {
        guest_id: guest.id,
        kit_version: lock.kit_version,
        profile: lock.profile,
        format: opts.format,
        layers_applied,
        layer_overlay_cpio_bytes: layers_cpio.len(),
        guest_overlay_cpio_bytes: overlay_cpio.len(),
        final_initramfs_bytes: final_initramfs.len(),
        mzd_boot_initramfs_bytes,
        stage1_bin_bytes,
        stage1_version,
        stage2_overlay_bytes,
        slot_initramfs_bytes,
        zimage_bytes: base.zimage.len(),
        dtb_bytes: base.dtb.len(),
        rootfs_tar_bytes,
        rootfs_tar_sha256,
        elapsed: t0.elapsed(),
        live_usb_dir,
        split_toob_dir,
        verified_manifest,
        compat_warnings,
    })
}

/// Best-effort compatibility inspection for `mzd-pack lock`: compares the written lockfile's
/// `kit_version` and `profile` against `manifest.json` inside `bundle_path` (when readable) and
/// the `PROTOCOL_V1` compatibility policy. Never fails locking if decompression tools are absent.
pub fn check_lock_bundle_compatibility(bundle_path: &Path, lock: &KitLock) -> Vec<CompatWarning> {
    let base_meta = read_regular_no_symlink(bundle_path, tar::MAX_BASE_TAR_BYTES)
        .ok()
        .and_then(|raw| parse_base_tarball_bytes(&raw).ok())
        .map(|entries| extract_base_meta_from_raw_entries(&entries))
        .or_else(|| {
            let fname = bundle_path.file_name()?.to_str()?;
            let stem = fname
                .strip_suffix(".tar.zst")
                .or_else(|| fname.strip_suffix(".tar.gz"))
                .or_else(|| fname.strip_suffix(".tar"))?;
            let ver = infer_kit_version_from_prefix(stem)?;
            Some(BaseManifestMeta {
                kit_version: Some(ver),
                ..BaseManifestMeta::default()
            })
        });

    check_compatibility(&CompatCheckInput {
        tool_version: tool_semver(),
        guest: None,
        lock: Some(lock),
        base_meta: base_meta.as_ref(),
        cargo_deps: None,
    })
}

/// Generate a pinned `mzd-kit.lock` for a `mzd-kit-base` tarball (zero sidecar layers).
pub fn write_lock_for_bundle(
    bundle_path: &Path,
    kit_version: &str,
    profile: &str,
    out_lock: &Path,
) -> Result<KitLock, PackError> {
    write_lock_for_bundle_and_layers(bundle_path, kit_version, profile, &[], out_lock)
}

/// Generate a pinned `mzd-kit.lock` for a `mzd-kit-base` tarball plus zero or more sidecar layers.
pub fn write_lock_for_bundle_and_layers(
    bundle_path: &Path,
    kit_version: &str,
    profile: &str,
    layer_specs: &[(String, PathBuf)],
    out_lock: &Path,
) -> Result<KitLock, PackError> {
    let raw = read_regular_no_symlink(bundle_path, tar::MAX_BASE_TAR_BYTES)?;
    let digest = sha256_bytes(&raw);
    let fname = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| PackError::Safety("invalid bundle filename".to_string()))?;

    let mut locked_layers = Vec::with_capacity(layer_specs.len());
    for (id, path) in layer_specs {
        validate_guest_id(id)?;
        let lraw = read_regular_no_symlink(path, tar::MAX_BASE_TAR_BYTES)?;
        let lsha = sha256_bytes(&lraw);
        let lfname = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| PackError::Safety(format!("invalid layer filename for `{id}`")))?;
        locked_layers.push(LockedLayer {
            id: id.clone(),
            bundle: PathBuf::from(lfname),
            sha256: lsha,
        });
    }

    let lock = KitLock {
        schema: 1,
        kit_version: kit_version.to_string(),
        profile: profile.to_string(),
        base_bundle: PathBuf::from(fname),
        base_sha256: digest,
        layers: locked_layers,
    };
    let text = format_kit_lock(&lock);
    let parsed = parse_kit_lock(&text)?;
    write_file_strict(out_lock, text.as_bytes())?;
    Ok(parsed)
}

/// Verify an already-packed FAT32 Live-USB directory against `cmu-boot.toml` via `mzd-boot-kexec`.
pub fn verify_live_usb_dir(dir: &Path) -> Result<LiveUsbManifest, PackError> {
    let raw = read_regular_no_symlink(&dir.join("cmu-boot.toml"), 64 * 1024)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| PackError::Integrity("cmu-boot.toml is not UTF-8".to_string()))?;
    let manifest = parse_manifest(text)
        .map_err(|e| PackError::Integrity(format!("cmu-boot.toml parse failed: {e}")))?;

    let k_bytes = read_regular_no_symlink(&dir.join(&manifest.kernel), 64 * 1024 * 1024)?;
    if sha256_bytes(&k_bytes) != manifest.kernel_sha256 {
        return Err(PackError::Integrity("kernel SHA-256 mismatch".to_string()));
    }
    let d_bytes = read_regular_no_symlink(&dir.join(&manifest.dtb), 2 * 1024 * 1024)?;
    if sha256_bytes(&d_bytes) != manifest.dtb_sha256 {
        return Err(PackError::Integrity("dtb SHA-256 mismatch".to_string()));
    }
    if let (Some(ir_path), Some(expected)) = (&manifest.initramfs, manifest.initramfs_sha256) {
        let ir_bytes = read_regular_no_symlink(&dir.join(ir_path), 64 * 1024 * 1024)?;
        if sha256_bytes(&ir_bytes) != expected {
            return Err(PackError::Integrity(
                "initramfs SHA-256 mismatch".to_string(),
            ));
        }
    }
    if let (Some(mb_path), Some(expected)) = (
        &manifest.mzd_boot_initramfs,
        manifest.mzd_boot_initramfs_sha256,
    ) {
        let mb_bytes = read_regular_no_symlink(&dir.join(mb_path), 64 * 1024 * 1024)?;
        if sha256_bytes(&mb_bytes) != expected {
            return Err(PackError::Integrity(
                "mzd_boot_initramfs SHA-256 mismatch".to_string(),
            ));
        }
    }
    if let (Some(ko_path), Some(expected)) = (&manifest.kexec_module, manifest.kexec_module_sha256)
    {
        let ko_bytes = read_regular_no_symlink(&dir.join(ko_path), 16 * 1024 * 1024)?;
        if sha256_bytes(&ko_bytes) != expected {
            return Err(PackError::Integrity(
                "kexec_module SHA-256 mismatch".to_string(),
            ));
        }
    }
    if manifest.stage1_bin.is_some() != manifest.stage2_overlay.is_some() {
        return Err(PackError::Integrity(
            "cmu-boot.toml must pair stage1_bin and stage2_overlay together".to_string(),
        ));
    }
    if let (Some(s1_path), Some(expected)) = (&manifest.stage1_bin, manifest.stage1_bin_sha256) {
        let s1_bytes = read_regular_no_symlink(&dir.join(s1_path), MZD1_MAX_BYTES)?;
        if sha256_bytes(&s1_bytes) != expected {
            return Err(PackError::Integrity(
                "stage1_bin SHA-256 mismatch".to_string(),
            ));
        }
        parse_and_verify_mzd1(&s1_bytes).map_err(|e| {
            PackError::Integrity(format!("stage1_bin failed MZD1 verification: {e}"))
        })?;
    }
    if let (Some(ov_path), Some(expected)) =
        (&manifest.stage2_overlay, manifest.stage2_overlay_sha256)
    {
        let ov_bytes = read_regular_no_symlink(&dir.join(ov_path), MAX_STAGE2_OVERLAY_BYTES)?;
        if sha256_bytes(&ov_bytes) != expected {
            return Err(PackError::Integrity(
                "stage2_overlay SHA-256 mismatch".to_string(),
            ));
        }
    }
    if let (Some(si_path), Some(expected)) =
        (&manifest.slot_initramfs, manifest.slot_initramfs_sha256)
    {
        let si_bytes = read_regular_no_symlink(&dir.join(si_path), MAX_SLOT_INITRAMFS_BYTES)?;
        if sha256_bytes(&si_bytes) != expected {
            return Err(PackError::Integrity(
                "slot_initramfs SHA-256 mismatch".to_string(),
            ));
        }
        let valid_magic = si_bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
            || si_bytes.starts_with(&[0x1f, 0x8b])
            || si_bytes.starts_with(b"070701")
            || si_bytes.starts_with(b"070702");
        if !valid_magic {
            return Err(PackError::Integrity(
                "slot_initramfs must be a zstd/gzip compressed or uncompressed SVR4 newc CPIO archive (xz is unsupported by Stage 1)"
                    .to_string(),
            ));
        }
    }
    for rel in ["rootfs.tar", "boot/rootfs.tar"] {
        let tar_path = dir.join(rel);
        if fs::symlink_metadata(&tar_path).is_ok() {
            validate_tar_file_header(&tar_path)
                .map_err(|e| PackError::Integrity(format!("invalid {rel}: {e}")))?;
            if let Some(expected) = lookup_sha256sums_digest(dir, rel)? {
                let (_, actual) = stream_sha256_file(&tar_path)?;
                if actual != expected {
                    return Err(PackError::Integrity(format!("{rel} SHA-256 mismatch")));
                }
            }
        }
    }
    for rel in [INSTALL_TIPS_REL_PATH, "install-tips.txt"] {
        let tips_path = dir.join(rel);
        if fs::symlink_metadata(&tips_path).is_ok() {
            let bytes = read_regular_no_symlink(&tips_path, MAX_INSTALL_TIPS_FILE_BYTES)?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| PackError::Integrity(format!("{rel} is not valid UTF-8")))?;
            let mut count = 0usize;
            for (idx, line) in text.lines().enumerate() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                count += 1;
                if count > manifest::MAX_INSTALL_TIPS {
                    return Err(PackError::Integrity(format!(
                        "{rel} exceeds max {} tips",
                        manifest::MAX_INSTALL_TIPS
                    )));
                }
                if t.len() > manifest::MAX_INSTALL_TIP_BYTES
                    || !t.bytes().all(|b| (0x20..=0x7e).contains(&b))
                {
                    return Err(PackError::Integrity(format!(
                        "{rel}:{} invalid printable ASCII tip",
                        idx + 1
                    )));
                }
            }
            if let Some(expected) = lookup_sha256sums_digest(dir, rel)?
                && sha256_bytes(&bytes) != expected
            {
                return Err(PackError::Integrity(format!("{rel} SHA-256 mismatch")));
            }
        }
    }
    Ok(manifest)
}
