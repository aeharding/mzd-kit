// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust FIPS 180-4 / RFC 6234 streaming SHA-256 implementation.
//!
//! Zero external dependencies and zero `unsafe` code so the chainloader stays
//! small, fully auditable, and builds offline for both macOS and static ARMv7
//! musl (stock Mazda Connect Linux 3.0.35 carrier).

use std::fmt;
use std::io::{self, Read};

/// Streaming read buffer size (64 KiB) — keeps memory footprint tiny on ARMv7.
const STREAM_BUF_LEN: usize = 64 * 1024;

/// Initial hash values H^(0) per FIPS 180-4 §5.3.3.
const INIT_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Round constants K_0..K_63 per FIPS 180-4 §4.2.2.
const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// A validated 32-byte SHA-256 digest.
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 32]);

/// Error returned when parsing a hex-encoded SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestParseError {
    InvalidLength { got: usize },
    InvalidHexChar { pos: usize, ch: char },
}

impl fmt::Display for DigestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { got } => {
                write!(f, "expected 64 hex characters for SHA-256, got {got}")
            }
            Self::InvalidHexChar { pos, ch } => {
                write!(f, "invalid hex character {ch:?} at byte offset {pos}")
            }
        }
    }
}

impl std::error::Error for DigestParseError {}

impl Digest {
    /// Parse a strict 64-character hex string (case-insensitive, no whitespace).
    pub fn from_hex(s: &str) -> Result<Self, DigestParseError> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(DigestParseError::InvalidLength { got: bytes.len() });
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = decode_nibble(pair[0], i * 2)?;
            let lo = decode_nibble(pair[1], i * 2 + 1)?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// Format as a 64-character lowercase hexadecimal string.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for &b in &self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    /// Constant-time digest comparison.
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut diff = 0u8;
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({})", self.to_hex())
    }
}

fn decode_nibble(b: u8, pos: usize) -> Result<u8, DigestParseError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(DigestParseError::InvalidHexChar { pos, ch: b as char }),
    }
}

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: INIT_STATE,
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.block_len > 0 {
            let need = 64 - self.block_len;
            if data.len() < need {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..need]);
            let blk = self.block;
            compress(&mut self.state, &blk);
            self.block_len = 0;
            data = &data[need..];
        }

        let (chunks, rem) = data.as_chunks::<64>();
        for blk in chunks {
            compress(&mut self.state, blk);
        }

        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> Digest {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;

        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let blk = self.block;
            compress(&mut self.state, &blk);
            self.block_len = 0;
        }

        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.block;
        compress(&mut self.state, &blk);

        let mut out = [0u8; 32];
        for (i, &word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        Digest(out)
    }

    /// Hash an in-memory slice in one shot.
    pub fn hash_bytes(data: &[u8]) -> Digest {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }

    /// Stream from any [`Read`] in fixed 64 KiB chunks, returning `(digest, bytes_read)`.
    pub fn hash_reader<R: Read>(reader: &mut R) -> io::Result<(Digest, u64)> {
        let mut hasher = Self::new();
        let mut buf = vec![0u8; STREAM_BUF_LEN];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total = total.checked_add(n as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "stream length overflow")
            })?;
        }
        Ok((hasher.finalize(), total))
    }
}

