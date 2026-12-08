// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-safe atomic framing (`GLP1`), IEEE 802.3 CRC32, standard RFC 4648 base64,
//! secret buffer zeroization, and double-buffered
//! `open(O_CREAT|O_EXCL|O_NOFOLLOW) -> write -> fsync -> rename -> fsync(dir_fd)` persistence.
//!
//! Format on disk (human-inspectable & forward-compatible):
//! ```text
//! GLP1 crc32=a1b2c3d4 schema=1 gen=7 ts=1764988800 len=1234
//! <UTF-8 JSON payload bytes>
//! ```
//! The CRC32 covers the canonical metadata prefix followed by the exact UTF-8 JSON body:
//! ```text
//! GLP1 schema=<schema> gen=<gen> ts=<ts> len=<len>\n<UTF-8 JSON payload bytes>
//! ```
//! So:
//! - Any torn write, bit-rot, zeroed flash block, OR header metadata tamper (`schema`, `gen`,
//!   `ts`, `len`) is caught BEFORE JSON parsing.
//! - Future `#[serde(default)]` schema additions never cause false CRC mismatches.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::time::{SystemTime, UNIX_EPOCH};

/// Framing magic prefix for Greenlight Persistence v1 files.
pub const FRAME_MAGIC: &str = "GLP1";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Metadata header parsed from a `GLP1` framed record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub crc32: u32,
    pub schema: u32,
    pub generation: u64,
    pub updated_epoch_s: u64,
    pub payload_len: u64,
}

/// Outcome of loading a double-buffered `GLP1` file (`primary` + `.bak`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoubleBufferLoad<T> {
    /// Loaded cleanly from the primary file.
    Primary { header: FrameHeader, value: T },
    /// Primary was missing, corrupt, or failed semantic validation; recovered cleanly from `.bak`.
    RecoveredFromBackup {
        header: FrameHeader,
        value: T,
        primary_error: String,
    },
    /// Neither primary nor backup exists (fresh data partition).
    NotFound,
}

/// Errors returned by framed atomic persistence operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityError {
    Io {
        path: PathBuf,
        source: String,
    },
    SymlinkRejected {
        path: PathBuf,
    },
    MountBoundaryViolation {
        path: PathBuf,
        expected_dev: u64,
        actual_dev: u64,
    },
    TooLarge {
        path: PathBuf,
        size: u64,
        limit: u64,
    },
    InvalidFrame {
        path: PathBuf,
        reason: String,
    },
    CrcMismatch {
        path: PathBuf,
        expected: u32,
        actual: u32,
    },
    UnsupportedSchema {
        path: PathBuf,
        got: u32,
        expected: u32,
    },
    ValidationFailed {
        path: PathBuf,
        reason: String,
    },
    Serialize(String),
    Deserialize {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for IntegrityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
            Self::SymlinkRejected { path } => {
                write!(f, "symlink rejected at {}", path.display())
            }
            Self::MountBoundaryViolation {
                path,
                expected_dev,
                actual_dev,
            } => write!(
                f,
                "mount boundary violation at {}: expected st_dev {expected_dev}, got {actual_dev}",
                path.display()
            ),
            Self::TooLarge { path, size, limit } => {
                write!(
                    f,
                    "file {} size {size} exceeds safety cap {limit}",
                    path.display()
                )
            }
            Self::InvalidFrame { path, reason } => {
                write!(f, "invalid GLP1 frame in {}: {reason}", path.display())
            }
            Self::CrcMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "CRC32 mismatch in {}: expected {expected:08x}, got {actual:08x}",
                path.display()
            ),
            Self::UnsupportedSchema {
                path,
                got,
                expected,
            } => write!(
                f,
                "unsupported schema {got} in {} (expected {expected})",
                path.display()
            ),
            Self::ValidationFailed { path, reason } => {
                write!(
                    f,
                    "semantic validation failed for {}: {reason}",
                    path.display()
                )
            }
            Self::Serialize(s) => write!(f, "serialization failed: {s}"),
            Self::Deserialize { path, reason } => {
                write!(f, "JSON decode failed for {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for IntegrityError {}

// ── Secret Buffer Zeroization ────────────────────────────────────────────────

/// Overwrite a byte slice with zeros using volatile writes so the compiler cannot elide it.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed pointer to a `u8`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zeroize a `String`'s UTF-8 buffer in place and clear its length.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: Writing all 0x00 bytes produces valid UTF-8, and we immediately clear `s`.
    unsafe {
        zeroize_bytes(s.as_bytes_mut());
    }
    s.clear();
}

/// Owned byte buffer whose contents are automatically zeroized on drop.
pub struct ZeroizingBytes(pub Vec<u8>);

impl ZeroizingBytes {
    pub fn with_capacity(cap: usize) -> Self {
        Self(Vec::with_capacity(cap))
    }

    pub fn from_vec(v: Vec<u8>) -> Self {
        Self(v)
    }

    pub fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Deref for ZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ZeroizingBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl fmt::Debug for ZeroizingBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ZeroizingBytes(<redacted len={}>)", self.0.len())
    }
}

