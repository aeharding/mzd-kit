// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe `MZD1` Stage 1 bootloader image header parser and verifier (Issue #38).
//!
//! Matches `boot/stage1/pack_stage1.py` and `boot/stage1/board/mazda/cmu_gen1/cmu_gen1.c`
//! byte-for-byte so `option-a2-ffx00`, `mzd-boot-kexec`, `mzd-boot-cli`, and `mzd-pack` share
//! a single zero-dependency source of truth for `mzd-stage1.bin` validation.

#![forbid(unsafe_code)]

use crate::mzb1::crc32_ieee;
use std::fmt;

/// 4-byte ASCII magic (`"MZD1"`) located at offset `0x40` inside the 512-byte Stage 1 preamble.
pub const MZD1_MAGIC: [u8; 4] = *b"MZD1";
/// Length of the 512-byte ARM32 `zImage` + `MZD1` + early PIC stub preamble.
pub const MZD1_PREAMBLE_LEN: usize = 0x200;
/// Offset of ARM32 `zImage` magic (`0x016F2818`).
pub const MZD1_ZIMAGE_MAGIC_OFF: usize = 0x24;
/// ARM32 Linux `zImage` magic constant.
pub const MZD1_ZIMAGE_MAGIC: u32 = 0x016F_2818;
/// Offset of ARM32 `zImage` `_start` (`0`).
pub const MZD1_ZIMAGE_START_OFF: usize = 0x28;
/// Offset of ARM32 `zImage` `_end` (`== total image length`).
pub const MZD1_ZIMAGE_END_OFF: usize = 0x2C;
/// Offset of the 64-byte `MZD1` header inside `mzd-stage1.bin`.
pub const MZD1_HDR_OFF: usize = 0x40;
/// Exact byte length of the `MZD1` header (`64 B`).
pub const MZD1_HDR_LEN: usize = 64;
/// Offset of the early PIC stub / start of the `payload_crc32` coverage region (`0x80`).
pub const MZD1_STUB_OFF: usize = 0x80;
/// Minimum plausible packed Stage 1 image size (`0x200` preamble + `64 B` payload).
pub const MZD1_MIN_BYTES: usize = MZD1_PREAMBLE_LEN + 64;
/// Maximum allowed packed Stage 1 image size (`256 KiB`; production U-Boot SPL is `< 96 KiB`).
pub const MZD1_MAX_BYTES: usize = 256 * 1024;
/// Recommended production Stage 1 size budget (`96 KiB`, matching `build-stage1-uboot.sh`).
pub const MZD1_STAGE1_BUDGET_BYTES: usize = 96 * 1024;
/// Backend flag for stripped mainline U-Boot Stage 1 (`pack_stage1.py::MZD1_BACKEND_UBOOT`).
pub const MZD1_BACKEND_UBOOT: u16 = 0x0001;
/// Default Stage 1 capability bitmap (`cmu_gen1.c::MZD_STAGE1_CAPS`).
pub const MZD1_CAPS_DEFAULT: u32 = 0x0000_003F;

/// Errors returned while verifying a packed `mzd-stage1.bin` image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mzd1Error {
    TooSmall(usize),
    TooLarge { actual: usize, max: usize },
    UnalignedLength(usize),
    BadZimageMagic(u32),
    BadZimageBounds { start: u32, end: u32, total: usize },
    BadMagic([u8; 4]),
    BadHeaderLen(u16),
    BadAbiVersion(u16),
    PayloadLenMismatch { declared: u32, actual: usize },
    HeaderCrcMismatch { expected: u32, actual: u32 },
    PayloadCrcMismatch { expected: u32, actual: u32 },
}

