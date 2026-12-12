// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic IEC 62106 / NRSC-4-B FM RDS & RBDS 4-block group decoder.
//!
//! Decodes standard 4 × 16-bit RDS/RBDS groups (`[Block A, Block B, Block C, Block D]`) into
//! normalized station metadata ([`RdsMetadataUpdate`]: `PS`, `RT`, `PTY`, `PI`) and optional
//! Group 4A Clock Time observations ([`RdsClockTime`]).
//!
//! Designed strictly `#![forbid(unsafe_code)]`, zero external crates, zero heap growth on
//! malformed input.

#![forbid(unsafe_code)]

use crate::time::civil_to_utc_ms;
use mzd_protocol::VehicleRegion;

/// Standard 4-block (64-bit payload) IEC 62106 / NRSC-4-B RDS/RBDS group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdsRawGroup {
    /// Block A: 16-bit Program Identification (`PI`) code.
    pub block_a: u16,
    /// Block B: `[15:12]` Group Type, `[11]` Version (`0`=A, `1`=B), `[10]` TP, `[9:5]` PTY, `[4:0]` type-specific.
    pub block_b: u16,
    /// Block C: Group-specific data (or `PI` repeat in Version B groups).
    pub block_c: u16,
    /// Block D: Group-specific data (PS/RT characters, TMC payload, or CT time bits).
    pub block_d: u16,
}

impl RdsRawGroup {
    /// Program Identification (`PI`) code from Block A.
    #[inline]
    pub const fn pi(self) -> u16 {
        self.block_a
    }

    /// 4-bit RDS group type (`0..=15`) from Block B `[15:12]`.
    #[inline]
    pub const fn group_type(self) -> u8 {
        ((self.block_b >> 12) & 0x0F) as u8
    }

    /// `false` = Version A, `true` = Version B (Block B bit 11).
    #[inline]
    pub const fn is_version_b(self) -> bool {
        (self.block_b & 0x0800) != 0
    }

    /// Traffic Programme (`TP`) flag (Block B bit 10).
    #[inline]
    pub const fn tp(self) -> bool {
        (self.block_b & 0x0400) != 0
    }

    /// 5-bit Program Type (`PTY`, `0..=31`) from Block B `[9:5]`.
    #[inline]
    pub const fn pty_code(self) -> u8 {
        ((self.block_b >> 5) & 0x1F) as u8
    }
}

/// Normalized RDS / HD station metadata delta delivered upward into [`crate::tuner::TunerController`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RdsMetadataUpdate {
    pub pi: Option<u16>,
    /// `true` when Block A `PI` transitioned from a previously seen non-zero station to a new station,
    /// signalling callers to clear stale `station` / `radio_text` / `pty` / `hd_subchannel` fields.
    pub pi_changed: bool,
    pub station: Option<String>,
    pub radio_text: Option<String>,
    pub pty: Option<String>,
    pub hd_subchannel: Option<u8>,
}

impl RdsMetadataUpdate {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pi.is_none()
            && !self.pi_changed
            && self.station.is_none()
            && self.radio_text.is_none()
            && self.pty.is_none()
            && self.hd_subchannel.is_none()
    }
}

/// Decoded RDS Group 4A Clock Time & Date (`CT`, IEC 62106 §3.1.5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdsClockTime {
    /// UTC timestamp in milliseconds since Unix epoch (`1970-01-01T00:00:00Z`).
    pub utc_ms: i64,
    /// Signed local time offset from UTC in minutes (multiple of 30 minutes, `-720..=+720`).
    pub utc_offset_min: i16,
}

