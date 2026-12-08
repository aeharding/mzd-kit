// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic, integrity-verified snapshot vaults for runtime key & pairing directories
//! (BlueZ `/var/lib/bluetooth` and CarPlay/HomeKit `/var/lib/greenlight/carplay`).
//!
//! Why atomic bundle snapshots instead of raw `cp -a`?
//! 1. **Zero torn pairings on 0.41 s ACC-OFF power drop:** An entire BlueZ adapter +
//!    device pairing tree commits in a single double-buffered `tmp -> fsync -> rename -> fsync(dir)`
//!    operation (with `.bak` rollback if primary is ever damaged).
//! 2. **POSIX permission preservation on FAT32 USB drives:** Secret pairing keys keep
//!    owner-only `0600`/`0400` file modes and `0700` directory modes when restored into
//!    volatile tmpfs at early boot.
//! 3. **Zero wear on unchanged state:** Content fingerprinting skips SD writes completely
//!    when no new device was paired or updated.

use crate::integrity::{
    DoubleBufferLoad, IntegrityError, ZeroizingBytes, atomic_write_file, b64_decode, b64_encode,
    crc32, is_non_posix_chmod_error, load_double_buffered_validated, open_dir_nofollow,
    save_double_buffered_on_dev, zeroize_string,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// Schema version for `.vault` GLP1 bundles.
pub const VAULT_SCHEMA_V1: u32 = 1;

/// Subdirectory inside `<data_dir>` holding persisted `.vault` snapshots (`0700`).
pub const VAULTS_SUBDIR: &str = "vaults";

/// Default live runtime BlueZ pairing directory (tmpfs on initramfs).
pub const DEFAULT_BLUEZ_RUNTIME_DIR: &str = "/var/lib/bluetooth";

/// Default live runtime CarPlay/HomeKit pairing directory (tmpfs on initramfs).
pub const DEFAULT_CARPLAY_RUNTIME_DIR: &str = "/var/lib/greenlight/carplay";

/// Default root directory for mzd-kit guest application persistent state (`/var/lib/mzd/guest/<id>/`).
pub const DEFAULT_GUEST_RUNTIME_ROOT: &str = "/var/lib/mzd/guest";

/// Maximum guest identifier length so `guest-<id>` always fits within the 48-byte vault name limit.
pub const MAX_GUEST_ID_LEN: usize = 42;

/// Default maximum total raw payload size per vault (4 MiB — BlueZ/HAP trees are typically <64 KiB).
pub const DEFAULT_MAX_VAULT_RAW_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum serialized `.vault` file size (accounts for base64 + JSON overhead).
pub const MAX_VAULT_ENCODED_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum files permitted inside a single runtime vault snapshot.
pub const MAX_VAULT_ENTRIES: usize = 512;

/// Maximum directory nesting depth inside a runtime vault capture.
pub const MAX_VAULT_RECURSION_DEPTH: usize = 16;

/// Well-known and extensible key vault identities.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VaultKind {
    /// BlueZ Bluetooth adapter & bonded device link keys (`/var/lib/bluetooth`).
    Bluez,
    /// HomeKit / Wireless CarPlay accessory identity & controller keys.
    CarPlayHomeKit,
    /// Additional named vault (validated lowercase `[a-z0-9_-]`, excluding FAT32 reserved names).
    Custom(String),
}

impl VaultKind {
    pub fn vault_name(&self) -> &str {
        match self {
            Self::Bluez => "bluez",
            Self::CarPlayHomeKit => "carplay-homekit",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn filename(&self) -> String {
        format!("{}.vault", self.vault_name())
    }

    pub fn validate(&self) -> Result<(), VaultError> {
        let name = self.vault_name();
        if name.is_empty()
            || name.len() > 48
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(VaultError::InvalidName(name.to_string()));
        }
        if is_fat32_reserved_name(name) {
            return Err(VaultError::InvalidName(format!(
                "{name} (reserved FAT32/Windows device name)"
            )));
        }
        Ok(())
    }

    /// Construct a validated guest application vault identity (`guest-<id>`).
    pub fn guest(guest_id: &str) -> Result<Self, VaultError> {
        validate_guest_id(guest_id)?;
        let kind = Self::Custom(format!("guest-{guest_id}"));
        kind.validate()?;
        Ok(kind)
    }
}

/// Validate a guest application identifier for `/var/lib/mzd/guest/<id>/`.
///
/// Enforces lowercase ASCII `[a-z0-9][a-z0-9_-]{0,41}` and rejects FAT32/Windows reserved device
/// names and path traversal characters (`..`, `/`, `\`, NUL).
pub fn validate_guest_id(guest_id: &str) -> Result<(), VaultError> {
    let bytes = guest_id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > MAX_GUEST_ID_LEN
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || !bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        return Err(VaultError::InvalidName(guest_id.to_string()));
    }
    if is_fat32_reserved_name(guest_id) {
        return Err(VaultError::InvalidName(format!(
            "{guest_id} (reserved FAT32/Windows device name)"
        )));
    }
    Ok(())
}

