// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe, zero-dependency RFC 1952 (gzip) + RFC 1951 (DEFLATE) bounded decompressor.
//!
//! Used by Stage 2 PID-1 verified USB self-upgrade (`stage2-overlay.cpio.gz` -> `/mzd-boot`)
//! inside Stock `3.0.35` initramfs where no `/bin/gunzip` or external crate dependencies exist.
//!
//! Safety invariants:
//! - `#![forbid(unsafe_code)]`, zero external crate dependencies.
//! - Hard `max_output_bytes` ceiling prevents OOM / zip-bomb exhaustion on 512 MiB CMU RAM.
//! - Thin stack frames (all Huffman tables heap-allocated) safe for Stock `3.0.35` 128 KiB stacks.
//! - Verifies RFC 1952 header flags, optional `FHCRC`, IEEE CRC-32, and `ISIZE` fail-closed.

#![forbid(unsafe_code)]

use crate::OptionA2Error;

const GZIP_ID1: u8 = 0x1f;
const GZIP_ID2: u8 = 0x8b;
const GZIP_CM_DEFLATE: u8 = 8;

const F_HCRC: u8 = 0x02;
const F_EXTRA: u8 = 0x04;
const F_NAME: u8 = 0x08;
const F_COMMENT: u8 = 0x10;
const F_RESERVED: u8 = 0xe0;

const FAST_BITS: usize = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;
const FAST_MASK: u32 = (FAST_SIZE as u32) - 1;
const MAX_HUFF_BITS: usize = 15;

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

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

fn bit_reverse(mut v: u32, bits: usize) -> usize {
    let mut out = 0u32;
    for _ in 0..bits {
        out = (out << 1) | (v & 1);
        v >>= 1;
    }
    out as usize
}

fn checked_slice<'a>(
    src: &'a [u8],
    pos: usize,
    len: usize,
    err_msg: &str,
) -> Result<(&'a [u8], usize), OptionA2Error> {
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= src.len())
        .ok_or_else(|| OptionA2Error::IntegrityMismatch(err_msg.to_string()))?;
    Ok((&src[pos..end], end))
}

