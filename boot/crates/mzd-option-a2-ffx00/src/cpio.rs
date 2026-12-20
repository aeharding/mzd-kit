// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust SVR4 `newc` (`070701`) CPIO builder & parser (zero external dependencies).
//!
//! Used by `mzd-pack` to construct deterministic, 4-byte-aligned initramfs layer and guest
//! overlay archives appended to `guest-base-initramfs`.

use crate::OptionA2Error;

/// SVR4 `newc` magic (`"070701"`).
pub const CPIO_NEWC_MAGIC: &[u8; 6] = b"070701";
/// SVR4 `crc` magic (`"070702"`, identical 110-byte header layout to `newc`).
pub const CPIO_CRC_MAGIC: &[u8; 6] = b"070702";
/// POSIX `S_IFMT` file-type mask and `S_IFREG` regular-file mode bits.
const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
/// Fixed 110-byte `newc` header length.
pub const CPIO_NEWC_HDR_LEN: usize = 110;
/// Standard CPIO end-of-archive marker name.
pub const CPIO_TRAILER_NAME: &str = "TRAILER!!!";

/// Directory file mode (`S_IFDIR | 0755`).
pub const CPIO_MODE_DIR: u32 = 0o040_755;
/// Read-only regular file mode (`S_IFREG | 0444`).
pub const CPIO_MODE_REG_RO: u32 = 0o100_444;
/// Executable regular file mode (`S_IFREG | 0755`).
pub const CPIO_MODE_REG_EXEC: u32 = 0o100_755;

/// One entry in a `newc` CPIO archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpioEntry<'a> {
    pub name: &'a str,
    pub mode: u32,
    pub data: &'a [u8],
}

/// Round `n` up to the next 4-byte boundary (required between `newc` headers, data, and
/// concatenated Linux initramfs archives in `init/initramfs.c`).
pub const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn push_zeros(out: &mut Vec<u8>, count: usize) {
    out.resize(out.len() + count, 0u8);
}

fn validate_cpio_rel_path(name: &str) -> Result<(), OptionA2Error> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\0')
        || name
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid CPIO relative path `{name}`"
        )));
    }
    Ok(())
}

/// Append a single `newc` (`070701`) entry to `out`.
pub fn append_newc_entry(
    out: &mut Vec<u8>,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<(), OptionA2Error> {
    if name != CPIO_TRAILER_NAME {
        validate_cpio_rel_path(name)?;
    }
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1; // includes trailing NUL
    let filesize = data.len();
    if namesize > u32::MAX as usize || filesize > u32::MAX as usize {
        return Err(OptionA2Error::InvalidInput(
            "CPIO entry exceeds 32-bit newc header limits".to_string(),
        ));
    }

    // Standard 110-byte SVR4 newc header (13 x 8-hex-digit fields after 6-byte magic):
    // magic(6) ino(8) mode(8) uid(8) gid(8) nlink(8) mtime(8) filesize(8)
    // devmajor(8) devminor(8) rdevmajor(8) rdevminor(8) namesize(8) check(8)
    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0u32, // uid = root
        0u32, // gid = root
        nlink,
        0u32, // mtime = 0 (reproducible!)
        filesize as u32,
        0u32, // devmajor
        0u32, // devminor
        0u32, // rdevmajor
        0u32, // rdevminor
        namesize as u32,
        0u32, // check = 0 for newc
    );
    debug_assert_eq!(hdr.len(), CPIO_NEWC_HDR_LEN);

    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
    push_zeros(out, hdr_pad);

    out.extend_from_slice(data);
    let data_pad = align4(filesize) - filesize;
    push_zeros(out, data_pad);
    Ok(())
}