// ── CRC32 & GLP1 Framing ─────────────────────────────────────────────────────

fn crc32_step(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    crc
}

/// Compute standard IEEE 802.3 CRC-32 (`0xEDB88320`).
pub fn crc32(bytes: &[u8]) -> u32 {
    !crc32_step(0xffff_ffffu32, bytes)
}

/// Compute the canonical `GLP1` CRC32 covering header metadata (`schema`, `gen`, `ts`, `len`)
/// plus the exact UTF-8 JSON body bytes:
/// `CRC32("GLP1 schema=<schema> gen=<gen> ts=<ts> len=<len>\n" || body)`.
pub fn compute_frame_crc32(schema: u32, generation: u64, updated_epoch_s: u64, body: &[u8]) -> u32 {
    let prefix = format!(
        "{FRAME_MAGIC} schema={schema} gen={generation} ts={updated_epoch_s} len={}\n",
        body.len()
    );
    let state = crc32_step(0xffff_ffffu32, prefix.as_bytes());
    !crc32_step(state, body)
}

/// Current Unix epoch timestamp in seconds (0 if clock precedes 1970).
pub fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Encode a `GLP1` framed record with CRC32 over canonical header metadata + exact JSON payload bytes.
pub fn encode_framed<T: Serialize>(
    schema: u32,
    generation: u64,
    updated_epoch_s: u64,
    value: &T,
) -> Result<(FrameHeader, Vec<u8>), IntegrityError> {
    let mut payload = ZeroizingBytes::from_vec(
        serde_json::to_vec_pretty(value).map_err(|e| IntegrityError::Serialize(e.to_string()))?,
    );
    payload.as_mut_vec().push(b'\n');
    let payload_len = payload.len() as u64;
    let checksum = compute_frame_crc32(schema, generation, updated_epoch_s, &payload);
    let header = FrameHeader {
        crc32: checksum,
        schema,
        generation,
        updated_epoch_s,
        payload_len,
    };
    let head_line = format!(
        "{FRAME_MAGIC} crc32={checksum:08x} schema={schema} gen={generation} ts={updated_epoch_s} len={payload_len}\n"
    );
    let mut out = Vec::with_capacity(head_line.len() + payload.len());
    out.extend_from_slice(head_line.as_bytes());
    out.extend_from_slice(&payload);
    Ok((header, out))
}

