// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency Netlink-style 4-byte-aligned binary TLV codec (`[tag: u16][len: u16][val][pad]`).
//!
//! Used inside `/run/mzd/hal.sock` payloads strictly for variable-length strings, descriptor
//! lists, and additive v1 fields so unknown tags are skipped cleanly in O(1).

#![forbid(unsafe_code)]

use std::fmt;

/// Fixed 4-byte TLV header size (`tag: u16 LE` + `len: u16 LE`).
pub const TLV_HDR_LEN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlvError {
    Truncated,
    Overflow,
    InvalidUtf8,
}

impl fmt::Display for TlvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated binary TLV attribute"),
            Self::Overflow => f.write_str("binary TLV payload exceeds u16 length bound"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 in binary TLV string attribute"),
        }
    }
}

impl std::error::Error for TlvError {}

/// Round `len` up to the next 4-byte boundary (`NLA_ALIGNTO = 4`).
#[inline]
pub const fn align4(len: usize) -> usize {
    (len + 3) & !3
}

/// Append one 4-byte-aligned TLV attribute (`[tag: u16 LE][len: u16 LE][val][0..3 zero pad]`).
pub fn push_tlv(buf: &mut Vec<u8>, tag: u16, val: &[u8]) -> Result<(), TlvError> {
    let len_u16 = u16::try_from(val.len()).map_err(|_| TlvError::Overflow)?;
    let pad = align4(val.len()) - val.len();
    buf.reserve(TLV_HDR_LEN + val.len() + pad);
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&len_u16.to_le_bytes());
    buf.extend_from_slice(val);
    buf.resize(buf.len() + pad, 0);
    Ok(())
}

/// Append a UTF-8 string TLV attribute.
pub fn push_tlv_str(buf: &mut Vec<u8>, tag: u16, s: &str) -> Result<(), TlvError> {
    push_tlv(buf, tag, s.as_bytes())
}

/// Append a `u32` little-endian TLV attribute.
pub fn push_tlv_u32(buf: &mut Vec<u8>, tag: u16, v: u32) -> Result<(), TlvError> {
    push_tlv(buf, tag, &v.to_le_bytes())
}

/// Append a `u64` little-endian TLV attribute.
pub fn push_tlv_u64(buf: &mut Vec<u8>, tag: u16, v: u64) -> Result<(), TlvError> {
    push_tlv(buf, tag, &v.to_le_bytes())
}

/// Zero-allocation iterator over 4-byte-aligned TLV attributes.
#[derive(Clone, Copy)]
pub struct TlvIter<'a> {
    rem: &'a [u8],
}

impl<'a> TlvIter<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { rem: bytes }
    }
}

impl<'a> Iterator for TlvIter<'a> {
    type Item = Result<(u16, &'a [u8]), TlvError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rem.is_empty() {
            return None;
        }
        if self.rem.len() < TLV_HDR_LEN {
            self.rem = &[];
            return Some(Err(TlvError::Truncated));
        }
        let tag = u16::from_le_bytes([self.rem[0], self.rem[1]]);
        let len = usize::from(u16::from_le_bytes([self.rem[2], self.rem[3]]));
        let padded = align4(len);
        let total = TLV_HDR_LEN.saturating_add(padded);
        if self.rem.len() < TLV_HDR_LEN.saturating_add(len) {
            self.rem = &[];
            return Some(Err(TlvError::Truncated));
        }
        let val = &self.rem[TLV_HDR_LEN..TLV_HDR_LEN + len];
        // Allow final attribute to omit trailing alignment padding if truncated cleanly at len.
        self.rem = if self.rem.len() >= total {
            &self.rem[total..]
        } else {
            &[]
        };
        Some(Ok((tag, val)))
    }
}

/// Decode a UTF-8 string slice from a TLV value.
pub fn tlv_as_str(val: &[u8]) -> Result<&str, TlvError> {
    std::str::from_utf8(val).map_err(|_| TlvError::InvalidUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlv_4byte_alignment_roundtrip_and_unknown_tag_skip() {
        let mut buf = Vec::new();
        push_tlv_str(&mut buf, 0x0001, "WORT").unwrap();
        push_tlv_str(&mut buf, 0x0099, "future-ext").unwrap();
        push_tlv_u64(&mut buf, 0x0002, 16_777_216).unwrap();
        assert_eq!(buf.len() % 4, 0);

        let items: Vec<(u16, &[u8])> = TlvIter::new(&buf).collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, 0x0001);
        assert_eq!(tlv_as_str(items[0].1).unwrap(), "WORT");
        assert_eq!(items[1].0, 0x0099);
        assert_eq!(
            u64::from_le_bytes(items[2].1.try_into().unwrap()),
            16_777_216
        );
    }

    #[test]
    fn tlv_truncated_payload_fails_closed() {
        let bad = [0x01u8, 0x00, 0x08, 0x00, 0xAA, 0xBB];
        let mut it = TlvIter::new(&bad);
        assert_eq!(it.next(), Some(Err(TlvError::Truncated)));
        assert_eq!(it.next(), None);
    }
}
