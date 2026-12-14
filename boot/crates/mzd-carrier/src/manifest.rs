// SPDX-License-Identifier: GPL-3.0-or-later
//! Strict schema v1 parser, validator, and serializer for `/cmu-boot.toml`.
//!
//! Implements the Generic CMU SD-Card Chainload Boot Specification (`docs/boot-spec.md`):
//! - Requires `schema = 1`, `name`, `board`, relative payload paths (`kexec_module`, `kernel`,
//!   `dtb`, plus optional `initramfs` for backward compatibility), and matching `[sha256]` digests.
//! - Rejects path traversal (`..`), `.`, absolute paths, backslashes, drive
//!   prefixes, control chars, duplicate keys/tables, and unknown keys/tables.

use crate::sha256::{Digest, DigestParseError, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Supported `cmu-boot.toml` schema version.
pub const MANIFEST_SCHEMA_V1: u32 = 1;

/// Default descriptor filename at the root of the FAT32 `CMUBOOT` partition.
pub const DEFAULT_MANIFEST_FILENAME: &str = "cmu-boot.toml";

/// Default anti-bootloop attempt budget if `[safety]` or `max_unsettled_boots` is omitted.
pub const DEFAULT_MAX_UNSETTLED_BOOTS: u32 = 2;

/// Upper bound on `max_unsettled_boots` to prevent accidentally disabling bootloop protection.
pub const MAX_UNSETTLED_BOOTS_LIMIT: u32 = 64;

/// Maximum accepted `cmu-boot.toml` file size (64 KiB).
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Chainload & optional standalone bootloader payload slots defined by schema v1.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum PayloadKind {
    KexecModule,
    Kernel,
    Dtb,
    Initramfs,
    MzdBootInitramfs,
    Stage1Bin,
    Stage2Overlay,
    SlotInitramfs,
}

impl PayloadKind {
    pub const ALL: [Self; 4] = [Self::KexecModule, Self::Kernel, Self::Dtb, Self::Initramfs];

    pub fn as_key(self) -> &'static str {
        match self {
            Self::KexecModule => "kexec_module",
            Self::Kernel => "kernel",
            Self::Dtb => "dtb",
            Self::Initramfs => "initramfs",
            Self::MzdBootInitramfs => "mzd_boot_initramfs",
            Self::Stage1Bin => "stage1_bin",
            Self::Stage2Overlay => "stage2_overlay",
            Self::SlotInitramfs => "slot_initramfs",
        }
    }
}

impl fmt::Display for PayloadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_key())
    }
}

/// Validated relative POSIX path guaranteed to stay strictly inside the boot partition root.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafeRelPath(String);

impl SafeRelPath {
    /// Validate a relative path from `cmu-boot.toml`.
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        if raw.is_empty() {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "path must not be empty".to_string(),
            });
        }
        if raw.starts_with('/') || raw.starts_with('\\') {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "absolute paths are forbidden".to_string(),
            });
        }
        if raw.ends_with('/') || raw.ends_with('\\') {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "trailing slash is forbidden".to_string(),
            });
        }
        if raw.contains('\\') {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "backslashes are forbidden; use forward slashes".to_string(),
            });
        }
        if raw.contains(':') {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "colons / drive prefixes are forbidden".to_string(),
            });
        }
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "control characters and NUL bytes are forbidden".to_string(),
            });
        }

        let mut segment_count = 0usize;
        for seg in raw.split('/') {
            if seg.is_empty() {
                return Err(ManifestError::InvalidPath {
                    path: raw.to_string(),
                    reason: "empty path segment ('//') is forbidden".to_string(),
                });
            }
            if seg == "." || seg == ".." {
                return Err(ManifestError::InvalidPath {
                    path: raw.to_string(),
                    reason: "relative traversal segments ('.' or '..') are forbidden".to_string(),
                });
            }
            segment_count += 1;
        }
        if segment_count == 0 {
            return Err(ManifestError::InvalidPath {
                path: raw.to_string(),
                reason: "path must contain at least one component".to_string(),
            });
        }

        // Cross-check with std::path::Path components as defense in depth.
        let p = Path::new(raw);
        for comp in p.components() {
            if !matches!(comp, Component::Normal(_)) {
                return Err(ManifestError::InvalidPath {
                    path: raw.to_string(),
                    reason: "path contains non-normal component".to_string(),
                });
            }
        }

        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    pub fn join_under(&self, root: &Path) -> PathBuf {
        let mut out = root.to_path_buf();
        for seg in self.segments() {
            out.push(seg);
        }
        out
    }
}

impl fmt::Display for SafeRelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Chainload handoff mode for `kexec_module` in `cmu-boot.toml`.
///
/// Legacy monolithic `.incbin` (`embedded`) mode has been removed in Phase 1.5; all builds
/// standardize on decoupled `oc_kexec_jump.ko` + `GLK2` cached `__copy_from_user` DDR3 handoff.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum KexecMode {
    /// Decoupled ~6 KiB `oc_kexec_jump.ko` + `GLK2` cached `__copy_from_user` DDR3 handoff
    /// (`0x37ff1000` descriptor -> `0x38000000` staging), supporting payloads up to 64 MiB.
    #[default]
    Staged,
}