/// Resolve the runtime directory `<root>/<guest_id>` (typically `/var/lib/mzd/guest/<id>`).
pub fn guest_runtime_dir(
    runtime_root: impl AsRef<Path>,
    guest_id: &str,
) -> Result<PathBuf, VaultError> {
    validate_guest_id(guest_id)?;
    Ok(runtime_root.as_ref().join(guest_id))
}

fn is_fat32_reserved_name(name: &str) -> bool {
    matches!(
        name,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

impl fmt::Display for VaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.vault_name())
    }
}

/// Binding between a persisted vault and its live volatile runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultBinding {
    pub kind: VaultKind,
    pub runtime_dir: PathBuf,
    pub max_raw_bytes: u64,
}

impl VaultBinding {
    pub fn bluez(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            kind: VaultKind::Bluez,
            runtime_dir: runtime_dir.into(),
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        }
    }

    pub fn carplay_homekit(runtime_dir: impl Into<PathBuf>) -> Self {
        Self {
            kind: VaultKind::CarPlayHomeKit,
            runtime_dir: runtime_dir.into(),
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        }
    }

    /// Bind a crash-safe guest application state vault for `/var/lib/mzd/guest/<id>/`.
    pub fn guest(guest_id: &str, runtime_root: impl AsRef<Path>) -> Result<Self, VaultError> {
        let kind = VaultKind::guest(guest_id)?;
        let runtime_dir = guest_runtime_dir(runtime_root, guest_id)?;
        Ok(Self {
            kind,
            runtime_dir,
            max_raw_bytes: DEFAULT_MAX_VAULT_RAW_BYTES,
        })
    }
}

/// Single regular file captured inside a vault snapshot.
///
/// Implements redacted [`fmt::Debug`] (never prints `data_b64`) and zeroes `data_b64` on [`Drop`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultFileEntry {
    /// Strict relative POSIX path inside `runtime_dir` (no `..`, no leading `/`).
    pub rel_path: String,
    /// POSIX permission bits (clamped to owner-only `(mode & 0o600) | 0o400` on restore).
    pub mode: u32,
    /// Raw byte length before base64 encoding.
    pub size_bytes: u64,
    /// IEEE CRC32 of raw file bytes.
    pub crc32: u32,
    /// Standard RFC 4648 base64 encoding of file contents.
    pub data_b64: String,
}

impl fmt::Debug for VaultFileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultFileEntry")
            .field("rel_path", &self.rel_path)
            .field("mode", &format_args!("{:#o}", self.mode))
            .field("size_bytes", &self.size_bytes)
            .field("crc32", &format_args!("{:08x}", self.crc32))
            .field(
                "data_b64",
                &format_args!("<redacted len={}>", self.data_b64.len()),
            )
            .finish()
    }
}

impl Drop for VaultFileEntry {
    fn drop(&mut self) {
        zeroize_string(&mut self.data_b64);
    }
}

/// Complete serialized vault snapshot stored inside a `GLP1` envelope.
///
/// Implements redacted [`fmt::Debug`] so secret pairing material is never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSnapshot {
    pub vault_name: String,
    /// Deterministic fingerprint (CRC32 + total size) over sorted `(rel_path, mode, bytes)` entries.
    pub content_crc32: u32,
    pub total_raw_bytes: u64,
    pub files: Vec<VaultFileEntry>,
}

impl fmt::Debug for VaultSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultSnapshot")
            .field("vault_name", &self.vault_name)
            .field("content_crc32", &format_args!("{:08x}", self.content_crc32))
            .field("total_raw_bytes", &self.total_raw_bytes)
            .field("files", &self.files)
            .finish()
    }
}

/// Result of syncing or explicitly clearing a runtime directory into persistent storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultSyncOutcome {
    /// Runtime directory changed and was atomically committed + fsync'd.
    Synced {
        vault: VaultKind,
        file_count: usize,
        raw_bytes: u64,
        generation: u64,
    },
    /// Runtime directory matches persisted vault fingerprint; 0 bytes written.
    Unchanged { vault: VaultKind, file_count: usize },
    /// Runtime directory does not exist or has no files yet; skipped cleanly without overwriting backup.
    RuntimeEmpty { vault: VaultKind },
    /// Explicitly cleared via `clear_vault` (empty snapshot persisted so removed pairings stay removed).
    Cleared { vault: VaultKind, generation: u64 },
}

