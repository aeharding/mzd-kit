// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-safe anti-bootloop attempt counter persisted on the FAT32 `CMUBOOT` partition.
//!
//! Protocol:
//! 1. Before calling `SYS_init_module(oc_kexec.ko)`, the chainloader computes the next
//!    state with `remaining_attempts` decremented by 1 and `status=unsettled`.
//! 2. It writes the state to `cmu-boot.state.tmp`, calls `fsync` on the file descriptor,
//!    atomically `rename(2)`s it over `cmu-boot.state`, and calls `fsync` on the parent
//!    directory file descriptor.
//! 3. Once Greenlight OS boots healthy, it invokes `greenlight-boot settle` (or
//!    [`settle_boot`]), which atomically writes `status=settled` and restores
//!    `remaining_attempts = max_unsettled_boots`.
//! 4. If `max_unsettled_boots` consecutive boots crash before settling, `remaining_attempts`
//!    reaches `0` and the chainloader skips kexec, falling straight through to stock Mazda
//!    Connect so a broken kernel can NEVER bootloop the vehicle head unit.
//!
//! Compatibility note: Uses only classic POSIX `open`, `write`, `fsync`, and `rename`
//! syscalls — 100% compatible with stock Mazda Connect Linux 3.0.35 VFAT (`CONFIG_VFAT_FS=y`)
//! without relying on `renameat2` or `O_TMPFILE`.

use crate::manifest::{BootManifest, MAX_UNSETTLED_BOOTS_LIMIT};
use crate::sha256::Digest;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// State file stored at the root of the boot partition alongside `cmu-boot.toml`.
pub const DEFAULT_STATE_FILENAME: &str = "cmu-boot.state";
const TMP_STATE_FILENAME: &str = "cmu-boot.state.tmp";
const STATE_SCHEMA_V1: u32 = 1;
const MAX_STATE_BYTES: u64 = 4096;

/// Lifecycle state of the most recent chainload attempt.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum BootStatus {
    /// Target OS booted healthy and called `settle`.
    Settled,
    /// Chainloader decremented the counter and jumped; target OS has not settled yet.
    Unsettled,
}

impl BootStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Unsettled => "unsettled",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "settled" => Ok(Self::Settled),
            "unsettled" => Ok(Self::Unsettled),
            other => Err(format!("invalid status {other:?}")),
        }
    }
}

impl fmt::Display for BootStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Persisted anti-bootloop state record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootState {
    pub schema: u32,
    pub status: BootStatus,
    pub remaining_attempts: u32,
    pub max_attempts: u32,
    pub boot_count: u64,
    pub manifest_sha256: Option<Digest>,
    /// One-shot "Reboot to Stock Mazda" flag (`greenlight-boot skip-once`, Issue #29).
    /// Cleared automatically on the next ignition while exiting code `14` without burning
    /// `remaining_attempts`.
    pub skip_next_boot: bool,
}

/// Computed pre-kexec state transition (before persisting to disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptPlan {
    pub current_remaining: u32,
    pub next_state: BootState,
    pub reset_for_new_manifest: bool,
}

