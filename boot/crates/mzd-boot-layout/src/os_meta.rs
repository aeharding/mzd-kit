// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable single-slot OS metadata (`p4:/mzd-boot/os/meta.toml`) and shared `DefaultOs`
//! power-on policy enum for Two-Stage `mzd-boot` (`MZB1 v2`).
//!
//! Layout on `mmcblk0p4` (`ext4`, writable custom OS sandbox):
//! ```text
//! /mzd-boot/
//! ├── os/
//! │   ├── boot/                # zImage, board.dtb, initramfs.cpio.{zst,gz}, optional cmdline
//! │   ├── rootfs/              # Installed OS rootfs (mounted RO + switch_root by slot-init)
//! │   └── meta.toml            # Immutable OS identity (schema, id, name, version, rootfs_tar_sha256)
//! └── persist/                 # Persistent OS data (bluetooth, carplay, mzd, shaders, init)
//! ```
//!
//! All mutable boot-control state (3-strike trial counter, `default_os`, `next_action`, and
//! `last_stage1_rc`) lives exclusively in the atomic dual-sector `MZB1 v2` control block on
//! `/dev/mmcblk0boot1` sectors `1` and `5` (`crate::mzb1`).

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Supported `meta.toml` schema version.
pub const OS_META_SCHEMA: u32 = 1;
/// Maximum bounded size of `meta.toml` (`16 KiB`).
pub const MAX_OS_META_BYTES: u64 = 16 * 1024;
/// Canonical relative path of the installed OS directory inside mounted `mmcblk0p4`.
pub const OS_DIR_REL_PATH: &str = "mzd-boot/os";
/// Staging directory used during power-cut-safe single-slot atomic update (`os.next -> os`).
pub const OS_NEXT_DIR_REL_PATH: &str = "mzd-boot/os.next";
/// Temporary backup directory held across the 2-rename atomic swap (`os -> os.prev`).
pub const OS_PREV_DIR_REL_PATH: &str = "mzd-boot/os.prev";
/// Canonical relative path of the installed OS boot payload directory inside `mmcblk0p4`.
pub const OS_BOOT_DIR_REL_PATH: &str = "mzd-boot/os/boot";
/// Canonical relative path of the installed OS rootfs directory inside `mmcblk0p4`.
pub const OS_ROOTFS_DIR_REL_PATH: &str = "mzd-boot/os/rootfs";
/// Canonical relative path of `meta.toml` inside mounted `mmcblk0p4`.
pub const OS_META_REL_PATH: &str = "mzd-boot/os/meta.toml";
/// Canonical relative path of backed-up 512 B factory MBR inside mounted `mmcblk0p3`.
pub const FACTORY_MBR_REL_PATH: &str = "mzd-boot/factory/mbr-factory.bin";
/// Canonical relative path of backed-up 512 B factory `/dev/ffx00` Sector 0 inside mounted `mmcblk0p3`.
pub const FACTORY_SECTOR0_REL_PATH: &str = "mzd-boot/factory/ffx00-sector0.bin";
/// Default fallback display label when an OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Maximum permitted `id` length (`[a-z0-9][a-z0-9_-]{0,47}`).
pub const MAX_OS_ID_BYTES: usize = 48;

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00b6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOs {
    /// Boot the installed custom OS on `mmcblk0p4:/mzd-boot/os/` automatically.
    Custom,
    /// Boot preserved factory Mazda Connect automatically from `mmcblk0p3:/mzd-boot/factory/`.
    Stock,
}

impl DefaultOs {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "custom" => Some(Self::Custom),
            "stock" => Some(Self::Stock),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Stock => "stock",
        }
    }
}

/// Validate an optional stable machine OS identifier (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn is_valid_os_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_OS_ID_BYTES {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Errors returned while parsing, validating, loading, or saving `meta.toml` or `journal.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsMetaError {
    Io(String),
    SymlinkRejected(String),
    TooLarge { actual: u64, max: u64 },
    Parse { line: usize, detail: String },
    InvalidSchema(u32),
    InvalidField { field: &'static str, detail: String },
}