/// Decode and CRC32-verify a `GLP1` framed record (covering both canonical header metadata and body).
pub fn decode_framed<T: DeserializeOwned>(
    path: &Path,
    expected_schema: u32,
    raw: &[u8],
) -> Result<(FrameHeader, T), IntegrityError> {
    let (header, body) = verify_frame_raw(path, expected_schema, raw)?;
    let value: T = serde_json::from_slice(body).map_err(|e| IntegrityError::Deserialize {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    Ok((header, value))
}

fn parse_header_line(path: &Path, line: &str) -> Result<FrameHeader, IntegrityError> {
    let mut parts = line.split_whitespace();
    let magic = parts.next().unwrap_or("");
    if magic != FRAME_MAGIC {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("bad magic {magic:?} (expected {FRAME_MAGIC:?})"),
        });
    }

    let mut crc: Option<u32> = None;
    let mut schema: Option<u32> = None;
    let mut generation: Option<u64> = None;
    let mut ts: Option<u64> = None;
    let mut payload_len: Option<u64> = None;

    for tok in parts {
        let Some((k, v)) = tok.split_once('=') else {
            return Err(IntegrityError::InvalidFrame {
                path: path.to_path_buf(),
                reason: format!("malformed header token {tok:?}"),
            });
        };
        match k {
            "crc32" => {
                if crc.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"crc32\"".to_string(),
                    });
                }
                if v.len() != 8 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: format!("crc32 must be exactly 8 hex digits, got {v:?}"),
                    });
                }
                crc =
                    Some(
                        u32::from_str_radix(v, 16).map_err(|_| IntegrityError::InvalidFrame {
                            path: path.to_path_buf(),
                            reason: format!("invalid crc32 {v:?}"),
                        })?,
                    );
            }
            "schema" => {
                if schema.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"schema\"".to_string(),
                    });
                }
                schema = Some(parse_strict_u32(path, "schema", v)?);
            }
            "gen" => {
                if generation.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"gen\"".to_string(),
                    });
                }
                generation = Some(parse_strict_u64(path, "gen", v)?);
            }
            "ts" => {
                if ts.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"ts\"".to_string(),
                    });
                }
                ts = Some(parse_strict_u64(path, "ts", v)?);
            }
            "len" => {
                if payload_len.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"len\"".to_string(),
                    });
                }
                payload_len = Some(parse_strict_u64(path, "len", v)?);
            }
            other => {
                return Err(IntegrityError::InvalidFrame {
                    path: path.to_path_buf(),
                    reason: format!("unknown header key {other:?}"),
                });
            }
        }
    }

    Ok(FrameHeader {
        crc32: crc.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing crc32".to_string(),
        })?,
        schema: schema.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing schema".to_string(),
        })?,
        generation: generation.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing gen".to_string(),
        })?,
        updated_epoch_s: ts.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing ts".to_string(),
        })?,
        payload_len: payload_len.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing len".to_string(),
        })?,
    })
}

fn parse_strict_u32(path: &Path, key: &str, v: &str) -> Result<u32, IntegrityError> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("invalid {key} {v:?}"),
        });
    }
    v.parse::<u32>().map_err(|_| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("invalid {key} {v:?}"),
    })
}

fn parse_strict_u64(path: &Path, key: &str, v: &str) -> Result<u64, IntegrityError> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("invalid {key} {v:?}"),
        });
    }
    v.parse::<u64>().map_err(|_| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("invalid {key} {v:?}"),
    })
}

fn verify_frame_raw<'a>(
    path: &Path,
    expected_schema: u32,
    raw: &'a [u8],
) -> Result<(FrameHeader, &'a [u8]), IntegrityError> {
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing header newline".to_string(),
        });
    };
    let head_str = std::str::from_utf8(&raw[..nl]).map_err(|e| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("header is not UTF-8: {e}"),
    })?;
    let header = parse_header_line(path, head_str.trim_end_matches('\r'))?;
    if header.schema != expected_schema {
        return Err(IntegrityError::UnsupportedSchema {
            path: path.to_path_buf(),
            got: header.schema,
            expected: expected_schema,
        });
    }
    let body = &raw[nl + 1..];
    let actual_crc = compute_frame_crc32(
        header.schema,
        header.generation,
        header.updated_epoch_s,
        body,
    );
    if actual_crc != header.crc32 {
        return Err(IntegrityError::CrcMismatch {
            path: path.to_path_buf(),
            expected: header.crc32,
            actual: actual_crc,
        });
    }
    if body.len() as u64 != header.payload_len {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!(
                "payload length mismatch: header len={}, actual {}",
                header.payload_len,
                body.len()
            ),
        });
    }
    Ok((header, body))
}

// ── FD-Verified Directory & Bounded Regular File I/O ─────────────────────────