/// Result of restoring a persisted vault into a volatile runtime directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultRestoreOutcome {
    Restored {
        vault: VaultKind,
        file_count: usize,
        raw_bytes: u64,
        recovered_from_backup: bool,
    },
    /// No persisted vault file exists yet (first boot).
    NoPersistedVault { vault: VaultKind },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    InvalidName(String),
    InvalidEntryPath { rel_path: String, reason: String },
    SymlinkRejected(PathBuf),
    SizeLimitExceeded { limit: u64 },
    EntryLimitExceeded { limit: usize },
    DepthLimitExceeded { limit: usize },
    CorruptEntry { rel_path: String, reason: String },
    Integrity(IntegrityError),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(n) => write!(f, "invalid vault name {n:?}"),
            Self::InvalidEntryPath { rel_path, reason } => {
                write!(f, "unsafe vault path {rel_path:?}: {reason}")
            }
            Self::SymlinkRejected(p) => write!(f, "symlink rejected in vault: {}", p.display()),
            Self::SizeLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum raw byte cap of {limit} bytes")
            }
            Self::EntryLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum file count of {limit}")
            }
            Self::DepthLimitExceeded { limit } => {
                write!(f, "vault exceeds maximum directory depth of {limit}")
            }
            Self::CorruptEntry { rel_path, reason } => {
                write!(f, "corrupt vault entry {rel_path:?}: {reason}")
            }
            Self::Integrity(e) => write!(f, "vault integrity error: {e}"),
            Self::Io { path, source } => {
                write!(f, "vault I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for VaultError {}

impl From<IntegrityError> for VaultError {
    fn from(e: IntegrityError) -> Self {
        match e {
            IntegrityError::SymlinkRejected { path } => Self::SymlinkRejected(path),
            other => Self::Integrity(other),
        }
    }
}

/// Validate a relative POSIX path inside a vault snapshot (zero path traversal or escape).
pub fn validate_vault_rel_path(rel: &str) -> Result<(), VaultError> {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(VaultError::InvalidEntryPath {
            rel_path: rel.to_string(),
            reason: "must be a clean relative POSIX path".to_string(),
        });
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(VaultError::InvalidEntryPath {
                rel_path: rel.to_string(),
                reason: "empty or traversal segment forbidden".to_string(),
            });
        }
    }
    for comp in Path::new(rel).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(VaultError::InvalidEntryPath {
                rel_path: rel.to_string(),
                reason: "non-normal path component".to_string(),
            });
        }
    }
    Ok(())
}

/// Clamp restored secret-vault file permissions to owner-only readable (`0o400` or `0o600`):
/// strips all group/world and execute bits while ensuring owner read access.
pub fn clamp_vault_file_mode(mode: u32) -> u32 {
    (mode & 0o600) | 0o400
}

/// Capture all regular files under `runtime_dir` into a deterministic, sorted [`VaultSnapshot`].
///
/// Rejects symlinks (including dangling symlinks), non-regular entries (FIFOs/sockets/devices),
/// enforces `MAX_VAULT_RECURSION_DEPTH`, propagates all `read_dir` errors, and enforces `max_raw_bytes`.
pub fn capture_runtime_dir(
    kind: &VaultKind,
    runtime_dir: &Path,
    max_raw_bytes: u64,
) -> Result<Option<VaultSnapshot>, VaultError> {
    kind.validate()?;
    let root_meta = match fs::symlink_metadata(runtime_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VaultError::Io {
                path: runtime_dir.to_path_buf(),
                source: e.to_string(),
            });
        }
    };
    if root_meta.file_type().is_symlink() {
        return Err(VaultError::SymlinkRejected(runtime_dir.to_path_buf()));
    }
    if !root_meta.file_type().is_dir() {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            source: "runtime vault path is not a directory".to_string(),
        });
    }
    // Verify via O_DIRECTORY | O_NOFOLLOW to eliminate TOCTOU on root.
    let _ = open_dir_nofollow(runtime_dir, None)?;

    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    walk_dir_capture(
        runtime_dir,
        runtime_dir,
        0,
        max_raw_bytes,
        &mut total_bytes,
        &mut files,
    )?;

    if files.is_empty() {
        return Ok(None);
    }

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let content_crc32 = compute_snapshot_fingerprint(&files);

    Ok(Some(VaultSnapshot {
        vault_name: kind.vault_name().to_string(),
        content_crc32,
        total_raw_bytes: total_bytes,
        files,
    }))
}

