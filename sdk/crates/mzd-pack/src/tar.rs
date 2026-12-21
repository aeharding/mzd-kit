// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust fail-closed USTAR/PAX tarball reader for `mzd-kit-base-<ver>.tar(.zst|.gz)`.
//!
//! Strictly rejects symlinks, hardlinks, device nodes, absolute paths, and `..` traversal.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::process::{Command, Stdio};

/// Maximum permitted uncompressed base tarball size (128 MiB).
pub const MAX_BASE_TAR_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug)]
pub struct TarError(pub String);

impl fmt::Display for TarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TarError {}

fn parse_octal(field: &[u8]) -> Result<usize, TarError> {
    let trimmed = field
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .collect::<Vec<u8>>();
    let s = std::str::from_utf8(&trimmed)
        .map_err(|_| TarError("invalid UTF-8 in tar octal field".to_string()))?
        .trim();
    if s.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(s, 8).map_err(|_| TarError(format!("invalid tar octal `{s}`")))
}

fn parse_str_field(field: &[u8]) -> Result<String, TarError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end])
        .map_err(|_| TarError("invalid UTF-8 in tar path field".to_string()))?;
    Ok(s.to_string())
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data).ok()?;
    for line in text.lines() {
        let (_, kv) = line.split_once(' ')?;
        if let Some(val) = kv.strip_prefix("path=") {
            return Some(val.to_string());
        }
    }
    None
}

fn normalize_tar_rel_path(raw: &str) -> Result<String, TarError> {
    let trimmed = raw.strip_prefix("./").unwrap_or(raw);
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(TarError(format!(
            "unsafe path in base tarball rejected fail-closed: `{raw}`"
        )));
    }
    Ok(trimmed.to_string())
}

/// Regular file extracted from a USTAR/PAX tarball with its POSIX permission bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarFile {
    pub mode: u32,
    pub data: Vec<u8>,
}

/// Map of normalized tar entry paths to their regular-file payloads and permission bits.
pub type TarFileEntries = BTreeMap<String, TarFile>;

/// Parse an uncompressed USTAR/PAX tar stream into a map of relative paths -> file mode + bytes.
pub fn read_tar_files(tar_bytes: &[u8]) -> Result<TarFileEntries, TarError> {
    if tar_bytes.len() > MAX_BASE_TAR_BYTES {
        return Err(TarError(format!(
            "tarball exceeds maximum {} bytes",
            MAX_BASE_TAR_BYTES
        )));
    }
    let mut entries = BTreeMap::new();
    let mut pos = 0usize;
    let mut pax_path_override: Option<String> = None;

    while pos + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name = parse_str_field(&hdr[0..100])?;
        let mode = (parse_octal(&hdr[100..108])? as u32) & 0o7777;
        let size = parse_octal(&hdr[124..136])?;
        let typeflag = hdr[156];
        let prefix = parse_str_field(&hdr[345..500])?;

        let padded_size = size
            .checked_add(511)
            .ok_or_else(|| TarError("tar entry size overflow".to_string()))?
            & !511;
        let payload_end = pos
            .checked_add(size)
            .ok_or_else(|| TarError("tar entry payload offset overflow".to_string()))?;
        let next_pos = pos
            .checked_add(padded_size)
            .ok_or_else(|| TarError("tar entry padded offset overflow".to_string()))?;
        if next_pos > tar_bytes.len() {
            return Err(TarError("truncated tar entry payload".to_string()));
        }
        let payload = &tar_bytes[pos..payload_end];
        pos = next_pos;

        match typeflag {
            b'x' => {
                // PAX extended header for the next entry
                pax_path_override = parse_pax_path(payload);
                continue;
            }
            b'g' => {
                // PAX global extended header
                continue;
            }
            b'5' => {
                // Directory entry
                pax_path_override = None;
                continue;
            }
            0 | b'0' => {
                let full_name = if let Some(p) = pax_path_override.take() {
                    p
                } else if !prefix.is_empty() {
                    format!("{prefix}/{name}")
                } else {
                    name
                };
                let norm = normalize_tar_rel_path(&full_name)?;
                if entries
                    .insert(
                        norm.clone(),
                        TarFile {
                            mode,
                            data: payload.to_vec(),
                        },
                    )
                    .is_some()
                {
                    return Err(TarError(format!("duplicate entry `{norm}` in tarball")));
                }
            }
            other => {
                return Err(TarError(format!(
                    "unsupported tar entry typeflag 0x{other:02x} rejected fail-closed"
                )));
            }
        }
    }

    Ok(entries)
}

