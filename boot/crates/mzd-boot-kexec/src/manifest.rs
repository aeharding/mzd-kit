// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict fail-closed parser for `cmu-boot.toml` (schema = 1) USB Live-CD manifests.
//!
//! 100% compatible with plain 1-partition FAT32 Live-CD USB sticks (including Greenlight OS
//! and third-party Mazda Connect Gen-1 OS images). Rejects unknown/duplicate keys, path
//! traversal (`..`), absolute paths, control characters, and missing SHA-256 digests.

#![forbid(unsafe_code)]

use crate::sha256::Digest;
use std::collections::HashSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};

/// Supported `cmu-boot.toml` schema version.
pub const SUPPORTED_SCHEMA: u32 = 1;

/// Default display label when optional `name` is omitted or blank in `cmu-boot.toml`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Alias retained for compatibility.
pub const DEFAULT_USB_OS_NAME: &str = DEFAULT_UNNAMED_OS;
/// Maximum length of optional short ASCII `version` in `cmu-boot.toml`.
pub const MAX_VERSION_BYTES: usize = 24;
/// Maximum length of optional machine-stable `id` in `cmu-boot.toml`.
pub const MAX_ID_BYTES: usize = 48;

/// Validate an optional stable machine OS identifier (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn is_valid_manifest_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_ID_BYTES {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Format `<Name> <Version>` when `version` is non-empty, or `<Name>` (or `<unnamed>`) with
/// zero trailing whitespace when `version` is omitted or blank.
pub fn format_os_display_name(name: &str, version: Option<&str>) -> String {
    let base = name.trim();
    let base = if base.is_empty() {
        DEFAULT_UNNAMED_OS
    } else {
        base
    };
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) if !base.contains(v) => format!("{base} {v}"),
        _ => base.to_string(),
    }
}

/// Maximum permitted `cmu-boot.toml` size (`64 KiB`).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Parsed safety policy from `[safety]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSafety {
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: String,
}

impl Default for ManifestSafety {
    fn default() -> Self {
        Self {
            max_unsettled_boots: 2,
            defer_on_reverse: true,
            escape_hatch: "hold-back".to_string(),
        }
    }
}

/// Parsed and validated `cmu-boot.toml` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveUsbManifest {
    pub schema: u32,
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub board: String,
    pub kexec_module: Option<PathBuf>,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: Option<PathBuf>,
    /// Optional slim standalone `mzd-boot` initramfs (`zImage + dtb + mzd_boot_initramfs <= 17.808 MiB`)
    /// flashed into `/dev/ffx00` during Path A installs/bootloader updates when `initramfs` is a
    /// larger Live-USB `Try` guest initramfs. Falls back to `initramfs` when omitted.
    pub mzd_boot_initramfs: Option<PathBuf>,
    /// Optional `#38` Stage 1 bare-metal SPL image (`MZD1` header + CRC-32 verified, `<= 256 KiB`)
    /// flashed into `/dev/ffx00` during Two-Stage 4-partition installs and bootloader updates.
    pub stage1_bin: Option<PathBuf>,
    /// Optional `#37` Pure-Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio.gz` or `.cpio`)
    /// installed into `p3:/mzd-boot/factory/` and used for direct Bone-Stock OEM -> Stage 2 entry.
    pub stage2_overlay: Option<PathBuf>,
    /// Optional minimal slot switch-root initramfs staged into `p4:/mzd-boot/slots/{a|b}/boot/`.
    pub slot_initramfs: Option<PathBuf>,
    pub cmdline: Option<String>,
    pub kexec_module_sha256: Option<Digest>,
    pub kernel_sha256: Digest,
    pub dtb_sha256: Digest,
    pub initramfs_sha256: Option<Digest>,
    pub mzd_boot_initramfs_sha256: Option<Digest>,
    pub stage1_bin_sha256: Option<Digest>,
    pub stage2_overlay_sha256: Option<Digest>,
    pub slot_initramfs_sha256: Option<Digest>,
    /// Optional pack-time SHA-256 of `rootfs.tar` for zero-unpack OS identity matching.
    pub rootfs_tar_sha256: Option<Digest>,
    pub safety: ManifestSafety,
}