fn walk_dir_capture(
    root: &Path,
    cur: &Path,
    depth: usize,
    max_raw_bytes: u64,
    total_bytes: &mut u64,
    out: &mut Vec<VaultFileEntry>,
) -> Result<(), VaultError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for item in fs::read_dir(cur).map_err(|e| VaultError::Io {
        path: cur.to_path_buf(),
        source: e.to_string(),
    })? {
        let de = item.map_err(|e| VaultError::Io {
            path: cur.to_path_buf(),
            source: e.to_string(),
        })?;
        entries.push(de.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path).map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        if meta.file_type().is_symlink() {
            return Err(VaultError::SymlinkRejected(path));
        }
        if meta.file_type().is_dir() {
            if depth >= MAX_VAULT_RECURSION_DEPTH {
                return Err(VaultError::DepthLimitExceeded {
                    limit: MAX_VAULT_RECURSION_DEPTH,
                });
            }
            // Verify child dir with O_DIRECTORY | O_NOFOLLOW before descending.
            let _ = open_dir_nofollow(&path, None)?;
            walk_dir_capture(root, &path, depth + 1, max_raw_bytes, total_bytes, out)?;
            continue;
        }
        if !meta.file_type().is_file() {
            continue;
        }

        // Ignore transient `.tmp` staging files during capture.
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".tmp"))
        {
            continue;
        }

        if out.len() >= MAX_VAULT_ENTRIES {
            return Err(VaultError::EntryLimitExceeded {
                limit: MAX_VAULT_ENTRIES,
            });
        }

        let rel = path.strip_prefix(root).map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| VaultError::InvalidEntryPath {
                rel_path: rel.display().to_string(),
                reason: "non-UTF-8 path".to_string(),
            })?
            .to_string();
        validate_vault_rel_path(&rel_str)?;

        let remaining = max_raw_bytes.saturating_sub(*total_bytes);

        // TOCTOU-free open: O_NOFOLLOW | O_NONBLOCK, then inspect fstat on the open FD.
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    VaultError::SymlinkRejected(path.clone())
                } else {
                    VaultError::Io {
                        path: path.clone(),
                        source: e.to_string(),
                    }
                }
            })?;
        let fd_meta = f.metadata().map_err(|e| VaultError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
        if !fd_meta.file_type().is_file() {
            continue;
        }
        if fd_meta.len() > remaining {
            return Err(VaultError::SizeLimitExceeded {
                limit: max_raw_bytes,
            });
        }

        let cap = usize::try_from(fd_meta.len().min(remaining)).unwrap_or(0);
        let mut raw = ZeroizingBytes::with_capacity(cap);
        f.take(remaining.saturating_add(1))
            .read_to_end(raw.as_mut_vec())
            .map_err(|e| VaultError::Io {
                path: path.clone(),
                source: e.to_string(),
            })?;
        if raw.len() as u64 > remaining {
            return Err(VaultError::SizeLimitExceeded {
                limit: max_raw_bytes,
            });
        }

        *total_bytes = total_bytes.saturating_add(raw.len() as u64);
        let mode = fd_meta.permissions().mode() & 0o777;

        out.push(VaultFileEntry {
            rel_path: rel_str,
            mode,
            size_bytes: raw.len() as u64,
            crc32: crc32(&raw),
            data_b64: b64_encode(&raw),
        });
    }
    Ok(())
}

/// Verify `<data_dir>` and atomically ensure `<data_dir>/vaults` exists with `0o700` mode,
/// rejecting symlinks and enforcing `expected_st_dev`.
fn ensure_vaults_dir_0700(
    data_dir: &Path,
    expected_st_dev: Option<u64>,
) -> Result<(PathBuf, u64), VaultError> {
    let (_, data_dev) = open_dir_nofollow(data_dir, expected_st_dev)?;
    let enforced_dev = expected_st_dev.unwrap_or(data_dev);
    let vaults_dir = data_dir.join(VAULTS_SUBDIR);

    match fs::symlink_metadata(&vaults_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VaultError::SymlinkRejected(vaults_dir));
            }
            if !meta.file_type().is_dir() {
                return Err(VaultError::Io {
                    path: vaults_dir,
                    source: "vaults path is not a directory".to_string(),
                });
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(0o700)
                .create(&vaults_dir)
                .map_err(|e| VaultError::Io {
                    path: vaults_dir.clone(),
                    source: e.to_string(),
                })?;
        }
        Err(e) => {
            return Err(VaultError::Io {
                path: vaults_dir,
                source: e.to_string(),
            });
        }
    }

    let (dir_fd, vaults_dev) = open_dir_nofollow(&vaults_dir, Some(enforced_dev))?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(VaultError::Io {
            path: vaults_dir,
            source: format!("fchmod(0700) on vaults dir failed: {e}"),
        });
    }
    Ok((vaults_dir, vaults_dev))
}

