// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency standard PNG encoder (RFC 2083 / ISO 15948) for headless `mzd-vm` screenshots.
//!
//! Encodes 8-bit RGB (`color_type = 2`) PNGs using standard zlib-wrapped RFC 1951 stored DEFLATE
//! blocks with exact IEEE 802.3 CRC-32 and RFC 1950 Adler-32 checksums — zero external image or
//! compression crates required, 100% deterministic, and works headlessly on macOS, Linux CI, and
//! SSH without any display server.
#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::Path;

const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_STORED_BLOCK: usize = 65_535;
const ADLER_MOD: u32 = 65_521;

/// Encode an `XRGB8888` (`0x00RRGGBB`) pixel buffer (`width * height`) into a standard PNG byte vector.
pub fn encode_xrgb_png(width: u32, height: u32, xrgb: &[u32]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("PNG width and height must be non-zero".to_string());
    }
    let expected_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "PNG dimensions overflow".to_string())?;
    if xrgb.len() < expected_pixels {
        return Err(format!(
            "pixel buffer too small ({} < {expected_pixels})",
            xrgb.len()
        ));
    }

    let row_bytes = 1usize + (width as usize) * 3;
    let raw_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "PNG raw scanline size overflow".to_string())?;

    // Build unfiltered scanlines: [filter=0][R, G, B, ...] per row, computing Adler-32 on the fly.
    let mut raw = Vec::with_capacity(raw_len);
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;

    for y in 0..(height as usize) {
        let row = &xrgb[y * (width as usize)..(y + 1) * (width as usize)];
        raw.push(0u8); // filter type 0 (None)
        s2 += s1;
        if s2 >= ADLER_MOD {
            s2 -= ADLER_MOD;
        }
        for &px in row {
            let r = ((px >> 16) & 0xFF) as u8;
            let g = ((px >> 8) & 0xFF) as u8;
            let b = (px & 0xFF) as u8;
            raw.push(r);
            raw.push(g);
            raw.push(b);

            s1 += u32::from(r);
            if s1 >= ADLER_MOD {
                s1 -= ADLER_MOD;
            }
            s2 += s1;
            if s2 >= ADLER_MOD {
                s2 -= ADLER_MOD;
            }

            s1 += u32::from(g);
            if s1 >= ADLER_MOD {
                s1 -= ADLER_MOD;
            }
            s2 += s1;
            if s2 >= ADLER_MOD {
                s2 -= ADLER_MOD;
            }

            s1 += u32::from(b);
            if s1 >= ADLER_MOD {
                s1 -= ADLER_MOD;
            }
            s2 += s1;
            if s2 >= ADLER_MOD {
                s2 -= ADLER_MOD;
            }
        }
    }
    let adler32 = (s2 << 16) | s1;

    // Wrap raw scanlines in a standard zlib stream (CMF=0x78, FLG=0x01) of stored DEFLATE blocks.
    let num_blocks = raw.len().div_ceil(MAX_STORED_BLOCK).max(1);
    let mut zlib = Vec::with_capacity(2 + raw.len() + num_blocks * 5 + 4);
    zlib.push(0x78); // CM=8 (DEFLATE), CINFO=7 (32K window)
    zlib.push(0x01); // FCHECK makes (0x7801 % 31 == 0), FDICT=0, FLEVEL=0

    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(MAX_STORED_BLOCK);
        let is_final = offset + chunk_len == raw.len();
        zlib.push(if is_final { 0x01 } else { 0x00 }); // BFINAL | BTYPE=00 (stored)
        let len_u16 = chunk_len as u16;
        let nlen_u16 = !len_u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&nlen_u16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32.to_be_bytes());

    let mut png = Vec::with_capacity(PNG_SIG.len() + 25 + 12 + zlib.len() + 12);
    png.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth = 8
    ihdr[9] = 2; // color type = 2 (Truecolour RGB)
    ihdr[10] = 0; // compression = deflate
    ihdr[11] = 0; // filter = adaptive
    ihdr[12] = 0; // interlace = none
    write_chunk(&mut png, *b"IHDR", &ihdr);
    write_chunk(&mut png, *b"IDAT", &zlib);
    write_chunk(&mut png, *b"IEND", &[]);
    Ok(png)
}