/// Map 5-bit RDS/RBDS Program Type (`0..=31`) to a human-readable label for `region`.
///
/// Uses the NRSC-4-B (RBDS) table for [`VehicleRegion::NorthAmerica`] (and [`VehicleRegion::Unknown`]
/// fallback, matching `RadioBand::region_grid`) and the IEC 62106 (RDS) table for
/// [`VehicleRegion::Europe`] / [`VehicleRegion::Japan`]. Returns `None` for `0` ("None / Undefined")
/// and unassigned codes.
pub const fn pty_name(region: VehicleRegion, pty_code: u8) -> Option<&'static str> {
    match region {
        VehicleRegion::NorthAmerica | VehicleRegion::Unknown => match pty_code {
            1 => Some("News"),
            2 => Some("Information"),
            3 => Some("Sports"),
            4 => Some("Talk"),
            5 => Some("Rock"),
            6 => Some("Classic Rock"),
            7 => Some("Adult Hits"),
            8 => Some("Soft Rock"),
            9 => Some("Top 40"),
            10 => Some("Country"),
            11 => Some("Oldies"),
            12 => Some("Soft"),
            13 => Some("Nostalgia"),
            14 => Some("Jazz"),
            15 => Some("Classical"),
            16 => Some("Rhythm and Blues"),
            17 => Some("Soft R&B"),
            18 => Some("Foreign Language"),
            19 => Some("Religious Music"),
            20 => Some("Religious Talk"),
            21 => Some("Personality"),
            22 => Some("Public"),
            23 => Some("College"),
            24 => Some("Spanish Talk"),
            25 => Some("Spanish Music"),
            26 => Some("Hip-Hop"),
            29 => Some("Weather"),
            30 => Some("Emergency Test"),
            31 => Some("Emergency!"),
            _ => None,
        },
        _ => match pty_code {
            1 => Some("News"),
            2 => Some("Current Affairs"),
            3 => Some("Information"),
            4 => Some("Sport"),
            5 => Some("Education"),
            6 => Some("Drama"),
            7 => Some("Culture"),
            8 => Some("Science"),
            9 => Some("Varied"),
            10 => Some("Pop Music"),
            11 => Some("Rock Music"),
            12 => Some("Easy Listening"),
            13 => Some("Light Classical"),
            14 => Some("Serious Classical"),
            15 => Some("Other Music"),
            16 => Some("Weather"),
            17 => Some("Finance"),
            18 => Some("Children's Programmes"),
            19 => Some("Social Affairs"),
            20 => Some("Religion"),
            21 => Some("Phone-In"),
            22 => Some("Travel"),
            23 => Some("Leisure"),
            24 => Some("Jazz Music"),
            25 => Some("Country Music"),
            26 => Some("National Music"),
            27 => Some("Oldies Music"),
            28 => Some("Folk Music"),
            29 => Some("Documentary"),
            30 => Some("Alarm Test"),
            31 => Some("Alarm!"),
            _ => None,
        },
    }
}