/// Rolling 16-word, 64-round unrolled FIPS 180-4 SHA-256 block compression (zero `unsafe`).
///
/// Unrolling by 8 rounds eliminates register-copy shuffles and array bounds checks so
/// ARMv7 Cortex-A9 achieves multi-fold higher throughput during cold-boot verification.
/// `#[inline(never)]` keeps one hot copy resident in Cortex-A9's 32 KiB L1 I-cache.
#[inline(never)]
fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [
        u32::from_be_bytes([block[0], block[1], block[2], block[3]]),
        u32::from_be_bytes([block[4], block[5], block[6], block[7]]),
        u32::from_be_bytes([block[8], block[9], block[10], block[11]]),
        u32::from_be_bytes([block[12], block[13], block[14], block[15]]),
        u32::from_be_bytes([block[16], block[17], block[18], block[19]]),
        u32::from_be_bytes([block[20], block[21], block[22], block[23]]),
        u32::from_be_bytes([block[24], block[25], block[26], block[27]]),
        u32::from_be_bytes([block[28], block[29], block[30], block[31]]),
        u32::from_be_bytes([block[32], block[33], block[34], block[35]]),
        u32::from_be_bytes([block[36], block[37], block[38], block[39]]),
        u32::from_be_bytes([block[40], block[41], block[42], block[43]]),
        u32::from_be_bytes([block[44], block[45], block[46], block[47]]),
        u32::from_be_bytes([block[48], block[49], block[50], block[51]]),
        u32::from_be_bytes([block[52], block[53], block[54], block[55]]),
        u32::from_be_bytes([block[56], block[57], block[58], block[59]]),
        u32::from_be_bytes([block[60], block[61], block[62], block[63]]),
    ];

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    macro_rules! round {
        ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident, $k:expr, $w:expr) => {{
            let s1 = $e.rotate_right(6) ^ $e.rotate_right(11) ^ $e.rotate_right(25);
            let ch = ($e & $f) ^ ((!$e) & $g);
            let temp1 = $h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add($k)
                .wrapping_add($w);
            let s0 = $a.rotate_right(2) ^ $a.rotate_right(13) ^ $a.rotate_right(22);
            let maj = ($a & $b) ^ ($a & $c) ^ ($b & $c);
            $d = $d.wrapping_add(temp1);
            $h = temp1.wrapping_add(s0.wrapping_add(maj));
        }};
    }

    macro_rules! expand {
        ($i:expr) => {{
            let w15 = w[($i + 1) & 15];
            let w2 = w[($i + 14) & 15];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            let nw = w[$i & 15]
                .wrapping_add(s0)
                .wrapping_add(w[($i + 9) & 15])
                .wrapping_add(s1);
            w[$i & 15] = nw;
            nw
        }};
    }

    // Rounds 0..16 (initial 16 message words)
    round!(a, b, c, d, e, f, g, h, K[0], w[0]);
    round!(h, a, b, c, d, e, f, g, K[1], w[1]);
    round!(g, h, a, b, c, d, e, f, K[2], w[2]);
    round!(f, g, h, a, b, c, d, e, K[3], w[3]);
    round!(e, f, g, h, a, b, c, d, K[4], w[4]);
    round!(d, e, f, g, h, a, b, c, K[5], w[5]);
    round!(c, d, e, f, g, h, a, b, K[6], w[6]);
    round!(b, c, d, e, f, g, h, a, K[7], w[7]);

    round!(a, b, c, d, e, f, g, h, K[8], w[8]);
    round!(h, a, b, c, d, e, f, g, K[9], w[9]);
    round!(g, h, a, b, c, d, e, f, K[10], w[10]);
    round!(f, g, h, a, b, c, d, e, K[11], w[11]);
    round!(e, f, g, h, a, b, c, d, K[12], w[12]);
    round!(d, e, f, g, h, a, b, c, K[13], w[13]);
    round!(c, d, e, f, g, h, a, b, K[14], w[14]);
    round!(b, c, d, e, f, g, h, a, K[15], w[15]);

    // Rounds 16..64 (rolling 16-word schedule, 8 rounds per block)
    macro_rules! eight_expanded_rounds {
        ($base:expr) => {{
            let w0 = expand!($base);
            round!(a, b, c, d, e, f, g, h, K[$base], w0);
            let w1 = expand!($base + 1);
            round!(h, a, b, c, d, e, f, g, K[$base + 1], w1);
            let w2 = expand!($base + 2);
            round!(g, h, a, b, c, d, e, f, K[$base + 2], w2);
            let w3 = expand!($base + 3);
            round!(f, g, h, a, b, c, d, e, K[$base + 3], w3);
            let w4 = expand!($base + 4);
            round!(e, f, g, h, a, b, c, d, K[$base + 4], w4);
            let w5 = expand!($base + 5);
            round!(d, e, f, g, h, a, b, c, K[$base + 5], w5);
            let w6 = expand!($base + 6);
            round!(c, d, e, f, g, h, a, b, K[$base + 6], w6);
            let w7 = expand!($base + 7);
            round!(b, c, d, e, f, g, h, a, K[$base + 7], w7);
        }};
    }

    macro_rules! expand_final {
        ($i:expr) => {{
            let w15 = w[($i + 1) & 15];
            let w2 = w[($i + 14) & 15];
            let s0 = w15.rotate_right(7) ^ w15.rotate_right(18) ^ (w15 >> 3);
            let s1 = w2.rotate_right(17) ^ w2.rotate_right(19) ^ (w2 >> 10);
            w[$i & 15]
                .wrapping_add(s0)
                .wrapping_add(w[($i + 9) & 15])
                .wrapping_add(s1)
        }};
    }

    eight_expanded_rounds!(16);
    eight_expanded_rounds!(24);
    eight_expanded_rounds!(32);
    eight_expanded_rounds!(40);
    eight_expanded_rounds!(48);

    // Final 8 rounds (56..64): rounds 56..62 still feed w[i-2] for rounds 58..63;
    // only rounds 62 and 63 are never read again.
    let w56 = expand!(56);
    round!(a, b, c, d, e, f, g, h, K[56], w56);
    let w57 = expand!(57);
    round!(h, a, b, c, d, e, f, g, K[57], w57);
    let w58 = expand!(58);
    round!(g, h, a, b, c, d, e, f, K[58], w58);
    let w59 = expand!(59);
    round!(f, g, h, a, b, c, d, e, K[59], w59);
    let w60 = expand!(60);
    round!(e, f, g, h, a, b, c, d, K[60], w60);
    let w61 = expand!(61);
    round!(d, e, f, g, h, a, b, c, K[61], w61);
    let w62 = expand_final!(62);
    round!(c, d, e, f, g, h, a, b, K[62], w62);
    let w63 = expand_final!(63);
    round!(b, c, d, e, f, g, h, a, K[63], w63);

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}
