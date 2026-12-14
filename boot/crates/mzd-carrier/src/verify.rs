// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming SHA-256 payload verification with `openat(..., O_NOFOLLOW)` containment.
//!
//! Guarantees:
//! - Every payload path in `cmu-boot.toml` is opened step-by-step from an open `boot_dir`
//!   directory descriptor via `openat(O_NOFOLLOW | O_CLOEXEC)` — closing check-then-open
//!   symlink TOCTOU races (100% Linux 3.0.35 compatible; `openat` landed in Linux 2.6.16).
//! - Rejects empty (0-byte) payloads, non-regular files (dirs/FIFOs/devices), and enforces
//!   strict per-payload size caps (`dtb <= 4 MiB`, `kexec_module <= 64 MiB`,
//!   `kernel <= 64 MiB`, `initramfs <= 256 MiB`).
//! - Uses fallible `try_reserve_exact` when loading `kexec_module` into memory so OOM falls
//!   through cleanly to stock Mazda Connect instead of aborting.

use crate::manifest::{BootManifest, KexecMode, PayloadKind, SafeRelPath};
use crate::sha256::{Digest, Sha256};
use crate::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES,
    StagedPayloadPlan, plan_staged_payload, plan_staged_payload_from_slices,
};
use std::ffi::CString;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// Maximum decoupled `oc_kexec_jump.ko` size accepted into memory (512 KiB).
pub const MAX_KEXEC_MODULE_BYTES: u64 = MAX_STAGED_JUMP_MODULE_BYTES;
/// Maximum `zImage` kernel size (64 MiB).
pub const MAX_KERNEL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum compiled Device Tree Blob size (4 MiB).
pub const MAX_DTB_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum `initramfs.cpio.gz` / `initramfs.cpio.xz` size (256 MiB).
pub const MAX_INITRAMFS_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum `#38` Stage 1 bare-metal SPL size (256 KiB).
pub const MAX_STAGE1_BIN_BYTES: u64 = 256 * 1024;
/// Maximum `#37` Stock-`3.0.35` Stage 2 overlay size (12 MiB).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// ELF magic (`\x7fELF`) required at offset 0 for `kexec_module` (`oc_kexec.ko`).
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// Flattened Device Tree (FDT) big-endian magic (`0xd00dfeed`) required at offset 0 for `dtb`.
pub const FDT_MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// ARM Linux `zImage` little-endian magic (`0x016f2818`) at byte offset `0x24` (36..40).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = [0x18, 0x28, 0x6f, 0x01];
/// Legacy U-Boot `uImage` big-endian magic (`0x27051956`) at offset 0 (also accepted for `kernel`).
pub const UIMAGE_MAGIC_BE: [u8; 4] = [0x27, 0x05, 0x19, 0x56];