impl KexecMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        match s {
            "staged" => Ok(Self::Staged),
            "embedded" => Err(ManifestError::InvalidValue {
                field: "kexec_mode".to_string(),
                reason: "legacy \"embedded\" kexec_mode has been removed; use \"staged\" (oc_kexec_jump.ko)"
                    .to_string(),
            }),
            other => Err(ManifestError::InvalidValue {
                field: "kexec_mode".to_string(),
                reason: format!("unsupported kexec_mode {other:?} (expected \"staged\")"),
            }),
        }
    }
}

impl fmt::Display for KexecMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Escape hatch policy during early boot.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EscapeHatch {
    /// Holding the Commander Back button during early boot skips chainload -> stock Mazda.
    HoldBack,
    /// Escape hatch disabled.
    None,
}

impl EscapeHatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HoldBack => "hold-back",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Result<Self, ManifestError> {
        match s {
            "hold-back" => Ok(Self::HoldBack),
            "none" => Ok(Self::None),
            other => Err(ManifestError::InvalidValue {
                field: "safety.escape_hatch".to_string(),
                reason: format!(
                    "unsupported escape_hatch {other:?} (expected \"hold-back\" or \"none\")"
                ),
            }),
        }
    }
}

impl fmt::Display for EscapeHatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `[sha256]` section of `cmu-boot.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sha256Manifest {
    pub kexec_module: Digest,
    pub kernel: Digest,
    pub dtb: Digest,
    /// Optional (`None`) when initramfs is embedded directly inside `zImage`
    /// (`CONFIG_INITRAMFS_SOURCE`). Must be paired with `manifest.initramfs`.
    pub initramfs: Option<Digest>,
    /// Optional slim standalone `mzd-boot` initramfs digest for `/dev/ffx00` Path A installs.
    /// Must be paired with `manifest.mzd_boot_initramfs`.
    pub mzd_boot_initramfs: Option<Digest>,
    /// Optional `#38` Stage 1 bare-metal SPL (`mzd-stage1.bin`) SHA-256 digest.
    pub stage1_bin: Option<Digest>,
    /// Optional `#37` Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio[.gz]`) SHA-256 digest.
    pub stage2_overlay: Option<Digest>,
    /// Optional minimal slot initramfs (`slot-initramfs.cpio.zst`) SHA-256 digest.
    pub slot_initramfs: Option<Digest>,
    /// Optional precomputed `rootfs.tar` SHA-256 digest (`[sha256].rootfs_tar` or
    /// `[sha256].rootfs_tar_sha256`) used for zero-unpack OS identity matching.
    pub rootfs_tar: Option<Digest>,
}

impl Sha256Manifest {
    pub fn get(&self, kind: PayloadKind) -> Option<Digest> {
        match kind {
            PayloadKind::KexecModule => Some(self.kexec_module),
            PayloadKind::Kernel => Some(self.kernel),
            PayloadKind::Dtb => Some(self.dtb),
            PayloadKind::Initramfs => self.initramfs,
            PayloadKind::MzdBootInitramfs => self.mzd_boot_initramfs,
            PayloadKind::Stage1Bin => self.stage1_bin,
            PayloadKind::Stage2Overlay => self.stage2_overlay,
            PayloadKind::SlotInitramfs => self.slot_initramfs,
        }
    }
}

/// `[safety]` section of `cmu-boot.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyPolicy {
    pub max_unsettled_boots: u32,
    pub defer_on_reverse: bool,
    pub escape_hatch: EscapeHatch,
}

impl Default for SafetyPolicy {
    fn default() -> Self {
        Self {
            max_unsettled_boots: DEFAULT_MAX_UNSETTLED_BOOTS,
            defer_on_reverse: true,
            escape_hatch: EscapeHatch::HoldBack,
        }
    }
}

/// Parsed and strictly validated `cmu-boot.toml` (schema v1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootManifest {
    pub schema: u32,
    /// Optional stable slug identifier (`[a-z0-9][a-z0-9_-]{0,47}`, e.g. `"greenlight"`).
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub mzd_boot_version: Option<String>,
    pub board: String,
    pub kexec_mode: KexecMode,
    pub kexec_module: SafeRelPath,
    pub kernel: SafeRelPath,
    pub dtb: SafeRelPath,
    /// Optional legacy standalone initramfs path (omitted when initramfs is embedded inside
    /// the single-pass `zImage` to fit CMUBOOT FAT32).
    pub initramfs: Option<SafeRelPath>,
    /// Optional slim standalone `mzd-boot` initramfs path (`zImage + dtb + mzd_boot_initramfs <= 17.808 MiB`)
    /// used by Path A `/dev/ffx00` installation when `initramfs` is a larger Live-USB `Try` payload.
    pub mzd_boot_initramfs: Option<SafeRelPath>,
    /// Optional `#38` Stage 1 bare-metal SPL (`mzd-stage1.bin`) path.
    pub stage1_bin: Option<SafeRelPath>,
    /// Optional `#37` Stock-`3.0.35` Stage 2 overlay (`stage2-overlay.cpio[.gz]`) path.
    pub stage2_overlay: Option<SafeRelPath>,
    /// Optional minimal slot initramfs (`slot-initramfs.cpio.zst`) path.
    pub slot_initramfs: Option<SafeRelPath>,
    pub cmdline: Option<String>,
    pub sha256: Sha256Manifest,
    pub safety: SafetyPolicy,
}