/// Sync a live runtime directory (e.g., `/var/lib/bluetooth`) into `<data_dir>/vaults/<name>.vault`.
///
/// Skips writing to SD/USB when the runtime content matches the already-persisted snapshot.
pub fn sync_vault_to_disk(
    data_dir: &Path,
    binding: &VaultBinding,
) -> Result<VaultSyncOutcome, VaultError> {
    sync_vault_to_disk_on_dev(data_dir, binding, None)
}

/// Same as [`sync_vault_to_disk`], additionally enforcing `expected_st_dev` on `data_dir` and `vaults/`.
pub fn sync_vault_to_disk_on_dev(
    data_dir: &Path,
    binding: &VaultBinding,
    expected_st_dev: Option<u64>,
) -> Result<VaultSyncOutcome, VaultError> {
    binding.kind.validate()?;
    let Some(snapshot) =
        capture_runtime_dir(&binding.kind, &binding.runtime_dir, binding.max_raw_bytes)?
    else {
        return Ok(VaultSyncOutcome::RuntimeEmpty {
            vault: binding.kind.clone(),
        });
    };

    let (vaults_dir, vaults_dev) = ensure_vaults_dir_0700(data_dir, expected_st_dev)?;
    let filename = binding.kind.filename();

    let next_gen = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |snap| validate_snapshot_metadata(snap, binding).map_err(|e| e.to_string()),
    ) {
        Ok(DoubleBufferLoad::Primary { header, value })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, value, .. }) => {
            if value.content_crc32 == snapshot.content_crc32
                && value.total_raw_bytes == snapshot.total_raw_bytes
                && value.files == snapshot.files
            {
                return Ok(VaultSyncOutcome::Unchanged {
                    vault: binding.kind.clone(),
                    file_count: snapshot.files.len(),
                });
            }
            header.generation.saturating_add(1)
        }
        Ok(DoubleBufferLoad::NotFound) | Err(_) => 1,
    };

    let header = save_double_buffered_on_dev(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        next_gen,
        &snapshot,
        0o600,
        MAX_VAULT_ENCODED_BYTES,
        Some(vaults_dev),
    )?;

    Ok(VaultSyncOutcome::Synced {
        vault: binding.kind.clone(),
        file_count: snapshot.files.len(),
        raw_bytes: snapshot.total_raw_bytes,
        generation: header.generation,
    })
}

/// Explicitly persist an intentional empty vault snapshot (e.g. after unpairing the last
/// Bluetooth or CarPlay device) so old pairings are never resurrected on next boot.
pub fn clear_vault_on_disk(
    data_dir: &Path,
    kind: &VaultKind,
) -> Result<VaultSyncOutcome, VaultError> {
    clear_vault_on_disk_on_dev(data_dir, kind, None)
}

/// Same as [`clear_vault_on_disk`], enforcing `expected_st_dev`.
pub fn clear_vault_on_disk_on_dev(
    data_dir: &Path,
    kind: &VaultKind,
    expected_st_dev: Option<u64>,
) -> Result<VaultSyncOutcome, VaultError> {
    kind.validate()?;
    let (vaults_dir, vaults_dev) = ensure_vaults_dir_0700(data_dir, expected_st_dev)?;
    let filename = kind.filename();

    let next_gen = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |_| Ok(()),
    ) {
        Ok(DoubleBufferLoad::Primary { header, .. })
        | Ok(DoubleBufferLoad::RecoveredFromBackup { header, .. }) => {
            header.generation.saturating_add(1)
        }
        Ok(DoubleBufferLoad::NotFound) | Err(_) => 1,
    };

    let empty_snapshot = VaultSnapshot {
        vault_name: kind.vault_name().to_string(),
        content_crc32: compute_snapshot_fingerprint(&[]),
        total_raw_bytes: 0,
        files: Vec::new(),
    };

    let header = save_double_buffered_on_dev(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        next_gen,
        &empty_snapshot,
        0o600,
        MAX_VAULT_ENCODED_BYTES,
        Some(vaults_dev),
    )?;

    Ok(VaultSyncOutcome::Cleared {
        vault: kind.clone(),
        generation: header.generation,
    })
}

struct DecodedVaultFile {
    rel_path: String,
    mode: u32,
    bytes: ZeroizingBytes,
}