/// Validate payload binary header magic (ELF for `kexec_module`, FDT for `dtb`,
/// ARM `zImage`/`uImage` for `kernel`) from the first >= 40 bytes of the file.
pub fn validate_payload_magic(
    kind: PayloadKind,
    rel: &SafeRelPath,
    header: &[u8],
) -> Result<(), VerifyError> {
    match kind {
        PayloadKind::KexecModule => {
            if header.len() >= 4 && header[..4] == ELF_MAGIC {
                Ok(())
            } else {
                Err(VerifyError::InvalidMagic {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected: "ELF header (\\x7fELF)",
                })
            }
        }
        PayloadKind::Dtb => {
            if header.len() >= 4 && header[..4] == FDT_MAGIC {
                Ok(())
            } else {
                Err(VerifyError::InvalidMagic {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected: "FDT DTB magic (0xd00dfeed)",
                })
            }
        }
        PayloadKind::Kernel => {
            let is_arm_zimage = header.len() >= ARM_ZIMAGE_MAGIC_OFFSET + 4
                && header[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
                    == ARM_ZIMAGE_MAGIC_LE;
            let is_uimage = header.len() >= 4 && header[..4] == UIMAGE_MAGIC_BE;
            if is_arm_zimage || is_uimage {
                Ok(())
            } else {
                Err(VerifyError::InvalidMagic {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected: "ARM zImage magic (0x016f2818 @ 0x24) or uImage magic (0x27051956)",
                })
            }
        }
        PayloadKind::Stage1Bin => {
            let is_arm_zimage = header.len() >= ARM_ZIMAGE_MAGIC_OFFSET + 4
                && header[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
                    == ARM_ZIMAGE_MAGIC_LE;
            if is_arm_zimage {
                Ok(())
            } else {
                Err(VerifyError::InvalidMagic {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected: "Stage 1 ARM zImage header (0x016f2818 @ 0x24)",
                })
            }
        }
        PayloadKind::Stage2Overlay => {
            let is_gzip = header.len() >= 2 && header[0] == 0x1f && header[1] == 0x8b;
            let is_cpio =
                header.len() >= 6 && (&header[..6] == b"070701" || &header[..6] == b"070702");
            if is_gzip || is_cpio {
                Ok(())
            } else {
                Err(VerifyError::InvalidMagic {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected: "gzip (1f 8b) or newc CPIO (070701/070702)",
                })
            }
        }
        PayloadKind::Initramfs | PayloadKind::MzdBootInitramfs | PayloadKind::SlotInitramfs => {
            Ok(())
        }
    }
}

/// Stream-hash a reader while capturing up to the first 64 header bytes in a single pass.
fn hash_reader_with_header<R: Read>(reader: &mut R) -> io::Result<(Digest, u64, [u8; 64], usize)> {
    let mut hasher = Sha256::new();
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 64 * 1024];
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hasher.finalize(), total, header, header_len))
}

/// Return the hard safety size cap for a given payload slot.
pub fn max_bytes_for_payload(kind: PayloadKind) -> u64 {
    max_bytes_for_manifest_payload(kind, KexecMode::Staged)
}

/// Return the hard safety size cap for a payload slot under a specific [`KexecMode`].
pub fn max_bytes_for_manifest_payload(kind: PayloadKind, _mode: KexecMode) -> u64 {
    match kind {
        PayloadKind::KexecModule => MAX_STAGED_JUMP_MODULE_BYTES,
        PayloadKind::Kernel => MAX_KERNEL_BYTES,
        PayloadKind::Dtb => MAX_DTB_BYTES,
        PayloadKind::Stage1Bin => MAX_STAGE1_BIN_BYTES,
        PayloadKind::Stage2Overlay => MAX_STAGE2_OVERLAY_BYTES,
        PayloadKind::Initramfs | PayloadKind::MzdBootInitramfs | PayloadKind::SlotInitramfs => {
            MAX_INITRAMFS_BYTES
        }
    }
}

/// Verified metadata for a single chainload payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPayload {
    pub kind: PayloadKind,
    pub rel_path: SafeRelPath,
    pub resolved_path: PathBuf,
    pub size_bytes: u64,
    pub sha256: Digest,
}

/// Complete integrity verification report for all 4 payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub payloads: Vec<VerifiedPayload>,
    pub total_bytes: u64,
}