/// Atomically write an `XRGB8888` framebuffer as a standard PNG file (`tmp -> rename`).
pub fn write_xrgb_png(path: &Path, width: u32, height: u32, xrgb: &[u32]) -> Result<(), String> {
    let bytes = encode_xrgb_png(width, height, xrgb)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent dir {}: {e}", parent.display()))?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("screenshot"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("create {}: {e}", tmp_path.display()))?;
        f.write_all(&bytes)
            .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        f.flush()
            .map_err(|e| format!("flush {}: {e}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp_path.display(), path.display()))?;
    Ok(())
}

fn write_chunk(dst: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    dst.extend_from_slice(&(data.len() as u32).to_be_bytes());
    dst.extend_from_slice(&kind);
    dst.extend_from_slice(data);
    let crc = crc32_chunk(&kind, data);
    dst.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_chunk(kind: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in kind.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent PNG + stored-DEFLATE verifier proving byte-exact RGB pixel fidelity and valid CRCs.
    pub fn verify_and_decode_stored_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        assert!(bytes.len() > 8 + 25 + 12, "PNG too short");
        assert_eq!(&bytes[0..8], &PNG_SIG, "invalid PNG signature");

        let mut off = 8usize;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut idat = Vec::new();
        let mut saw_ihdr = false;
        let mut saw_iend = false;

        while off < bytes.len() {
            assert!(off + 12 <= bytes.len(), "truncated PNG chunk");
            let len = u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = bytes[off + 4..off + 8].try_into().unwrap();
            let data_start = off + 8;
            let data_end = data_start + len;
            assert!(data_end + 4 <= bytes.len(), "chunk exceeds buffer");
            let data = &bytes[data_start..data_end];
            let got_crc = u32::from_be_bytes(bytes[data_end..data_end + 4].try_into().unwrap());
            assert_eq!(
                got_crc,
                crc32_chunk(&kind, data),
                "CRC-32 mismatch for chunk {:?}",
                std::str::from_utf8(&kind)
            );
            off = data_end + 4;

            match &kind {
                b"IHDR" => {
                    assert_eq!(len, 13);
                    width = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(data[8], 8);
                    assert_eq!(data[9], 2);
                    assert_eq!(data[10], 0);
                    assert_eq!(data[11], 0);
                    assert_eq!(data[12], 0);
                    saw_ihdr = true;
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => {
                    assert_eq!(len, 0);
                    saw_iend = true;
                }
                _ => {}
            }
        }
        assert!(saw_ihdr && saw_iend, "missing IHDR or IEND");

        // Verify zlib header + stored DEFLATE blocks + Adler-32.
        assert!(idat.len() >= 6);
        assert_eq!(idat[0], 0x78);
        assert_eq!(
            ((u16::from(idat[0]) << 8) | u16::from(idat[1])) % 31,
            0,
            "invalid zlib FCHECK"
        );
        let mut zoff = 2usize;
        let mut raw = Vec::new();
        loop {
            assert!(zoff + 5 <= idat.len() - 4, "truncated DEFLATE block header");
            let bhdr = idat[zoff];
            let bfinal = (bhdr & 1) != 0;
            let btype = (bhdr >> 1) & 3;
            assert_eq!(btype, 0, "expected stored DEFLATE block");
            let blen = u16::from_le_bytes([idat[zoff + 1], idat[zoff + 2]]);
            let bnlen = u16::from_le_bytes([idat[zoff + 3], idat[zoff + 4]]);
            assert_eq!(blen, !bnlen, "DEFLATE LEN/NLEN mismatch");
            zoff += 5;
            assert!(zoff + usize::from(blen) <= idat.len() - 4);
            raw.extend_from_slice(&idat[zoff..zoff + usize::from(blen)]);
            zoff += usize::from(blen);
            if bfinal {
                break;
            }
        }
        assert_eq!(zoff, idat.len() - 4, "trailing bytes before Adler-32");
        let got_adler = u32::from_be_bytes(idat[zoff..zoff + 4].try_into().unwrap());
        let mut a1 = 1u32;
        let mut a2 = 0u32;
        for &b in &raw {
            a1 = (a1 + u32::from(b)) % ADLER_MOD;
            a2 = (a2 + a1) % ADLER_MOD;
        }
        assert_eq!(got_adler, (a2 << 16) | a1, "Adler-32 mismatch");

        let row_stride = 1 + (width as usize) * 3;
        assert_eq!(raw.len(), row_stride * (height as usize));
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for row in raw.chunks_exact(row_stride) {
            assert_eq!(row[0], 0);
            rgb.extend_from_slice(&row[1..]);
        }
        (width, height, rgb)
    }

    #[test]
    fn encodes_800x480_png_with_exact_crc_adler_and_pixels() {
        let w = 800u32;
        let h = 480u32;
        let mut fb = vec![0u32; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let r = (x * 255 / w) & 0xFF;
                let g = (y * 255 / h) & 0xFF;
                let b = (x ^ y) & 0xFF;
                fb[(y * w + x) as usize] = (r << 16) | (g << 8) | b;
            }
        }
        let png = encode_xrgb_png(w, h, &fb).expect("encode 800x480 PNG");
        let (dw, dh, rgb) = verify_and_decode_stored_png(&png);
        assert_eq!((dw, dh), (800, 480));
        assert_eq!(rgb[0..3], [0, 0, 0]);
        let idx = ((240 * 800 + 400) * 3) as usize;
        let px = fb[(240 * 800 + 400) as usize];
        assert_eq!(
            rgb[idx..idx + 3],
            [
                ((px >> 16) & 0xFF) as u8,
                ((px >> 8) & 0xFF) as u8,
                (px & 0xFF) as u8
            ]
        );
    }
}
