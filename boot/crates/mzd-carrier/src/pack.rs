// SPDX-License-Identifier: GPL-3.0-or-later
//! FAT32 `CMUBOOT` SD-card packer (`mzd-carrier pack`).
//!
//! Copies (or hashes in place) the 4 mandatory payloads (`kexec_module`, `kernel`,
//! `dtb`, `initramfs`), computes streaming SHA-256 digests, writes a schema-v1
//! `cmu-boot.toml`, resets `cmu-boot.state` to `settled`, and immediately runs a
//! full disk verification pass to prove the packed directory is valid.

use crate::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, KexecMode, MANIFEST_SCHEMA_V1, ManifestError,
    PayloadKind, SafeRelPath, SafetyPolicy, Sha256Manifest,
};
use crate::sha256::{Digest, Sha256};
use crate::state::{self, BootState, StateError};
use crate::verify::{self, VerificationReport, VerifyError};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const COPY_BUF_LEN: usize = 64 * 1024;
const TMP_MANIFEST_FILENAME: &str = "cmu-boot.toml.tmp";

/// Resolved source paths for the 4 payloads before packing.
#[derive(Debug, Clone)]
pub struct DiscoveredArtifacts {
    pub kexec_module: PathBuf,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: PathBuf,
}

/// Resolved source paths when `initramfs` is optional (e.g. `KexecMode::Staged` with initramfs
/// embedded inside `zImage` via `CONFIG_INITRAMFS_SOURCE`).
#[derive(Debug, Clone)]
pub struct DiscoveredArtifactsOptional {
    pub kexec_module: PathBuf,
    pub kernel: PathBuf,
    pub dtb: PathBuf,
    pub initramfs: Option<PathBuf>,
}

/// Resolve the effective [`KexecMode`] (always `KexecMode::Staged` in GLK2).
pub fn resolve_kexec_mode(explicit: Option<KexecMode>, _kexec_module_src: &Path) -> KexecMode {
    explicit.unwrap_or(KexecMode::Staged)
}

/// Options controlling `mzd-carrier pack`.
#[derive(Debug, Clone)]
pub struct PackOptions {
    pub out_dir: PathBuf,
    pub name: String,
    pub board: String,
    pub cmdline: Option<String>,
    /// Optional explicit kexec mode (`None` defaults to `KexecMode::Staged`).
    pub kexec_mode: Option<KexecMode>,
    pub safety: SafetyPolicy,
    pub kexec_module_src: PathBuf,
    pub kernel_src: PathBuf,
    pub dtb_src: PathBuf,
    /// Optional standalone initramfs source path (`PathBuf::new()` omits standalone initramfs
    /// on FAT32 `CMUBOOT`, standard for single-pass LZ4 `zImage` builds).
    pub initramfs_src: PathBuf,
    /// Subdirectory inside `out_dir` where payloads are copied (default `"boot"`).
    pub boot_subdir: String,
    /// If true, payloads already reside under `out_dir` and are hashed in place.
    pub in_place: bool,
}

/// Summary returned after packing and re-verifying a `CMUBOOT` directory.
#[derive(Debug)]
pub struct PackResult {
    pub manifest_path: PathBuf,
    pub manifest: BootManifest,
    pub report: VerificationReport,
    pub state: BootState,
}