impl BootManifest {
    /// Load and validate a `cmu-boot.toml` file from disk (size-capped to 64 KiB).
    pub fn from_file(path: &Path) -> Result<Self, ManifestError> {
        use std::os::unix::fs::OpenOptionsExt;

        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    ManifestError::InvalidValue {
                        field: "manifest".to_string(),
                        reason: format!(
                            "{} is a symlink (rejected via O_NOFOLLOW)",
                            path.display()
                        ),
                    }
                } else {
                    ManifestError::Io {
                        path: path.to_path_buf(),
                        source: e.to_string(),
                    }
                }
            })?;
        let meta = f.metadata().map_err(|e| ManifestError::Io {
            path: path.to_path_buf(),
            source: e.to_string(),
        })?;
        if !meta.file_type().is_file() {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!("{} must be a regular file", path.display()),
            });
        }
        if meta.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!(
                    "manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes (got {})",
                    meta.len()
                ),
            });
        }
        let mut buf = Vec::new();
        f.take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| ManifestError::Io {
                path: path.to_path_buf(),
                source: e.to_string(),
            })?;
        if buf.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::InvalidValue {
                field: "manifest".to_string(),
                reason: format!("manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes"),
            });
        }
        let text = String::from_utf8(buf).map_err(|e| ManifestError::Syntax {
            line: 1,
            reason: format!("manifest is not valid UTF-8: {e}"),
        })?;
        Self::parse(&text)
    }

    /// Parse and strictly validate a `cmu-boot.toml` document.
    pub fn parse(input: &str) -> Result<Self, ManifestError> {
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        let mut section = Section::Root;
        let mut seen_tables = BTreeSet::new();
        let mut seen_keys = BTreeSet::new();

        let mut schema: Option<u32> = None;
        let mut id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut version: Option<String> = None;
        let mut mzd_boot_version: Option<String> = None;
        let mut board: Option<String> = None;
        let mut kexec_mode = KexecMode::Staged;
        let mut kexec_module: Option<SafeRelPath> = None;
        let mut kernel: Option<SafeRelPath> = None;
        let mut dtb: Option<SafeRelPath> = None;
        let mut initramfs: Option<SafeRelPath> = None;
        let mut mzd_boot_initramfs: Option<SafeRelPath> = None;
        let mut stage1_bin: Option<SafeRelPath> = None;
        let mut stage2_overlay: Option<SafeRelPath> = None;
        let mut slot_initramfs: Option<SafeRelPath> = None;
        let mut cmdline: Option<String> = None;

        let mut sha_kexec: Option<Digest> = None;
        let mut sha_kernel: Option<Digest> = None;
        let mut sha_dtb: Option<Digest> = None;
        let mut sha_initramfs: Option<Digest> = None;
        let mut sha_mzd_boot_initramfs: Option<Digest> = None;
        let mut sha_stage1_bin: Option<Digest> = None;
        let mut sha_stage2_overlay: Option<Digest> = None;
        let mut sha_slot_initramfs: Option<Digest> = None;
        let mut sha_rootfs_tar: Option<Digest> = None;

        let mut safety = SafetyPolicy::default();

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_comment(raw_line, line_no)?.trim();
            if line.is_empty() {
                continue;
            }

            if line.starts_with('[') {
                if !line.ends_with(']') {
                    return Err(ManifestError::Syntax {
                        line: line_no,
                        reason: "unterminated table header".to_string(),
                    });
                }
                let table_name = line[1..line.len() - 1].trim();
                let next_section = match table_name {
                    "sha256" => Section::Sha256,
                    "safety" => Section::Safety,
                    other => {
                        return Err(ManifestError::UnknownTable {
                            line: line_no,
                            table: other.to_string(),
                        });
                    }
                };
                if !seen_tables.insert(table_name.to_string()) {
                    return Err(ManifestError::DuplicateTable {
                        line: line_no,
                        table: table_name.to_string(),
                    });
                }
                section = next_section;
                continue;
            }

            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: "expected `key = value` assignment".to_string(),
                });
            };
            let key = raw_key.trim();
            validate_bare_key(key, line_no)?;
            let val_str = raw_val.trim();
            if val_str.is_empty() {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("missing value for key `{key}`"),
                });
            }

            let full_key = match section {
                Section::Root => key.to_string(),
                Section::Sha256 => format!("sha256.{key}"),
                Section::Safety => format!("safety.{key}"),
            };
            if !seen_keys.insert(full_key.clone()) {
                return Err(ManifestError::DuplicateKey {
                    line: line_no,
                    key: full_key,
                });
            }

            match (section, key) {
                (Section::Root, "schema") => {
                    let v = parse_u32(val_str, line_no, "schema")?;
                    if v != MANIFEST_SCHEMA_V1 {
                        return Err(ManifestError::UnsupportedSchema {
                            got: v,
                            expected: MANIFEST_SCHEMA_V1,
                        });
                    }
                    schema = Some(v);
                }
                (Section::Root, "id") => {
                    let s = parse_string(val_str, line_no, "id")?;
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if !mzd_boot_kexec::manifest::is_valid_manifest_id(trimmed) {
                            return Err(ManifestError::InvalidValue {
                                field: "id".to_string(),
                                reason: "id must match [a-z0-9][a-z0-9_-]{0,47}".to_string(),
                            });
                        }
                        id = Some(trimmed.to_string());
                    }
                }
                (Section::Root, "name") => {
                    let s = parse_string(val_str, line_no, "name")?;
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        validate_non_empty_single_line(trimmed, "name")?;
                        name = Some(trimmed.to_string());
                    }
                }
                (Section::Root, "version") => {
                    let s = parse_string(val_str, line_no, "version")?;
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if !trimmed.is_ascii()
                            || trimmed.len() > 24
                            || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
                        {
                            return Err(ManifestError::InvalidValue {
                                field: "version".to_string(),
                                reason: "version must be printable ASCII <= 24 bytes".to_string(),
                            });
                        }
                        version = Some(trimmed.to_string());
                    }
                }
                (Section::Root, "mzd_boot_version") => {
                    let s = parse_string(val_str, line_no, "mzd_boot_version")?;
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if !trimmed.is_ascii()
                            || trimmed.len() > 24
                            || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
                        {
                            return Err(ManifestError::InvalidValue {
                                field: "mzd_boot_version".to_string(),
                                reason: "mzd_boot_version must be printable ASCII <= 24 bytes"
                                    .to_string(),
                            });
                        }
                        mzd_boot_version = Some(trimmed.to_string());
                    }
                }
                (Section::Root, "board") => {
                    let s = parse_string(val_str, line_no, "board")?;
                    validate_non_empty_single_line(&s, "board")?;
                    board = Some(s);
                }
                (Section::Root, "kexec_mode") => {
                    let s = parse_string(val_str, line_no, "kexec_mode")?;
                    kexec_mode = KexecMode::parse(&s)?;
                }
                (Section::Root, "kexec_module") => {
                    let s = parse_string(val_str, line_no, "kexec_module")?;
                    kexec_module = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "kernel") => {
                    let s = parse_string(val_str, line_no, "kernel")?;
                    kernel = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "dtb") => {
                    let s = parse_string(val_str, line_no, "dtb")?;
                    dtb = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "initramfs") => {
                    let s = parse_string(val_str, line_no, "initramfs")?;
                    initramfs = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "mzd_boot_initramfs") => {
                    let s = parse_string(val_str, line_no, "mzd_boot_initramfs")?;
                    mzd_boot_initramfs = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "stage1_bin") => {
                    let s = parse_string(val_str, line_no, "stage1_bin")?;
                    stage1_bin = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "stage2_overlay") => {
                    let s = parse_string(val_str, line_no, "stage2_overlay")?;
                    stage2_overlay = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "slot_initramfs") => {
                    let s = parse_string(val_str, line_no, "slot_initramfs")?;
                    slot_initramfs = Some(SafeRelPath::parse(&s)?);
                }
                (Section::Root, "cmdline") => {
                    let s = parse_string(val_str, line_no, "cmdline")?;
                    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        return Err(ManifestError::InvalidValue {
                            field: "cmdline".to_string(),
                            reason: "cmdline must not contain NUL or ASCII control characters"
                                .to_string(),
                        });
                    }
                    cmdline = Some(s);
                }
                (Section::Sha256, "kexec_module") => {
                    sha_kexec = Some(parse_digest_field(val_str, line_no, "sha256.kexec_module")?);
                }
                (Section::Sha256, "kernel") => {
                    sha_kernel = Some(parse_digest_field(val_str, line_no, "sha256.kernel")?);
                }
                (Section::Sha256, "dtb") => {
                    sha_dtb = Some(parse_digest_field(val_str, line_no, "sha256.dtb")?);
                }
                (Section::Sha256, "initramfs") => {
                    sha_initramfs = Some(parse_digest_field(val_str, line_no, "sha256.initramfs")?);
                }
                (Section::Sha256, "mzd_boot_initramfs") => {
                    sha_mzd_boot_initramfs = Some(parse_digest_field(
                        val_str,
                        line_no,
                        "sha256.mzd_boot_initramfs",
                    )?);
                }
                (Section::Sha256, "stage1_bin") => {
                    sha_stage1_bin =
                        Some(parse_digest_field(val_str, line_no, "sha256.stage1_bin")?);
                }
                (Section::Sha256, "stage2_overlay") => {
                    sha_stage2_overlay = Some(parse_digest_field(
                        val_str,
                        line_no,
                        "sha256.stage2_overlay",
                    )?);
                }
                (Section::Sha256, "slot_initramfs") => {
                    sha_slot_initramfs = Some(parse_digest_field(
                        val_str,
                        line_no,
                        "sha256.slot_initramfs",
                    )?);
                }
                (Section::Sha256, "rootfs_tar" | "rootfs_tar_sha256") => {
                    if sha_rootfs_tar.is_some() {
                        return Err(ManifestError::DuplicateKey {
                            line: line_no,
                            key: full_key,
                        });
                    }
                    sha_rootfs_tar = Some(parse_digest_field(val_str, line_no, &full_key)?);
                }
                (Section::Safety, "max_unsettled_boots") => {
                    let v = parse_u32(val_str, line_no, "safety.max_unsettled_boots")?;
                    if v == 0 || v > MAX_UNSETTLED_BOOTS_LIMIT {
                        return Err(ManifestError::InvalidValue {
                            field: "safety.max_unsettled_boots".to_string(),
                            reason: format!(
                                "must be between 1 and {MAX_UNSETTLED_BOOTS_LIMIT} (got {v})"
                            ),
                        });
                    }
                    safety.max_unsettled_boots = v;
                }
                (Section::Safety, "defer_on_reverse") => {
                    safety.defer_on_reverse =
                        parse_bool(val_str, line_no, "safety.defer_on_reverse")?;
                }
                (Section::Safety, "escape_hatch") => {
                    let s = parse_string(val_str, line_no, "safety.escape_hatch")?;
                    safety.escape_hatch = EscapeHatch::parse(&s)?;
                }
                _ => {
                    return Err(ManifestError::UnknownKey {
                        line: line_no,
                        key: full_key,
                    });
                }
            }
        }

        let schema = schema.ok_or(ManifestError::MissingField("schema"))?;
        let name = name.unwrap_or_else(|| "<unnamed>".to_string());
        let board = board.ok_or(ManifestError::MissingField("board"))?;
        let kexec_module = kexec_module.ok_or(ManifestError::MissingField("kexec_module"))?;
        let kernel = kernel.ok_or(ManifestError::MissingField("kernel"))?;
        let dtb = dtb.ok_or(ManifestError::MissingField("dtb"))?;

        // Strict fail-closed `initramfs` <-> `sha256.initramfs` pairing:
        // either BOTH are omitted (standard 3-payload staged manifest where initramfs is embedded
        // inside single-pass LZ4 `zImage`) OR BOTH are present (legacy 4-payload manifest).
        let (initramfs, sha_initramfs) = match (initramfs, sha_initramfs) {
            (Some(_), None) => return Err(ManifestError::MissingField("sha256.initramfs")),
            (None, Some(_)) => return Err(ManifestError::MissingField("initramfs")),
            (path, digest) => (path, digest),
        };
        let (mzd_boot_initramfs, sha_mzd_boot_initramfs) =
            match (mzd_boot_initramfs, sha_mzd_boot_initramfs) {
                (Some(_), None) => {
                    return Err(ManifestError::MissingField("sha256.mzd_boot_initramfs"));
                }
                (None, Some(_)) => return Err(ManifestError::MissingField("mzd_boot_initramfs")),
                (path, digest) => (path, digest),
            };
        let (stage1_bin, sha_stage1_bin) = match (stage1_bin, sha_stage1_bin) {
            (Some(_), None) => return Err(ManifestError::MissingField("sha256.stage1_bin")),
            (None, Some(_)) => return Err(ManifestError::MissingField("stage1_bin")),
            (path, digest) => (path, digest),
        };
        let (stage2_overlay, sha_stage2_overlay) = match (stage2_overlay, sha_stage2_overlay) {
            (Some(_), None) => return Err(ManifestError::MissingField("sha256.stage2_overlay")),
            (None, Some(_)) => return Err(ManifestError::MissingField("stage2_overlay")),
            (path, digest) => (path, digest),
        };
        if stage1_bin.is_some() != stage2_overlay.is_some() {
            return Err(ManifestError::InvalidValue {
                field: if stage1_bin.is_none() {
                    "stage1_bin".to_string()
                } else {
                    "stage2_overlay".to_string()
                },
                reason: "stage1_bin and stage2_overlay must either both be set or both omitted"
                    .to_string(),
            });
        }
        let (slot_initramfs, sha_slot_initramfs) = match (slot_initramfs, sha_slot_initramfs) {
            (Some(_), None) => return Err(ManifestError::MissingField("sha256.slot_initramfs")),
            (None, Some(_)) => return Err(ManifestError::MissingField("slot_initramfs")),
            (path, digest) => (path, digest),
        };

        let sha256 = Sha256Manifest {
            kexec_module: sha_kexec.ok_or(ManifestError::MissingField("sha256.kexec_module"))?,
            kernel: sha_kernel.ok_or(ManifestError::MissingField("sha256.kernel"))?,
            dtb: sha_dtb.ok_or(ManifestError::MissingField("sha256.dtb"))?,
            initramfs: sha_initramfs,
            mzd_boot_initramfs: sha_mzd_boot_initramfs,
            stage1_bin: sha_stage1_bin,
            stage2_overlay: sha_stage2_overlay,
            slot_initramfs: sha_slot_initramfs,
            rootfs_tar: sha_rootfs_tar,
        };

        Ok(Self {
            schema,
            id,
            name,
            version,
            mzd_boot_version,
            board,
            kexec_mode,
            kexec_module,
            kernel,
            dtb,
            initramfs,
            mzd_boot_initramfs,
            stage1_bin,
            stage2_overlay,
            slot_initramfs,
            cmdline,
            sha256,
            safety,
        })
    }

    /// Return all declared payloads in canonical verification order.
    pub fn payloads(&self) -> Vec<(PayloadKind, &SafeRelPath, Digest)> {
        let mut out = Vec::with_capacity(8);
        out.push((
            PayloadKind::KexecModule,
            &self.kexec_module,
            self.sha256.kexec_module,
        ));
        out.push((PayloadKind::Kernel, &self.kernel, self.sha256.kernel));
        out.push((PayloadKind::Dtb, &self.dtb, self.sha256.dtb));
        if let (Some(rel), Some(digest)) = (&self.initramfs, self.sha256.initramfs) {
            out.push((PayloadKind::Initramfs, rel, digest));
        }
        if let (Some(rel), Some(digest)) =
            (&self.mzd_boot_initramfs, self.sha256.mzd_boot_initramfs)
        {
            out.push((PayloadKind::MzdBootInitramfs, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.stage1_bin, self.sha256.stage1_bin) {
            out.push((PayloadKind::Stage1Bin, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.stage2_overlay, self.sha256.stage2_overlay) {
            out.push((PayloadKind::Stage2Overlay, rel, digest));
        }
        if let (Some(rel), Some(digest)) = (&self.slot_initramfs, self.sha256.slot_initramfs) {
            out.push((PayloadKind::SlotInitramfs, rel, digest));
        }
        out
    }

    /// Compute a canonical fingerprint of this boot image (board, paths, cmdline, and 4 digests).
    ///
    /// Used by the anti-bootloop state machine so flashing a newly packed image onto the SD card
    /// cleanly resets an exhausted attempt budget from a prior broken build.
    pub fn fingerprint(&self) -> Digest {
        let mut h = Sha256::new();
        h.update(b"mzd-carrier-v1\0");
        h.update(&self.schema.to_be_bytes());
        hash_len_prefixed(&mut h, self.board.as_bytes());
        for (kind, rel, digest) in self.payloads() {
            hash_len_prefixed(&mut h, kind.as_key().as_bytes());
            hash_len_prefixed(&mut h, rel.as_str().as_bytes());
            h.update(digest.as_bytes());
        }
        if let Some(ref cmd) = self.cmdline {
            h.update(&[1]);
            hash_len_prefixed(&mut h, cmd.as_bytes());
        } else {
            h.update(&[0]);
        }
        hash_len_prefixed(&mut h, self.kexec_mode.as_str().as_bytes());
        h.finalize()
    }

    /// Serialize into canonical, human-readable `cmu-boot.toml` (schema v1).
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str("# mzd-boot SD-Card Chainload Descriptor (schema v1)\n");
        out.push_str(&format!("schema = {}\n", self.schema));
        if let Some(ref id) = self.id {
            out.push_str(&format!("id = {}\n", toml_quote(id)));
        }
        out.push_str(&format!("name = {}\n", toml_quote(&self.name)));
        if let Some(ref version) = self.version {
            out.push_str(&format!("version = {}\n", toml_quote(version)));
        }
        if let Some(ref mb_ver) = self.mzd_boot_version {
            out.push_str(&format!("mzd_boot_version = {}\n", toml_quote(mb_ver)));
        }
        out.push_str(&format!("board = {}\n", toml_quote(&self.board)));
        out.push_str(&format!(
            "kexec_mode = {}\n",
            toml_quote(self.kexec_mode.as_str())
        ));
        out.push('\n');
        out.push_str("# Files relative to the boot partition root\n");
        out.push_str(&format!(
            "kexec_module = {}\n",
            toml_quote(self.kexec_module.as_str())
        ));
        out.push_str(&format!("kernel = {}\n", toml_quote(self.kernel.as_str())));
        out.push_str(&format!("dtb = {}\n", toml_quote(self.dtb.as_str())));
        if let Some(ref initramfs) = self.initramfs {
            out.push_str(&format!("initramfs = {}\n", toml_quote(initramfs.as_str())));
        }
        if let Some(ref mb_initramfs) = self.mzd_boot_initramfs {
            out.push_str(&format!(
                "mzd_boot_initramfs = {}\n",
                toml_quote(mb_initramfs.as_str())
            ));
        }
        if let Some(ref s1) = self.stage1_bin {
            out.push_str(&format!("stage1_bin = {}\n", toml_quote(s1.as_str())));
        }
        if let Some(ref s2) = self.stage2_overlay {
            out.push_str(&format!("stage2_overlay = {}\n", toml_quote(s2.as_str())));
        }
        if let Some(ref si) = self.slot_initramfs {
            out.push_str(&format!("slot_initramfs = {}\n", toml_quote(si.as_str())));
        }
        if let Some(ref cmd) = self.cmdline {
            out.push('\n');
            out.push_str("# Optional kernel cmdline override\n");
            out.push_str(&format!("cmdline = {}\n", toml_quote(cmd)));
        }
        out.push('\n');
        out.push_str("# Integrity (required — chainloader refuses to boot on SHA-256 mismatch)\n");
        out.push_str("[sha256]\n");
        out.push_str(&format!(
            "kexec_module = {}\n",
            toml_quote(&self.sha256.kexec_module.to_hex())
        ));
        out.push_str(&format!(
            "kernel = {}\n",
            toml_quote(&self.sha256.kernel.to_hex())
        ));
        out.push_str(&format!(
            "dtb = {}\n",
            toml_quote(&self.sha256.dtb.to_hex())
        ));
        if let Some(ref sha_initramfs) = self.sha256.initramfs {
            out.push_str(&format!(
                "initramfs = {}\n",
                toml_quote(&sha_initramfs.to_hex())
            ));
        }
        if let Some(ref sha_mb_initramfs) = self.sha256.mzd_boot_initramfs {
            out.push_str(&format!(
                "mzd_boot_initramfs = {}\n",
                toml_quote(&sha_mb_initramfs.to_hex())
            ));
        }
        if let Some(ref sha_s1) = self.sha256.stage1_bin {
            out.push_str(&format!("stage1_bin = {}\n", toml_quote(&sha_s1.to_hex())));
        }
        if let Some(ref sha_s2) = self.sha256.stage2_overlay {
            out.push_str(&format!(
                "stage2_overlay = {}\n",
                toml_quote(&sha_s2.to_hex())
            ));
        }
        if let Some(ref sha_si) = self.sha256.slot_initramfs {
            out.push_str(&format!(
                "slot_initramfs = {}\n",
                toml_quote(&sha_si.to_hex())
            ));
        }
        if let Some(ref sha_rootfs_tar) = self.sha256.rootfs_tar {
            out.push_str(&format!(
                "rootfs_tar = {}\n",
                toml_quote(&sha_rootfs_tar.to_hex())
            ));
        }
        out.push('\n');
        out.push_str("# Safety policy\n");
        out.push_str("[safety]\n");
        out.push_str(&format!(
            "max_unsettled_boots = {}\n",
            self.safety.max_unsettled_boots
        ));
        out.push_str(&format!(
            "defer_on_reverse = {}\n",
            self.safety.defer_on_reverse
        ));
        out.push_str(&format!(
            "escape_hatch = {}\n",
            toml_quote(self.safety.escape_hatch.as_str())
        ));
        out
    }
}

/// Errors produced while loading, parsing, or validating `cmu-boot.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Io {
        path: PathBuf,
        source: String,
    },
    Syntax {
        line: usize,
        reason: String,
    },
    UnknownTable {
        line: usize,
        table: String,
    },
    DuplicateTable {
        line: usize,
        table: String,
    },
    UnknownKey {
        line: usize,
        key: String,
    },
    DuplicateKey {
        line: usize,
        key: String,
    },
    MissingField(&'static str),
    UnsupportedSchema {
        got: u32,
        expected: u32,
    },
    InvalidPath {
        path: String,
        reason: String,
    },
    InvalidDigest {
        field: String,
        source: DigestParseError,
    },
    InvalidValue {
        field: String,
        reason: String,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "failed to read manifest {}: {source}", path.display())
            }
            Self::Syntax { line, reason } => {
                write!(f, "TOML syntax error on line {line}: {reason}")
            }
            Self::UnknownTable { line, table } => {
                write!(f, "unknown TOML table [{table}] on line {line}")
            }
            Self::DuplicateTable { line, table } => {
                write!(f, "duplicate TOML table [{table}] on line {line}")
            }
            Self::UnknownKey { line, key } => {
                write!(f, "unknown TOML key `{key}` on line {line}")
            }
            Self::DuplicateKey { line, key } => {
                write!(f, "duplicate TOML key `{key}` on line {line}")
            }
            Self::MissingField(field) => write!(f, "missing required manifest field `{field}`"),
            Self::UnsupportedSchema { got, expected } => {
                write!(f, "unsupported manifest schema {got} (expected {expected})")
            }
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid payload path {path:?}: {reason}")
            }
            Self::InvalidDigest { field, source } => {
                write!(f, "invalid SHA-256 digest in `{field}`: {source}")
            }
            Self::InvalidValue { field, reason } => {
                write!(f, "invalid value for `{field}`: {reason}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Section {
    Root,
    Sha256,
    Safety,
}

fn hash_len_prefixed(h: &mut Sha256, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_be_bytes());
    h.update(bytes);
}