/// Validate a vault snapshot completely (vault_name, entry count, relative paths, path-prefix
/// conflicts, base64, per-file CRC32 & size, total_raw_bytes, and content_crc32) BEFORE touching
/// `runtime_dir`.
fn decode_and_validate_snapshot(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(Vec<DecodedVaultFile>, u64), VaultError> {
    if snapshot.vault_name != binding.kind.vault_name() {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "vault_name mismatch: expected {:?}, got {:?}",
                binding.kind.vault_name(),
                snapshot.vault_name
            ),
        });
    }
    if snapshot.files.len() > MAX_VAULT_ENTRIES {
        return Err(VaultError::EntryLimitExceeded {
            limit: MAX_VAULT_ENTRIES,
        });
    }

    let mut file_paths: BTreeSet<&str> = BTreeSet::new();
    let mut dir_prefixes: BTreeSet<String> = BTreeSet::new();
    let mut decoded_files: Vec<DecodedVaultFile> = Vec::with_capacity(snapshot.files.len());
    let mut total_bytes = 0u64;

    for entry in &snapshot.files {
        validate_vault_rel_path(&entry.rel_path)?;
        if !file_paths.insert(entry.rel_path.as_str()) {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: "duplicate relative path in vault".to_string(),
            });
        }
        // Reject path-prefix conflict where this file collides with an ancestor dir of another entry.
        if dir_prefixes.contains(entry.rel_path.as_str()) {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: "path prefix conflict between file and directory".to_string(),
            });
        }
        // Record every ancestor directory prefix of this entry and reject collision with an existing file.
        let mut prefix = String::new();
        let segs: Vec<&str> = entry.rel_path.split('/').collect();
        for seg in &segs[..segs.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if file_paths.contains(prefix.as_str()) {
                return Err(VaultError::CorruptEntry {
                    rel_path: entry.rel_path.clone(),
                    reason: format!("path prefix conflict with file {prefix:?}"),
                });
            }
            dir_prefixes.insert(prefix.clone());
        }

        let raw_vec = b64_decode(&entry.data_b64).map_err(|reason| VaultError::CorruptEntry {
            rel_path: entry.rel_path.clone(),
            reason,
        })?;
        let raw = ZeroizingBytes::from_vec(raw_vec);
        if raw.len() as u64 != entry.size_bytes {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: format!(
                    "decoded size {} != recorded size {}",
                    raw.len(),
                    entry.size_bytes
                ),
            });
        }
        let actual_crc = crc32(&raw);
        if actual_crc != entry.crc32 {
            return Err(VaultError::CorruptEntry {
                rel_path: entry.rel_path.clone(),
                reason: format!(
                    "per-file CRC32 mismatch: expected {:08x}, got {:08x}",
                    entry.crc32, actual_crc
                ),
            });
        }
        total_bytes = total_bytes.saturating_add(raw.len() as u64);
        if total_bytes > binding.max_raw_bytes {
            return Err(VaultError::SizeLimitExceeded {
                limit: binding.max_raw_bytes,
            });
        }
        decoded_files.push(DecodedVaultFile {
            rel_path: entry.rel_path.clone(),
            mode: clamp_vault_file_mode(entry.mode),
            bytes: raw,
        });
    }

    if total_bytes != snapshot.total_raw_bytes {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "snapshot total_raw_bytes {} != computed sum {total_bytes}",
                snapshot.total_raw_bytes
            ),
        });
    }

    let mut sorted_refs: Vec<&VaultFileEntry> = snapshot.files.iter().collect();
    sorted_refs.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let expected_fp = compute_snapshot_fingerprint_refs(&sorted_refs);
    if expected_fp != snapshot.content_crc32 {
        return Err(VaultError::CorruptEntry {
            rel_path: String::new(),
            reason: format!(
                "snapshot content_crc32 mismatch: recorded {:08x}, computed {:08x}",
                snapshot.content_crc32, expected_fp
            ),
        });
    }

    Ok((decoded_files, total_bytes))
}