/// Failure during payload resolution or SHA-256 verification (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    Missing {
        kind: PayloadKind,
        path: PathBuf,
    },
    SymlinkRejected {
        kind: PayloadKind,
        path: PathBuf,
    },
    NotRegularFile {
        kind: PayloadKind,
        path: PathBuf,
    },
    EscapesBootDir {
        kind: PayloadKind,
        path: PathBuf,
    },
    EmptyPayload {
        kind: PayloadKind,
        rel_path: String,
    },
    TooLarge {
        kind: PayloadKind,
        size: u64,
        limit: u64,
    },
    InvalidMagic {
        kind: PayloadKind,
        rel_path: String,
        expected: &'static str,
    },
    HashMismatch {
        kind: PayloadKind,
        rel_path: String,
        expected: Digest,
        actual: Digest,
    },
    Io {
        kind: PayloadKind,
        path: PathBuf,
        source: String,
    },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { kind, path } => {
                write!(f, "missing payload `{kind}` at {}", path.display())
            }
            Self::SymlinkRejected { kind, path } => {
                write!(
                    f,
                    "symlink rejected while resolving payload `{kind}` at {}",
                    path.display()
                )
            }
            Self::NotRegularFile { kind, path } => {
                write!(
                    f,
                    "payload `{kind}` at {} is not a regular file",
                    path.display()
                )
            }
            Self::EscapesBootDir { kind, path } => {
                write!(
                    f,
                    "payload `{kind}` at {} escapes boot directory root",
                    path.display()
                )
            }
            Self::EmptyPayload { kind, rel_path } => {
                write!(f, "payload `{kind}` ({rel_path}) is empty (0 bytes)")
            }
            Self::TooLarge { kind, size, limit } => {
                write!(
                    f,
                    "payload `{kind}` size {size} bytes exceeds safety limit of {limit} bytes"
                )
            }
            Self::InvalidMagic {
                kind,
                rel_path,
                expected,
            } => write!(
                f,
                "invalid binary header magic for `{kind}` ({rel_path}): expected {expected}"
            ),
            Self::HashMismatch {
                kind,
                rel_path,
                expected,
                actual,
            } => write!(
                f,
                "SHA-256 mismatch for `{kind}` ({rel_path}): expected {expected}, got {actual}"
            ),
            Self::Io { kind, path, source } => {
                write!(
                    f,
                    "I/O error verifying `{kind}` at {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for VerifyError {}

/// Open `rel` strictly inside `boot_dir` via step-by-step `openat(O_NOFOLLOW | O_CLOEXEC)`
/// with zero check-then-open symlink TOCTOU window, returning `(File, canonical_path)`.
pub fn open_contained_file(
    boot_dir: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
) -> Result<(File, PathBuf), VerifyError> {
    let canon_root = fs::canonicalize(boot_dir).map_err(|e| VerifyError::Io {
        kind,
        path: boot_dir.to_path_buf(),
        source: e.to_string(),
    })?;

    let c_root =
        CString::new(canon_root.to_string_lossy().as_bytes()).map_err(|_| VerifyError::Io {
            kind,
            path: canon_root.clone(),
            source: "boot_dir contains NUL".to_string(),
        })?;
    let root_raw = unsafe {
        libc::open(
            c_root.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(VerifyError::Io {
            kind,
            path: canon_root,
            source: io::Error::last_os_error().to_string(),
        });
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };

    let segments: Vec<&str> = rel.segments().collect();
    let mut cur_path = canon_root.clone();

    for (idx, seg) in segments.iter().enumerate() {
        cur_path.push(seg);
        let is_last = idx + 1 == segments.len();
        let c_seg = CString::new(*seg).map_err(|_| VerifyError::Io {
            kind,
            path: cur_path.clone(),
            source: "segment contains NUL".to_string(),
        })?;

        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };

        let next_raw = unsafe { libc::openat(dir_fd.as_raw_fd(), c_seg.as_ptr(), flags) };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            return Err(classify_openat_error(kind, &cur_path, &err));
        }

        if is_last {
            let file = unsafe { File::from_raw_fd(next_raw) };
            let meta = file.metadata().map_err(|e| VerifyError::Io {
                kind,
                path: cur_path.clone(),
                source: e.to_string(),
            })?;
            if !meta.file_type().is_file() {
                return Err(VerifyError::NotRegularFile {
                    kind,
                    path: cur_path,
                });
            }
            if !cur_path.starts_with(&canon_root) {
                return Err(VerifyError::EscapesBootDir {
                    kind,
                    path: cur_path,
                });
            }
            return Ok((file, cur_path));
        } else {
            dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        }
    }

    Err(VerifyError::Missing {
        kind,
        path: cur_path,
    })
}

fn classify_openat_error(kind: PayloadKind, path: &Path, err: &io::Error) -> VerifyError {
    match err.raw_os_error() {
        Some(libc::ENOENT) => VerifyError::Missing {
            kind,
            path: path.to_path_buf(),
        },
        Some(libc::ELOOP) => VerifyError::SymlinkRejected {
            kind,
            path: path.to_path_buf(),
        },
        Some(libc::ENOTDIR) => {
            if fs::symlink_metadata(path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                VerifyError::SymlinkRejected {
                    kind,
                    path: path.to_path_buf(),
                }
            } else {
                VerifyError::NotRegularFile {
                    kind,
                    path: path.to_path_buf(),
                }
            }
        }
        _ => VerifyError::Io {
            kind,
            path: path.to_path_buf(),
            source: err.to_string(),
        },
    }
}

/// Resolve `rel` strictly inside `boot_dir`, rejecting symlinks, non-files, and escapes.
pub fn resolve_contained_file(
    boot_dir: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
) -> Result<PathBuf, VerifyError> {
    let (_file, path) = open_contained_file(boot_dir, kind, rel)?;
    Ok(path)
}

/// Verify all 4 payloads using streaming 64 KiB SHA-256 (zero large allocations).
pub fn verify_all_streaming(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<VerificationReport, VerifyError> {
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;

    for (kind, rel, expected) in manifest.payloads() {
        let limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        let (file, resolved) = open_contained_file(boot_dir, kind, rel)?;
        let meta = file.metadata().map_err(|e| VerifyError::Io {
            kind,
            path: resolved.clone(),
            source: e.to_string(),
        })?;
        if meta.len() == 0 {
            return Err(VerifyError::EmptyPayload {
                kind,
                rel_path: rel.as_str().to_string(),
            });
        }
        if meta.len() > limit {
            return Err(VerifyError::TooLarge {
                kind,
                size: meta.len(),
                limit,
            });
        }
        let mut bounded = file.take(limit + 1);
        let (actual, size_bytes, header, header_len) = hash_reader_with_header(&mut bounded)
            .map_err(|e| VerifyError::Io {
                kind,
                path: resolved.clone(),
                source: e.to_string(),
            })?;
        if size_bytes == 0 {
            return Err(VerifyError::EmptyPayload {
                kind,
                rel_path: rel.as_str().to_string(),
            });
        }
        if size_bytes > limit {
            return Err(VerifyError::TooLarge {
                kind,
                size: size_bytes,
                limit,
            });
        }
        if !actual.ct_eq(&expected) {
            return Err(VerifyError::HashMismatch {
                kind,
                rel_path: rel.as_str().to_string(),
                expected,
                actual,
            });
        }
        validate_payload_magic(kind, rel, &header[..header_len])?;
        total_bytes = total_bytes.saturating_add(size_bytes);
        verified.push(VerifiedPayload {
            kind,
            rel_path: rel.clone(),
            resolved_path: resolved,
            size_bytes,
            sha256: actual,
        });
    }

    validate_staged_preflight(boot_dir, manifest)?;

    Ok(VerificationReport {
        payloads: verified,
        total_bytes,
    })
}

fn map_staged_preflight_error(
    boot_dir: &Path,
    manifest: &BootManifest,
    err: crate::stager::StageError,
) -> VerifyError {
    match err {
        crate::stager::StageError::InvalidSize { payload_bytes, .. } => {
            if payload_bytes > MAX_STAGED_PAYLOAD_BYTES as u64 {
                VerifyError::TooLarge {
                    kind: PayloadKind::Kernel,
                    size: payload_bytes,
                    limit: MAX_STAGED_PAYLOAD_BYTES as u64,
                }
            } else {
                VerifyError::InvalidMagic {
                    kind: PayloadKind::Kernel,
                    rel_path: manifest.kernel.as_str().to_string(),
                    expected: "staged zImage+dtb payload >= 4096 bytes",
                }
            }
        }
        crate::stager::StageError::InvalidZimageHeader(_) => VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            rel_path: manifest.kernel.as_str().to_string(),
            expected: "ARM zImage magic (0x016f2818 @ 0x24) required by oc_kexec_jump.ko",
        },
        other => VerifyError::Io {
            kind: PayloadKind::Kernel,
            path: manifest.kernel.join_under(boot_dir),
            source: format!(
                "{other} (staged payload must be {MIN_STAGED_PAYLOAD_BYTES}..={MAX_STAGED_PAYLOAD_BYTES} bytes)"
            ),
        },
    }
}

/// Validate `zImage` + `dtb` staging compatibility in `KexecMode::Staged` before Step 5
/// (zero `/dev/mem` touches; catches non-ARM-zImage or >64 MiB / <4 KiB combined payload early).
fn validate_staged_preflight(boot_dir: &Path, manifest: &BootManifest) -> Result<(), VerifyError> {
    let (mut kfile, _) = open_contained_file(boot_dir, PayloadKind::Kernel, &manifest.kernel)?;
    let (mut dfile, _) = open_contained_file(boot_dir, PayloadKind::Dtb, &manifest.dtb)?;
    plan_staged_payload(&mut kfile, &mut dfile)
        .map(|_| ())
        .map_err(|err| map_staged_preflight_error(boot_dir, manifest, err))
}

/// SHA-256-verified in-memory `kernel` + `dtb` (+ optional external `initramfs`) buffers
/// prepared for zero-TOCTOU, single-pass DDR3 staging in `KexecMode::Staged`.
#[derive(Debug, Clone)]
pub struct StagedBootBuffers {
    pub kernel_bytes: Vec<u8>,
    pub dtb_bytes: Vec<u8>,
    pub initramfs_bytes: Option<Vec<u8>>,
    pub plan: StagedPayloadPlan,
}

/// Result of [`verify_and_load_boot_payloads`] for live `execute_boot()`.
#[derive(Debug)]
pub struct VerifiedBootPayloads {
    /// Payloads cryptographically verified with SHA-256 during this boot.
    pub report: VerificationReport,
    /// Exact verified bytes of `oc_kexec_jump.ko` (zero-TOCTOU).
    pub module_bytes: Vec<u8>,
    /// Pre-verified RAM buffers for `GLK2` cached staging (`kernel_bytes` + `dtb_bytes` + `plan`).
    pub staged_buffers: StagedBootBuffers,
    /// Contained canonical path of optional `manifest.initramfs` (`None` in 3-payload manifests).
    pub initramfs_path: Option<PathBuf>,
}

/// Verify and load active boot payloads in a single RAM pass for `GLK2` `execute_boot()`:
/// - Verifies `kexec_module`, `kernel`, `dtb`, and optional external `initramfs` in a SINGLE pass
///   into fallibly-reserved RAM buffers (eliminating redundant SD reads, duplicate SHA-256 passes,
///   and TOCTOU windows).
/// - When `manifest.initramfs` is declared (e.g. `--fastboot-emmc-boot1` bundles), verifies its
///   SHA-256 digest and keeps the verified bytes in RAM so `GLK2` can stage it alongside `zImage ||
///   patched_dtb` with `/chosen/linux,initrd-{start,end}` (Phase 5 P1).
pub fn verify_and_load_boot_payloads(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<VerifiedBootPayloads, VerifyError> {
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;
    let mut kexec_bytes: Option<Vec<u8>> = None;
    let mut kernel_bytes: Option<Vec<u8>> = None;
    let mut dtb_bytes: Option<Vec<u8>> = None;
    let mut initramfs_bytes: Option<Vec<u8>> = None;
    let mut initramfs_path: Option<PathBuf> = None;

    for (kind, rel, expected) in manifest.payloads() {
        let base_limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        // External initramfs staged inside the 64 MiB GLK2 DDR3 window cannot exceed 64 MiB.
        let limit = if kind == PayloadKind::Initramfs {
            base_limit.min(MAX_STAGED_PAYLOAD_BYTES as u64)
        } else {
            base_limit
        };
        let (file, resolved) = open_contained_file(boot_dir, kind, rel)?;
        let meta = file.metadata().map_err(|e| VerifyError::Io {
            kind,
            path: resolved.clone(),
            source: e.to_string(),
        })?;
        if meta.len() == 0 {
            return Err(VerifyError::EmptyPayload {
                kind,
                rel_path: rel.as_str().to_string(),
            });
        }
        if meta.len() > limit {
            return Err(VerifyError::TooLarge {
                kind,
                size: meta.len(),
                limit,
            });
        }

        // Install/Two-Stage-only payloads are not loaded into `GLK2` Live-USB Try RAM:
        // stream-verify their SHA-256 & header magic in a 64 KiB heap buffer!
        if matches!(
            kind,
            PayloadKind::MzdBootInitramfs
                | PayloadKind::Stage1Bin
                | PayloadKind::Stage2Overlay
                | PayloadKind::SlotInitramfs
        ) {
            let mut bounded = file.take(limit + 1);
            let (actual, size_bytes, header, header_len) = hash_reader_with_header(&mut bounded)
                .map_err(|e| VerifyError::Io {
                    kind,
                    path: resolved.clone(),
                    source: e.to_string(),
                })?;
            if size_bytes == 0 {
                return Err(VerifyError::EmptyPayload {
                    kind,
                    rel_path: rel.as_str().to_string(),
                });
            }
            if size_bytes > limit {
                return Err(VerifyError::TooLarge {
                    kind,
                    size: size_bytes,
                    limit,
                });
            }
            if !actual.ct_eq(&expected) {
                return Err(VerifyError::HashMismatch {
                    kind,
                    rel_path: rel.as_str().to_string(),
                    expected,
                    actual,
                });
            }
            validate_payload_magic(kind, rel, &header[..header_len])?;
            total_bytes = total_bytes.saturating_add(size_bytes);
            verified.push(VerifiedPayload {
                kind,
                rel_path: rel.clone(),
                resolved_path: resolved,
                size_bytes,
                sha256: actual,
            });
            continue;
        }

        let cap = usize::try_from(meta.len()).map_err(|_| VerifyError::TooLarge {
            kind,
            size: meta.len(),
            limit,
        })?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(cap).map_err(|e| VerifyError::Io {
            kind,
            path: resolved.clone(),
            source: format!("fallible allocation of {cap} bytes failed: {e}"),
        })?;
        file.take(limit + 1)
            .read_to_end(&mut buf)
            .map_err(|e| VerifyError::Io {
                kind,
                path: resolved.clone(),
                source: e.to_string(),
            })?;
        if buf.is_empty() {
            return Err(VerifyError::EmptyPayload {
                kind,
                rel_path: rel.as_str().to_string(),
            });
        }
        if buf.len() as u64 > limit {
            return Err(VerifyError::TooLarge {
                kind,
                size: buf.len() as u64,
                limit,
            });
        }
        let actual = Sha256::hash_bytes(&buf);
        let size_bytes = buf.len() as u64;
        if !actual.ct_eq(&expected) {
            return Err(VerifyError::HashMismatch {
                kind,
                rel_path: rel.as_str().to_string(),
                expected,
                actual,
            });
        }
        validate_payload_magic(kind, rel, &buf)?;
        match kind {
            PayloadKind::KexecModule => kexec_bytes = Some(buf),
            PayloadKind::Kernel => kernel_bytes = Some(buf),
            PayloadKind::Dtb => dtb_bytes = Some(buf),
            PayloadKind::Initramfs => {
                initramfs_path = Some(resolved.clone());
                initramfs_bytes = Some(buf);
            }
            PayloadKind::MzdBootInitramfs
            | PayloadKind::Stage1Bin
            | PayloadKind::Stage2Overlay
            | PayloadKind::SlotInitramfs => unreachable!("handled via streaming path above"),
        }

        total_bytes = total_bytes.saturating_add(size_bytes);
        verified.push(VerifiedPayload {
            kind,
            rel_path: rel.clone(),
            resolved_path: resolved,
            size_bytes,
            sha256: actual,
        });
    }

    let module_bytes = kexec_bytes.expect("PayloadKind::KexecModule is always verified");
    let kb = kernel_bytes.expect("PayloadKind::Kernel is always verified");
    let db = dtb_bytes.expect("PayloadKind::Dtb is always verified");
    let plan = plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(boot_dir, manifest, err))?;

    Ok(VerifiedBootPayloads {
        report: VerificationReport {
            payloads: verified,
            total_bytes,
        },
        module_bytes,
        staged_buffers: StagedBootBuffers {
            kernel_bytes: kb,
            dtb_bytes: db,
            initramfs_bytes,
            plan,
        },
        initramfs_path,
    })
}