impl fmt::Display for OsMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::SymlinkRejected(p) => write!(f, "symlink rejected: {p}"),
            Self::TooLarge { actual, max } => {
                write!(f, "file too large ({actual} bytes > {max} bytes)")
            }
            Self::Parse { line, detail } => write!(f, "TOML parse error at line {line}: {detail}"),
            Self::InvalidSchema(v) => write!(f, "unsupported schema version {v}"),
            Self::InvalidField { field, detail } => write!(f, "invalid `{field}`: {detail}"),
        }
    }
}

impl std::error::Error for OsMetaError {}

/// Immutable identity metadata for the single installed OS at `p4:/mzd-boot/os/meta.toml`.
///
/// Serialized strictly as flat top-level `key = "value"` lines (no TOML sections) so
/// `bsp/mazda-gen1/init/slot-init` can parse it in pure POSIX shell with zero forks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsMeta {
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub rootfs_tar_sha256: Option<String>,
    pub mzd_boot_version: Option<String>,
}

impl Default for OsMeta {
    fn default() -> Self {
        Self {
            id: None,
            name: DEFAULT_UNNAMED_OS.to_string(),
            version: None,
            rootfs_tar_sha256: None,
            mzd_boot_version: None,
        }
    }
}

impl OsMeta {
    /// Formatted display label (`"<name> <version>"` or `"<name>"`), avoiding duplicate versions.
    pub fn display_label(&self) -> String {
        let name = self.name.trim();
        let name = if name.is_empty() {
            DEFAULT_UNNAMED_OS
        } else {
            name
        };
        match self
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(ver) if !name.contains(ver) => format!("{name} {ver}"),
            _ => name.to_string(),
        }
    }

    /// Strictly validate every field before writing or trusting loaded metadata.
    pub fn validate(&self) -> Result<(), OsMetaError> {
        if let Some(ref id) = self.id {
            if !is_valid_os_id(id) {
                return Err(OsMetaError::InvalidField {
                    field: "id",
                    detail: format!("`{id}` must match [a-z0-9][a-z0-9_-]{{0,47}}"),
                });
            }
        }
        let name = self.name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err(OsMetaError::InvalidField {
                field: "name",
                detail: "must be 1..=64 printable bytes".to_string(),
            });
        }
        if let Some(ref ver) = self.version {
            let v = ver.trim();
            if v.is_empty() || v.len() > 48 || v.chars().any(char::is_control) {
                return Err(OsMetaError::InvalidField {
                    field: "version",
                    detail: "must be 1..=48 printable bytes".to_string(),
                });
            }
        }
        if let Some(ref sha) = self.rootfs_tar_sha256 {
            validate_sha256_hex("rootfs_tar_sha256", sha)?;
        }
        if let Some(ref mbv) = self.mzd_boot_version {
            let v = mbv.trim();
            if v.is_empty() || v.len() > 32 || v.chars().any(char::is_control) {
                return Err(OsMetaError::InvalidField {
                    field: "mzd_boot_version",
                    detail: "must be 1..=32 printable bytes".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Serialize to canonical deterministic flat TOML.
    pub fn to_toml(&self) -> Result<String, OsMetaError> {
        self.validate()?;
        let mut out = String::new();
        out.push_str("# mzd-boot single-slot OS metadata (immutable per install)\n");
        out.push_str(&format!("schema = {OS_META_SCHEMA}\n"));
        if let Some(ref id) = self.id {
            out.push_str(&format!("id = \"{}\"\n", escape_toml(id)));
        }
        out.push_str(&format!("name = \"{}\"\n", escape_toml(self.name.trim())));
        if let Some(ref ver) = self.version {
            out.push_str(&format!("version = \"{}\"\n", escape_toml(ver.trim())));
        }
        if let Some(ref sha) = self.rootfs_tar_sha256 {
            out.push_str(&format!(
                "rootfs_tar_sha256 = \"{}\"\n",
                escape_toml(&sha.to_ascii_lowercase())
            ));
        }
        if let Some(ref mbv) = self.mzd_boot_version {
            out.push_str(&format!(
                "mzd_boot_version = \"{}\"\n",
                escape_toml(mbv.trim())
            ));
        }
        Ok(out)
    }

    /// Strictly parse flat `meta.toml` (rejects sections, unknown keys, duplicate keys, bad schema).
    pub fn parse(raw: &str) -> Result<Self, OsMetaError> {
        if raw.len() as u64 > MAX_OS_META_BYTES {
            return Err(OsMetaError::TooLarge {
                actual: raw.len() as u64,
                max: MAX_OS_META_BYTES,
            });
        }
        let mut schema: Option<u32> = None;
        let mut id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut version: Option<String> = None;
        let mut rootfs_tar_sha256: Option<String> = None;
        let mut mzd_boot_version: Option<String> = None;
        let mut seen = HashSet::new();

        for (idx, raw_line) in raw.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                return Err(OsMetaError::Parse {
                    line: line_no,
                    detail: format!("unexpected section `{line}` in flat meta.toml"),
                });
            }
            let Some((k_raw, v_raw)) = line.split_once('=') else {
                return Err(OsMetaError::Parse {
                    line: line_no,
                    detail: "expected `key = value`".to_string(),
                });
            };
            let key = k_raw.trim();
            let val = v_raw.trim();
            if !seen.insert(key.to_string()) {
                return Err(OsMetaError::Parse {
                    line: line_no,
                    detail: format!("duplicate key `{key}`"),
                });
            }
            match key {
                "schema" => schema = Some(parse_u32(val, line_no, "schema")?),
                "id" => {
                    let s = parse_quoted(val, line_no, "id")?;
                    if !s.is_empty() {
                        id = Some(s);
                    }
                }
                "name" => name = Some(parse_quoted(val, line_no, "name")?),
                "version" => {
                    let s = parse_quoted(val, line_no, "version")?;
                    if !s.is_empty() {
                        version = Some(s);
                    }
                }
                "rootfs_tar_sha256" => {
                    let s = parse_quoted(val, line_no, "rootfs_tar_sha256")?;
                    if !s.is_empty() {
                        rootfs_tar_sha256 = Some(s.to_ascii_lowercase());
                    }
                }
                "mzd_boot_version" => {
                    let s = parse_quoted(val, line_no, "mzd_boot_version")?;
                    if !s.is_empty() {
                        mzd_boot_version = Some(s);
                    }
                }
                other => {
                    return Err(OsMetaError::Parse {
                        line: line_no,
                        detail: format!("unknown key `{other}`"),
                    });
                }
            }
        }

        let schema_v = schema.ok_or(OsMetaError::InvalidField {
            field: "schema",
            detail: "missing required `schema = 1`".to_string(),
        })?;
        if schema_v != OS_META_SCHEMA {
            return Err(OsMetaError::InvalidSchema(schema_v));
        }

        let meta = Self {
            id,
            name: name.unwrap_or_else(|| DEFAULT_UNNAMED_OS.to_string()),
            version,
            rootfs_tar_sha256,
            mzd_boot_version,
        };
        meta.validate()?;
        Ok(meta)
    }
}

/// Strictly load `meta.toml` from disk (rejects symlinks and oversized files).
pub fn load_os_meta(path: &Path) -> Result<OsMeta, OsMetaError> {
    let md = fs::symlink_metadata(path)
        .map_err(|e| OsMetaError::Io(format!("stat {}: {e}", path.display())))?;
    if md.file_type().is_symlink() {
        return Err(OsMetaError::SymlinkRejected(path.display().to_string()));
    }
    if !md.file_type().is_file() {
        return Err(OsMetaError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if md.len() > MAX_OS_META_BYTES {
        return Err(OsMetaError::TooLarge {
            actual: md.len(),
            max: MAX_OS_META_BYTES,
        });
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| OsMetaError::Io(format!("read {}: {e}", path.display())))?;
    OsMeta::parse(&raw)
}

/// Atomically persist `meta.toml` (`write .tmp -> fsync -> rename -> dir fsync`), rejecting symlinks.
pub fn save_os_meta_atomic(path: &Path, meta: &OsMeta) -> Result<(), OsMetaError> {
    let serialized = meta.to_toml()?;
    if let Ok(md) = fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(path.display().to_string()));
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| OsMetaError::Io(format!("{} has no parent directory", path.display())))?;
    if let Ok(pmd) = fs::symlink_metadata(parent) {
        if pmd.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(parent.display().to_string()));
        }
    } else {
        fs::create_dir_all(parent)
            .map_err(|e| OsMetaError::Io(format!("mkdir {}: {e}", parent.display())))?;
    }

    let tmp_name = format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meta.toml")
    );
    let tmp_path = parent.join(tmp_name);
    if let Ok(tmd) = fs::symlink_metadata(&tmp_path) {
        if tmd.file_type().is_symlink() {
            return Err(OsMetaError::SymlinkRejected(tmp_path.display().to_string()));
        }
        let _ = fs::remove_file(&tmp_path);
    }

    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| OsMetaError::Io(format!("create {}: {e}", tmp_path.display())))?;
    f.write_all(serialized.as_bytes())
        .map_err(|e| OsMetaError::Io(format!("write {}: {e}", tmp_path.display())))?;
    f.sync_all()
        .map_err(|e| OsMetaError::Io(format!("fsync {}: {e}", tmp_path.display())))?;
    drop(f);

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        OsMetaError::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ))
    })?;

    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared Zero-Dependency Flat TOML Helpers (used by os_meta & recovery)