fn validate_snapshot_metadata(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(), VaultError> {
    let _ = decode_and_validate_snapshot(snapshot, binding)?;
    Ok(())
}

/// Safely verify and atomically create `dir` with `0o700` permissions without following symlinks
/// or creating `0755`-then-`chmod` race windows.
fn ensure_runtime_dir_0700(runtime_dir: &Path) -> Result<(), VaultError> {
    if runtime_dir.as_os_str().is_empty() {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            source: "empty runtime_dir".to_string(),
        });
    }
    for comp in runtime_dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(VaultError::InvalidEntryPath {
                rel_path: runtime_dir.display().to_string(),
                reason: "runtime_dir must not contain `..`".to_string(),
            });
        }
    }

    // Walk up using `symlink_metadata` so existing or dangling symlinks anywhere at or
    // above a non-existent suffix are rejected immediately!
    let mut cur = runtime_dir.to_path_buf();
    let mut rev_suffix: Vec<OsString> = Vec::new();
    let ancestor = loop {
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(VaultError::SymlinkRejected(cur));
                }
                if !meta.file_type().is_dir() {
                    return Err(VaultError::Io {
                        path: cur,
                        source: "runtime_dir ancestor is not a directory".to_string(),
                    });
                }
                break cur;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Err(VaultError::Io {
                        path: runtime_dir.to_path_buf(),
                        source: "no existing ancestor for runtime_dir".to_string(),
                    });
                };
                rev_suffix.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Err(VaultError::Io {
                        path: runtime_dir.to_path_buf(),
                        source: "no parent directory for runtime_dir".to_string(),
                    });
                };
                cur = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent.to_path_buf()
                };
            }
            Err(e) => {
                return Err(VaultError::Io {
                    path: cur,
                    source: e.to_string(),
                });
            }
        }
    };

    // On Linux, also check intermediate components of `ancestor` itself for symlinks so
    // `/tmp/evil_link/existing_sub` cannot sneak past `symlink_metadata(leaf)`.
    #[cfg(target_os = "linux")]
    {
        let mut walk = PathBuf::new();
        for comp in ancestor.components() {
            walk.push(comp);
            if matches!(comp, Component::RootDir) {
                continue;
            }
            if let Ok(m) = fs::symlink_metadata(&walk)
                && m.file_type().is_symlink()
            {
                return Err(VaultError::SymlinkRejected(walk));
            }
        }
    }

    let _ = open_dir_nofollow(&ancestor, None)?;
    rev_suffix.reverse();

    let mut path = ancestor;
    for seg in rev_suffix {
        path.push(&seg);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(VaultError::SymlinkRejected(path));
                }
                if !meta.file_type().is_dir() {
                    return Err(VaultError::Io {
                        path,
                        source: "path component is not a directory".to_string(),
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .map_err(|e| VaultError::Io {
                        path: path.clone(),
                        source: e.to_string(),
                    })?;
            }
            Err(e) => {
                return Err(VaultError::Io {
                    path,
                    source: e.to_string(),
                });
            }
        }
        let _ = open_dir_nofollow(&path, None)?;
    }

    let (dir_fd, _) = open_dir_nofollow(runtime_dir, None)?;
    if let Err(e) = dir_fd.set_permissions(fs::Permissions::from_mode(0o700))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(VaultError::Io {
            path: runtime_dir.to_path_buf(),
            source: format!("fchmod(0700) on runtime_dir failed: {e}"),
        });
    }
    Ok(())
}

/// Restore `<data_dir>/vaults/<name>.vault` (or `.bak`) into `binding.runtime_dir`.
///
/// Validates `vaults_dir`, `vault_name`, `total_raw_bytes`, `content_crc32`, path-prefix
/// disjointness, base64 payloads, and per-file CRC32 BEFORE touching `binding.runtime_dir`
/// (falling back automatically to `.bak` if primary fails semantic validation!).
pub fn restore_vault_from_disk(
    data_dir: &Path,
    binding: &VaultBinding,
) -> Result<VaultRestoreOutcome, VaultError> {
    restore_vault_from_disk_on_dev(data_dir, binding, None)
}

/// Same as [`restore_vault_from_disk`], verifying `data_dir` and `vaults/` reside on `expected_st_dev`.
pub fn restore_vault_from_disk_on_dev(
    data_dir: &Path,
    binding: &VaultBinding,
    expected_st_dev: Option<u64>,
) -> Result<VaultRestoreOutcome, VaultError> {
    binding.kind.validate()?;

    // Verify data_dir is not a symlink (and if missing in read-only mode, report NoPersistedVault).
    match fs::symlink_metadata(data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VaultError::SymlinkRejected(data_dir.to_path_buf()));
            }
            if !meta.file_type().is_dir() {
                return Err(VaultError::Io {
                    path: data_dir.to_path_buf(),
                    source: "data_dir is not a directory".to_string(),
                });
            }
            let _ = open_dir_nofollow(data_dir, expected_st_dev)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultRestoreOutcome::NoPersistedVault {
                vault: binding.kind.clone(),
            });
        }
        Err(e) => {
            return Err(VaultError::Io {
                path: data_dir.to_path_buf(),
                source: e.to_string(),
            });
        }
    }

    let vaults_dir = data_dir.join(VAULTS_SUBDIR);
    match fs::symlink_metadata(&vaults_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VaultError::SymlinkRejected(vaults_dir));
            }
            if !meta.file_type().is_dir() {
                return Err(VaultError::Io {
                    path: vaults_dir,
                    source: "vaults path is not a directory".to_string(),
                });
            }
            let _ = open_dir_nofollow(&vaults_dir, expected_st_dev)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultRestoreOutcome::NoPersistedVault {
                vault: binding.kind.clone(),
            });
        }
        Err(e) => {
            return Err(VaultError::Io {
                path: vaults_dir,
                source: e.to_string(),
            });
        }
    }

    let filename = binding.kind.filename();
    let mut validation_err: Option<VaultError> = None;

    let (snapshot, recovered_from_backup) = match load_double_buffered_validated::<VaultSnapshot, _>(
        &vaults_dir,
        &filename,
        VAULT_SCHEMA_V1,
        MAX_VAULT_ENCODED_BYTES,
        |snap| match validate_snapshot_metadata(snap, binding) {
            Ok(()) => Ok(()),
            Err(err) => {
                let msg = err.to_string();
                validation_err = Some(err);
                Err(msg)
            }
        },
    ) {
        Ok(DoubleBufferLoad::Primary { value, .. }) => (value, false),
        Ok(DoubleBufferLoad::RecoveredFromBackup { value, .. }) => (value, true),
        Ok(DoubleBufferLoad::NotFound) => {
            return Ok(VaultRestoreOutcome::NoPersistedVault {
                vault: binding.kind.clone(),
            });
        }
        Err(IntegrityError::ValidationFailed { .. }) => {
            if let Some(ve) = validation_err {
                return Err(ve);
            }
            return Err(VaultError::CorruptEntry {
                rel_path: String::new(),
                reason: "vault snapshot validation failed".to_string(),
            });
        }
        Err(e) => return Err(VaultError::from(e)),
    };

    let (file_count, total_bytes) = restore_snapshot_to_runtime_dir(&snapshot, binding)?;

    Ok(VaultRestoreOutcome::Restored {
        vault: binding.kind.clone(),
        file_count,
        raw_bytes: total_bytes,
        recovered_from_backup,
    })
}