/// Convert a single IEC 62106 Annex E Table E.1 (Basic RDS G0) byte to Unicode `char`.
///
/// Stops/filters non-printable control bytes (`< 0x20` and `0x7F`).
pub const fn decode_rds_g0_byte(b: u8) -> Option<char> {
    match b {
        0x00..=0x1F | 0x7F => None,
        // RDS G0 differs from plain ASCII at 4 positions:
        0x24 => Some('¤'),
        0x5E => Some('―'),
        0x60 => Some('‖'),
        0x7E => Some('¯'),
        0x20..=0x7D => Some(b as char),
        // IEC 62106 Annex E Table E.1 G0 upper half (0x80..=0xFF):
        0x80 => Some('á'),
        0x81 => Some('à'),
        0x82 => Some('é'),
        0x83 => Some('è'),
        0x84 => Some('í'),
        0x85 => Some('ì'),
        0x86 => Some('ó'),
        0x87 => Some('ò'),
        0x88 => Some('ú'),
        0x89 => Some('ù'),
        0x8A => Some('Ñ'),
        0x8B => Some('Ç'),
        0x8C => Some('Ş'),
        0x8D => Some('β'),
        0x8E => Some('¡'),
        0x8F => Some('Ĳ'),
        0x90 => Some('â'),
        0x91 => Some('ä'),
        0x92 => Some('ê'),
        0x93 => Some('ë'),
        0x94 => Some('î'),
        0x95 => Some('ï'),
        0x96 => Some('ô'),
        0x97 => Some('ö'),
        0x98 => Some('û'),
        0x99 => Some('ü'),
        0x9A => Some('ñ'),
        0x9B => Some('ç'),
        0x9C => Some('ş'),
        0x9D => Some('ğ'),
        0x9E => Some('ı'),
        0x9F => Some('ĳ'),
        0xA0 => Some('ª'),
        0xA1 => Some('α'),
        0xA2 => Some('©'),
        0xA3 => Some('‰'),
        0xA4 => Some('Ğ'),
        0xA5 => Some('ě'),
        0xA6 => Some('ň'),
        0xA7 => Some('ő'),
        0xA8 => Some('π'),
        0xA9 => Some('€'),
        0xAA => Some('£'),
        0xAB => Some('$'),
        0xAC => Some('←'),
        0xAD => Some('↑'),
        0xAE => Some('→'),
        0xAF => Some('↓'),
        0xB0 => Some('º'),
        0xB1 => Some('¹'),
        0xB2 => Some('²'),
        0xB3 => Some('³'),
        0xB4 => Some('±'),
        0xB5 => Some('İ'),
        0xB6 => Some('ń'),
        0xB7 => Some('ű'),
        0xB8 => Some('µ'),
        0xB9 => Some('¿'),
        0xBA => Some('÷'),
        0xBB => Some('°'),
        0xBC => Some('¼'),
        0xBD => Some('½'),
        0xBE => Some('¾'),
        0xBF => Some('§'),
        0xC0 => Some('Á'),
        0xC1 => Some('À'),
        0xC2 => Some('É'),
        0xC3 => Some('È'),
        0xC4 => Some('Í'),
        0xC5 => Some('Ì'),
        0xC6 => Some('Ó'),
        0xC7 => Some('Ò'),
        0xC8 => Some('Ú'),
        0xC9 => Some('Ù'),
        0xCA => Some('Ř'),
        0xCB => Some('Č'),
        0xCC => Some('Š'),
        0xCD => Some('Ž'),
        0xCE => Some('Đ'),
        0xCF => Some('Ŀ'),
        0xD0 => Some('Â'),
        0xD1 => Some('Ä'),
        0xD2 => Some('Ê'),
        0xD3 => Some('Ë'),
        0xD4 => Some('Î'),
        0xD5 => Some('Ï'),
        0xD6 => Some('Ô'),
        0xD7 => Some('Ö'),
        0xD8 => Some('Û'),
        0xD9 => Some('Ü'),
        0xDA => Some('ř'),
        0xDB => Some('č'),
        0xDC => Some('š'),
        0xDD => Some('ž'),
        0xDE => Some('đ'),
        0xDF => Some('ŀ'),
        0xE0 => Some('Ã'),
        0xE1 => Some('Å'),
        0xE2 => Some('Æ'),
        0xE3 => Some('Œ'),
        0xE4 => Some('ŷ'),
        0xE5 => Some('Ý'),
        0xE6 => Some('Õ'),
        0xE7 => Some('Ø'),
        0xE8 => Some('Þ'),
        0xE9 => Some('Ŋ'),
        0xEA => Some('Ŕ'),
        0xEB => Some('Ć'),
        0xEC => Some('Ś'),
        0xED => Some('Ź'),
        0xEE => Some('Ŧ'),
        0xEF => Some('ð'),
        0xF0 => Some('ã'),
        0xF1 => Some('å'),
        0xF2 => Some('æ'),
        0xF3 => Some('œ'),
        0xF4 => Some('ŵ'),
        0xF5 => Some('ý'),
        0xF6 => Some('õ'),
        0xF7 => Some('ø'),
        0xF8 => Some('þ'),
        0xF9 => Some('ŋ'),
        0xFA => Some('ŕ'),
        0xFB => Some('ć'),
        0xFC => Some('ś'),
        0xFD => Some('ź'),
        0xFE => Some('ŧ'),
        0xFF => None,
    }
}