/// Build a complete, deterministic, 4-byte-aligned SVR4 `newc` CPIO archive containing
/// `entries` (plus automatic parent directories for nested paths) terminated by `TRAILER!!!`.
pub fn build_newc_archive(entries: &[CpioEntry<'_>]) -> Result<Vec<u8>, OptionA2Error> {
    let mut out = Vec::new();
    let mut created_dirs: Vec<String> = Vec::new();
    let mut next_ino: u32 = 1;

    for e in entries {
        validate_cpio_rel_path(e.name)?;
        // Automatically emit parent directories so Linux unpack_to_rootfs() always succeeds
        // even when concatenated onto a minimal initramfs that lacks those directories.
        let parts: Vec<&str> = e.name.split('/').collect();
        if parts.len() > 1 {
            let mut prefix = String::new();
            for dir_seg in &parts[..parts.len() - 1] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(dir_seg);
                if !created_dirs.iter().any(|d| d == &prefix) {
                    append_newc_entry(&mut out, next_ino, CPIO_MODE_DIR, 2, &prefix, &[])?;
                    next_ino = next_ino.wrapping_add(1);
                    created_dirs.push(prefix.clone());
                }
            }
        }
        let nlink = if (e.mode & 0o170_000) == 0o040_000 {
            2
        } else {
            1
        };
        append_newc_entry(&mut out, next_ino, e.mode, nlink, e.name, e.data)?;
        next_ino = next_ino.wrapping_add(1);
    }

    append_newc_entry(&mut out, 0, 0, 1, CPIO_TRAILER_NAME, &[])?;
    debug_assert_eq!(out.len() % 4, 0);
    Ok(out)
}

/// Build the uncompressed `newc` CPIO trailer wrapping the user's own Stock 3.0.35
/// sectors `0..=7,783` at `entry_path` (default [`STOCK_EMBED_CPIO_PATH`]).
pub fn build_stock_cpio_trailer(
    stock_toob_bytes: &[u8],
    entry_path: &str,
) -> Result<Vec<u8>, OptionA2Error> {
    build_newc_archive(&[CpioEntry {
        name: entry_path,
        mode: CPIO_MODE_REG_RO,
        data: stock_toob_bytes,
    }])
}

/// Compute the 4-byte zero padding needed after `base_initramfs_len` before concatenating a
/// second CPIO archive (Linux `init/initramfs.c` skips NUL padding up to a 4-byte boundary).
pub const fn concat_pad_len(base_initramfs_len: usize) -> usize {
    align4(base_initramfs_len) - base_initramfs_len
}

/// One parsed entry from a `newc` CPIO archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCpioEntry<'a> {
    pub name: String,
    pub mode: u32,
    pub data: &'a [u8],
}

fn parse_one_newc_archive<'a>(
    archive: &'a [u8],
    start: usize,
    out: &mut Vec<ParsedCpioEntry<'a>>,
) -> Result<usize, OptionA2Error> {
    let mut pos = start;
    while let Some(hdr_end) = pos.checked_add(CPIO_NEWC_HDR_LEN) {
        if hdr_end > archive.len() {
            break;
        }
        let magic = &archive[pos..pos + 6];
        if magic != CPIO_NEWC_MAGIC && magic != CPIO_CRC_MAGIC {
            return Err(OptionA2Error::InvalidInput(format!(
                "invalid CPIO newc magic at offset {pos}"
            )));
        }
        let parse_hex = |off: usize| -> Result<u32, OptionA2Error> {
            let s = std::str::from_utf8(&archive[pos + off..pos + off + 8]).map_err(|_| {
                OptionA2Error::InvalidInput(format!("non-ASCII CPIO header field at {pos}+{off}"))
            })?;
            u32::from_str_radix(s, 16)
                .map_err(|_| OptionA2Error::InvalidInput(format!("invalid hex CPIO header `{s}`")))
        };
        let mode = parse_hex(14)?;
        let filesize = parse_hex(54)? as usize;
        let namesize = parse_hex(94)? as usize;
        if namesize == 0 {
            return Err(OptionA2Error::InvalidInput(
                "CPIO entry has zero namesize".to_string(),
            ));
        }
        let name_start = hdr_end;
        let name_end = name_start
            .checked_add(namesize)
            .ok_or_else(|| OptionA2Error::InvalidInput("CPIO namesize overflow".to_string()))?;
        if name_end > archive.len() {
            return Err(OptionA2Error::InvalidInput(
                "CPIO name extends past archive EOF".to_string(),
            ));
        }
        let raw_name = &archive[name_start..name_end];
        let trimmed = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
        let name = std::str::from_utf8(trimmed)
            .map_err(|_| OptionA2Error::InvalidInput("non-UTF-8 CPIO entry name".to_string()))?
            .to_string();

        let data_start = align4(name_end);
        let data_end = data_start
            .checked_add(filesize)
            .ok_or_else(|| OptionA2Error::InvalidInput("CPIO filesize overflow".to_string()))?;
        if data_end > archive.len() {
            return Err(OptionA2Error::InvalidInput(format!(
                "CPIO entry `{name}` data extends past archive EOF"
            )));
        }
        if name == CPIO_TRAILER_NAME {
            return Ok(align4(data_end));
        }
        out.push(ParsedCpioEntry {
            name,
            mode,
            data: &archive[data_start..data_end],
        });
        pos = align4(data_end);
    }
    Err(OptionA2Error::InvalidInput(
        "CPIO archive missing TRAILER!!!".to_string(),
    ))
}

