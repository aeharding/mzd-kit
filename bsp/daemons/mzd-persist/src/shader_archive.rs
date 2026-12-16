// SPDX-License-Identifier: GPL-3.0-or-later
//! Compact zero-dependency Mesa `etnaviv` warm shader cache archive (`GLM1`).
//!
//! Used by [`crate::live_usb::LiveUsbStore`] to persist bounded (`<= 512 KiB`) warm Mesa shader
//! caches inside `<usb>/greenlight-data/mesa-shader-cache.glm1` with header+payload CRC32 and
//! Mesa build-id invalidation across upgrades.

use crate::integrity::{atomic_write_file, crc32, open_dir_nofollow};
use crate::vault::validate_vault_rel_path;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Default Mesa 24.0.9 RAM shader cache directory restored at early boot.
pub const DEFAULT_MESA_SHADER_CACHE_DIR: &str = "/var/cache/mesa-shader-cache";

/// Default Mesa build-id fingerprint hashed into `GLM1.build_id_hash`.
pub const DEFAULT_MESA_BUILD_ID: &str = "mesa-24.0.9-etnaviv-gc2000";

/// `GLM1` Mesa 24.0.9 Warm Shader Cache framing constants (payload capped at `512 KiB`).
pub const GLM1_MAGIC: [u8; 4] = *b"GLM1";
pub const GLM1_VERSION: u32 = 1;
pub const GLM1_HEADER_LEN: usize = 32;
pub const GLM1_MAX_PAYLOAD_CAP: usize = 512 * 1024;
pub const GLM1_MAX_FILES: usize = 1024;
pub const GLM1_MAX_DEPTH: usize = 8;

/// Errors produced while encoding or restoring a `GLM1` shader cache archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderArchiveError {
    PayloadTooLarge { actual: usize, max: usize },
    CorruptHeader(String),
    CorruptPayload(String),
    SymlinkRejected(PathBuf),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for ShaderArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { actual, max } => {
                write!(f, "GLM1 archive payload {actual} bytes exceeds max {max}")
            }
            Self::CorruptHeader(s) => write!(f, "corrupt GLM1 header: {s}"),
            Self::CorruptPayload(s) => write!(f, "corrupt GLM1 payload: {s}"),
            Self::SymlinkRejected(p) => write!(f, "symlink rejected at {}", p.display()),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for ShaderArchiveError {}

/// Decoded `GLM1` 32-byte Mesa shader cache header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShaderArchiveHeader {
    pub version: u32,
    pub payload_len: u32,
    pub payload_crc32: u32,
    pub build_id_hash: u32,
    pub seq: u64,
}

impl ShaderArchiveHeader {
    pub fn encode(&self) -> [u8; GLM1_HEADER_LEN] {
        let mut out = [0u8; GLM1_HEADER_LEN];
        out[0..4].copy_from_slice(&GLM1_MAGIC);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_crc32.to_le_bytes());
        out[16..20].copy_from_slice(&self.build_id_hash.to_le_bytes());
        out[20..28].copy_from_slice(&self.seq.to_le_bytes());
        let hdr_crc = crc32(&out[0..28]);
        out[28..32].copy_from_slice(&hdr_crc.to_le_bytes());
        out
    }

    pub fn decode(raw: &[u8], max_payload_len: usize) -> Result<Self, ShaderArchiveError> {
        if raw.len() < GLM1_HEADER_LEN {
            return Err(ShaderArchiveError::CorruptHeader(
                "GLM1 truncated".to_string(),
            ));
        }
        if raw[0..4] != GLM1_MAGIC {
            return Err(ShaderArchiveError::CorruptHeader(
                "GLM1 bad magic".to_string(),
            ));
        }
        let stored_crc = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
        let calc_crc = crc32(&raw[0..28]);
        if stored_crc != calc_crc {
            return Err(ShaderArchiveError::CorruptHeader(format!(
                "GLM1 header crc mismatch (stored=0x{stored_crc:08x} calc=0x{calc_crc:08x})"
            )));
        }
        let version = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        if version != GLM1_VERSION {
            return Err(ShaderArchiveError::CorruptHeader(format!(
                "GLM1 unsupported version {version}"
            )));
        }
        let payload_len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
        if payload_len == 0 || (payload_len as usize) > max_payload_len {
            return Err(ShaderArchiveError::CorruptHeader(format!(
                "GLM1 payload_len {payload_len} out of bounds (1..={max_payload_len})"
            )));
        }
        let payload_crc32 = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]);
        let build_id_hash = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let seq = u64::from_le_bytes([
            raw[20], raw[21], raw[22], raw[23], raw[24], raw[25], raw[26], raw[27],
        ]);
        if seq == 0 {
            return Err(ShaderArchiveError::CorruptHeader("GLM1 seq==0".to_string()));
        }
        Ok(Self {
            version,
            payload_len,
            payload_crc32,
            build_id_hash,
            seq,
        })
    }
}