struct BitReader<'a> {
    src: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(src: &'a [u8], pos: usize) -> Self {
        Self {
            src,
            pos,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    fn refill(&mut self, need: u32) {
        while self.bit_cnt < need && self.pos < self.src.len() {
            self.bit_buf |= u64::from(self.src[self.pos]) << self.bit_cnt;
            self.pos += 1;
            self.bit_cnt += 8;
        }
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, OptionA2Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n);
        if self.bit_cnt < n {
            return Err(OptionA2Error::IntegrityMismatch(
                "truncated DEFLATE bitstream".to_string(),
            ));
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    /// Discard partial bits to the next byte boundary and rewind any whole pre-buffered bytes
    /// back into `self.pos` so subsequent byte-aligned reads (stored blocks / gzip trailer) are exact.
    fn align_to_byte(&mut self) {
        let drop_bits = self.bit_cnt & 7;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
        let whole_bytes = (self.bit_cnt / 8) as usize;
        self.pos = self.pos.saturating_sub(whole_bytes);
        self.bit_buf = 0;
        self.bit_cnt = 0;
    }

    fn read_u16_le_aligned(&mut self) -> Result<u16, OptionA2Error> {
        debug_assert_eq!(self.bit_cnt, 0);
        let (hdr, end) = checked_slice(
            self.src,
            self.pos,
            2,
            "truncated DEFLATE stored block header",
        )?;
        self.pos = end;
        Ok(u16::from_le_bytes([hdr[0], hdr[1]]))
    }

    fn read_slice_aligned(&mut self, len: usize) -> Result<&'a [u8], OptionA2Error> {
        debug_assert_eq!(self.bit_cnt, 0);
        let (s, end) = checked_slice(
            self.src,
            self.pos,
            len,
            "truncated DEFLATE stored block payload",
        )?;
        self.pos = end;
        Ok(s)
    }
}

struct HuffmanTree {
    max_bits: usize,
    counts: [u16; MAX_HUFF_BITS + 1],
    first_code: [u32; MAX_HUFF_BITS + 1],
    first_sym: [u16; MAX_HUFF_BITS + 1],
    symbols: Vec<u16>,
    /// 9-bit LSB-indexed lookup table (`(sym << 4) | len`; `0` = code > 9 bits or invalid).
    fast: Vec<u16>,
}

impl HuffmanTree {
    fn from_lengths(lengths: &[u8], allow_empty: bool) -> Result<Self, OptionA2Error> {
        let mut counts = [0u16; MAX_HUFF_BITS + 1];
        let mut max_bits = 0usize;
        let mut total_syms = 0usize;

        for &len in lengths {
            let l = usize::from(len);
            if l > MAX_HUFF_BITS {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "DEFLATE Huffman code length {l} exceeds {MAX_HUFF_BITS}"
                )));
            }
            if l > 0 {
                counts[l] = counts[l].saturating_add(1);
                max_bits = max_bits.max(l);
                total_syms += 1;
            }
        }

        if total_syms == 0 {
            if allow_empty {
                return Ok(Self {
                    max_bits: 0,
                    counts,
                    first_code: [0; MAX_HUFF_BITS + 1],
                    first_sym: [0; MAX_HUFF_BITS + 1],
                    symbols: Vec::new(),
                    fast: vec![0u16; FAST_SIZE],
                });
            }
            return Err(OptionA2Error::IntegrityMismatch(
                "empty DEFLATE Huffman tree".to_string(),
            ));
        }

        // Verify Kraft inequality: never over-subscribed (`left < 0`); allow single-symbol
        // length-1 trees permitted by RFC 1951 (e.g. blocks with 1 distance symbol).
        let mut left: i32 = 1;
        for &c in &counts[1..=MAX_HUFF_BITS] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(OptionA2Error::IntegrityMismatch(
                    "over-subscribed DEFLATE Huffman tree".to_string(),
                ));
            }
        }
        if left > 0 && !(total_syms == 1 && max_bits == 1) {
            return Err(OptionA2Error::IntegrityMismatch(
                "incomplete DEFLATE Huffman tree".to_string(),
            ));
        }

        let mut first_code = [0u32; MAX_HUFF_BITS + 1];
        let mut first_sym = [0u16; MAX_HUFF_BITS + 1];
        let mut code = 0u32;
        let mut sym_off = 0u16;
        for bits in 1..=max_bits {
            code = (code + u32::from(counts[bits - 1])) << 1;
            first_code[bits] = code;
            first_sym[bits] = sym_off;
            sym_off = sym_off.saturating_add(counts[bits]);
        }

        let mut next_sym = first_sym;
        let mut next_code = first_code;
        let mut symbols = vec![0u16; total_syms];
        let mut fast = vec![0u16; FAST_SIZE];

        for (sym, &len_u8) in lengths.iter().enumerate() {
            let len = usize::from(len_u8);
            if len == 0 {
                continue;
            }
            let idx = usize::from(next_sym[len]);
            symbols[idx] = sym as u16;
            next_sym[len] += 1;

            let c = next_code[len];
            next_code[len] += 1;
            if len <= FAST_BITS {
                let rev = bit_reverse(c, len);
                let packed = ((sym as u16) << 4) | (len as u16);
                let step = 1usize << len;
                let mut slot = rev;
                while slot < FAST_SIZE {
                    fast[slot] = packed;
                    slot += step;
                }
            }
        }

        Ok(Self {
            max_bits,
            counts,
            first_code,
            first_sym,
            symbols,
            fast,
        })
    }

    fn fixed_lit_len() -> Self {
        let mut lens = [0u8; 288];
        lens[0..=143].fill(8);
        lens[144..=255].fill(9);
        lens[256..=279].fill(7);
        lens[280..=287].fill(8);
        Self::from_lengths(&lens, false).expect("RFC 1951 fixed literal/length tree is valid")
    }

    fn fixed_dist() -> Self {
        let lens = [5u8; 32];
        Self::from_lengths(&lens, false).expect("RFC 1951 fixed distance tree is valid")
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, OptionA2Error> {
        if self.max_bits == 0 {
            return Err(OptionA2Error::IntegrityMismatch(
                "DEFLATE decode attempted on empty Huffman tree".to_string(),
            ));
        }
        br.refill(FAST_BITS as u32);
        if br.bit_cnt >= FAST_BITS as u32 {
            let entry = self.fast[(br.bit_buf as u32 & FAST_MASK) as usize];
            if entry != 0 {
                let len = u32::from(entry & 0x0f);
                br.bit_buf >>= len;
                br.bit_cnt -= len;
                return Ok(entry >> 4);
            }
        }
        let mut code = 0u32;
        for len in 1..=self.max_bits {
            code = (code << 1) | br.read_bits(1)?;
            let count = u32::from(self.counts[len]);
            if count > 0 && code >= self.first_code[len] {
                let diff = code - self.first_code[len];
                if diff < count {
                    let idx = usize::from(self.first_sym[len]) + (diff as usize);
                    return Ok(self.symbols[idx]);
                }
            }
        }
        Err(OptionA2Error::IntegrityMismatch(
            "invalid DEFLATE Huffman code".to_string(),
        ))
    }
}