/// Open a directory with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` and verify its `st_dev`.
pub(crate) fn open_dir_nofollow(
    dir: &Path,
    expected_st_dev: Option<u64>,
) -> Result<(File, u64), IntegrityError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|e| {
            let is_symlink_err = e.raw_os_error() == Some(libc::ELOOP)
                || (e.raw_os_error() == Some(libc::ENOTDIR)
                    && fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()));
            if is_symlink_err {
                IntegrityError::SymlinkRejected {
                    path: dir.to_path_buf(),
                }
            } else {
                IntegrityError::Io {
                    path: dir.to_path_buf(),
                    source: e.to_string(),
                }
            }
        })?;
    let meta = file.metadata().map_err(|e| IntegrityError::Io {
        path: dir.to_path_buf(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_dir() {
        return Err(IntegrityError::Io {
            path: dir.to_path_buf(),
            source: "path is not a directory".to_string(),
        });
    }
    let actual_dev = meta.dev();
    if let Some(expected_dev) = expected_st_dev
        && actual_dev != expected_dev
    {
        return Err(IntegrityError::MountBoundaryViolation {
            path: dir.to_path_buf(),
            expected_dev,
            actual_dev,
        });
    }
    Ok((file, actual_dev))
}

/// Verify via `O_DIRECTORY | O_NOFOLLOW` + `fstat` that `dir` is still a non-symlink directory
/// on `expected_st_dev` (zero TOCTOU).
pub fn verify_dir_st_dev(dir: &Path, expected_st_dev: u64) -> Result<(), IntegrityError> {
    let _ = open_dir_nofollow(dir, Some(expected_st_dev))?;
    Ok(())
}

/// Read a regular non-symlink file with a hard byte cap using `O_NOFOLLOW | O_NONBLOCK`
/// and `fstat` on the open descriptor (zero check-then-open TOCTOU).
pub fn read_regular_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, IntegrityError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(IntegrityError::SymlinkRejected {
                path: path.to_path_buf(),
            });
        }
        Err(e) => {
            return Err(IntegrityError::Io {
                path: path.to_path_buf(),
                source: e.to_string(),
            });
        }
    };

    let meta = file.metadata().map_err(|e| IntegrityError::Io {
        path: path.to_path_buf(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_file() {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "path is not a regular file".to_string(),
        });
    }
    if meta.len() > max_bytes {
        return Err(IntegrityError::TooLarge {
            path: path.to_path_buf(),
            size: meta.len(),
            limit: max_bytes,
        });
    }

    let cap = usize::try_from(meta.len().min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| IntegrityError::Io {
            path: path.to_path_buf(),
            source: e.to_string(),
        })?;
    if buf.len() as u64 > max_bytes {
        zeroize_bytes(&mut buf);
        return Err(IntegrityError::TooLarge {
            path: path.to_path_buf(),
            size: buf.len() as u64,
            limit: max_bytes,
        });
    }
    Ok(Some(buf))
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Atomically write `bytes` to `dir/filename`:
/// verify `dir` (`O_DIRECTORY | O_NOFOLLOW`) -> `open(.{filename}.{pid}.{seq}.tmp, O_CREAT|O_EXCL|O_NOFOLLOW)`
/// -> `fchmod(mode)` -> `write_all` -> `flush` -> `fsync(tmp)` -> `rename` -> `fsync(dir_fd)`.
///
/// Never calls `create_dir_all` (callers must create directories explicitly after verifying mount
/// boundaries) and always unlinks the staging temp file via an RAII guard on any failure.
pub fn atomic_write_file(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), IntegrityError> {
    atomic_write_file_on_dev(dir, filename, bytes, mode, None)
}

/// Same as [`atomic_write_file`], additionally enforcing `fstat(dir_fd).st_dev == expected_st_dev`
/// before creating the temp file and before `rename` (prevents writing onto rootfs if removable
/// storage is hot-unplugged or unmounted).
pub fn atomic_write_file_on_dev(
    dir: &Path,
    filename: &str,
    bytes: &[u8],
    mode: u32,
    expected_st_dev: Option<u64>,
) -> Result<(), IntegrityError> {
    if filename.is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\0')
    {
        return Err(IntegrityError::Io {
            path: dir.join(filename),
            source: format!("invalid filename {filename:?}"),
        });
    }

    let (dir_fd, dir_dev) = open_dir_nofollow(dir, expected_st_dev)?;
    let final_path = dir.join(filename);
    if let Ok(meta) = fs::symlink_metadata(&final_path)
        && meta.file_type().is_symlink()
    {
        return Err(IntegrityError::SymlinkRejected { path: final_path });
    }

    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{filename}.{}.{seq}.tmp", std::process::id()));

    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp_path)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                IntegrityError::SymlinkRejected {
                    path: tmp_path.clone(),
                }
            } else {
                IntegrityError::Io {
                    path: tmp_path.clone(),
                    source: e.to_string(),
                }
            }
        })?;
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

    let tmp_meta = f.metadata().map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    if tmp_meta.dev() != dir_dev {
        return Err(IntegrityError::MountBoundaryViolation {
            path: tmp_path,
            expected_dev: dir_dev,
            actual_dev: tmp_meta.dev(),
        });
    }

    // Explicitly apply permissions even if process umask intervened.
    // Ignore ONLY non-POSIX filesystem errors (e.g. FAT32 vfat returns EPERM/EINVAL/ENOTSUP).
    if let Err(e) = f.set_permissions(fs::Permissions::from_mode(mode))
        && !is_non_posix_chmod_error(&e)
    {
        return Err(IntegrityError::Io {
            path: tmp_path,
            source: format!("fchmod({mode:#o}) failed: {e}"),
        });
    }

    f.write_all(bytes).map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    f.flush().map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: e.to_string(),
    })?;
    fsync_file(&f).map_err(|e| IntegrityError::Io {
        path: tmp_path.clone(),
        source: format!("fsync failed: {e}"),
    })?;
    drop(f);

    // Re-verify target directory is still the exact same device before rename.
    let _ = open_dir_nofollow(dir, Some(dir_dev))?;

    fs::rename(&tmp_path, &final_path).map_err(|e| IntegrityError::Io {
        path: final_path.clone(),
        source: format!("rename failed: {e}"),
    })?;
    tmp_guard.disarm();

    fsync_fd(&dir_fd).map_err(|e| IntegrityError::Io {
        path: dir.to_path_buf(),
        source: format!("fsync parent dir failed: {e}"),
    })?;

    Ok(())
}