/// Validate and restore an in-memory [`VaultSnapshot`] atomically into `binding.runtime_dir`
/// with symlink rejection and `0700`/`0600` POSIX permissions preserved (shared by both SD
/// `.vault` files and raw `/dev/mmcblk0boot1` `GLB1` A/B slots).
pub fn restore_snapshot_to_runtime_dir(
    snapshot: &VaultSnapshot,
    binding: &VaultBinding,
) -> Result<(usize, u64), VaultError> {
    binding.kind.validate()?;
    validate_snapshot_metadata(snapshot, binding)?;

    // Decode and re-verify completely BEFORE touching `binding.runtime_dir`.
    let (decoded_files, total_bytes) = decode_and_validate_snapshot(snapshot, binding)?;

    ensure_runtime_dir_0700(&binding.runtime_dir)?;

    for file in &decoded_files {
        let mut target = binding.runtime_dir.clone();
        let segs: Vec<&str> = file.rel_path.split('/').collect();
        for dir_seg in &segs[..segs.len() - 1] {
            target.push(dir_seg);
            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(VaultError::SymlinkRejected(target));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(VaultError::Io {
                            path: target,
                            source: "restore target parent is not a directory".to_string(),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new()
                        .mode(0o700)
                        .create(&target)
                        .map_err(|e| VaultError::Io {
                            path: target.clone(),
                            source: e.to_string(),
                        })?;
                }
                Err(e) => {
                    return Err(VaultError::Io {
                        path: target,
                        source: e.to_string(),
                    });
                }
            }
            let (sub_fd, _) = open_dir_nofollow(&target, None)?;
            if let Err(e) = sub_fd.set_permissions(fs::Permissions::from_mode(0o700))
                && !is_non_posix_chmod_error(&e)
            {
                return Err(VaultError::Io {
                    path: target,
                    source: format!("fchmod(0700) failed: {e}"),
                });
            }
        }
        let file_name = segs[segs.len() - 1];
        let full_file = target.join(file_name);
        if let Ok(meta) = fs::symlink_metadata(&full_file)
            && meta.file_type().is_symlink()
        {
            return Err(VaultError::SymlinkRejected(full_file));
        }
        atomic_write_file(&target, file_name, &file.bytes, file.mode)?;
    }

    Ok((decoded_files.len(), total_bytes))
}

fn compute_snapshot_fingerprint(files: &[VaultFileEntry]) -> u32 {
    let refs: Vec<&VaultFileEntry> = files.iter().collect();
    compute_snapshot_fingerprint_refs(&refs)
}

fn compute_snapshot_fingerprint_refs(files: &[&VaultFileEntry]) -> u32 {
    let mut buf = Vec::new();
    for f in files {
        buf.extend_from_slice(&(f.rel_path.len() as u32).to_be_bytes());
        buf.extend_from_slice(f.rel_path.as_bytes());
        buf.extend_from_slice(&f.mode.to_be_bytes());
        buf.extend_from_slice(&f.size_bytes.to_be_bytes());
        buf.extend_from_slice(&f.crc32.to_be_bytes());
    }
    crc32(&buf)
}