impl fmt::Display for Mzd1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooSmall(n) => {
                write!(f, "MZD1 image too small ({n} bytes, min {MZD1_MIN_BYTES})")
            }
            Self::TooLarge { actual, max } => {
                write!(f, "MZD1 image too large ({actual} bytes, max {max})")
            }
            Self::UnalignedLength(n) => {
                write!(f, "MZD1 image length {n} is not 4-byte aligned")
            }
            Self::BadZimageMagic(m) => {
                write!(f, "MZD1 bad ARM32 zImage magic 0x{m:08x} at 0x24")
            }
            Self::BadZimageBounds { start, end, total } => write!(
                f,
                "MZD1 zImage _start={start}, _end={end} does not match total length {total}"
            ),
            Self::BadMagic(m) => write!(f, "MZD1 bad magic at 0x40: {m:02x?}"),
            Self::BadHeaderLen(n) => {
                write!(f, "MZD1 bad hdr_len={n} (expected {MZD1_HDR_LEN})")
            }
            Self::BadAbiVersion(v) => write!(f, "MZD1 invalid abi_ver={v} (must be >= 1)"),
            Self::PayloadLenMismatch { declared, actual } => write!(
                f,
                "MZD1 payload_len={declared} does not match image length {actual}"
            ),
            Self::HeaderCrcMismatch { expected, actual } => write!(
                f,
                "MZD1 hdr_crc32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
            ),
            Self::PayloadCrcMismatch { expected, actual } => write!(
                f,
                "MZD1 payload_crc32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
            ),
        }
    }
}

impl std::error::Error for Mzd1Error {}

/// Validated 64-byte `MZD1` Stage 1 bootloader image header (`offset 0x40..0x80`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzd1Header {
    pub abi_ver: u16,
    pub ver_major: u16,
    pub ver_minor: u16,
    pub ver_patch: u16,
    pub backend_flags: u16,
    pub caps_bitmap: u32,
    pub payload_len: u32,
    pub payload_crc32: u32,
    pub build_sha: [u8; 16],
    pub epoch_s: u64,
    pub hdr_crc32: u32,
}

impl Mzd1Header {
    /// Canonical `"MAJOR.MINOR.PATCH"` semver string matching `cmu_gen1.c::MZD_STAGE1_VER_STR`.
    pub fn semver_string(&self) -> String {
        format!("{}.{}.{}", self.ver_major, self.ver_minor, self.ver_patch)
    }