/// Double-buffered power-loss-safe save:
/// 1. Encode framed payload and enforce `encoded.len() <= max_bytes` BEFORE touching disk.
/// 2. If an existing valid `filename` is present, rotate it atomically into `filename.bak`
///    (so the previous known-good state survives even if power drops during step 3).
/// 3. Atomically write & fsync the new framed payload to `filename`.
pub fn save_double_buffered<T: Serialize>(
    dir: &Path,
    filename: &str,
    schema: u32,
    generation: u64,
    value: &T,
    mode: u32,
    max_bytes: u64,
) -> Result<FrameHeader, IntegrityError> {
    save_double_buffered_on_dev(
        dir, filename, schema, generation, value, mode, max_bytes, None,
    )
}

/// Same as [`save_double_buffered`], enforcing `expected_st_dev` on every directory/file write.
#[allow(clippy::too_many_arguments)]
pub fn save_double_buffered_on_dev<T: Serialize>(
    dir: &Path,
    filename: &str,
    schema: u32,
    generation: u64,
    value: &T,
    mode: u32,
    max_bytes: u64,
    expected_st_dev: Option<u64>,
) -> Result<FrameHeader, IntegrityError> {
    let (header, encoded_vec) = encode_framed(schema, generation, now_epoch_s(), value)?;
    let encoded = ZeroizingBytes::from_vec(encoded_vec);
    let primary_path = dir.join(filename);

    // P0-5: Enforce write-side size cap BEFORE rotating `.bak` or writing primary!
    if encoded.len() as u64 > max_bytes {
        return Err(IntegrityError::TooLarge {
            path: primary_path,
            size: encoded.len() as u64,
            limit: max_bytes,
        });
    }

    // Verify target directory and device boundary before touching `.bak` or primary.
    let (_, dir_dev) = open_dir_nofollow(dir, expected_st_dev)?;
    let enforced_dev = Some(expected_st_dev.unwrap_or(dir_dev));
    let bak_name = format!("{filename}.bak");

    // Rotate existing valid primary into `.bak` before replacing primary.
    if let Ok(Some(prev_vec)) = read_regular_bounded(&primary_path, max_bytes) {
        let prev_bytes = ZeroizingBytes::from_vec(prev_vec);
        if verify_frame_raw(&primary_path, schema, &prev_bytes).is_ok() {
            atomic_write_file_on_dev(dir, &bak_name, &prev_bytes, mode, enforced_dev)?;
        }
    }

    atomic_write_file_on_dev(dir, filename, &encoded, mode, enforced_dev)?;
    Ok(header)
}

/// Load a double-buffered `GLP1` file, automatically falling back to `.bak` on corruption.
pub fn load_double_buffered<T: DeserializeOwned>(
    dir: &Path,
    filename: &str,
    expected_schema: u32,
    max_bytes: u64,
) -> Result<DoubleBufferLoad<T>, IntegrityError> {
    load_double_buffered_validated(dir, filename, expected_schema, max_bytes, |_| Ok(()))
}

