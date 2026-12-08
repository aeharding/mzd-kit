// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust ARM32 `zImage` validation and appended-DTB splicing.

#![forbid(unsafe_code)]

use crate::fdt::{FDT_MAGIC, FDT_MAX_BYTES};
use std::fmt;

/// ARM32 Linux `zImage` magic offset (`0x24`) and little-endian value (`0x016f2818`).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = [0x18, 0x28, 0x6f, 0x01];

/// Minimum valid ARM32 `zImage` header length (`48` bytes covers `_magic`, `_start`, `_end`).
pub const MIN_ZIMAGE_BYTES: usize = 48;
/// Maximum combined `zImage || dtb` payload accepted for USB Live-CD boot (`96 MiB`,
/// keeping `[0x1200_0000 .. 0x1800_0000)` strictly below the `lvds_fb0` carveout).
pub const MAX_ZIMAGE_BYTES: usize = 96 * 1024 * 1024;

/// Errors from ARM32 `zImage` validation or DTB splicing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZimageError(pub String);

impl fmt::Display for ZimageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ZimageError {}

/// Validated `zImage || patched_dtb` buffer ready to stage into `SYS_kexec_load`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedZimage {
    pub bytes: Vec<u8>,
    pub raw_zimage_len: usize,
    pub stripped_embedded_dtb: bool,
}

/// Validate the ARM32 `zImage` header magic at offset `0x24`.
pub fn validate_zimage_header(zimage: &[u8]) -> Result<(), ZimageError> {
    if zimage.len() < MIN_ZIMAGE_BYTES {
        return Err(ZimageError(format!(
            "zImage too small ({} bytes; need >= {MIN_ZIMAGE_BYTES})",
            zimage.len()
        )));
    }
    if zimage.len() > MAX_ZIMAGE_BYTES {
        return Err(ZimageError(format!(
            "zImage size {} exceeds ceiling {MAX_ZIMAGE_BYTES}",
            zimage.len()
        )));
    }
    if zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(ZimageError(
            "missing ARM32 zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }
    Ok(())
}

/// Compute the raw `zImage` prefix length before any pre-appended DTB.
///
/// Returns `(raw_len, stripped_embedded_dtb)`.
pub fn strip_appended_dtb_len(zimage: &[u8]) -> Result<(usize, bool), ZimageError> {
    validate_zimage_header(zimage)?;
    let z_start = u32::from_le_bytes([zimage[0x28], zimage[0x29], zimage[0x2a], zimage[0x2b]]);
    let z_end = u32::from_le_bytes([zimage[0x2c], zimage[0x2d], zimage[0x2e], zimage[0x2f]]);
    if z_end > z_start {
        let zsz = (z_end - z_start) as usize;
        if zsz >= MIN_ZIMAGE_BYTES
            && zsz < zimage.len()
            && zimage.len() - zsz >= 4
            && zimage[zsz..zsz + 4] == FDT_MAGIC
        {
            return Ok((zsz, true));
        }
    }
    Ok((zimage.len(), false))
}

/// Validate `zimage` and `dtb`, strip any stale appended DTB from `zimage`, and splice
/// `raw_zimage || dtb` so BOTH `CONFIG_ARM_APPENDED_DTB=y` and standard `r2`-DTB kernels boot.
pub fn splice_zimage_with_dtb(zimage: &[u8], dtb: &[u8]) -> Result<PreparedZimage, ZimageError> {
    let (raw_zimage_len, stripped_embedded_dtb) = strip_appended_dtb_len(zimage)?;
    if dtb.len() < 40 || dtb.len() > FDT_MAX_BYTES || dtb[..4] != FDT_MAGIC {
        return Err(ZimageError(format!(
            "invalid DTB payload (len={}, expected FDT magic 0xd00dfeed)",
            dtb.len()
        )));
    }
    let total = raw_zimage_len
        .checked_add(dtb.len())
        .ok_or_else(|| ZimageError("zImage + DTB length overflow".to_string()))?;
    if total > MAX_ZIMAGE_BYTES {
        return Err(ZimageError(format!(
            "spliced zImage+DTB size {total} exceeds safe ceiling {MAX_ZIMAGE_BYTES}"
        )));
    }
    let mut bytes = Vec::with_capacity(total);
    bytes.extend_from_slice(&zimage[..raw_zimage_len]);
    bytes.extend_from_slice(dtb);
    Ok(PreparedZimage {
        bytes,
        raw_zimage_len,
        stripped_embedded_dtb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_zimage(raw_len: usize) -> Vec<u8> {
        let mut buf = vec![0xAAu8; raw_len];
        buf[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        buf[0x2c..0x30].copy_from_slice(&(raw_len as u32).to_le_bytes());
        buf
    }

    fn fake_dtb(fill: u8) -> Vec<u8> {
        let mut dtb = vec![fill; 64];
        dtb[..4].copy_from_slice(&FDT_MAGIC);
        dtb
    }

    #[test]
    fn splices_plain_zimage_and_replaces_existing_appended_dtb() {
        let plain = fake_zimage(128);
        let dtb1 = fake_dtb(0x11);
        let first = splice_zimage_with_dtb(&plain, &dtb1).expect("splice plain");
        assert!(!first.stripped_embedded_dtb);
        assert_eq!(first.raw_zimage_len, 128);
        assert_eq!(first.bytes.len(), 192);

        let dtb2 = fake_dtb(0x22);
        let second = splice_zimage_with_dtb(&first.bytes, &dtb2).expect("replace appended dtb");
        assert!(second.stripped_embedded_dtb);
        assert_eq!(second.raw_zimage_len, 128);
        assert_eq!(second.bytes.len(), 192);
        assert_eq!(&second.bytes[128..], dtb2.as_slice());
    }

    #[test]
    fn rejects_invalid_zimage_or_dtb_magic() {
        assert!(splice_zimage_with_dtb(&[0u8; 64], &fake_dtb(0x11)).is_err());
        assert!(splice_zimage_with_dtb(&fake_zimage(64), &[0u8; 64]).is_err());
    }
}