    /// Lowercase 32-char hex representation of the truncated 16-byte git/build SHA.
    pub fn build_sha_hex(&self) -> String {
        let mut out = String::with_capacity(32);
        for b in &self.build_sha {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

/// Strictly parse and cryptographically verify (header + payload IEEE 802.3 CRC-32) a packed
/// `mzd-stage1.bin` image against [`MZD1_MAX_BYTES`].
pub fn parse_and_verify_mzd1(image: &[u8]) -> Result<Mzd1Header, Mzd1Error> {
    parse_and_verify_mzd1_with_max(image, MZD1_MAX_BYTES)
}

/// Strictly parse and verify a packed `mzd-stage1.bin` image with a custom size ceiling.
pub fn parse_and_verify_mzd1_with_max(
    image: &[u8],
    max_bytes: usize,
) -> Result<Mzd1Header, Mzd1Error> {
    if image.len() < MZD1_MIN_BYTES {
        return Err(Mzd1Error::TooSmall(image.len()));
    }
    if image.len() > max_bytes {
        return Err(Mzd1Error::TooLarge {
            actual: image.len(),
            max: max_bytes,
        });
    }
    if image.len() % 4 != 0 {
        return Err(Mzd1Error::UnalignedLength(image.len()));
    }

    let zmagic = u32::from_le_bytes([
        image[MZD1_ZIMAGE_MAGIC_OFF],
        image[MZD1_ZIMAGE_MAGIC_OFF + 1],
        image[MZD1_ZIMAGE_MAGIC_OFF + 2],
        image[MZD1_ZIMAGE_MAGIC_OFF + 3],
    ]);
    if zmagic != MZD1_ZIMAGE_MAGIC {
        return Err(Mzd1Error::BadZimageMagic(zmagic));
    }
    let zstart = u32::from_le_bytes([
        image[MZD1_ZIMAGE_START_OFF],
        image[MZD1_ZIMAGE_START_OFF + 1],
        image[MZD1_ZIMAGE_START_OFF + 2],
        image[MZD1_ZIMAGE_START_OFF + 3],
    ]);
    let zend = u32::from_le_bytes([
        image[MZD1_ZIMAGE_END_OFF],
        image[MZD1_ZIMAGE_END_OFF + 1],
        image[MZD1_ZIMAGE_END_OFF + 2],
        image[MZD1_ZIMAGE_END_OFF + 3],
    ]);
    if zstart != 0 || (zend as usize) != image.len() {
        return Err(Mzd1Error::BadZimageBounds {
            start: zstart,
            end: zend,
            total: image.len(),
        });
    }

    let hdr = &image[MZD1_HDR_OFF..MZD1_HDR_OFF + MZD1_HDR_LEN];
    let magic = [hdr[0], hdr[1], hdr[2], hdr[3]];
    if magic != MZD1_MAGIC {
        return Err(Mzd1Error::BadMagic(magic));
    }
    let abi_ver = u16::from_le_bytes([hdr[4], hdr[5]]);
    let hdr_len = u16::from_le_bytes([hdr[6], hdr[7]]);
    let ver_major = u16::from_le_bytes([hdr[8], hdr[9]]);
    let ver_minor = u16::from_le_bytes([hdr[10], hdr[11]]);
    let ver_patch = u16::from_le_bytes([hdr[12], hdr[13]]);
    let backend_flags = u16::from_le_bytes([hdr[14], hdr[15]]);
    let caps_bitmap = u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
    let payload_len = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
    let payload_crc32 = u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
    let mut build_sha = [0u8; 16];
    build_sha.copy_from_slice(&hdr[28..44]);
    let epoch_s = u64::from_le_bytes([
        hdr[44], hdr[45], hdr[46], hdr[47], hdr[48], hdr[49], hdr[50], hdr[51],
    ]);
    // hdr[52..60] reserved
    let hdr_crc32 = u32::from_le_bytes([hdr[60], hdr[61], hdr[62], hdr[63]]);

    if hdr_len as usize != MZD1_HDR_LEN {
        return Err(Mzd1Error::BadHeaderLen(hdr_len));
    }
    if abi_ver == 0 {
        return Err(Mzd1Error::BadAbiVersion(abi_ver));
    }
    if (payload_len as usize) != image.len() {
        return Err(Mzd1Error::PayloadLenMismatch {
            declared: payload_len,
            actual: image.len(),
        });
    }

    let calc_hdr_crc = crc32_ieee(&hdr[..60]);
    if calc_hdr_crc != hdr_crc32 {
        return Err(Mzd1Error::HeaderCrcMismatch {
            expected: calc_hdr_crc,
            actual: hdr_crc32,
        });
    }

    let calc_payload_crc = crc32_ieee(&image[MZD1_STUB_OFF..]);
    if calc_payload_crc != payload_crc32 {
        return Err(Mzd1Error::PayloadCrcMismatch {
            expected: calc_payload_crc,
            actual: payload_crc32,
        });
    }

    Ok(Mzd1Header {
        abi_ver,
        ver_major,
        ver_minor,
        ver_patch,
        backend_flags,
        caps_bitmap,
        payload_len,
        payload_crc32,
        build_sha,
        epoch_s,
        hdr_crc32,
    })
}

/// Build a structurally and CRC-valid synthetic `mzd-stage1.bin` image matching `pack_stage1.py`
/// (useful for deterministic cross-platform tests across `mzd-boot-*`, `option-a2-ffx00`, and
/// `mzd-pack`).
pub fn build_synthetic_mzd1_image(
    ver_major: u16,
    ver_minor: u16,
    ver_patch: u16,
    abi_ver: u16,
    body: &[u8],
) -> Vec<u8> {
    let min_body = 64usize;
    let body_len = ((body.len().max(min_body)) + 3) & !3;
    let total_len = MZD1_PREAMBLE_LEN + body_len;
    let mut img = vec![0u8; total_len];

    // ARM32 NOP sled (`0xE1A00000`) in 0x000..0x020 + branch to 0x080 at 0x020
    for i in (0..0x20).step_by(4) {
        img[i..i + 4].copy_from_slice(&0xE1A0_0000u32.to_le_bytes());
    }
    img[0x20..0x24].copy_from_slice(&0xEA00_0016u32.to_le_bytes()); // b +0x60 -> 0x080
    img[MZD1_ZIMAGE_MAGIC_OFF..MZD1_ZIMAGE_MAGIC_OFF + 4]
        .copy_from_slice(&MZD1_ZIMAGE_MAGIC.to_le_bytes());
    img[MZD1_ZIMAGE_START_OFF..MZD1_ZIMAGE_START_OFF + 4].copy_from_slice(&0u32.to_le_bytes());
    img[MZD1_ZIMAGE_END_OFF..MZD1_ZIMAGE_END_OFF + 4]
        .copy_from_slice(&(total_len as u32).to_le_bytes());

    // Populate stub + payload body before computing CRCs
    for i in (MZD1_STUB_OFF..MZD1_PREAMBLE_LEN).step_by(4) {
        img[i..i + 4].copy_from_slice(&0xE1A0_0000u32.to_le_bytes());
    }
    img[MZD1_PREAMBLE_LEN..MZD1_PREAMBLE_LEN + body.len()].copy_from_slice(body);

    let payload_crc = crc32_ieee(&img[MZD1_STUB_OFF..]);
    let mut hdr = [0u8; MZD1_HDR_LEN];
    hdr[0..4].copy_from_slice(&MZD1_MAGIC);
    hdr[4..6].copy_from_slice(&abi_ver.to_le_bytes());
    hdr[6..8].copy_from_slice(&(MZD1_HDR_LEN as u16).to_le_bytes());
    hdr[8..10].copy_from_slice(&ver_major.to_le_bytes());
    hdr[10..12].copy_from_slice(&ver_minor.to_le_bytes());
    hdr[12..14].copy_from_slice(&ver_patch.to_le_bytes());
    hdr[14..16].copy_from_slice(&MZD1_BACKEND_UBOOT.to_le_bytes());
    hdr[16..20].copy_from_slice(&MZD1_CAPS_DEFAULT.to_le_bytes());
    hdr[20..24].copy_from_slice(&(total_len as u32).to_le_bytes());
    hdr[24..28].copy_from_slice(&payload_crc.to_le_bytes());
    hdr[28..44].copy_from_slice(&[0xABu8; 16]);
    hdr[44..52].copy_from_slice(&1_734_000_000u64.to_le_bytes());
    let hdr_crc = crc32_ieee(&hdr[..60]);
    hdr[60..64].copy_from_slice(&hdr_crc.to_le_bytes());

    img[MZD1_HDR_OFF..MZD1_HDR_OFF + MZD1_HDR_LEN].copy_from_slice(&hdr);
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mzd1_roundtrip_and_tamper_rejection() {
        let img = build_synthetic_mzd1_image(1, 2, 3, 1, b"stage1-uboot-spl-payload");
        let parsed = parse_and_verify_mzd1(&img).expect("valid MZD1 image");
        assert_eq!(parsed.semver_string(), "1.2.3");
        assert_eq!(parsed.abi_ver, 1);
        assert_eq!(parsed.backend_flags, MZD1_BACKEND_UBOOT);
        assert_eq!(parsed.caps_bitmap, MZD1_CAPS_DEFAULT);
        assert_eq!(parsed.payload_len as usize, img.len());

        // Header CRC tamper rejected
        let mut bad_hdr = img.clone();
        bad_hdr[MZD1_HDR_OFF + 8] ^= 0x01;
        assert!(matches!(
            parse_and_verify_mzd1(&bad_hdr),
            Err(Mzd1Error::HeaderCrcMismatch { .. })
        ));

        // Payload CRC tamper rejected
        let mut bad_body = img.clone();
        bad_body[MZD1_PREAMBLE_LEN] ^= 0xFF;
        assert!(matches!(
            parse_and_verify_mzd1(&bad_body),
            Err(Mzd1Error::PayloadCrcMismatch { .. })
        ));

        // Bad ARM zImage magic rejected
        let mut bad_z = img.clone();
        bad_z[MZD1_ZIMAGE_MAGIC_OFF] ^= 0xFF;
        assert!(matches!(
            parse_and_verify_mzd1(&bad_z),
            Err(Mzd1Error::BadZimageMagic(_))
        ));

        // Unaligned length rejected
        let mut unaligned = img.clone();
        unaligned.push(0);
        assert!(matches!(
            parse_and_verify_mzd1(&unaligned),
            Err(Mzd1Error::UnalignedLength(_))
        ));
    }
}