/// Anti-bootloop state machine errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    Exhausted { max_attempts: u32, boot_count: u64 },
    InvalidPolicy { reason: String },
    Corrupt { path: PathBuf, reason: String },
    Io { path: PathBuf, source: String },
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted {
                max_attempts,
                boot_count,
            } => write!(
                f,
                "anti-bootloop attempts exhausted (0/{max_attempts} remaining after {boot_count} boot(s)); falling through to stock"
            ),
            Self::InvalidPolicy { reason } => write!(
                f,
                "invalid anti-bootloop safety policy ({reason}); failing closed to stock"
            ),
            Self::Corrupt { path, reason } => write!(
                f,
                "corrupt anti-bootloop state file {} ({reason}); failing closed to stock",
                path.display()
            ),
            Self::Io { path, source } => write!(
                f,
                "I/O error accessing state file {}: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for StateError {}

impl BootState {
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("schema={}\n", self.schema));
        out.push_str(&format!("status={}\n", self.status.as_str()));
        out.push_str(&format!("remaining_attempts={}\n", self.remaining_attempts));
        out.push_str(&format!("max_attempts={}\n", self.max_attempts));
        out.push_str(&format!("boot_count={}\n", self.boot_count));
        if let Some(ref fp) = self.manifest_sha256 {
            out.push_str(&format!("manifest_sha256={}\n", fp.to_hex()));
        }
        if self.skip_next_boot {
            out.push_str("skip_next_boot=true\n");
        }
        out
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let mut seen_keys = BTreeSet::new();
        let mut schema: Option<u32> = None;
        let mut status: Option<BootStatus> = None;
        let mut remaining_attempts: Option<u32> = None;
        let mut max_attempts: Option<u32> = None;
        let mut boot_count: Option<u64> = None;
        let mut manifest_sha256: Option<Digest> = None;
        let mut skip_next_boot = false;

        for (idx, raw) in input.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!("line {}: expected key=value", idx + 1));
            };
            let k = k.trim();
            let v = v.trim();
            if !seen_keys.insert(k) {
                return Err(format!("line {}: duplicate state key {k:?}", idx + 1));
            }
            match k {
                "schema" => {
                    let s = v
                        .parse::<u32>()
                        .map_err(|_| format!("line {}: invalid schema {v:?}", idx + 1))?;
                    if s != STATE_SCHEMA_V1 {
                        return Err(format!("unsupported state schema {s}"));
                    }
                    schema = Some(s);
                }
                "status" => {
                    status = Some(BootStatus::parse(v)?);
                }
                "remaining_attempts" => {
                    remaining_attempts =
                        Some(v.parse::<u32>().map_err(|_| {
                            format!("line {}: invalid remaining_attempts", idx + 1)
                        })?);
                }
                "max_attempts" => {
                    max_attempts = Some(
                        v.parse::<u32>()
                            .map_err(|_| format!("line {}: invalid max_attempts", idx + 1))?,
                    );
                }
                "boot_count" => {
                    boot_count = Some(
                        v.parse::<u64>()
                            .map_err(|_| format!("line {}: invalid boot_count", idx + 1))?,
                    );
                }
                "manifest_sha256" => {
                    manifest_sha256 =
                        Some(Digest::from_hex(v).map_err(|e| {
                            format!("line {}: invalid manifest_sha256: {e}", idx + 1)
                        })?);
                }
                "skip_next_boot" => {
                    skip_next_boot = match v {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(format!(
                                "line {}: invalid skip_next_boot {other:?} (expected true/false)",
                                idx + 1
                            ));
                        }
                    };
                }
                other => return Err(format!("line {}: unknown state key {other:?}", idx + 1)),
            }
        }

        let schema = schema.ok_or_else(|| "missing `schema`".to_string())?;
        let status = status.ok_or_else(|| "missing `status`".to_string())?;
        let remaining_attempts =
            remaining_attempts.ok_or_else(|| "missing `remaining_attempts`".to_string())?;
        let max_attempts = max_attempts.ok_or_else(|| "missing `max_attempts`".to_string())?;
        let boot_count = boot_count.ok_or_else(|| "missing `boot_count`".to_string())?;
        if max_attempts == 0 {
            return Err("`max_attempts` must be >= 1".to_string());
        }
        if remaining_attempts > max_attempts {
            return Err(format!(
                "`remaining_attempts` ({remaining_attempts}) exceeds `max_attempts` ({max_attempts})"
            ));
        }

        Ok(Self {
            schema,
            status,
            remaining_attempts,
            max_attempts,
            boot_count,
            manifest_sha256,
            skip_next_boot,
        })
    }
}

pub fn state_file_path(boot_dir: &Path) -> PathBuf {
    boot_dir.join(DEFAULT_STATE_FILENAME)
}