fn decode_huffman_block(
    br: &mut BitReader<'_>,
    lit_tree: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut Vec<u8>,
    member_out_start: usize,
    max_output_bytes: usize,
) -> Result<(), OptionA2Error> {
    loop {
        let sym = lit_tree.decode(br)?;
        if sym < 256 {
            if out.len() >= max_output_bytes {
                return Err(OptionA2Error::InvalidInput(format!(
                    "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
                )));
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else if sym <= 285 {
            let lidx = usize::from(sym - 257);
            let extra = u32::from(LEN_EXTRA[lidx]);
            let length = usize::from(LEN_BASE[lidx]) + (br.read_bits(extra)? as usize);

            let dsym = dist_tree.decode(br)?;
            if dsym >= 30 {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "invalid DEFLATE distance symbol {dsym}"
                )));
            }
            let didx = usize::from(dsym);
            let dextra = u32::from(DIST_EXTRA[didx]);
            let dist = usize::from(DIST_BASE[didx]) + (br.read_bits(dextra)? as usize);
            let avail = out.len().saturating_sub(member_out_start);
            if dist == 0 || dist > avail {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "DEFLATE back-reference distance {dist} exceeds available window {avail}"
                )));
            }
            let new_len = out.len().checked_add(length).ok_or_else(|| {
                OptionA2Error::InvalidInput("gzip output length overflow".to_string())
            })?;
            if new_len > max_output_bytes {
                return Err(OptionA2Error::InvalidInput(format!(
                    "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
                )));
            }
            let start = out.len() - dist;
            if dist >= length {
                out.extend_from_within(start..start + length);
            } else {
                out.reserve(length);
                for i in 0..length {
                    let b = out[start + i];
                    out.push(b);
                }
            }
        } else {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "invalid DEFLATE literal/length symbol {sym}"
            )));
        }
    }
}