/// Parse an uncompressed SVR4 `newc` (`070701`) or `crc` (`070702`) CPIO archive and return
/// parsed entries up to the first `TRAILER!!!`.
pub fn parse_newc_entries(archive: &[u8]) -> Result<Vec<ParsedCpioEntry<'_>>, OptionA2Error> {
    let mut out = Vec::new();
    parse_one_newc_archive(archive, 0, &mut out)?;
    Ok(out)
}

/// Parse an entire uncompressed SVR4 `newc`/`crc` CPIO stream including any NUL-padded
/// concatenated CPIO archives (matching Linux `init/initramfs.c` `unpack_to_rootfs`), failing
/// closed on non-zero trailing garbage after `TRAILER!!!`.
fn parse_all_newc_stream_entries(
    archive: &[u8],
) -> Result<Vec<ParsedCpioEntry<'_>>, OptionA2Error> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        pos = parse_one_newc_archive(archive, pos, &mut out)?;
        while pos < archive.len() && archive[pos] == 0 {
            pos += 1;
        }
        if pos >= archive.len() {
            return Ok(out);
        }
    }
}

/// Validate that `initramfs` begins with a recognized Linux initramfs stream magic
/// (`ZSTD`, `GZIP`, `LZ4 legacy`, `XZ`, or raw `newc` CPIO `070701`).
pub fn validate_initramfs_magic(initramfs: &[u8]) -> Result<&'static str, OptionA2Error> {
    if initramfs.len() < 16 {
        return Err(OptionA2Error::InvalidInput(format!(
            "initramfs too small ({} bytes)",
            initramfs.len()
        )));
    }
    if initramfs.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok("zstd")
    } else if initramfs.starts_with(&[0x1f, 0x8b]) {
        Ok("gzip")
    } else if initramfs.starts_with(&[0x02, 0x21, 0x4c, 0x18]) {
        Ok("lz4")
    } else if initramfs.starts_with(&[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) {
        Ok("xz")
    } else if initramfs.starts_with(CPIO_NEWC_MAGIC) || initramfs.starts_with(CPIO_CRC_MAGIC) {
        Ok("cpio")
    } else {
        Err(OptionA2Error::InvalidInput(format!(
            "unrecognized initramfs magic {:02x} {:02x} {:02x} {:02x} (expected zstd/gzip/lz4/xz/newc cpio)",
            initramfs[0], initramfs[1], initramfs[2], initramfs[3]
        )))
    }
}

fn normalize_cpio_member_name(raw: &str) -> Option<String> {
    let mut s = raw;
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    if s.is_empty()
        || s.ends_with('/')
        || s.contains('\0')
        || s.contains('\\')
        || s.split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(s.to_string())
}