#[derive(Debug)]
pub enum PackError {
    Discovery(String),
    InvalidInput(String),
    Manifest(ManifestError),
    Verify(VerifyError),
    State(StateError),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Discovery(s) => write!(f, "artifact discovery failed: {s}"),
            Self::InvalidInput(s) => write!(f, "invalid pack input: {s}"),
            Self::Manifest(e) => write!(f, "manifest error: {e}"),
            Self::Verify(e) => write!(f, "post-pack verification failed: {e}"),
            Self::State(e) => write!(f, "state initialization failed: {e}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for PackError {}

/// Auto-discover standard build outputs in an artifact directory.
///
/// Any explicitly supplied override takes precedence; missing slots are resolved from
/// `artifact_dir` (and `artifact_dir/boot` if present). Fails with an explicit candidate
/// list if a slot is missing or ambiguous.
pub fn discover_artifacts(
    artifact_dir: &Path,
    kexec_override: Option<PathBuf>,
    kernel_override: Option<PathBuf>,
    dtb_override: Option<PathBuf>,
    initramfs_override: Option<PathBuf>,
) -> Result<DiscoveredArtifacts, PackError> {
    let found = discover_artifacts_optional(
        artifact_dir,
        kexec_override,
        kernel_override,
        dtb_override,
        initramfs_override,
        false,
        false,
    )?;
    let initramfs = found.initramfs.ok_or_else(|| {
        PackError::Discovery(format!(
            "no `initramfs` artifact found in {} (pass --initramfs explicitly)",
            artifact_dir.display()
        ))
    })?;
    Ok(DiscoveredArtifacts {
        kexec_module: found.kexec_module,
        kernel: found.kernel,
        dtb: found.dtb,
        initramfs,
    })
}

/// Auto-discover build outputs with optional standalone `initramfs` handling for `KexecMode::Staged`:
/// - `omit_initramfs == true`: skips initramfs discovery entirely (`initramfs = None`).
/// - `allow_missing_initramfs == true`: returns `initramfs = None` if no standalone initramfs
///   archive is present in `artifact_dir` (still rejects ambiguous multiple matches).
pub fn discover_artifacts_optional(
    artifact_dir: &Path,
    kexec_override: Option<PathBuf>,
    kernel_override: Option<PathBuf>,
    dtb_override: Option<PathBuf>,
    initramfs_override: Option<PathBuf>,
    omit_initramfs: bool,
    allow_missing_initramfs: bool,
) -> Result<DiscoveredArtifactsOptional, PackError> {
    let mut files = Vec::new();
    collect_regular_files(artifact_dir, &mut files)?;
    let boot_sub = artifact_dir.join("boot");
    if boot_sub.is_dir() {
        collect_regular_files(&boot_sub, &mut files)?;
    }
    files.sort();

    let kexec_module = match kexec_override {
        Some(p) => p,
        None => {
            let mut candidates: Vec<&PathBuf> = files
                .iter()
                .filter(|p| {
                    file_name_str(p)
                        .map(|n| n.starts_with("oc_kexec") && n.ends_with(".ko"))
                        .unwrap_or(false)
                })
                .collect();
            // When both decoupled `oc_kexec_jump*.ko` and legacy monolithic `oc_kexec*.ko` exist,
            // prefer the decoupled jump module (bypasses 11.86 MiB MODULES_VADDR ceiling).
            if candidates.len() > 1 {
                let jump_only: Vec<&PathBuf> = candidates
                    .iter()
                    .copied()
                    .filter(|p| {
                        file_name_str(p)
                            .map(|n| n.starts_with("oc_kexec_jump"))
                            .unwrap_or(false)
                    })
                    .collect();
                if jump_only.len() == 1 {
                    candidates = jump_only;
                }
            }
            choose_one(candidates, PayloadKind::KexecModule, artifact_dir)?
        }
    };

    let kernel = match kernel_override {
        Some(p) => p,
        None => {
            let mut candidates: Vec<&PathBuf> = files
                .iter()
                .filter(|p| {
                    file_name_str(p)
                        .map(|n| n.starts_with("zImage"))
                        .unwrap_or(false)
                })
                .collect();
            // If both raw `zImage-*` and appended `zImage-*-dtb` exist, prefer the raw zImage
            // when a standalone `.dtb` is also packed; otherwise accept the unique zImage*.
            if candidates.len() > 1 {
                let non_dtb: Vec<&PathBuf> = candidates
                    .iter()
                    .copied()
                    .filter(|p| {
                        file_name_str(p)
                            .map(|n| !n.ends_with("-dtb"))
                            .unwrap_or(false)
                    })
                    .collect();
                if non_dtb.len() == 1 {
                    candidates = non_dtb;
                }
            }
            choose_one(candidates, PayloadKind::Kernel, artifact_dir)?
        }
    };

    let dtb = match dtb_override {
        Some(p) => p,
        None => pick_unique(&files, PayloadKind::Dtb, |name| name.ends_with(".dtb"))?,
    };

    let is_initramfs_ext = |n: &str| {
        n.ends_with(".cpio")
            || n.ends_with(".cpio.lz4")
            || n.ends_with(".cpio.zst")
            || n.ends_with(".cpio.xz")
            || n.ends_with(".cpio.gz")
    };
    let initramfs = if omit_initramfs {
        None
    } else {
        match initramfs_override {
            Some(p) => Some(p),
            None => {
                let mut candidates: Vec<&PathBuf> = files
                    .iter()
                    .filter(|p| {
                        file_name_str(p)
                            .map(|n| n.starts_with("initramfs") && is_initramfs_ext(n))
                            .unwrap_or(false)
                    })
                    .collect();
                if candidates.is_empty() {
                    candidates = files
                        .iter()
                        .filter(|p| {
                            file_name_str(p)
                                .map(|n| is_initramfs_ext(n) && !n.contains("overlay"))
                                .unwrap_or(false)
                        })
                        .collect();
                }
                // Prefer uncompressed `.cpio` (single-pass LZ4 zImage companion) if present uniquely alongside legacy compressed archives.
                if candidates.len() > 1 {
                    let raw_only: Vec<&PathBuf> = candidates
                        .iter()
                        .copied()
                        .filter(|p| {
                            file_name_str(p)
                                .map(|n| n.ends_with(".cpio"))
                                .unwrap_or(false)
                        })
                        .collect();
                    if raw_only.len() == 1 {
                        candidates = raw_only;
                    }
                }
                if candidates.is_empty() && allow_missing_initramfs {
                    None
                } else {
                    Some(choose_one(
                        candidates,
                        PayloadKind::Initramfs,
                        artifact_dir,
                    )?)
                }
            }
        }
    };

    Ok(DiscoveredArtifactsOptional {
        kexec_module,
        kernel,
        dtb,
        initramfs,
    })
}

/// Pack a FAT32 `CMUBOOT`-ready directory, write `cmu-boot.toml`, reset `cmu-boot.state`,
/// and run a complete post-pack verification from disk.
pub fn pack_boot_dir(opts: &PackOptions) -> Result<PackResult, PackError> {
    let resolved_mode = resolve_kexec_mode(opts.kexec_mode, &opts.kexec_module_src);
    let omit_initramfs = opts.initramfs_src.as_os_str().is_empty();

    fs::create_dir_all(&opts.out_dir).map_err(|e| PackError::Io {
        path: opts.out_dir.clone(),
        source: e.to_string(),
    })?;

    let (kexec_rel, kexec_sha) =
        stage_payload(opts, PayloadKind::KexecModule, &opts.kexec_module_src)?;
    let (kernel_rel, kernel_sha) = stage_payload(opts, PayloadKind::Kernel, &opts.kernel_src)?;
    let (dtb_rel, dtb_sha) = stage_payload(opts, PayloadKind::Dtb, &opts.dtb_src)?;
    let (initramfs_rel, initramfs_sha) = if omit_initramfs {
        (None, None)
    } else {
        let (rel, sha) = stage_payload(opts, PayloadKind::Initramfs, &opts.initramfs_src)?;
        (Some(rel), Some(sha))
    };

    let manifest = BootManifest {
        schema: MANIFEST_SCHEMA_V1,
        id: None,
        name: opts.name.clone(),
        version: None,
        mzd_boot_version: None,
        board: opts.board.clone(),
        kexec_mode: resolved_mode,
        kexec_module: kexec_rel,
        kernel: kernel_rel,
        dtb: dtb_rel,
        initramfs: initramfs_rel,
        mzd_boot_initramfs: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        cmdline: opts.cmdline.clone(),
        sha256: Sha256Manifest {
            kexec_module: kexec_sha,
            kernel: kernel_sha,
            dtb: dtb_sha,
            initramfs: initramfs_sha,
            mzd_boot_initramfs: None,
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            rootfs_tar: None,
        },
        safety: opts.safety.clone(),
    };

    // Round-trip through strict parser before touching disk.
    let toml_text = manifest.to_toml_string();
    let validated = BootManifest::parse(&toml_text).map_err(PackError::Manifest)?;

    state::atomic_write_and_fsync(
        &opts.out_dir,
        TMP_MANIFEST_FILENAME,
        DEFAULT_MANIFEST_FILENAME,
        toml_text.as_bytes(),
    )
    .map_err(|(path, source)| PackError::Io { path, source })?;

    let manifest_path = opts.out_dir.join(DEFAULT_MANIFEST_FILENAME);

    // Initialize a fresh settled anti-bootloop state for the newly packed image.
    let boot_state = state::settle_boot(&opts.out_dir, &validated).map_err(PackError::State)?;

    // Reload manifest from disk and run full streaming verification to guarantee validity.
    let disk_manifest = BootManifest::from_file(&manifest_path).map_err(PackError::Manifest)?;
    let report =
        verify::verify_all_streaming(&opts.out_dir, &disk_manifest).map_err(PackError::Verify)?;

    Ok(PackResult {
        manifest_path,
        manifest: disk_manifest,
        report,
        state: boot_state,
    })
}

fn stage_payload(
    opts: &PackOptions,
    kind: PayloadKind,
    src: &Path,
) -> Result<(SafeRelPath, Digest), PackError> {
    let mut reader = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(src)
        .map_err(|e| PackError::Io {
            path: src.to_path_buf(),
            source: format!("missing or symlinked source for `{kind}`: {e}"),
        })?;
    let meta = reader.metadata().map_err(|e| PackError::Io {
        path: src.to_path_buf(),
        source: e.to_string(),
    })?;
    if !meta.file_type().is_file() {
        return Err(PackError::InvalidInput(format!(
            "source for `{kind}` ({}) is not a regular file",
            src.display()
        )));
    }
    if meta.len() == 0 {
        return Err(PackError::InvalidInput(format!(
            "source for `{kind}` ({}) is empty (0 bytes)",
            src.display()
        )));
    }

    if opts.in_place {
        let canon_out = fs::canonicalize(&opts.out_dir).map_err(|e| PackError::Io {
            path: opts.out_dir.clone(),
            source: e.to_string(),
        })?;
        let canon_src = fs::canonicalize(src).map_err(|e| PackError::Io {
            path: src.to_path_buf(),
            source: e.to_string(),
        })?;
        let rel = canon_src.strip_prefix(&canon_out).map_err(|_| {
            PackError::InvalidInput(format!(
                "--in-place source {} is outside --out-dir {}",
                src.display(),
                opts.out_dir.display()
            ))
        })?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| PackError::InvalidInput(format!("non-UTF-8 path {}", rel.display())))?;
        let safe_rel = SafeRelPath::parse(rel_str).map_err(PackError::Manifest)?;
        let (digest, _) = Sha256::hash_reader(&mut reader).map_err(|e| PackError::Io {
            path: src.to_path_buf(),
            source: e.to_string(),
        })?;
        return Ok((safe_rel, digest));
    }

    let fname = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| PackError::InvalidInput(format!("invalid filename {}", src.display())))?;
    let clean_subdir = opts.boot_subdir.trim_matches('/');
    let rel_str = if clean_subdir.is_empty() {
        fname.to_string()
    } else {
        format!("{clean_subdir}/{fname}")
    };
    let safe_rel = SafeRelPath::parse(&rel_str).map_err(PackError::Manifest)?;
    let dst = safe_rel.join_under(&opts.out_dir);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| PackError::Io {
            path: parent.to_path_buf(),
            source: e.to_string(),
        })?;
    }

    // Stream copy + SHA-256 in one pass (avoiding redundant copy if src == dst).
    let same_file = match (fs::canonicalize(src), fs::canonicalize(&dst)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same_file {
        let (digest, _) = Sha256::hash_reader(&mut reader).map_err(|e| PackError::Io {
            path: src.to_path_buf(),
            source: e.to_string(),
        })?;
        return Ok((safe_rel, digest));
    }

    let tmp_dst = dst.with_file_name(format!("{fname}.tmp"));
    let _ = fs::remove_file(&tmp_dst);
    let mut writer = OpenOptions::new()
        .create_new(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_dst)
        .map_err(|e| PackError::Io {
            path: tmp_dst.clone(),
            source: e.to_string(),
        })?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_BUF_LEN];
    loop {
        let n = reader.read(&mut buf).map_err(|e| PackError::Io {
            path: src.to_path_buf(),
            source: e.to_string(),
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).map_err(|e| PackError::Io {
            path: tmp_dst.clone(),
            source: e.to_string(),
        })?;
    }
    writer.flush().map_err(|e| PackError::Io {
        path: tmp_dst.clone(),
        source: e.to_string(),
    })?;
    state::fsync_file(&writer).map_err(|e| PackError::Io {
        path: tmp_dst.clone(),
        source: e.to_string(),
    })?;
    drop(writer);
    fs::rename(&tmp_dst, &dst).map_err(|e| {
        let _ = fs::remove_file(&tmp_dst);
        PackError::Io {
            path: dst.clone(),
            source: e.to_string(),
        }
    })?;
    if let Some(parent) = dst.parent() {
        state::fsync_dir(parent).map_err(|e| PackError::Io {
            path: parent.to_path_buf(),
            source: e.to_string(),
        })?;
    }

    Ok((safe_rel, hasher.finalize()))
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), PackError> {
    let entries = fs::read_dir(dir).map_err(|e| PackError::Io {
        path: dir.to_path_buf(),
        source: e.to_string(),
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            out.push(path);
        }
    }
    Ok(())
}

fn file_name_str(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}

fn pick_unique<F>(files: &[PathBuf], kind: PayloadKind, pred: F) -> Result<PathBuf, PackError>
where
    F: Fn(&str) -> bool,
{
    let matches: Vec<&PathBuf> = files
        .iter()
        .filter(|p| file_name_str(p).map(&pred).unwrap_or(false))
        .collect();
    let root = files
        .first()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new("."));
    choose_one(matches, kind, root)
}

fn choose_one(
    matches: Vec<&PathBuf>,
    kind: PayloadKind,
    search_dir: &Path,
) -> Result<PathBuf, PackError> {
    match matches.len() {
        0 => Err(PackError::Discovery(format!(
            "no `{kind}` artifact found in {} (pass --{} explicitly)",
            search_dir.display(),
            kind.as_key().replace('_', "-")
        ))),
        1 => Ok(matches[0].clone()),
        _ => {
            let names: Vec<String> = matches.iter().map(|p| p.display().to_string()).collect();
            Err(PackError::Discovery(format!(
                "multiple `{kind}` candidates found ({}); pass --{} explicitly",
                names.join(", "),
                kind.as_key().replace('_', "-")
            )))
        }
    }
}