impl LiveUsbManifest {
    /// Display label formatted as `<Name> <Version>` when `version` is present, else `<Name>`
    /// (or `<unnamed>` when `name` was omitted/blank).
    pub fn display_name(&self) -> String {
        format_os_display_name(&self.name, self.version.as_deref())
    }
}

/// Manifest parsing or validation error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError(pub String);

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ManifestError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Sha256,
    Safety,
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_quoted_string(val: &str, line_no: usize, key: &str) -> Result<String, ManifestError> {
    let t = val.trim();
    if t.len() < 2 || !t.starts_with('"') || !t.ends_with('"') {
        return Err(ManifestError(format!(
            "line {line_no}: expected quoted string for `{key}`"
        )));
    }
    let inner = &t[1..t.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported escape '\\{other}' in `{key}`"
                    )));
                }
                None => {
                    return Err(ManifestError(format!(
                        "line {line_no}: trailing backslash in `{key}`"
                    )));
                }
            }
        } else if (c as u32) < 0x20 || c as u32 == 0x7f {
            return Err(ManifestError(format!(
                "line {line_no}: control character forbidden in `{key}`"
            )));
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_bool(val: &str, line_no: usize, key: &str) -> Result<bool, ManifestError> {
    match val.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ManifestError(format!(
            "line {line_no}: invalid boolean '{other}' for `{key}`"
        ))),
    }
}

fn validate_relative_artifact_path(
    raw: &str,
    line_no: usize,
    key: &str,
) -> Result<PathBuf, ManifestError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(ManifestError(format!(
            "line {line_no}: invalid path length for `{key}`"
        )));
    }
    if raw.starts_with('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(ManifestError(format!(
            "line {line_no}: `{key}` must be a clean relative POSIX path"
        )));
    }
    let path = Path::new(raw);
    let mut comp_count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    ManifestError(format!("line {line_no}: non-UTF-8 segment in `{key}`"))
                })?;
                if s.is_empty() || s == "." || s == ".." {
                    return Err(ManifestError(format!(
                        "line {line_no}: traversal segment forbidden in `{key}`"
                    )));
                }
                comp_count += 1;
            }
            _ => {
                return Err(ManifestError(format!(
                    "line {line_no}: path traversal or root component forbidden in `{key}`"
                )));
            }
        }
    }
    if comp_count == 0 {
        return Err(ManifestError(format!("line {line_no}: empty path `{key}`")));
    }
    Ok(path.to_path_buf())
}