/// Load `cmu-boot.state` if present. Returns `Ok(None)` when absent; fails closed
/// (`Err(StateError::Corrupt)`) if the file is a symlink, oversized, or unparseable.
pub fn load_state(boot_dir: &Path) -> Result<Option<BootState>, StateError> {
    let path = state_file_path(boot_dir);
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(StateError::Corrupt {
                path,
                reason: "state path is a symlink (rejected via O_NOFOLLOW)".to_string(),
            });
        }
        Err(e) => {
            return Err(StateError::Io {
                path,
                source: e.to_string(),
            });
        }
    };
    let meta = f.metadata().map_err(|e| StateError::Io {
        path: path.clone(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_file() {
        return Err(StateError::Corrupt {
            path,
            reason: "state path is not a regular file".to_string(),
        });
    }
    if meta.len() > MAX_STATE_BYTES {
        return Err(StateError::Corrupt {
            path,
            reason: format!("state file exceeds {MAX_STATE_BYTES} bytes"),
        });
    }

    let mut buf = Vec::new();
    f.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| StateError::Io {
            path: path.clone(),
            source: e.to_string(),
        })?;
    if buf.len() as u64 > MAX_STATE_BYTES {
        return Err(StateError::Corrupt {
            path,
            reason: format!("state file exceeds {MAX_STATE_BYTES} bytes"),
        });
    }
    let text = String::from_utf8(buf).map_err(|e| StateError::Corrupt {
        path: path.clone(),
        reason: format!("invalid UTF-8: {e}"),
    })?;
    let parsed = BootState::parse(&text).map_err(|reason| StateError::Corrupt { path, reason })?;
    Ok(Some(parsed))
}

/// Compute the next anti-bootloop state transition without writing to disk.
pub fn plan_next_attempt(
    existing: Option<&BootState>,
    manifest: &BootManifest,
) -> Result<AttemptPlan, StateError> {
    let max_attempts = manifest.safety.max_unsettled_boots;
    if max_attempts == 0 || max_attempts > MAX_UNSETTLED_BOOTS_LIMIT {
        return Err(StateError::InvalidPolicy {
            reason: format!(
                "max_unsettled_boots must be in 1..={MAX_UNSETTLED_BOOTS_LIMIT} (got {max_attempts})"
            ),
        });
    }
    let next_from_fresh = max_attempts
        .checked_sub(1)
        .ok_or_else(|| StateError::InvalidPolicy {
            reason: "max_unsettled_boots underflow".to_string(),
        })?;
    let fp = manifest.fingerprint();

    match existing {
        None => Ok(AttemptPlan {
            current_remaining: max_attempts,
            next_state: BootState {
                schema: STATE_SCHEMA_V1,
                status: BootStatus::Unsettled,
                remaining_attempts: next_from_fresh,
                max_attempts,
                boot_count: 1,
                manifest_sha256: Some(fp),
                skip_next_boot: false,
            },
            reset_for_new_manifest: false,
        }),
        Some(prev) => {
            let manifest_changed = prev
                .manifest_sha256
                .map(|old| !old.ct_eq(&fp))
                .unwrap_or(false);

            if manifest_changed {
                return Ok(AttemptPlan {
                    current_remaining: max_attempts,
                    next_state: BootState {
                        schema: STATE_SCHEMA_V1,
                        status: BootStatus::Unsettled,
                        remaining_attempts: next_from_fresh,
                        max_attempts,
                        boot_count: prev.boot_count.saturating_add(1),
                        manifest_sha256: Some(fp),
                        skip_next_boot: false,
                    },
                    reset_for_new_manifest: true,
                });
            }

            if prev.status == BootStatus::Settled {
                return Ok(AttemptPlan {
                    current_remaining: max_attempts,
                    next_state: BootState {
                        schema: STATE_SCHEMA_V1,
                        status: BootStatus::Unsettled,
                        remaining_attempts: next_from_fresh,
                        max_attempts,
                        boot_count: prev.boot_count.saturating_add(1),
                        manifest_sha256: Some(fp),
                        skip_next_boot: false,
                    },
                    reset_for_new_manifest: false,
                });
            }

            // Previous boot was unsettled.
            let current_remaining = prev.remaining_attempts.min(max_attempts);
            let Some(next_remaining) = current_remaining.checked_sub(1) else {
                return Err(StateError::Exhausted {
                    max_attempts: prev.max_attempts,
                    boot_count: prev.boot_count,
                });
            };

            Ok(AttemptPlan {
                current_remaining,
                next_state: BootState {
                    schema: STATE_SCHEMA_V1,
                    status: BootStatus::Unsettled,
                    remaining_attempts: next_remaining,
                    max_attempts,
                    boot_count: prev.boot_count.saturating_add(1),
                    manifest_sha256: Some(fp),
                    skip_next_boot: false,
                },
                reset_for_new_manifest: false,
            })
        }
    }
}

/// Atomically persist `state` to `<boot_dir>/cmu-boot.state` with full durability:
/// write temp file -> `fsync(tmp)` -> `rename(tmp, state)` -> `fsync(boot_dir)`.
pub fn save_state_atomic(boot_dir: &Path, state: &BootState) -> Result<(), StateError> {
    let content = state.serialize();
    atomic_write_and_fsync(
        boot_dir,
        TMP_STATE_FILENAME,
        DEFAULT_STATE_FILENAME,
        content.as_bytes(),
    )
    .map_err(|(path, source)| StateError::Io { path, source })
}

/// Mark the current boot healthy (`status=settled`, restoring `max_unsettled_boots`).
///
/// Called by Greenlight OS after bringing up core services (DRM + VIP watchdog).
pub fn settle_boot(boot_dir: &Path, manifest: &BootManifest) -> Result<BootState, StateError> {
    let prev_boot_count = match load_state(boot_dir) {
        Ok(Some(st)) => st.boot_count,
        Ok(None) | Err(StateError::Corrupt { .. }) => 0,
        Err(e) => return Err(e),
    };

    let settled = BootState {
        schema: STATE_SCHEMA_V1,
        status: BootStatus::Settled,
        remaining_attempts: manifest.safety.max_unsettled_boots,
        max_attempts: manifest.safety.max_unsettled_boots,
        boot_count: prev_boot_count,
        manifest_sha256: Some(manifest.fingerprint()),
        skip_next_boot: false,
    };
    save_state_atomic(boot_dir, &settled)?;
    Ok(settled)
}

/// Atomically arm the one-shot `skip_next_boot = true` escape hatch in `cmu-boot.state`
/// (`Settings -> System -> Reboot to Stock Mazda`, Issue #29) without burning `remaining_attempts`.
///
/// Fails closed if an existing `cmu-boot.state` is corrupt or a symlink.
pub fn request_skip_once(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<BootState, StateError> {
    let next = match load_state(boot_dir)? {
        Some(mut prev) => {
            prev.skip_next_boot = true;
            prev
        }
        None => BootState {
            schema: STATE_SCHEMA_V1,
            status: BootStatus::Settled,
            remaining_attempts: manifest.safety.max_unsettled_boots,
            max_attempts: manifest.safety.max_unsettled_boots,
            boot_count: 0,
            manifest_sha256: Some(manifest.fingerprint()),
            skip_next_boot: true,
        },
    };
    save_state_atomic(boot_dir, &next)?;
    Ok(next)
}

/// Atomically clear `skip_next_boot` after consuming the one-shot skip on boot,
/// preserving `status`, `remaining_attempts`, `max_attempts`, `boot_count`, and `manifest_sha256`.
pub fn clear_skip_once(boot_dir: &Path, state: &BootState) -> Result<BootState, StateError> {
    let mut cleared = state.clone();
    cleared.skip_next_boot = false;
    save_state_atomic(boot_dir, &cleared)?;
    Ok(cleared)
}

/// Shared crash-safe atomic write helper (`write -> fsync(file) -> rename -> fsync(parent_dir)`).
pub(crate) fn atomic_write_and_fsync(
    dir: &Path,
    tmp_name: &str,
    final_name: &str,
    bytes: &[u8],
) -> Result<(), (PathBuf, String)> {
    let tmp_path = dir.join(tmp_name);
    let final_path = dir.join(final_name);

    // Unlink any stale temp file or symlink before exclusive O_NOFOLLOW creation.
    let _ = fs::remove_file(&tmp_path);

    {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp_path)
            .map_err(|e| (tmp_path.clone(), e.to_string()))?;
        f.write_all(bytes)
            .map_err(|e| (tmp_path.clone(), e.to_string()))?;
        f.flush().map_err(|e| (tmp_path.clone(), e.to_string()))?;
        fsync_file(&f).map_err(|e| (tmp_path.clone(), format!("fsync file failed: {e}")))?;
    }

    fs::rename(&tmp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        (final_path.clone(), format!("rename failed: {e}"))
    })?;

    fsync_dir(dir).map_err(|e| (dir.to_path_buf(), format!("fsync parent dir failed: {e}")))?;
    Ok(())
}

/// Flush a regular file descriptor to stable storage.
pub(crate) fn fsync_file(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        Err(e) if is_fullfsync_unsupported(&e) => {
            let rc = unsafe { libc::fsync(file.as_raw_fd()) };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
        Err(e) => Err(e),
    }
}

/// Flush a directory file descriptor to stable storage so renames survive abrupt power loss.
pub(crate) fn fsync_dir(dir: &Path) -> io::Result<()> {
    let d = File::open(dir)?;
    let rc = unsafe { libc::fsync(d.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unreachable_patterns)]
fn is_fullfsync_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EINVAL) | Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP)
    )
}