/// Decode an IEC 62106 G0 byte slice (stopping at `0x00` or `0x0D` CR) into a trimmed UTF-8 `String`.
pub fn decode_rds_g0_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == 0x00 || b == 0x0D {
            break;
        }
        if let Some(ch) = decode_rds_g0_byte(b) {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// Decode an IEC 62106 §3.1.5.6 Group 4A Clock Time & Date (`CT`) group.
///
/// Returns `None` if `group` is not Group 4A or carries out-of-range fields.
/// Note: per `#22` Design Principle #6, this applies zero opinionated year bounds; any valid
/// Modified Julian Date (`MJD`, where `40587 == 1970-01-01`) is converted honestly.
pub fn decode_rds_clock_time(group: RdsRawGroup) -> Option<RdsClockTime> {
    if group.group_type() != 4 || group.is_version_b() {
        return None;
    }
    // 17-bit Modified Julian Date: Block B [1:0] << 15 | Block C [15:1]
    let mjd = (((group.block_b & 0x0003) as u32) << 15) | ((group.block_c >> 1) as u32);
    // 5-bit UTC hour: Block C [0] << 4 | Block D [15:12]
    let hour = (((group.block_c & 0x0001) << 4) | ((group.block_d >> 12) & 0x000F)) as u32;
    // 6-bit UTC minute: Block D [11:6]
    let minute = ((group.block_d >> 6) & 0x003F) as u32;
    // Local time offset: Block D [5] sign (1 = negative), [4:0] magnitude in half-hours (0..=24)
    let offset_neg = (group.block_d & 0x0020) != 0;
    let offset_half_hours = (group.block_d & 0x001F) as i16;
    if mjd == 0 || hour > 23 || minute > 59 || offset_half_hours > 24 {
        return None;
    }

    // MJD 40587 == 1970-01-01 (Unix day 0). Convert via civil date or exact day arithmetic:
    let (year, month, day) = mjd_to_civil(mjd)?;
    let utc_ms = civil_to_utc_ms(year, month, day, hour, minute, 0, 0)?;
    let offset_abs = offset_half_hours * 30;
    let utc_offset_min = if offset_neg { -offset_abs } else { offset_abs };
    Some(RdsClockTime {
        utc_ms,
        utc_offset_min,
    })
}

/// Convert Modified Julian Date (`MJD`) to Gregorian `(year, month, day)` using exact integer math.
/// (`MJD 40587 == 1970-01-01`, `MJD 0 == 1858-11-17`).
const fn mjd_to_civil(mjd: u32) -> Option<(i32, u32, u32)> {
    // Howard Hinnant civil-from-days algorithm shifted by Unix epoch (MJD 40587 -> z = 0).
    let z = (mjd as i64) - 40_587 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    if year < i32::MIN as i64 || year > i32::MAX as i64 {
        return None;
    }
    Some((year as i32, m as u32, d as u32))
}

/// Stateful IEC 62106 / NRSC-4-B RDS/RBDS multi-group accumulator (`PS`, `RT`, `PTY`, `PI`).
#[derive(Debug, Clone)]
pub struct RdsGroupDecoder {
    region: VehicleRegion,
    last_pi: Option<u16>,
    last_pty: Option<u8>,
    ps_buf: [u8; 8],
    ps_mask: u8,
    rt_buf: [u8; 64],
    rt_mask: u16,
    rt_ab_flag: Option<bool>,
    rt_is_2b: bool,
    last_station: Option<String>,
    last_radio_text: Option<String>,
}

impl Default for RdsGroupDecoder {
    fn default() -> Self {
        Self::new(VehicleRegion::NorthAmerica)
    }
}

impl RdsGroupDecoder {
    pub fn new(region: VehicleRegion) -> Self {
        Self {
            region,
            last_pi: None,
            last_pty: None,
            ps_buf: [b' '; 8],
            ps_mask: 0,
            rt_buf: [b' '; 64],
            rt_mask: 0,
            rt_ab_flag: None,
            rt_is_2b: false,
            last_station: None,
            last_radio_text: None,
        }
    }

    pub fn set_region(&mut self, region: VehicleRegion) {
        self.region = region;
    }

    /// Clear all in-flight and cached station metadata (call on tune/seek or PI change).
    pub fn reset(&mut self) {
        self.last_pi = None;
        self.last_pty = None;
        self.ps_buf = [b' '; 8];
        self.ps_mask = 0;
        self.clear_rt();
        self.last_station = None;
        self.last_radio_text = None;
    }

    fn clear_rt(&mut self) {
        self.rt_buf = [b' '; 64];
        self.rt_mask = 0;
        self.rt_ab_flag = None;
        self.rt_is_2b = false;
    }

    /// Feed one 4-block RDS/RBDS group and return a [`RdsMetadataUpdate`] when any field
    /// completes or changes.
    pub fn push_group(&mut self, group: RdsRawGroup) -> Option<RdsMetadataUpdate> {
        let mut out = RdsMetadataUpdate::default();

        // Station change detection via Block A PI code: never splice PS/RT across two stations.
        let pi = group.pi();
        if pi != 0 && self.last_pi != Some(pi) {
            if self.last_pi.is_some() {
                self.ps_buf = [b' '; 8];
                self.ps_mask = 0;
                self.clear_rt();
                self.last_station = None;
                self.last_radio_text = None;
                self.last_pty = None;
                out.pi_changed = true;
            }
            self.last_pi = Some(pi);
            out.pi = Some(pi);
        }

        // Program Type (Block B [9:5]) is present on every RDS group.
        let pty = group.pty_code();
        if pty != 0 && self.last_pty != Some(pty) {
            self.last_pty = Some(pty);
            if let Some(label) = pty_name(self.region, pty) {
                out.pty = Some(label.to_string());
            }
        }

        match (group.group_type(), group.is_version_b()) {
            // Group 0A / 0B: Program Service (PS) 8-character station name (4 × 2-byte segments).
            (0, _) => {
                let addr = (group.block_b & 0x0003) as usize;
                let [c0, c1] = group.block_d.to_be_bytes();
                self.ps_buf[addr * 2] = c0;
                self.ps_buf[addr * 2 + 1] = c1;
                self.ps_mask |= 1u8 << addr;
                if self.ps_mask == 0x0F {
                    let ps = decode_rds_g0_string(&self.ps_buf);
                    if !ps.is_empty() && self.last_station.as_deref() != Some(ps.as_str()) {
                        self.last_station = Some(ps.clone());
                        out.station = Some(ps);
                    }
                }
            }
            // Group 2A (64-char) / 2B (32-char): RadioText (RT).
            (2, is_2b) => {
                let ab = (group.block_b & 0x0010) != 0;
                if self.rt_ab_flag != Some(ab) || self.rt_is_2b != is_2b {
                    self.clear_rt();
                    self.rt_ab_flag = Some(ab);
                    self.rt_is_2b = is_2b;
                }
                let seg = (group.block_b & 0x000F) as usize;
                let stride = if is_2b { 2 } else { 4 };
                let base = seg * stride;
                if is_2b {
                    let [d0, d1] = group.block_d.to_be_bytes();
                    self.rt_buf[base] = d0;
                    self.rt_buf[base + 1] = d1;
                } else {
                    let [c0, c1] = group.block_c.to_be_bytes();
                    let [d0, d1] = group.block_d.to_be_bytes();
                    self.rt_buf[base] = c0;
                    self.rt_buf[base + 1] = c1;
                    self.rt_buf[base + 2] = d0;
                    self.rt_buf[base + 3] = d1;
                }
                self.rt_mask |= 1u16 << seg;

                // Scan received segments only for earliest 0x0D terminator so overwritten segments
                // never leave a stale terminator index.
                let mut earliest_cr: Option<usize> = None;
                for s in 0..16usize {
                    if (self.rt_mask & (1u16 << s)) == 0 {
                        continue;
                    }
                    let start = s * stride;
                    if let Some(rel) = self.rt_buf[start..start + stride]
                        .iter()
                        .position(|&b| b == 0x0D)
                    {
                        earliest_cr = Some(start + rel);
                        break;
                    }
                }

                let complete = match earliest_cr {
                    Some(term) => {
                        let needed_segs = (term / stride) + 1;
                        let required_mask = if needed_segs >= 16 {
                            u16::MAX
                        } else {
                            (1u16 << needed_segs) - 1
                        };
                        (self.rt_mask & required_mask) == required_mask
                    }
                    None => self.rt_mask == u16::MAX,
                };
                if complete {
                    let limit = earliest_cr.unwrap_or(stride * 16);
                    let rt = decode_rds_g0_string(&self.rt_buf[..limit]);
                    if !rt.is_empty() && self.last_radio_text.as_deref() != Some(rt.as_str()) {
                        self.last_radio_text = Some(rt.clone());
                        out.radio_text = Some(rt);
                    }
                }
            }
            _ => {}
        }

        (!out.is_empty()).then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_ps_group(pi: u16, pty: u8, seg: u8, ch0: u8, ch1: u8) -> RdsRawGroup {
        let block_b = ((pty as u16 & 0x1F) << 5) | (seg as u16 & 0x03);
        RdsRawGroup {
            block_a: pi,
            block_b,
            block_c: 0,
            block_d: u16::from_be_bytes([ch0, ch1]),
        }
    }

    fn mk_rt_2a_group(pi: u16, pty: u8, ab: bool, seg: u8, chunk: [u8; 4]) -> RdsRawGroup {
        let block_b = (2u16 << 12)
            | ((pty as u16 & 0x1F) << 5)
            | if ab { 0x0010 } else { 0 }
            | (seg as u16 & 0x0F);
        RdsRawGroup {
            block_a: pi,
            block_b,
            block_c: u16::from_be_bytes([chunk[0], chunk[1]]),
            block_d: u16::from_be_bytes([chunk[2], chunk[3]]),
        }
    }

    fn mk_rt_2b_group(pi: u16, pty: u8, ab: bool, seg: u8, chunk: [u8; 2]) -> RdsRawGroup {
        let block_b = (2u16 << 12)
            | 0x0800
            | ((pty as u16 & 0x1F) << 5)
            | if ab { 0x0010 } else { 0 }
            | (seg as u16 & 0x0F);
        RdsRawGroup {
            block_a: pi,
            block_b,
            block_c: pi,
            block_d: u16::from_be_bytes(chunk),
        }
    }

    #[test]
    fn ps_assembles_out_of_order_and_resets_on_pi_change() {
        let mut dec = RdsGroupDecoder::new(VehicleRegion::NorthAmerica);

        // Out-of-order 0A segments for "KEXP FM " (PI 0x54A1, PTY 5 = Rock in NA RBDS).
        let u0 = dec
            .push_group(mk_ps_group(0x54A1, 5, 2, b' ', b'F'))
            .expect("PI + PTY emitted on first group");
        assert_eq!(u0.pi, Some(0x54A1));
        assert_eq!(u0.pty.as_deref(), Some("Rock"));
        assert_eq!(u0.station, None);

        assert!(dec
            .push_group(mk_ps_group(0x54A1, 5, 0, b'K', b'E'))
            .is_none());
        assert!(dec
            .push_group(mk_ps_group(0x54A1, 5, 3, b'M', b' '))
            .is_none());
        let u3 = dec
            .push_group(mk_ps_group(0x54A1, 5, 1, b'X', b'P'))
            .expect("complete PS emitted on 4th segment");
        assert_eq!(u3.station.as_deref(), Some("KEXP FM"));

        // Duplicate complete PS is suppressed (no redundant HalEvent spam).
        assert!(dec
            .push_group(mk_ps_group(0x54A1, 5, 1, b'X', b'P'))
            .is_none());

        // Switching PI resets partial buffers so old segments never bleed into new station.
        let switch = dec
            .push_group(mk_ps_group(0x6100, 14, 0, b'K', b'N'))
            .expect("new PI + PTY");
        assert_eq!(switch.pi, Some(0x6100));
        assert_eq!(switch.pty.as_deref(), Some("Jazz"));
        assert_eq!(switch.station, None);
    }

    #[test]
    fn rt_2a_and_2b_handle_cr_termination_ab_toggle_and_rds_g0_accents() {
        let mut dec = RdsGroupDecoder::new(VehicleRegion::Europe);
        // Europe PTY 5 = "Education" (distinct from NA "Rock").
        // RDS G0 byte 0x82 = 'é', 0x97 = 'ö'.
        let u0 = dec
            .push_group(mk_rt_2a_group(0xD392, 5, false, 0, *b"Caf\x82"))
            .expect("PI + PTY");
        assert_eq!(u0.pty.as_deref(), Some("Education"));
        assert_eq!(u0.radio_text, None);

        let u1 = dec
            .push_group(mk_rt_2a_group(0xD392, 5, false, 1, *b" K\x97l"))
            .is_none();
        assert!(u1);
        let u2 = dec
            .push_group(mk_rt_2a_group(
                0xD392,
                5,
                false,
                2,
                [b'n', 0x0D, b'X', b'Y'],
            ))
            .expect("CR-terminated 2A RT");
        assert_eq!(u2.radio_text.as_deref(), Some("Café Köln"));

        // Toggling A/B flag resets RT buffer cleanly for next song/text.
        assert!(dec
            .push_group(mk_rt_2a_group(0xD392, 5, true, 0, *b"Live"))
            .is_none());
        let next = dec
            .push_group(mk_rt_2a_group(0xD392, 5, true, 1, [b'!', 0x0D, 0, 0]))
            .expect("new AB RT");
        assert_eq!(next.radio_text.as_deref(), Some("Live!"));

        // Group 2B (2 bytes/segment) also decodes cleanly.
        assert!(dec
            .push_group(mk_rt_2b_group(0xD392, 5, false, 0, *b"Hi"))
            .is_none());
        let rt2b = dec
            .push_group(mk_rt_2b_group(0xD392, 5, false, 1, [b'!', 0x0D]))
            .expect("2B RT");
        assert_eq!(rt2b.radio_text.as_deref(), Some("Hi!"));
    }

    #[test]
    fn group_4a_clock_time_decodes_mjd_utc_and_signed_offset_including_1975() {
        // 1975-06-15T14:30:00Z -> MJD 42578 (0xA652), offset -06:00 (neg=1, 12 half-hours)
        let mjd: u32 = 42_578;
        let hour: u32 = 14;
        let min: u32 = 30;
        let block_b = (4u16 << 12) | ((mjd >> 15) as u16 & 0x0003);
        let block_c = (((mjd & 0x7FFF) as u16) << 1) | ((hour >> 4) as u16 & 0x0001);
        let block_d = (((hour & 0x0F) as u16) << 12) | ((min as u16) << 6) | 0x0020 | 12;
        let ct = decode_rds_clock_time(RdsRawGroup {
            block_a: 0x1234,
            block_b,
            block_c,
            block_d,
        })
        .expect("valid Group 4A CT");
        assert_eq!(
            ct.utc_ms,
            civil_to_utc_ms(1975, 6, 15, 14, 30, 0, 0).unwrap()
        );
        assert_eq!(ct.utc_offset_min, -360);

        // Out-of-range hour (25) fails closed.
        let bad_c = (((mjd & 0x7FFF) as u16) << 1) | 1;
        let bad_d = (9u16 << 12) | (min as u16) << 6;
        assert!(decode_rds_clock_time(RdsRawGroup {
            block_a: 0x1234,
            block_b,
            block_c: bad_c,
            block_d: bad_d,
        })
        .is_none());
    }

    #[test]
    fn group_8a_tmc_extracts_pi_and_pty_without_corrupting_ps_or_rt() {
        let mut dec = RdsGroupDecoder::new(VehicleRegion::Europe);
        // Group 8A (type 8, version A), PI 0xF201, PTY 22 ("Travel")
        let tmc = RdsRawGroup {
            block_a: 0xF201,
            block_b: (8u16 << 12) | (22u16 << 5) | 0x0008,
            block_c: 0x1234,
            block_d: 0x5678,
        };
        let upd = dec.push_group(tmc).expect("PI + PTY from 8A");
        assert_eq!(upd.pi, Some(0xF201));
        assert_eq!(upd.pty.as_deref(), Some("Travel"));
        assert_eq!(upd.station, None);
        assert_eq!(upd.radio_text, None);
    }
}