/// Parse and strictly validate a `cmu-boot.toml` document.
pub fn parse_manifest(text: &str) -> Result<LiveUsbManifest, ManifestError> {
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError(format!(
            "manifest exceeds maximum {MAX_MANIFEST_BYTES} bytes"
        )));
    }

    let mut section = Section::Root;
    let mut seen_keys: HashSet<(u8, String)> = HashSet::new();

    let mut schema: Option<u32> = None;
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut mzd_boot_version: Option<String> = None;
    let mut board: Option<String> = None;
    let mut kexec_module: Option<PathBuf> = None;
    let mut kernel: Option<PathBuf> = None;
    let mut dtb: Option<PathBuf> = None;
    let mut initramfs: Option<PathBuf> = None;
    let mut mzd_boot_initramfs: Option<PathBuf> = None;
    let mut stage1_bin: Option<PathBuf> = None;
    let mut stage2_overlay: Option<PathBuf> = None;
    let mut slot_initramfs: Option<PathBuf> = None;
    let mut cmdline: Option<String> = None;
    let mut kexec_module_sha256: Option<Digest> = None;
    let mut kernel_sha256: Option<Digest> = None;
    let mut dtb_sha256: Option<Digest> = None;
    let mut initramfs_sha256: Option<Digest> = None;
    let mut mzd_boot_initramfs_sha256: Option<Digest> = None;
    let mut stage1_bin_sha256: Option<Digest> = None;
    let mut stage2_overlay_sha256: Option<Digest> = None;
    let mut slot_initramfs_sha256: Option<Digest> = None;
    let mut rootfs_tar_sha256: Option<Digest> = None;
    let mut safety = ManifestSafety::default();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec_name = line[1..line.len() - 1].trim();
            section = match sec_name {
                "sha256" => Section::Sha256,
                "safety" => Section::Safety,
                other => {
                    return Err(ManifestError(format!(
                        "line {line_no}: unknown section [{other}]"
                    )));
                }
            };
            continue;
        }

        let (key_raw, val_raw) = line.split_once('=').ok_or_else(|| {
            ManifestError(format!("line {line_no}: expected `key = value` assignment"))
        })?;
        let key = key_raw.trim();
        let val = val_raw.trim();
        let sec_id = match section {
            Section::Root => 0u8,
            Section::Sha256 => 1u8,
            Section::Safety => 2u8,
        };
        if !seen_keys.insert((sec_id, key.to_string())) {
            return Err(ManifestError(format!(
                "line {line_no}: duplicate key `{key}`"
            )));
        }

        match (section, key) {
            (Section::Root, "schema") => {
                let n = val.parse::<u32>().map_err(|_| {
                    ManifestError(format!("line {line_no}: invalid integer for schema"))
                })?;
                if n != SUPPORTED_SCHEMA {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported schema {n} (expected {SUPPORTED_SCHEMA})"
                    )));
                }
                schema = Some(n);
            }
            (Section::Root, "id") => {
                let s = parse_quoted_string(val, line_no, key)?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if !is_valid_manifest_id(trimmed) {
                        return Err(ManifestError(format!(
                            "line {line_no}: `id` `{trimmed}` must match [a-z0-9][a-z0-9_-]{{0,{}}}",
                            MAX_ID_BYTES - 1
                        )));
                    }
                    id = Some(trimmed.to_string());
                }
            }
            (Section::Root, "name") => name = Some(parse_quoted_string(val, line_no, key)?),
            (Section::Root, "version") => {
                let s = parse_quoted_string(val, line_no, key)?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if !trimmed.is_ascii() || trimmed.len() > MAX_VERSION_BYTES {
                        return Err(ManifestError(format!(
                            "line {line_no}: `version` must be printable ASCII <= {MAX_VERSION_BYTES} bytes"
                        )));
                    }
                    version = Some(trimmed.to_string());
                }
            }
            (Section::Root, "mzd_boot_version") => {
                let s = parse_quoted_string(val, line_no, key)?;
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    if !trimmed.is_ascii() || trimmed.len() > MAX_VERSION_BYTES {
                        return Err(ManifestError(format!(
                            "line {line_no}: `mzd_boot_version` must be printable ASCII <= {MAX_VERSION_BYTES} bytes"
                        )));
                    }
                    mzd_boot_version = Some(trimmed.to_string());
                }
            }
            (Section::Root, "board") => board = Some(parse_quoted_string(val, line_no, key)?),
            (Section::Root, "kexec_mode") => {
                // Validated for compatibility with Stock carrier manifests (`staged` or `direct`).
                let mode = parse_quoted_string(val, line_no, key)?;
                if mode != "staged" && mode != "direct" {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported kexec_mode '{mode}'"
                    )));
                }
            }
            (Section::Root, "kexec_module") => {
                let s = parse_quoted_string(val, line_no, key)?;
                kexec_module = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "kernel") => {
                let s = parse_quoted_string(val, line_no, key)?;
                kernel = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "dtb") => {
                let s = parse_quoted_string(val, line_no, key)?;
                dtb = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                initramfs = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "mzd_boot_initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                mzd_boot_initramfs = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "stage1_bin") => {
                let s = parse_quoted_string(val, line_no, key)?;
                stage1_bin = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "stage2_overlay") => {
                let s = parse_quoted_string(val, line_no, key)?;
                stage2_overlay = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "slot_initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                slot_initramfs = Some(validate_relative_artifact_path(&s, line_no, key)?);
            }
            (Section::Root, "cmdline") => {
                let s = parse_quoted_string(val, line_no, key)?;
                if s.len() > 512 {
                    return Err(ManifestError(format!(
                        "line {line_no}: cmdline exceeds 512 bytes"
                    )));
                }
                cmdline = Some(s);
            }
            (Section::Sha256, "kexec_module") => {
                let s = parse_quoted_string(val, line_no, key)?;
                kexec_module_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "kernel") => {
                let s = parse_quoted_string(val, line_no, key)?;
                kernel_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "dtb") => {
                let s = parse_quoted_string(val, line_no, key)?;
                dtb_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                initramfs_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "mzd_boot_initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                mzd_boot_initramfs_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "stage1_bin") => {
                let s = parse_quoted_string(val, line_no, key)?;
                stage1_bin_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "stage2_overlay") => {
                let s = parse_quoted_string(val, line_no, key)?;
                stage2_overlay_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "slot_initramfs") => {
                let s = parse_quoted_string(val, line_no, key)?;
                slot_initramfs_sha256 =
                    Some(Digest::from_hex(&s).map_err(|e| {
                        ManifestError(format!("line {line_no}: sha256.{key}: {e}"))
                    })?);
            }
            (Section::Sha256, "rootfs_tar" | "rootfs_tar_sha256")
            | (Section::Root, "rootfs_tar_sha256") => {
                if rootfs_tar_sha256.is_some() {
                    return Err(ManifestError(format!(
                        "line {line_no}: duplicate rootfs_tar SHA-256 definition (`{key}`)"
                    )));
                }
                let s = parse_quoted_string(val, line_no, key)?;
                rootfs_tar_sha256 = Some(
                    Digest::from_hex(&s)
                        .map_err(|e| ManifestError(format!("line {line_no}: {key}: {e}")))?,
                );
            }
            (Section::Safety, "max_unsettled_boots") => {
                let n = val.parse::<u32>().map_err(|_| {
                    ManifestError(format!(
                        "line {line_no}: invalid integer for max_unsettled_boots"
                    ))
                })?;
                if n == 0 || n > 10 {
                    return Err(ManifestError(format!(
                        "line {line_no}: max_unsettled_boots {n} outside [1, 10]"
                    )));
                }
                safety.max_unsettled_boots = n;
            }
            (Section::Safety, "defer_on_reverse") => {
                safety.defer_on_reverse = parse_bool(val, line_no, key)?;
            }
            (Section::Safety, "escape_hatch") => {
                let s = parse_quoted_string(val, line_no, key)?;
                if s != "hold-back" && s != "none" {
                    return Err(ManifestError(format!(
                        "line {line_no}: unsupported escape_hatch '{s}'"
                    )));
                }
                safety.escape_hatch = s;
            }
            (_, other) => {
                return Err(ManifestError(format!(
                    "line {line_no}: unknown key `{other}`"
                )));
            }
        }
    }

    let schema =
        schema.ok_or_else(|| ManifestError("missing required `schema = 1`".to_string()))?;
    let name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_UNNAMED_OS.to_string());
    let board = board.ok_or_else(|| ManifestError("missing required `board`".to_string()))?;
    let kernel = kernel.ok_or_else(|| ManifestError("missing required `kernel`".to_string()))?;
    let dtb = dtb.ok_or_else(|| ManifestError("missing required `dtb`".to_string()))?;
    let kernel_sha256 = kernel_sha256
        .ok_or_else(|| ManifestError("missing required `[sha256].kernel`".to_string()))?;
    let dtb_sha256 =
        dtb_sha256.ok_or_else(|| ManifestError("missing required `[sha256].dtb`".to_string()))?;

    if kexec_module.is_some() != kexec_module_sha256.is_some() {
        return Err(ManifestError(
            "`kexec_module` and `[sha256].kexec_module` must either both be set or both omitted"
                .to_string(),
        ));
    }

    if initramfs.is_some() != initramfs_sha256.is_some() {
        return Err(ManifestError(
            "`initramfs` and `[sha256].initramfs` must either both be set or both omitted"
                .to_string(),
        ));
    }

    if mzd_boot_initramfs.is_some() != mzd_boot_initramfs_sha256.is_some() {
        return Err(ManifestError(
            "`mzd_boot_initramfs` and `[sha256].mzd_boot_initramfs` must either both be set or both omitted"
                .to_string(),
        ));
    }

    if stage1_bin.is_some() != stage1_bin_sha256.is_some() {
        return Err(ManifestError(
            "`stage1_bin` and `[sha256].stage1_bin` must either both be set or both omitted"
                .to_string(),
        ));
    }

    if stage2_overlay.is_some() != stage2_overlay_sha256.is_some() {
        return Err(ManifestError(
            "`stage2_overlay` and `[sha256].stage2_overlay` must either both be set or both omitted"
                .to_string(),
        ));
    }

    if stage1_bin.is_some() != stage2_overlay.is_some() {
        return Err(ManifestError(
            "`stage1_bin` and `stage2_overlay` must either both be set or both omitted".to_string(),
        ));
    }

    if slot_initramfs.is_some() != slot_initramfs_sha256.is_some() {
        return Err(ManifestError(
            "`slot_initramfs` and `[sha256].slot_initramfs` must either both be set or both omitted"
                .to_string(),
        ));
    }

    Ok(LiveUsbManifest {
        schema,
        id,
        name,
        version,
        mzd_boot_version,
        board,
        kexec_module,
        kernel,
        dtb,
        initramfs,
        mzd_boot_initramfs,
        stage1_bin,
        stage2_overlay,
        slot_initramfs,
        cmdline,
        kexec_module_sha256,
        kernel_sha256,
        dtb_sha256,
        initramfs_sha256,
        mzd_boot_initramfs_sha256,
        stage1_bin_sha256,
        stage2_overlay_sha256,
        slot_initramfs_sha256,
        rootfs_tar_sha256,
        safety,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_DRIVE10_TOML: &str = r#"
schema = 1
name = "Greenlight OS 2.0.0"
board = "mazda-gen1-imx6q"
kexec_mode = "staged"

kexec_module = "boot/oc_kexec_jump-hw11.ko"
kernel = "boot/zImage-7.3.7-greenlight-hw11"
dtb = "boot/imx6q-mazda-cmu.dtb"

[sha256]
kexec_module = "1abb7d6890cfb5256a696251937d4bcd2101c4c5f4cd6d1faaa4c4556b2d5d09"
kernel = "1306a070708e79042672ea4bf7cae30bc03d9edf9390582bedadf57f8ded33d8"
dtb = "fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a"

[safety]
max_unsettled_boots = 2
defer_on_reverse = true
escape_hatch = "hold-back"
"#;

    #[test]
    fn parses_real_drive10_live_usb_manifest() {
        let m = parse_manifest(VALID_DRIVE10_TOML).expect("valid manifest");
        assert_eq!(m.schema, 1);
        assert_eq!(m.kernel, PathBuf::from("boot/zImage-7.3.7-greenlight-hw11"));
        assert_eq!(m.dtb, PathBuf::from("boot/imx6q-mazda-cmu.dtb"));
        assert!(m.initramfs.is_none());
        assert!(m.safety.defer_on_reverse);
    }

    #[test]
    fn rejects_traversal_absolute_and_unknown_keys() {
        assert!(parse_manifest(&VALID_DRIVE10_TOML.replace("boot/zImage", "../zImage")).is_err());
        assert!(
            parse_manifest(&VALID_DRIVE10_TOML.replace("boot/zImage", "/boot/zImage")).is_err()
        );
        assert!(parse_manifest(&format!("{VALID_DRIVE10_TOML}\nevil = \"1\"\n")).is_err());
        assert!(parse_manifest(&VALID_DRIVE10_TOML.replace("schema = 1", "schema = 2")).is_err());
    }

    #[test]
    fn optional_name_falls_back_to_unnamed_and_formats_optional_version() {
        let without_name = VALID_DRIVE10_TOML.replace("name = \"Greenlight OS 2.0.0\"\n", "");
        let m = parse_manifest(&without_name).expect("manifest without name");
        assert_eq!(m.name, DEFAULT_UNNAMED_OS);
        assert_eq!(m.version, None);
        assert_eq!(m.display_name(), "<unnamed>");

        let blank_name = VALID_DRIVE10_TOML.replace("Greenlight OS 2.0.0", "   ");
        let m2 = parse_manifest(&blank_name).expect("manifest with blank name");
        assert_eq!(m2.name, DEFAULT_UNNAMED_OS);
        assert_eq!(m2.display_name(), "<unnamed>");

        let with_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nversion = \"0.5.0\"",
        );
        let m3 = parse_manifest(&with_ver).expect("manifest with name + version");
        assert_eq!(m3.name, "Greenlight");
        assert_eq!(m3.version.as_deref(), Some("0.5.0"));
        assert_eq!(m3.display_name(), "Greenlight 0.5.0");

        let blank_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nversion = \"   \"",
        );
        let m4 = parse_manifest(&blank_ver).expect("manifest with blank version");
        assert_eq!(m4.version, None);
        assert_eq!(m4.display_name(), "Greenlight");

        let too_long_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nversion = \"01234567890123456789012345\"",
        );
        assert!(parse_manifest(&too_long_ver).is_err());

        let with_mb_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nversion = \"0.5.0\"\nmzd_boot_version = \"0.5.0\"",
        );
        let m5 = parse_manifest(&with_mb_ver).expect("manifest with mzd_boot_version");
        assert_eq!(m5.mzd_boot_version.as_deref(), Some("0.5.0"));

        let blank_mb_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nmzd_boot_version = \"  \"",
        );
        assert_eq!(
            parse_manifest(&blank_mb_ver).unwrap().mzd_boot_version,
            None
        );

        let bad_mb_ver = VALID_DRIVE10_TOML.replace(
            "name = \"Greenlight OS 2.0.0\"",
            "name = \"Greenlight\"\nmzd_boot_version = \"01234567890123456789012345\"",
        );
        assert!(parse_manifest(&bad_mb_ver).is_err());
    }

    #[test]
    fn optional_mzd_boot_initramfs_must_be_paired_and_relative() {
        let mb_sha = "3333333333333333333333333333333333333333333333333333333333333333";
        let paired = VALID_DRIVE10_TOML
            .replace(
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nmzd_boot_initramfs = \"boot/mzd-boot-initramfs.cpio.zst\"",
            )
            .replace(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
                &format!(
                    "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nmzd_boot_initramfs = \"{mb_sha}\""
                ),
            );
        let parsed = parse_manifest(&paired).expect("paired mzd_boot_initramfs");
        assert_eq!(
            parsed.mzd_boot_initramfs,
            Some(PathBuf::from("boot/mzd-boot-initramfs.cpio.zst"))
        );
        assert_eq!(
            parsed.mzd_boot_initramfs_sha256.map(|d| d.to_hex()),
            Some(mb_sha.to_string())
        );

        // Path without [sha256].mzd_boot_initramfs MUST fail closed!
        let path_only = VALID_DRIVE10_TOML.replace(
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
            "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nmzd_boot_initramfs = \"boot/mzd-boot-initramfs.cpio.zst\"",
        );
        assert!(parse_manifest(&path_only).is_err());

        // [sha256].mzd_boot_initramfs without path MUST fail closed!
        let sha_only = VALID_DRIVE10_TOML.replace(
            "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
            &format!(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nmzd_boot_initramfs = \"{mb_sha}\""
            ),
        );
        assert!(parse_manifest(&sha_only).is_err());

        // Traversal path MUST fail closed!
        assert!(parse_manifest(&paired.replace("boot/mzd-boot-initramfs", "../evil")).is_err());
    }

    #[test]
    fn optional_id_and_rootfs_tar_sha256_parse_and_fail_closed_on_bad_values() {
        let rf_sha = "4444444444444444444444444444444444444444444444444444444444444444";
        let with_id_and_tar = VALID_DRIVE10_TOML
            .replace("schema = 1\n", "schema = 1\nid = \"greenlight\"\n")
            .replace(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
                &format!(
                    "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nrootfs_tar = \"{rf_sha}\""
                ),
            );
        let parsed = parse_manifest(&with_id_and_tar).expect("valid id + rootfs_tar");
        assert_eq!(parsed.id.as_deref(), Some("greenlight"));
        assert_eq!(
            parsed.rootfs_tar_sha256.map(|d| d.to_hex()),
            Some(rf_sha.to_string())
        );

        // Alias `rootfs_tar_sha256` under [sha256] also parses cleanly
        let with_alias = with_id_and_tar.replace("rootfs_tar =", "rootfs_tar_sha256 =");
        let parsed_alias = parse_manifest(&with_alias).expect("alias rootfs_tar_sha256");
        assert_eq!(
            parsed_alias.rootfs_tar_sha256.map(|d| d.to_hex()),
            Some(rf_sha.to_string())
        );

        // Duplicate rootfs_tar + rootfs_tar_sha256 MUST fail closed
        let dup = with_id_and_tar.replace(
            &format!("rootfs_tar = \"{rf_sha}\""),
            &format!("rootfs_tar = \"{rf_sha}\"\nrootfs_tar_sha256 = \"{rf_sha}\""),
        );
        assert!(parse_manifest(&dup).is_err());

        // Invalid id (uppercase / spaces / leading dash) MUST fail closed
        assert!(parse_manifest(
            &with_id_and_tar.replace("id = \"greenlight\"", "id = \"Greenlight\"")
        )
        .is_err());
        assert!(
            parse_manifest(&with_id_and_tar.replace("id = \"greenlight\"", "id = \"-bad\""))
                .is_err()
        );
    }

    #[test]
    fn two_stage_stage1_bin_and_stage2_overlay_must_be_paired() {
        let s1_sha = "1111111111111111111111111111111111111111111111111111111111111111";
        let ov_sha = "2222222222222222222222222222222222222222222222222222222222222222";
        let paired = VALID_DRIVE10_TOML
            .replace(
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage1_bin = \"mzd-stage1.bin\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"",
            )
            .replace(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
                &format!(
                    "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage1_bin = \"{s1_sha}\"\nstage2_overlay = \"{ov_sha}\""
                ),
            );
        let parsed = parse_manifest(&paired).expect("paired two-stage manifest parses");
        assert_eq!(
            parsed.stage1_bin.as_deref(),
            Some(std::path::Path::new("mzd-stage1.bin"))
        );
        assert_eq!(
            parsed.stage2_overlay.as_deref(),
            Some(std::path::Path::new("stage2-overlay.cpio.gz"))
        );

        let only_stage1 = VALID_DRIVE10_TOML
            .replace(
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage1_bin = \"mzd-stage1.bin\"",
            )
            .replace(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
                &format!(
                    "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage1_bin = \"{s1_sha}\""
                ),
            );
        let err1 = parse_manifest(&only_stage1).expect_err("stage1_bin without stage2_overlay");
        assert!(err1.0.contains("stage1_bin"), "{}", err1.0);

        let only_overlay = VALID_DRIVE10_TOML
            .replace(
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"",
                "dtb = \"boot/imx6q-mazda-cmu.dtb\"\nstage2_overlay = \"stage2-overlay.cpio.gz\"",
            )
            .replace(
                "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"",
                &format!(
                    "dtb = \"fa8c090a5c08e35099743c0bc9f0875567c30b46bc0eb5897040d52ba0d7635a\"\nstage2_overlay = \"{ov_sha}\""
                ),
            );
        let err2 = parse_manifest(&only_overlay).expect_err("stage2_overlay without stage1_bin");
        assert!(err2.0.contains("stage2_overlay"), "{}", err2.0);
    }
}