// ---------------------------------------------------------------------------

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

pub(crate) fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn parse_quoted(val: &str, line: usize, key: &str) -> Result<String, OsMetaError> {
    if !val.starts_with('"') || !val.ends_with('"') || val.len() < 2 {
        return Err(OsMetaError::Parse {
            line,
            detail: format!("`{key}` must be a quoted string"),
        });
    }
    let inner = &val[1..val.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                _ => {
                    return Err(OsMetaError::Parse {
                        line,
                        detail: format!("unsupported escape sequence in `{key}`"),
                    });
                }
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

pub(crate) fn parse_u32(val: &str, line: usize, key: &str) -> Result<u32, OsMetaError> {
    val.parse::<u32>().map_err(|_| OsMetaError::Parse {
        line,
        detail: format!("`{key}` must be an unsigned integer"),
    })
}

pub(crate) fn parse_u64(val: &str, line: usize, key: &str) -> Result<u64, OsMetaError> {
    val.parse::<u64>().map_err(|_| OsMetaError::Parse {
        line,
        detail: format!("`{key}` must be an unsigned 64-bit integer"),
    })
}

pub(crate) fn validate_sha256_hex(field: &'static str, s: &str) -> Result<(), OsMetaError> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OsMetaError::InvalidField {
            field,
            detail: format!("expected 64-char hex SHA-256, got len={}", s.len()),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "mzd-os-meta-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn os_meta_roundtrip_atomic_save_load_and_display_label() {
        let tmp = TempDir::new("rt");
        let path = tmp.0.join("mzd-boot/os/meta.toml");
        let meta = OsMeta {
            id: Some("greenlight".to_string()),
            name: "Greenlight".to_string(),
            version: Some("2.0.0".to_string()),
            rootfs_tar_sha256: Some("a".repeat(64)),
            mzd_boot_version: Some("0.5.0".to_string()),
        };
        assert_eq!(meta.display_label(), "Greenlight 2.0.0");

        save_os_meta_atomic(&path, &meta).expect("atomic save");
        let loaded = load_os_meta(&path).expect("load back");
        assert_eq!(loaded, meta);

        // Flat TOML (zero section headers) so slot-init can parse with 0 forks.
        let txt = fs::read_to_string(&path).unwrap();
        assert!(!txt.contains('['));
        assert!(txt.contains("schema = 1\n"));
        assert!(txt.contains("id = \"greenlight\"\n"));
        assert!(txt.contains("name = \"Greenlight\"\n"));
        assert!(txt.contains("version = \"2.0.0\"\n"));
    }

    #[test]
    fn os_meta_rejects_bad_id_bad_sha_sections_unknown_keys_and_symlinks() {
        assert!(OsMeta::parse("schema = 1\n[slot_a]\nname = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 2\nname = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nunknown = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nid = \"Bad_ID\"\nname = \"X\"\n").is_err());
        assert!(OsMeta::parse("schema = 1\nrootfs_tar_sha256 = \"short\"\n").is_err());

        let tmp = TempDir::new("sym");
        let real = tmp.0.join("real.toml");
        fs::write(&real, "schema = 1\nname = \"Greenlight\"\n").unwrap();
        let link = tmp.0.join("meta.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            load_os_meta(&link),
            Err(OsMetaError::SymlinkRejected(_))
        ));
        assert!(matches!(
            save_os_meta_atomic(&link, &OsMeta::default()),
            Err(OsMetaError::SymlinkRejected(_))
        ));
    }
}