/// Load a double-buffered `GLP1` file with caller-supplied semantic validation `validate`.
///
/// If the primary file passes CRC32 + JSON parsing but fails `validate(&value)`, recovery
/// automatically falls back to `.bak` and validates `.bak` as well.
pub fn load_double_buffered_validated<T, F>(
    dir: &Path,
    filename: &str,
    expected_schema: u32,
    max_bytes: u64,
    mut validate: F,
) -> Result<DoubleBufferLoad<T>, IntegrityError>
where
    T: DeserializeOwned,
    F: FnMut(&T) -> Result<(), String>,
{
    let primary_path = dir.join(filename);
    let bak_path = dir.join(format!("{filename}.bak"));

    let primary_err = match read_regular_bounded(&primary_path, max_bytes) {
        Ok(Some(raw)) => {
            let bytes = ZeroizingBytes::from_vec(raw);
            match decode_framed::<T>(&primary_path, expected_schema, &bytes) {
                Ok((header, value)) => match validate(&value) {
                    Ok(()) => return Ok(DoubleBufferLoad::Primary { header, value }),
                    Err(reason) => Some(IntegrityError::ValidationFailed {
                        path: primary_path.clone(),
                        reason,
                    }),
                },
                Err(e) => Some(e),
            }
        }
        Ok(None) => None,
        Err(e) => Some(e),
    };

    match read_regular_bounded(&bak_path, max_bytes) {
        Ok(Some(raw)) => {
            let bak_bytes = ZeroizingBytes::from_vec(raw);
            let (header, value) = decode_framed::<T>(&bak_path, expected_schema, &bak_bytes)?;
            validate(&value).map_err(|reason| IntegrityError::ValidationFailed {
                path: bak_path.clone(),
                reason,
            })?;
            let reason = primary_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "primary file missing".to_string());
            Ok(DoubleBufferLoad::RecoveredFromBackup {
                header,
                value,
                primary_error: reason,
            })
        }
        Ok(None) => match primary_err {
            Some(e) => Err(e),
            None => Ok(DoubleBufferLoad::NotFound),
        },
        Err(bak_err) => Err(primary_err.unwrap_or(bak_err)),
    }
}

/// Flush a regular file descriptor to stable storage.
pub fn fsync_file(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if is_fullfsync_unsupported(&e) => fsync_fd(file),
        Err(e) => Err(e),
    }
}

pub(crate) fn fsync_fd(file: &File) -> io::Result<()> {
    let rc = unsafe { libc::fsync(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Flush a directory file descriptor to stable storage (rejects symlink directories).
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    let d = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    fsync_fd(&d)
}

#[allow(unreachable_patterns)]
fn is_fullfsync_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP)
    )
}

#[allow(unreachable_patterns)]
pub(crate) fn is_non_posix_chmod_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EPERM)
            | Some(libc::ENOTSUP)
            | Some(libc::EOPNOTSUPP)
            | Some(libc::ENOSYS)
            | Some(libc::EINVAL)
    )
}

// ── Minimal RFC 4648 Standard Base64 Codec (zero external deps) ──────────────

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(B64_ENC[(b0 >> 2) as usize] as char);
        out.push(B64_ENC[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("invalid base64 length {}", bytes.len()));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let total_chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let v0 = decode_b64_char(chunk[0])?;
        let v1 = decode_b64_char(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));

        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last {
                    return Err("unexpected base64 padding before end".to_string());
                }
                if (v1 & 0x0f) != 0 {
                    return Err("non-zero canonical base64 padding bits".to_string());
                }
            }
            (c2, b'=') => {
                if !is_last {
                    return Err("unexpected base64 padding before end".to_string());
                }
                let v2 = decode_b64_char(c2)?;
                if (v2 & 0x03) != 0 {
                    return Err("non-zero canonical base64 padding bits".to_string());
                }
                out.push((v1 << 4) | (v2 >> 2));
            }
            (b'=', _) => {
                return Err("malformed base64 padding".to_string());
            }
            (c2, c3) => {
                let v2 = decode_b64_char(c2)?;
                let v3 = decode_b64_char(c3)?;
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
    }
    Ok(out)
}

fn decode_b64_char(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(format!("invalid base64 byte 0x{other:02x}")),
    }
}