fn validate_bare_key(key: &str, line: usize) -> Result<(), ManifestError> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ManifestError::Syntax {
            line,
            reason: format!("invalid bare key {key:?}"),
        });
    }
    Ok(())
}

fn validate_non_empty_single_line(s: &str, field: &str) -> Result<(), ManifestError> {
    if s.trim().is_empty() {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not be empty".to_string(),
        });
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: "must not contain control characters".to_string(),
        });
    }
    Ok(())
}

/// Strip `#` comment outside single/double-quoted TOML strings.
fn strip_comment(line: &str, line_no: usize) -> Result<&str, ManifestError> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return Ok(&line[..i]),
                _ => {}
            }
        }
    }

    if in_double || in_single {
        return Err(ManifestError::Syntax {
            line: line_no,
            reason: "unterminated string literal".to_string(),
        });
    }
    Ok(line)
}

fn parse_string(val: &str, line_no: usize, field: &str) -> Result<String, ManifestError> {
    if val.starts_with('"') {
        if val.len() < 2 || !val.ends_with('"') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unterminated basic string for `{field}`"),
            });
        }
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let Some(esc) = chars.next() else {
                    return Err(ManifestError::Syntax {
                        line: line_no,
                        reason: format!("trailing backslash in `{field}`"),
                    });
                };
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let code = take_hex_unicode(&mut chars, 4, line_no, field)?;
                        out.push(code);
                    }
                    'U' => {
                        let code = take_hex_unicode(&mut chars, 8, line_no, field)?;
                        out.push(code);
                    }
                    other => {
                        return Err(ManifestError::Syntax {
                            line: line_no,
                            reason: format!("invalid escape `\\{other}` in `{field}`"),
                        });
                    }
                }
            } else if c == '"' {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("unexpected trailing characters after string in `{field}`"),
                });
            } else if (c as u32) < 0x20 && c != '\t' {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("unescaped control character in `{field}`"),
                });
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if val.starts_with('\'') {
        if val.len() < 2 || !val.ends_with('\'') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unterminated literal string for `{field}`"),
            });
        }
        let inner = &val[1..val.len() - 1];
        if inner.contains('\'') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unexpected trailing characters after literal string in `{field}`"),
            });
        }
        if inner.chars().any(|c| (c as u32) < 0x20 && c != '\t') {
            return Err(ManifestError::Syntax {
                line: line_no,
                reason: format!("unescaped control character in literal string `{field}`"),
            });
        }
        Ok(inner.to_string())
    } else {
        Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("expected quoted string on line {line_no}"),
        })
    }
}