/// Deterministic `GLM1` build-id hash for Mesa driver cache invalidation across upgrades.
pub fn shader_build_id_hash(build_id: &str) -> u32 {
    crc32(build_id.as_bytes())
}

/// Outcome of saving or restoring the `GLM1` Mesa 24.0.9 shader cache archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderCacheOutcome {
    Restored {
        seq: u64,
        file_count: usize,
        raw_bytes: usize,
    },
    Saved {
        seq: u64,
        file_count: usize,
        archive_bytes: usize,
        truncated_to_budget: bool,
    },
    Unchanged {
        seq: u64,
        archive_bytes: usize,
    },
    Empty,
    BuildIdMismatch {
        stored_hash: u32,
        expected_hash: u32,
    },
    CorruptIgnored(String),
}

fn collect_shader_files(
    root: &Path,
    rel_prefix: &str,
    depth: usize,
    out: &mut Vec<(String, u32, Vec<u8>)>,
    max_archive_bytes: usize,
    used_bytes: &mut usize,
    truncated: &mut bool,
) -> Result<(), ShaderArchiveError> {
    if depth > GLM1_MAX_DEPTH {
        return Ok(());
    }
    let dir = if rel_prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_prefix)
    };
    let Ok(meta) = fs::symlink_metadata(&dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(());
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return Ok(());
    };

    let mut names = Vec::new();
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();

    for name in names {
        if out.len() >= GLM1_MAX_FILES {
            *truncated = true;
            return Ok(());
        }
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if validate_vault_rel_path(&rel).is_err() {
            continue;
        }
        let full = dir.join(&name);
        let Ok(emeta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if emeta.file_type().is_symlink() {
            continue;
        }
        if emeta.file_type().is_dir() {
            collect_shader_files(
                root,
                &rel,
                depth + 1,
                out,
                max_archive_bytes,
                used_bytes,
                truncated,
            )?;
            continue;
        }
        if !emeta.file_type().is_file() {
            continue;
        }
        let rec_overhead = 2 + 4 + 4 + rel.len();
        let remaining = max_archive_bytes.saturating_sub(*used_bytes);
        if emeta.len() as usize + rec_overhead > remaining {
            *truncated = true;
            continue;
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&full)
        else {
            continue;
        };
        let Ok(fmeta) = file.metadata() else {
            continue;
        };
        if !fmeta.file_type().is_file() {
            continue;
        }
        let max_file = remaining.saturating_sub(rec_overhead) as u64;
        let mut data = Vec::with_capacity((fmeta.len().min(max_file)) as usize);
        if file
            .take(max_file.saturating_add(1))
            .read_to_end(&mut data)
            .is_err()
        {
            continue;
        }
        if data.len() + rec_overhead > remaining {
            *truncated = true;
            continue;
        }
        let mode = (fmeta.mode() & 0o644) | 0o600;
        *used_bytes += rec_overhead + data.len();
        out.push((rel, mode, data));
    }
    Ok(())
}