/// Parse an uncompressed USTAR/PAX tar stream into a map of relative paths -> file bytes.
pub fn read_tar_entries(tar_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, TarError> {
    Ok(read_tar_files(tar_bytes)?
        .into_iter()
        .map(|(k, f)| (k, f.data))
        .collect())
}

/// Map of normalized tar entry paths to their regular-file payloads.
pub type TarEntries = BTreeMap<String, Vec<u8>>;

fn run_decompressor(bin: &str, input: &[u8]) -> Result<Vec<u8>, TarError> {
    let mut child = Command::new(bin)
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound && bin == "zstd" {
                TarError(
                    "failed to invoke `zstd -dc`: executable not found on PATH — install zstd (macOS: `brew install zstd`; Debian/Ubuntu: `apt install zstd`)"
                        .to_string(),
                )
            } else {
                TarError(format!("failed to invoke `{bin} -dc`: {e}"))
            }
        })?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| TarError(format!("failed to open stdin pipe for `{bin} -dc`")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TarError(format!("failed to open stdout pipe for `{bin} -dc`")))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| TarError(format!("failed to open stderr pipe for `{bin} -dc`")))?;

    let payload = input.to_vec();
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        drop(stdin);
        Ok(())
    });
    let err_reader = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(4096).read_to_end(&mut buf);
        buf
    });

    // Decompression-bomb guard: cap decompressed tar stream to MAX_BASE_TAR_BYTES + 1 bytes.
    let mut out_bytes = Vec::new();
    let read_res = stdout
        .take((MAX_BASE_TAR_BYTES + 1) as u64)
        .read_to_end(&mut out_bytes);

    if out_bytes.len() > MAX_BASE_TAR_BYTES {
        let _ = child.kill();
        let _ = child.wait();
        let _ = writer.join();
        let _ = err_reader.join();
        return Err(TarError(format!(
            "{bin} decompressed payload exceeds maximum {MAX_BASE_TAR_BYTES} bytes"
        )));
    }

    let status = child
        .wait()
        .map_err(|e| TarError(format!("failed waiting on `{bin} -dc`: {e}")))?;
    let _ = writer.join();
    let err_bytes = err_reader.join().unwrap_or_default();

    read_res.map_err(|e| TarError(format!("failed reading `{bin} -dc` stdout: {e}")))?;
    if !status.success() {
        return Err(TarError(format!(
            "{bin} decompression failed: {}",
            String::from_utf8_lossy(&err_bytes).trim()
        )));
    }
    Ok(out_bytes)
}

/// Decompress `.tar.zst`, `.tar.gz`, or raw `.tar` bytes already verified by SHA-256 (zero TOCTOU)
/// and return normalized paths with POSIX permission bits.
pub fn parse_tarball_files_bytes(raw: &[u8]) -> Result<TarFileEntries, TarError> {
    let tar_bytes;
    let slice: &[u8] = if raw.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        tar_bytes = run_decompressor("zstd", raw)?;
        &tar_bytes
    } else if raw.starts_with(&[0x1F, 0x8B, 0x08]) {
        tar_bytes = run_decompressor("gzip", raw)?;
        &tar_bytes
    } else {
        raw
    };
    read_tar_files(slice)
}

/// Decompress `.tar.zst`, `.tar.gz`, or raw `.tar` bytes already verified by SHA-256 (zero TOCTOU).
pub fn parse_base_tarball_bytes(raw: &[u8]) -> Result<TarEntries, TarError> {
    Ok(parse_tarball_files_bytes(raw)?
        .into_iter()
        .map(|(k, f)| (k, f.data))
        .collect())
}