fn take_hex_unicode(
    chars: &mut std::str::Chars<'_>,
    digits: usize,
    line_no: usize,
    field: &str,
) -> Result<char, ManifestError> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        match chars.next() {
            Some(c) if c.is_ascii_hexdigit() => hex.push(c),
            _ => {
                return Err(ManifestError::Syntax {
                    line: line_no,
                    reason: format!("invalid unicode escape in `{field}`"),
                });
            }
        }
    }
    let cp = u32::from_str_radix(&hex, 16).map_err(|_| ManifestError::Syntax {
        line: line_no,
        reason: format!("invalid unicode scalar in `{field}`"),
    })?;
    char::from_u32(cp).ok_or_else(|| ManifestError::Syntax {
        line: line_no,
        reason: format!("invalid unicode scalar U+{cp:04X} in `{field}`"),
    })
}

fn parse_digest_field(val: &str, line_no: usize, field: &str) -> Result<Digest, ManifestError> {
    let s = parse_string(val, line_no, field)?;
    Digest::from_hex(&s).map_err(|source| ManifestError::InvalidDigest {
        field: field.to_string(),
        source,
    })
}

fn parse_u32(val: &str, line_no: usize, field: &str) -> Result<u32, ManifestError> {
    if val.is_empty()
        || val.starts_with('_')
        || val.ends_with('_')
        || val.contains("__")
        || (val.starts_with('0') && val.len() > 1)
    {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("invalid unsigned integer {val:?} on line {line_no}"),
        });
    }
    let clean: String = val.chars().filter(|&c| c != '_').collect();
    if !clean.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("invalid unsigned integer {val:?} on line {line_no}"),
        });
    }
    clean
        .parse::<u32>()
        .map_err(|_| ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("integer overflow in {val:?} on line {line_no}"),
        })
}

fn parse_bool(val: &str, line_no: usize, field: &str) -> Result<bool, ManifestError> {
    match val {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ManifestError::InvalidValue {
            field: field.to_string(),
            reason: format!("expected boolean `true` or `false` on line {line_no}, got {val:?}"),
        }),
    }
}

fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{007f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
