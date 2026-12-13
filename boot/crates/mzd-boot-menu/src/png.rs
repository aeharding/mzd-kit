// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe, zero-dependency PNG encoder (RGB24, RFC 1950/1951 stored DEFLATE) for
//! deterministic `--dump-png` offline visual parity testing of 800×480 `mzd-boot` screens.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % MOD;
        s2 = (s2 + s1) % MOD;
    }
    (s2 << 16) | s1
}

fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encode an `XRGB8888` (`0x00RRGGBB`) framebuffer slice into a standards-compliant RGB24 PNG.
pub fn encode_xrgb8888_png(pixels: &[u32], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "image dimension overflow".to_string())?;
    if pixels.len() != expected {
        return Err(format!(
            "framebuffer length {} does not match {}x{} ({expected})",
            pixels.len(),
            width,
            height
        ));
    }

    let row_bytes = 1usize + (width as usize) * 3;
    let mut raw = Vec::with_capacity(row_bytes * (height as usize));
    for y in 0..height as usize {
        raw.push(0); // PNG filter type 0 (None)
        let row = &pixels[y * (width as usize)..(y + 1) * (width as usize)];
        for &px in row {
            raw.push(((px >> 16) & 0xff) as u8);
            raw.push(((px >> 8) & 0xff) as u8);
            raw.push((px & 0xff) as u8);
        }
    }

    // Wrap raw scanlines in RFC 1950 zlib stream using RFC 1951 uncompressed DEFLATE blocks.
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65_535 + 1) * 5 + 6);
    zlib.push(0x78); // CMF: deflate, 32 KiB window
    zlib.push(0x01); // FLG: no dict, check bits valid (0x7801 % 31 == 0)
    let mut offset = 0usize;
    while offset < raw.len() {
        let remain = raw.len() - offset;
        let chunk_len = remain.min(65_535);
        let is_last = offset + chunk_len == raw.len();
        zlib.push(u8::from(is_last));
        let len_u16 = chunk_len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // color type: Truecolor RGB
    ihdr[10] = 0; // compression: deflate
    ihdr[11] = 0; // filter: adaptive
    ihdr[12] = 0; // interlace: none
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

/// Write an `XRGB8888` framebuffer as an RGB24 PNG file.
pub fn write_xrgb8888_png(path: &Path, pixels: &[u32], width: u32, height: u32) -> io::Result<()> {
    let bytes = encode_xrgb8888_png(pixels, width, height)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut file = File::create(path)?;
    file.write_all(&bytes)?;
    file.flush()
}