fn inflate_member(
    src: &[u8],
    start_pos: usize,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
) -> Result<usize, OptionA2Error> {
    let member_out_start = out.len();
    let mut br = BitReader::new(src, start_pos);

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_to_byte();
                let len = br.read_u16_le_aligned()?;
                let nlen = br.read_u16_le_aligned()?;
                if (len ^ nlen) != 0xffff {
                    return Err(OptionA2Error::IntegrityMismatch(format!(
                        "DEFLATE stored block len/nlen mismatch ({len:#x} vs {nlen:#x})"
                    )));
                }
                let raw = br.read_slice_aligned(usize::from(len))?;
                let new_len = out.len().checked_add(raw.len()).ok_or_else(|| {
                    OptionA2Error::InvalidInput("gzip output length overflow".to_string())
                })?;
                if new_len > max_output_bytes {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "gzip stream exceeds maximum uncompressed limit ({max_output_bytes} bytes)"
                    )));
                }
                out.extend_from_slice(raw);
            }
            1 => {
                let lit_tree = HuffmanTree::fixed_lit_len();
                let dist_tree = HuffmanTree::fixed_dist();
                decode_huffman_block(
                    &mut br,
                    &lit_tree,
                    &dist_tree,
                    out,
                    member_out_start,
                    max_output_bytes,
                )?;
            }
            2 => {
                let hlit = (br.read_bits(5)? as usize) + 257;
                let hdist = (br.read_bits(5)? as usize) + 1;
                let hclen = (br.read_bits(4)? as usize) + 4;
                if hlit > 286 || hdist > 32 {
                    return Err(OptionA2Error::IntegrityMismatch(format!(
                        "invalid DEFLATE dynamic header counts (hlit={hlit}, hdist={hdist})"
                    )));
                }
                let mut cl_lens = [0u8; 19];
                for &slot in &CL_ORDER[..hclen] {
                    cl_lens[slot] = br.read_bits(3)? as u8;
                }
                let cl_tree = HuffmanTree::from_lengths(&cl_lens, false)?;
                let total_codes = hlit + hdist;
                let mut all_lens = Vec::with_capacity(total_codes);
                while all_lens.len() < total_codes {
                    let sym = cl_tree.decode(&mut br)?;
                    match sym {
                        0..=15 => all_lens.push(sym as u8),
                        16 => {
                            let Some(&prev) = all_lens.last() else {
                                return Err(OptionA2Error::IntegrityMismatch(
                                    "DEFLATE repeat-prev (16) with no previous code length"
                                        .to_string(),
                                ));
                            };
                            let rep = (br.read_bits(2)? as usize) + 3;
                            let next_len = all_lens
                                .len()
                                .checked_add(rep)
                                .filter(|&n| n <= total_codes)
                                .ok_or_else(|| {
                                    OptionA2Error::IntegrityMismatch(
                                        "DEFLATE code-length repeat (16) overflows header"
                                            .to_string(),
                                    )
                                })?;
                            all_lens.resize(next_len, prev);
                        }
                        17 => {
                            let rep = (br.read_bits(3)? as usize) + 3;
                            let next_len = all_lens
                                .len()
                                .checked_add(rep)
                                .filter(|&n| n <= total_codes)
                                .ok_or_else(|| {
                                    OptionA2Error::IntegrityMismatch(
                                        "DEFLATE zero-repeat (17) overflows header".to_string(),
                                    )
                                })?;
                            all_lens.resize(next_len, 0);
                        }
                        18 => {
                            let rep = (br.read_bits(7)? as usize) + 11;
                            let next_len = all_lens
                                .len()
                                .checked_add(rep)
                                .filter(|&n| n <= total_codes)
                                .ok_or_else(|| {
                                    OptionA2Error::IntegrityMismatch(
                                        "DEFLATE zero-repeat (18) overflows header".to_string(),
                                    )
                                })?;
                            all_lens.resize(next_len, 0);
                        }
                        other => {
                            return Err(OptionA2Error::IntegrityMismatch(format!(
                                "invalid DEFLATE code-length symbol {other}"
                            )));
                        }
                    }
                }
                if all_lens[256] == 0 {
                    return Err(OptionA2Error::IntegrityMismatch(
                        "DEFLATE dynamic block missing EOB (256) code".to_string(),
                    ));
                }
                let lit_tree = HuffmanTree::from_lengths(&all_lens[..hlit], false)?;
                let dist_tree = HuffmanTree::from_lengths(&all_lens[hlit..], true)?;
                decode_huffman_block(
                    &mut br,
                    &lit_tree,
                    &dist_tree,
                    out,
                    member_out_start,
                    max_output_bytes,
                )?;
            }
            other => {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "invalid DEFLATE block type {other}"
                )));
            }
        }
        if bfinal == 1 {
            break;
        }
    }

    br.align_to_byte();
    Ok(br.pos)
}