fn canonicalize_cpio_archive_entry_name(raw: &str) -> Result<Option<String>, OptionA2Error> {
    if raw.contains('\0') || raw.contains('\\') {
        return Err(OptionA2Error::InvalidInput(format!(
            "stage2-overlay contains forbidden control/backslash entry `{raw}`"
        )));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(OptionA2Error::InvalidInput(format!(
                "stage2-overlay contains forbidden parent-traversal entry `{raw}`"
            )));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Ok(None);
    }
    Ok(Some(segs.join("/")))
}

/// Extract a single regular-file member (`wanted_rel`, e.g. `"mzd-boot"`) from a verified Stage 2
/// overlay archive (`stage2-overlay.cpio.gz` or uncompressed `stage2-overlay.cpio`), enforcing a
/// hard uncompressed byte cap (`max_uncompressed_bytes`), scanning the full CPIO stream (including
/// any concatenated archives) to reject duplicate entries normalizing to `wanted_rel`, and
/// rejecting symlinks, directories, traversal paths, or special nodes fail-closed.
pub fn extract_stage2_overlay_member(
    overlay_bytes: &[u8],
    wanted_rel: &str,
    max_uncompressed_bytes: usize,
) -> Result<Vec<u8>, OptionA2Error> {
    let wanted_norm = normalize_cpio_member_name(wanted_rel).ok_or_else(|| {
        OptionA2Error::InvalidInput(format!("invalid wanted CPIO member name `{wanted_rel}`"))
    })?;

    let decompressed: Vec<u8>;
    let cpio_slice: &[u8] = if overlay_bytes.starts_with(&[0x1f, 0x8b]) {
        decompressed = crate::gzip::decompress_gzip_bounded(overlay_bytes, max_uncompressed_bytes)?;
        &decompressed
    } else if overlay_bytes.starts_with(CPIO_NEWC_MAGIC)
        || overlay_bytes.starts_with(CPIO_CRC_MAGIC)
    {
        if overlay_bytes.len() > max_uncompressed_bytes {
            return Err(OptionA2Error::InvalidInput(format!(
                "uncompressed CPIO overlay exceeds maximum limit ({} > {max_uncompressed_bytes})",
                overlay_bytes.len()
            )));
        }
        overlay_bytes
    } else {
        return Err(OptionA2Error::InvalidInput(
            "stage2-overlay must be gzip (1f 8b) or SVR4 newc/crc CPIO (070701/070702)".to_string(),
        ));
    };

    let entries = parse_all_newc_stream_entries(cpio_slice)?;
    let mut found: Option<&[u8]> = None;
    for entry in entries {
        let Some(norm) = canonicalize_cpio_archive_entry_name(&entry.name)? else {
            continue;
        };
        if norm == wanted_norm {
            if found.is_some() {
                return Err(OptionA2Error::InvalidInput(format!(
                    "stage2-overlay contains duplicate entries normalizing to `{wanted_norm}` (duplicate `{}`)",
                    entry.name
                )));
            }
            if (entry.mode & S_IFMT) != S_IFREG {
                return Err(OptionA2Error::InvalidInput(format!(
                    "stage2-overlay member `{}` is not a regular file (mode=0o{:o})",
                    entry.name, entry.mode
                )));
            }
            found = Some(entry.data);
        }
    }
    found.map(<[u8]>::to_vec).ok_or_else(|| {
        OptionA2Error::InvalidInput(format!(
            "stage2-overlay does not contain regular member `{wanted_norm}`"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_mzd_boot_from_uncompressed_and_gzipped_stage2_overlay_and_rejects_symlinks() {
        let payload = b"\x7fELF-fake-mzd-boot-payload-bytes";
        let raw_cpio = build_newc_archive(&[
            CpioEntry {
                name: "bin/mzd-carrier",
                mode: CPIO_MODE_REG_EXEC,
                data: b"carrier",
            },
            CpioEntry {
                name: "mzd-boot",
                mode: CPIO_MODE_REG_EXEC,
                data: payload,
            },
        ])
        .unwrap();

        // Uncompressed newc extraction works for both `"mzd-boot"` and `"/mzd-boot"`.
        assert_eq!(
            extract_stage2_overlay_member(&raw_cpio, "mzd-boot", 1024 * 1024).unwrap(),
            payload
        );
        assert_eq!(
            extract_stage2_overlay_member(&raw_cpio, "/mzd-boot", 1024 * 1024).unwrap(),
            payload
        );

        // Missing member fails closed.
        assert!(extract_stage2_overlay_member(&raw_cpio, "no-such-bin", 1024 * 1024).is_err());

        // Symlink named `mzd-boot` (`S_IFLNK = 0o120_777`) MUST fail closed!
        let sym_cpio = build_newc_archive(&[CpioEntry {
            name: "mzd-boot",
            mode: 0o120_777,
            data: b"/tmp/evil",
        }])
        .unwrap();
        assert!(extract_stage2_overlay_member(&sym_cpio, "mzd-boot", 1024 * 1024).is_err());

        // Gzipped overlay (via system gzip when present) extracts bit-exact payload.
        if let Ok(mut child) = std::process::Command::new("gzip")
            .args(["-6", "-c"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        {
            use std::io::Write;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&raw_cpio).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            assert_eq!(
                extract_stage2_overlay_member(&out.stdout, "mzd-boot", 1024 * 1024).unwrap(),
                payload
            );
            // Bound enforcement fails closed.
            assert!(extract_stage2_overlay_member(&out.stdout, "mzd-boot", 32).is_err());
        }
    }

    /// Raw SVR4 `newc` entry writer bypassing `validate_cpio_rel_path` so tests can synthesize
    /// adversarial archives with `./mzd-boot`, `/mzd-boot`, or `..` traversal paths.
    fn append_raw_newc_entry_unchecked(
        out: &mut Vec<u8>,
        ino: u32,
        mode: u32,
        name: &str,
        data: &[u8],
    ) {
        let name_bytes = name.as_bytes();
        let namesize = name_bytes.len() + 1;
        let hdr = format!(
            "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
            ino,
            mode,
            0u32,
            0u32,
            1u32,
            0u32,
            data.len() as u32,
            0u32,
            0u32,
            0u32,
            0u32,
            namesize as u32,
            0u32,
        );
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(name_bytes);
        out.push(0);
        let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
        push_zeros(out, hdr_pad);
        out.extend_from_slice(data);
        let data_pad = align4(data.len()) - data.len();
        push_zeros(out, data_pad);
    }

    #[test]
    fn extract_stage2_overlay_member_fails_closed_on_duplicate_or_concatenated_entries() {
        // 1. Exact duplicate `"mzd-boot"` entries in one archive MUST fail closed.
        let mut dup_same = Vec::new();
        append_newc_entry(
            &mut dup_same,
            1,
            CPIO_MODE_REG_EXEC,
            1,
            "mzd-boot",
            b"first",
        )
        .unwrap();
        append_newc_entry(
            &mut dup_same,
            2,
            CPIO_MODE_REG_EXEC,
            1,
            "mzd-boot",
            b"second",
        )
        .unwrap();
        append_newc_entry(&mut dup_same, 0, 0, 1, CPIO_TRAILER_NAME, &[]).unwrap();
        assert!(matches!(
            extract_stage2_overlay_member(&dup_same, "mzd-boot", 1024 * 1024),
            Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
        ));

        // 2. Alias duplicate (`"mzd-boot"` + `"./mzd-boot"` or `"/mzd-boot"`) MUST fail closed.
        let mut dup_alias = Vec::new();
        append_raw_newc_entry_unchecked(&mut dup_alias, 1, CPIO_MODE_REG_EXEC, "mzd-boot", b"one");
        append_raw_newc_entry_unchecked(
            &mut dup_alias,
            2,
            CPIO_MODE_REG_EXEC,
            "./mzd-boot",
            b"two",
        );
        append_raw_newc_entry_unchecked(&mut dup_alias, 0, 0, CPIO_TRAILER_NAME, &[]);
        assert!(matches!(
            extract_stage2_overlay_member(&dup_alias, "mzd-boot", 1024 * 1024),
            Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
        ));

        // 3. Regular `"mzd-boot"` followed by symlink `"mzd-boot"` MUST fail closed.
        let mut reg_then_sym = Vec::new();
        append_newc_entry(
            &mut reg_then_sym,
            1,
            CPIO_MODE_REG_EXEC,
            1,
            "mzd-boot",
            b"bin",
        )
        .unwrap();
        append_newc_entry(&mut reg_then_sym, 2, 0o120_777, 1, "mzd-boot", b"/evil").unwrap();
        append_newc_entry(&mut reg_then_sym, 0, 0, 1, CPIO_TRAILER_NAME, &[]).unwrap();
        assert!(matches!(
            extract_stage2_overlay_member(&reg_then_sym, "mzd-boot", 1024 * 1024),
            Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
        ));

        // 4. Concatenated CPIO archives (Linux unpack_to_rootfs shadow-overwrite attack) with
        //    `"mzd-boot"` in archive 1 and `"mzd-boot"` in archive 2 MUST fail closed.
        let mut concat_dup = build_newc_archive(&[CpioEntry {
            name: "mzd-boot",
            mode: CPIO_MODE_REG_EXEC,
            data: b"archive1",
        }])
        .unwrap();
        concat_dup.extend_from_slice(&[0u8; 16]); // NUL padding between concatenated archives
        concat_dup.extend_from_slice(
            &build_newc_archive(&[CpioEntry {
                name: "mzd-boot",
                mode: CPIO_MODE_REG_EXEC,
                data: b"archive2",
            }])
            .unwrap(),
        );
        assert!(matches!(
            extract_stage2_overlay_member(&concat_dup, "mzd-boot", 1024 * 1024),
            Err(OptionA2Error::InvalidInput(msg)) if msg.contains("duplicate")
        ));

        // 5. GNU-cpio 512-byte NUL trailer padding after a single unique `"mzd-boot"` MUST succeed,
        //    while non-zero trailing garbage MUST fail closed.
        let mut nul_padded = build_newc_archive(&[CpioEntry {
            name: "mzd-boot",
            mode: CPIO_MODE_REG_EXEC,
            data: b"clean-bin",
        }])
        .unwrap();
        nul_padded.resize(512, 0);
        assert_eq!(
            extract_stage2_overlay_member(&nul_padded, "mzd-boot", 1024 * 1024).unwrap(),
            b"clean-bin"
        );
        let mut bad_tail = nul_padded;
        bad_tail.extend_from_slice(b"GARBAGE");
        assert!(extract_stage2_overlay_member(&bad_tail, "mzd-boot", 1024 * 1024).is_err());

        // 6. Parent traversal entry `"foo/../mzd-boot"` MUST fail closed.
        let mut traversal = Vec::new();
        append_raw_newc_entry_unchecked(&mut traversal, 1, CPIO_MODE_REG_EXEC, "mzd-boot", b"ok");
        append_raw_newc_entry_unchecked(
            &mut traversal,
            2,
            CPIO_MODE_REG_EXEC,
            "foo/../mzd-boot",
            b"smuggled",
        );
        append_raw_newc_entry_unchecked(&mut traversal, 0, 0, CPIO_TRAILER_NAME, &[]);
        assert!(matches!(
            extract_stage2_overlay_member(&traversal, "mzd-boot", 1024 * 1024),
            Err(OptionA2Error::InvalidInput(msg)) if msg.contains("parent-traversal")
        ));
    }
}