/// Encode `shader_dir` into a bounded, deterministic, zero-external-dep binary archive.
pub fn encode_shader_cache_dir(
    shader_dir: &Path,
    max_archive_bytes: usize,
) -> Result<(Vec<u8>, usize, bool), ShaderArchiveError> {
    if max_archive_bytes < 4 {
        return Err(ShaderArchiveError::PayloadTooLarge {
            actual: 4,
            max: max_archive_bytes,
        });
    }
    let mut entries = Vec::new();
    let mut used = 4usize; // entry_count: u32
    let mut truncated = false;
    collect_shader_files(
        shader_dir,
        "",
        0,
        &mut entries,
        max_archive_bytes,
        &mut used,
        &mut truncated,
    )?;
    if entries.is_empty() {
        return Ok((Vec::new(), 0, false));
    }

    let mut buf = Vec::with_capacity(used);
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (rel, mode, data) in &entries {
        let path_bytes = rel.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(&mode.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.extend_from_slice(data);
    }
    Ok((buf, entries.len(), truncated))
}

/// Validate and unpack a `GLM1` shader cache archive into `shader_dir`, rejecting symlinks,
/// duplicate/colliding paths, and path traversal before writing any file.
pub fn restore_shader_cache_archive(
    archive: &[u8],
    shader_dir: &Path,
) -> Result<(usize, usize), ShaderArchiveError> {
    if archive.len() < 4 {
        return Err(ShaderArchiveError::CorruptPayload(
            "GLM1 archive < 4 bytes".to_string(),
        ));
    }
    let count = u32::from_le_bytes([archive[0], archive[1], archive[2], archive[3]]) as usize;
    if count == 0 || count > GLM1_MAX_FILES {
        return Err(ShaderArchiveError::CorruptPayload(format!(
            "GLM1 archive entry count {count} out of bounds"
        )));
    }

    let mut pos = 4usize;
    let mut seen = BTreeSet::new();
    let mut decoded: Vec<(&str, u32, &[u8])> = Vec::with_capacity(count);
    let mut total_raw = 0usize;

    for _ in 0..count {
        if pos + 10 > archive.len() {
            return Err(ShaderArchiveError::CorruptPayload(
                "GLM1 archive truncated at record header".to_string(),
            ));
        }
        let path_len = u16::from_le_bytes([archive[pos], archive[pos + 1]]) as usize;
        let mode = u32::from_le_bytes([
            archive[pos + 2],
            archive[pos + 3],
            archive[pos + 4],
            archive[pos + 5],
        ]);
        let data_len = u32::from_le_bytes([
            archive[pos + 6],
            archive[pos + 7],
            archive[pos + 8],
            archive[pos + 9],
        ]) as usize;
        pos += 10;

        let path_end = pos.checked_add(path_len).ok_or_else(|| {
            ShaderArchiveError::CorruptPayload("GLM1 path_len overflow".to_string())
        })?;
        let data_end = path_end.checked_add(data_len).ok_or_else(|| {
            ShaderArchiveError::CorruptPayload("GLM1 data_len overflow".to_string())
        })?;
        if data_end > archive.len() {
            return Err(ShaderArchiveError::CorruptPayload(
                "GLM1 archive truncated inside record".to_string(),
            ));
        }
        let rel = std::str::from_utf8(&archive[pos..path_end])
            .map_err(|_| ShaderArchiveError::CorruptPayload("GLM1 non-UTF8 path".to_string()))?;
        validate_vault_rel_path(rel).map_err(|e| {
            ShaderArchiveError::CorruptPayload(format!("GLM1 invalid path `{rel}`: {e}"))
        })?;
        if !seen.insert(rel.to_string()) {
            return Err(ShaderArchiveError::CorruptPayload(format!(
                "GLM1 duplicate path `{rel}`"
            )));
        }
        let data = &archive[path_end..data_end];
        total_raw = total_raw.saturating_add(data.len());
        decoded.push((rel, (mode & 0o644) | 0o600, data));
        pos = data_end;
    }

    if pos != archive.len() {
        return Err(ShaderArchiveError::CorruptPayload(format!(
            "GLM1 trailing bytes ({} unread)",
            archive.len() - pos
        )));
    }

    match fs::symlink_metadata(shader_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ShaderArchiveError::SymlinkRejected(
                    shader_dir.to_path_buf(),
                ));
            }
            if !meta.file_type().is_dir() {
                return Err(ShaderArchiveError::Io {
                    path: shader_dir.to_path_buf(),
                    source: "shader_dir is not a directory".to_string(),
                });
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(shader_dir).map_err(|e| ShaderArchiveError::Io {
                path: shader_dir.to_path_buf(),
                source: e.to_string(),
            })?;
        }
        Err(e) => {
            return Err(ShaderArchiveError::Io {
                path: shader_dir.to_path_buf(),
                source: e.to_string(),
            });
        }
    }
    let _ = open_dir_nofollow(shader_dir, None).map_err(|e| ShaderArchiveError::Io {
        path: shader_dir.to_path_buf(),
        source: e.to_string(),
    })?;

    for (rel, mode, data) in decoded {
        let mut target = shader_dir.to_path_buf();
        let segs: Vec<&str> = rel.split('/').collect();
        for dir_seg in &segs[..segs.len() - 1] {
            target.push(dir_seg);
            match fs::symlink_metadata(&target) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(ShaderArchiveError::SymlinkRejected(target));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(ShaderArchiveError::Io {
                            path: target,
                            source: "shader cache parent is not a directory".to_string(),
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    DirBuilder::new().mode(0o755).create(&target).map_err(|e| {
                        ShaderArchiveError::Io {
                            path: target.clone(),
                            source: e.to_string(),
                        }
                    })?;
                }
                Err(e) => {
                    return Err(ShaderArchiveError::Io {
                        path: target,
                        source: e.to_string(),
                    });
                }
            }
        }
        let fname = segs[segs.len() - 1];
        let full = target.join(fname);
        if let Ok(meta) = fs::symlink_metadata(&full)
            && meta.file_type().is_symlink()
        {
            return Err(ShaderArchiveError::SymlinkRejected(full));
        }
        atomic_write_file(&target, fname, data, mode).map_err(|e| ShaderArchiveError::Io {
            path: full,
            source: e.to_string(),
        })?;
    }

    Ok((count, total_raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gl-shader-archive-test-{tag}-{}-{}",
            std::process::id(),
            crc32(tag.as_bytes())
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn glm1_header_and_archive_roundtrip_and_reject_corruption() {
        let root = temp_dir("roundtrip");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("a0")).unwrap();
        fs::write(src.join("a0/shader.bin"), b"GC2000_MESA24_BLOB").unwrap();
        symlink("/etc/passwd", src.join("a0/evil-link")).unwrap();

        let (archive, count, truncated) =
            encode_shader_cache_dir(&src, GLM1_MAX_PAYLOAD_CAP).unwrap();
        assert_eq!(count, 1);
        assert!(!truncated);

        let hdr = ShaderArchiveHeader {
            version: GLM1_VERSION,
            payload_len: archive.len() as u32,
            payload_crc32: crc32(&archive),
            build_id_hash: shader_build_id_hash(DEFAULT_MESA_BUILD_ID),
            seq: 1,
        };
        let enc = hdr.encode();
        assert_eq!(
            ShaderArchiveHeader::decode(&enc, GLM1_MAX_PAYLOAD_CAP).unwrap(),
            hdr
        );
        let mut bad = enc;
        bad[10] ^= 0xFF;
        assert!(ShaderArchiveHeader::decode(&bad, GLM1_MAX_PAYLOAD_CAP).is_err());

        let (restored, bytes) = restore_shader_cache_archive(&archive, &dst).unwrap();
        assert_eq!(restored, 1);
        assert_eq!(bytes, b"GC2000_MESA24_BLOB".len());
        assert_eq!(
            fs::read(dst.join("a0/shader.bin")).unwrap(),
            b"GC2000_MESA24_BLOB"
        );
        assert!(!dst.join("a0/evil-link").exists());

        let _ = fs::remove_dir_all(&root);
    }
}