fn skip_nul_terminated(src: &[u8], pos: &mut usize, field: &str) -> Result<(), OptionA2Error> {
    while *pos < src.len() {
        let b = src[*pos];
        *pos += 1;
        if b == 0 {
            return Ok(());
        }
    }
    Err(OptionA2Error::IntegrityMismatch(format!(
        "truncated gzip {field} field"
    )))
}

/// Decompress one or more concatenated RFC 1952 gzip members from `input` into a freshly
/// allocated buffer bounded strictly to `max_output_bytes`, verifying header flags, optional
/// `FHCRC`, IEEE CRC-32, and `ISIZE` on every member.
pub fn decompress_gzip_bounded(
    input: &[u8],
    max_output_bytes: usize,
) -> Result<Vec<u8>, OptionA2Error> {
    if input.len() < 18 {
        return Err(OptionA2Error::InvalidInput(format!(
            "gzip stream too short ({} < 18 bytes)",
            input.len()
        )));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < input.len() {
        let member_start = pos;
        let (hdr, after_hdr) = checked_slice(input, pos, 10, "truncated gzip member header")?;
        if hdr[0] != GZIP_ID1 || hdr[1] != GZIP_ID2 {
            return Err(OptionA2Error::InvalidInput(format!(
                "invalid gzip magic at offset {pos}: {:02x} {:02x}",
                hdr[0], hdr[1]
            )));
        }
        if hdr[2] != GZIP_CM_DEFLATE {
            return Err(OptionA2Error::InvalidInput(format!(
                "unsupported gzip compression method {} (expected 8/DEFLATE)",
                hdr[2]
            )));
        }
        let flg = hdr[3];
        if (flg & F_RESERVED) != 0 {
            return Err(OptionA2Error::InvalidInput(format!(
                "invalid gzip reserved flag bits {flg:#04x}"
            )));
        }
        pos = after_hdr;

        if (flg & F_EXTRA) != 0 {
            let (xlen_bytes, after_xlen) =
                checked_slice(input, pos, 2, "truncated gzip FEXTRA length")?;
            let xlen = u16::from_le_bytes([xlen_bytes[0], xlen_bytes[1]]) as usize;
            let (_, after_extra) =
                checked_slice(input, after_xlen, xlen, "truncated gzip FEXTRA payload")?;
            pos = after_extra;
        }
        if (flg & F_NAME) != 0 {
            skip_nul_terminated(input, &mut pos, "FNAME")?;
        }
        if (flg & F_COMMENT) != 0 {
            skip_nul_terminated(input, &mut pos, "FCOMMENT")?;
        }
        if (flg & F_HCRC) != 0 {
            let (hcrc_bytes, after_hcrc) = checked_slice(input, pos, 2, "truncated gzip FHCRC")?;
            let expected_hcrc = u16::from_le_bytes([hcrc_bytes[0], hcrc_bytes[1]]);
            let actual_hcrc = (crc32_ieee(&input[member_start..pos]) & 0xffff) as u16;
            if actual_hcrc != expected_hcrc {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "gzip FHCRC mismatch (expected {expected_hcrc:#06x}, got {actual_hcrc:#06x})"
                )));
            }
            pos = after_hcrc;
        }

        let member_out_start = out.len();
        pos = inflate_member(input, pos, &mut out, max_output_bytes)?;

        let (trailer, after_trailer) =
            checked_slice(input, pos, 8, "truncated gzip CRC32/ISIZE trailer")?;
        let expected_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
        let expected_isize = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
        pos = after_trailer;

        let member_bytes = &out[member_out_start..];
        let actual_crc = crc32_ieee(member_bytes);
        if actual_crc != expected_crc {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "gzip CRC-32 mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        let actual_isize = member_bytes.len() as u32;
        if actual_isize != expected_isize {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "gzip ISIZE mismatch (expected {expected_isize}, got {actual_isize})"
            )));
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a valid single-member RFC 1952 gzip wrapping stored (`btype=0`) DEFLATE blocks,
    /// optionally including FEXTRA, FNAME, FCOMMENT, and FHCRC.
    fn wrap_gzip_stored(payload: &[u8], with_optional_headers: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let flg = if with_optional_headers {
            F_EXTRA | F_NAME | F_COMMENT | F_HCRC
        } else {
            0
        };
        out.extend_from_slice(&[GZIP_ID1, GZIP_ID2, GZIP_CM_DEFLATE, flg, 0, 0, 0, 0, 0, 3]);
        if with_optional_headers {
            out.extend_from_slice(&4u16.to_le_bytes());
            out.extend_from_slice(b"MZD!");
            out.extend_from_slice(b"stage2-overlay.cpio\0");
            out.extend_from_slice(b"test comment\0");
            let hcrc = (crc32_ieee(&out) & 0xffff) as u16;
            out.extend_from_slice(&hcrc.to_le_bytes());
        }
        let chunks: Vec<&[u8]> = if payload.is_empty() {
            vec![&[]]
        } else {
            payload.chunks(65_535).collect()
        };
        for (i, ch) in chunks.iter().enumerate() {
            let bfinal = u8::from(i + 1 == chunks.len());
            out.push(bfinal); // btype=00 stored
            let len = ch.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(ch);
        }
        out.extend_from_slice(&crc32_ieee(payload).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn decompresses_stored_fixed_dynamic_and_real_gzip_streams_with_fail_closed_checks() {
        // 1. Stored block (empty + multi-chunk + all optional RFC 1952 header fields + FHCRC)
        let empty_gz = wrap_gzip_stored(b"", true);
        assert_eq!(decompress_gzip_bounded(&empty_gz, 1024).unwrap(), b"");

        let mut big = vec![0u8; 140_000];
        for (i, b) in big.iter_mut().enumerate() {
            *b = ((i * 37) ^ (i >> 5)) as u8;
        }
        let big_gz = wrap_gzip_stored(&big, true);
        assert_eq!(decompress_gzip_bounded(&big_gz, 200_000).unwrap(), big);

        // 2. Multi-member concatenated gzip
        let mut concat = wrap_gzip_stored(b"hello ", false);
        concat.extend_from_slice(&wrap_gzip_stored(b"mazda-stage2!", true));
        assert_eq!(
            decompress_gzip_bounded(&concat, 1024).unwrap(),
            b"hello mazda-stage2!"
        );

        // 3. Fixed-Huffman + overlapping RLE back-reference (real `printf 'A%.0s' {1..2000} | gzip -9`)
        //    AND Dynamic-Huffman stream via system `gzip` if available in test environment.
        let sample_payload: Vec<u8> = {
            let mut v = Vec::new();
            v.extend_from_slice(&[b'A'; 4096]);
            for i in 0..4096u32 {
                v.extend_from_slice(&format!("entry-{i:04}-greenlight-stage2\n").into_bytes());
            }
            for i in 0..8192usize {
                v.push(((i.wrapping_mul(251)) ^ (i >> 3)) as u8);
            }
            v
        };
        if let Ok(mut child) = std::process::Command::new("gzip")
            .args(["-9", "-c"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        {
            use std::io::Write;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&sample_payload).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success());
            let decoded = decompress_gzip_bounded(&out.stdout, sample_payload.len() + 64).unwrap();
            assert_eq!(decoded, sample_payload);

            // Hard max_output_bytes zip-bomb bound MUST fail closed!
            assert!(decompress_gzip_bounded(&out.stdout, sample_payload.len() - 1).is_err());

            // 1-bit CRC corruption MUST fail closed!
            let mut bad_crc = out.stdout.clone();
            let n = bad_crc.len();
            bad_crc[n - 6] ^= 0x01;
            assert!(matches!(
                decompress_gzip_bounded(&bad_crc, sample_payload.len() + 64),
                Err(OptionA2Error::IntegrityMismatch(_))
            ));

            // 1-byte ISIZE mismatch MUST fail closed!
            let mut bad_isize = out.stdout.clone();
            bad_isize[n - 1] ^= 0x01;
            assert!(matches!(
                decompress_gzip_bounded(&bad_isize, sample_payload.len() + 64),
                Err(OptionA2Error::IntegrityMismatch(_))
            ));

            // Truncated stream MUST fail closed!
            assert!(decompress_gzip_bounded(&out.stdout[..n - 9], sample_payload.len()).is_err());
        }

        // 4. Static fixed-Huffman vector ("Hello, world!\n" compressed with fixed Huffman `btype=1`)
        //    Verified via RFC 1952 gzip (34 bytes, IEEE CRC-32 = 0x7b55a718).
        const FIXED_HELLO_GZ: &[u8] = &[
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xf3, 0x48, 0xcd, 0xc9,
            0xc9, 0xd7, 0x51, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x51, 0xe4, 0x02, 0x00, 0x18, 0xa7,
            0x55, 0x7b, 0x0e, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            decompress_gzip_bounded(FIXED_HELLO_GZ, 64).unwrap(),
            b"Hello, world!\n"
        );

        // 5. Bad magic / reserved flag / bad FHCRC MUST fail closed!
        assert!(decompress_gzip_bounded(b"not-a-gzip-stream-at-all", 64).is_err());
        let mut bad_flg = empty_gz.clone();
        bad_flg[3] |= 0x20;
        assert!(decompress_gzip_bounded(&bad_flg, 64).is_err());
        let mut bad_hcrc = empty_gz;
        bad_hcrc[10] ^= 0xff;
        assert!(matches!(
            decompress_gzip_bounded(&bad_hcrc, 64),
            Err(OptionA2Error::IntegrityMismatch(_))
        ));
    }

    #[test]
    fn checked_slice_and_fextra_bounds_fail_closed_without_overflow() {
        // Direct checked_add overflow guard: pos + len wraps usize::MAX -> IntegrityMismatch.
        assert!(matches!(
            checked_slice(&[0u8; 32], usize::MAX - 1, 4, "overflow"),
            Err(OptionA2Error::IntegrityMismatch(msg)) if msg == "overflow"
        ));

        // Truncated FEXTRA with huge u16::MAX xlen MUST fail closed cleanly.
        let mut trunc_fextra = vec![
            GZIP_ID1,
            GZIP_ID2,
            GZIP_CM_DEFLATE,
            F_EXTRA,
            0,
            0,
            0,
            0,
            0,
            3,
        ];
        trunc_fextra.extend_from_slice(&u16::MAX.to_le_bytes());
        trunc_fextra.extend_from_slice(&[0u8; 16]);
        assert!(matches!(
            decompress_gzip_bounded(&trunc_fextra, 1024),
            Err(OptionA2Error::IntegrityMismatch(msg)) if msg.contains("FEXTRA payload")
        ));

        // Truncated second member header (< 10 bytes after valid first member) MUST fail closed.
        let mut trunc_member2 = wrap_gzip_stored(b"ok", false);
        trunc_member2.extend_from_slice(&[GZIP_ID1, GZIP_ID2, GZIP_CM_DEFLATE]);
        assert!(matches!(
            decompress_gzip_bounded(&trunc_member2, 1024),
            Err(OptionA2Error::IntegrityMismatch(msg)) if msg.contains("member header")
        ));
    }
}
