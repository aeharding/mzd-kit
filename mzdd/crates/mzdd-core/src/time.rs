// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic time-source normalization & independent observation registry (`mzd-kit#22`).
//!
//! Strictly implements **"signals, not decisions"**:
//! - Normalizes hardware quirks below the API (NMEA-0183 checksum validation, civil-date-to-UTC-ms
//!   conversion, and 1024-week GPS rollover unfolding on GNSS receivers).
//! - Exposes every time source independently with validity, uncertainty, and monotonic RX
//!   timestamp (`observed_mono_ms`).
//! - NEVER selects a winning source, NEVER touches `CLOCK_REALTIME`, and NEVER imposes
//!   opinionated year bounds on reported observations.

#![forbid(unsafe_code)]

use mzd_protocol::{HalEvent, TimeObservation, TimeSource};
use std::collections::BTreeMap;

/// Exact duration of one 10-bit GPS week rollover (`1024 weeks = 7,168 days` in milliseconds).
pub const GPS_WEEK_ROLLOVER_MS: i64 = 1024 * 7 * 86_400 * 1_000;
/// Mazda Connect Gen-1 hardware era floor (`2014-01-01T00:00:00Z`) used strictly to unfold
/// 1024-week rollovers on older 10-bit GNSS receivers (never applied to RTC/manual sources!).
pub const MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS: i64 = 1_388_534_400_000;

/// Returns `true` if `year` is a Gregorian leap year.
#[inline]
pub const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Days in Gregorian `month` (`1..=12`) for `year`.
#[inline]
pub const fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Convert a validated proleptic Gregorian date `(year, month 1..=12, day 1..=31)` to signed days
/// since `1970-01-01` (Howard Hinnant's exact integer civil-calendar formula).
pub const fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if month < 1 || month > 12 {
        return None;
    }
    let dim = days_in_month(year, month);
    if day < 1 || day > dim {
        return None;
    }
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64; // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    Some(era * 146_097 + doe as i64 - 719_468)
}

/// Convert a validated UTC calendar timestamp to signed Unix epoch milliseconds (`1970-01-01` = 0).
/// Supports pre-1970 negative timestamps, 1975, 2038+, and 2106+ with zero opinionated year limits.
pub const fn civil_to_utc_ms(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
    ms: u32,
) -> Option<i64> {
    if hour > 23 || min > 59 || sec > 60 || ms > 999 {
        return None;
    }
    let Some(days) = days_from_civil(year, month, day) else {
        return None;
    };
    let (eff_sec, eff_ms) = if sec == 60 {
        (59u32, 999u32)
    } else {
        (sec, ms)
    };
    let day_secs = (hour as i64) * 3_600 + (min as i64) * 60 + (eff_sec as i64);
    let total_secs = match days.checked_mul(86_400) {
        Some(s) => match s.checked_add(day_secs) {
            Some(v) => v,
            None => return None,
        },
        None => return None,
    };
    match total_secs.checked_mul(1_000) {
        Some(base_ms) => base_ms.checked_add(eff_ms as i64),
        None => None,
    }
}

/// Unfold 10-bit GPS week rollovers (`+1024 weeks` per step, max 4 epochs) for GNSS receivers
/// reporting dates prior to `floor_utc_ms` (e.g. `MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS`).
pub const fn normalize_gps_week_rollover(mut utc_ms: i64, floor_utc_ms: i64) -> i64 {
    let mut steps = 0u8;
    while utc_ms < floor_utc_ms && steps < 4 {
        match utc_ms.checked_add(GPS_WEEK_ROLLOVER_MS) {
            Some(next) => utc_ms = next,
            None => break,
        }
        steps += 1;
    }
    utc_ms
}

/// Pure safe bounded NMEA-0183 UTC parser (`$xxRMC` & `$xxZDA`) with fail-closed `*XX` XOR
/// checksum verification and automatic 1024-week GPS rollover normalization.
///
/// Provenance note: parser & rollover normalization are unit- and conformance-tested offline;
/// binding to a live Mazda Gen-1 GNSS UART remains gated on live hardware verification (`#22`).
#[derive(Debug, Clone)]
pub struct NmeaTimeParser {
    buf: Vec<u8>,
    oversized: bool,
    rollover_floor_ms: i64,
}

impl Default for NmeaTimeParser {
    fn default() -> Self {
        Self::new(MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS)
    }
}

impl NmeaTimeParser {
    pub fn new(rollover_floor_ms: i64) -> Self {
        Self {
            buf: Vec::with_capacity(128),
            oversized: false,
            rollover_floor_ms,
        }
    }

    /// Feed raw UART bytes and emit normalized [`TimeObservation`]s stamped at `now_mono_ms`.
    pub fn push_bytes(&mut self, data: &[u8], now_mono_ms: u64) -> Vec<TimeObservation> {
        let mut out = Vec::new();
        for &b in data {
            if b == b'\n' || b == b'\r' {
                if self.oversized {
                    self.oversized = false;
                    self.buf.clear();
                } else if !self.buf.is_empty() {
                    if let Ok(line) = std::str::from_utf8(&self.buf) {
                        if let Some(obs) = self.parse_sentence(line.trim(), now_mono_ms) {
                            out.push(obs);
                        }
                    }
                    self.buf.clear();
                }
            } else if self.oversized {
                // Continue discarding remainder of oversized garbage line until CR/LF.
            } else if self.buf.len() < 128 {
                self.buf.push(b);
            } else {
                // Bounded line buffer: discard entire oversized garbage line fail-closed until EOL.
                self.buf.clear();
                self.oversized = true;
            }
        }
        out
    }

    /// Parse a single checksum-verified NMEA-0183 `$xxRMC` or `$xxZDA` sentence.
    pub fn parse_sentence(&self, sentence: &str, now_mono_ms: u64) -> Option<TimeObservation> {
        let body = verify_nmea_checksum(sentence)?;
        let mut fields = body.split(',');
        let tag = fields.next()?;
        if tag.len() != 5 {
            return None;
        }
        let kind = &tag[2..5];
        match kind {
            "RMC" => self.parse_rmc(fields, now_mono_ms),
            "ZDA" => self.parse_zda(fields, now_mono_ms),
            _ => None,
        }
    }

    fn parse_rmc<'a>(
        &self,
        mut fields: impl Iterator<Item = &'a str>,
        now_mono_ms: u64,
    ) -> Option<TimeObservation> {
        let time_str = fields.next()?;
        let status = fields.next()?;
        if status == "V" {
            return Some(TimeObservation::invalid(TimeSource::Gnss, now_mono_ms));
        }
        if status != "A" {
            return None;
        }
        // Skip lat, N/S, lon, E/W, speed_knots, course_deg (6 fields)
        for _ in 0..6 {
            fields.next()?;
        }
        let date_str = fields.next()?;
        let (hour, min, sec, ms, has_frac) = parse_nmea_time(time_str)?;
        let (day, month, yy) = parse_nmea_dmy(date_str)?;
        let year = if yy >= 80 {
            1900 + yy as i32
        } else {
            2000 + yy as i32
        };
        let raw_utc = civil_to_utc_ms(year, month, day, hour, min, sec, ms)?;
        let utc_ms = normalize_gps_week_rollover(raw_utc, self.rollover_floor_ms);
        Some(TimeObservation {
            source: TimeSource::Gnss,
            valid: true,
            observed_mono_ms: now_mono_ms,
            utc_ms: Some(utc_ms),
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: Some(if has_frac { 100 } else { 1_000 }),
        })
    }

    fn parse_zda<'a>(
        &self,
        mut fields: impl Iterator<Item = &'a str>,
        now_mono_ms: u64,
    ) -> Option<TimeObservation> {
        let time_str = fields.next()?;
        let day_str = fields.next()?;
        let mon_str = fields.next()?;
        let year_str = fields.next()?;
        let tz_hr_str = fields.next().unwrap_or("");
        let tz_min_str = fields.next().unwrap_or("");

        if time_str.is_empty() || day_str.is_empty() || mon_str.is_empty() || year_str.is_empty() {
            return Some(TimeObservation::invalid(TimeSource::Gnss, now_mono_ms));
        }
        let (hour, min, sec, ms, has_frac) = parse_nmea_time(time_str)?;
        let day: u32 = day_str.parse().ok()?;
        let month: u32 = mon_str.parse().ok()?;
        let year: i32 = year_str.parse().ok()?;
        let raw_utc = civil_to_utc_ms(year, month, day, hour, min, sec, ms)?;
        let utc_ms = normalize_gps_week_rollover(raw_utc, self.rollover_floor_ms);

        // NMEA-0183 ZDA local zone fields: hours (-13..=+13), minutes (0..=59).
        // Note: strict NMEA-0183 defines field 5 as positive West of Greenwich (`UTC - local`),
        // whereas some receivers emit signed `local - UTC` or omit fields 5-6 entirely (`,,`).
        // Confirm the exact Mazda Gen-1 receiver sign convention on live silicon before enabling
        // the hardware GNSS UART (`#22`).
        let utc_offset_min = parse_zda_tz(tz_hr_str, tz_min_str);

        Some(TimeObservation {
            source: TimeSource::Gnss,
            valid: true,
            observed_mono_ms: now_mono_ms,
            utc_ms: Some(utc_ms),
            utc_offset_min,
            dst_offset_min: None,
            uncertainty_ms: Some(if has_frac { 100 } else { 1_000 }),
        })
    }
}

fn parse_zda_tz(tz_hr_str: &str, tz_min_str: &str) -> Option<i16> {
    if tz_hr_str.is_empty() {
        return None;
    }
    let hr: i16 = tz_hr_str.parse().ok()?;
    let mn: i16 = if tz_min_str.is_empty() {
        0
    } else {
        tz_min_str.parse().ok()?
    };
    if !(-14..=14).contains(&hr) || !(0..=59).contains(&mn) {
        return None;
    }
    let sign = if tz_hr_str.starts_with('-') || hr < 0 {
        -1
    } else {
        1
    };
    Some(hr * 60 + sign * mn)
}

fn verify_nmea_checksum(sentence: &str) -> Option<&str> {
    if !sentence.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return None;
    }
    let rest = sentence.strip_prefix('$')?;
    let (body, hex) = rest.split_once('*')?;
    if body.is_empty()
        || body.contains('$')
        || body.contains('*')
        || hex.len() != 2
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let expected = u8::from_str_radix(hex, 16).ok()?;
    let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
    (actual == expected).then_some(body)
}

fn parse_nmea_time(s: &str) -> Option<(u32, u32, u32, u32, bool)> {
    let (hms, frac) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    if hms.len() != 6 || !hms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = hms[0..2].parse().ok()?;
    let min: u32 = hms[2..4].parse().ok()?;
    let sec: u32 = hms[4..6].parse().ok()?;
    let (ms, has_frac) = match frac {
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => {
            let mut val = 0u32;
            let mut scale = 100u32;
            for b in f.bytes().take(3) {
                val += u32::from(b - b'0') * scale;
                scale /= 10;
            }
            (val, true)
        }
        Some("") | None => (0, false),
        _ => return None,
    };
    Some((hour, min, sec, ms, has_frac))
}

fn parse_nmea_dmy(s: &str) -> Option<(u32, u32, u32)> {
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let d: u32 = s[0..2].parse().ok()?;
    let m: u32 = s[2..4].parse().ok()?;
    let y: u32 = s[4..6].parse().ok()?;
    Some((d, m, y))
}

/// Independent per-source observation store inside Layer 1 (`mzdd-core`).
///
/// Stores the latest observation per [`TimeSource`] without picking a winner, enabling immediate
/// replay to newly connected `/run/mzd/hal.sock` clients while preserving original `observed_mono_ms`.
#[derive(Debug, Default, Clone)]
pub struct TimeSourceRegistry {
    latest: BTreeMap<TimeSource, TimeObservation>,
}

impl TimeSourceRegistry {
    /// Record an updated observation (valid or invalid) and return its wire [`HalEvent`].
    pub fn record(&mut self, obs: TimeObservation) -> HalEvent {
        self.latest.insert(obs.source, obs);
        HalEvent::TimeObservation(obs)
    }

    /// Return latest observation for `source`, if any has been recorded.
    pub fn get(&self, source: TimeSource) -> Option<&TimeObservation> {
        self.latest.get(&source)
    }

    /// Replay events emitted to newly connected `/run/mzd/hal.sock` clients after the core burst.
    pub fn replay_events(&self) -> Vec<HalEvent> {
        self.latest
            .values()
            .copied()
            .map(HalEvent::TimeObservation)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nmea_with_checksum(body: &str) -> String {
        let sum = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{sum:02X}\r\n")
    }

    #[test]
    fn civil_calendar_handles_1970_1975_leap_years_and_pre_1970() {
        assert_eq!(civil_to_utc_ms(1970, 1, 1, 0, 0, 0, 0), Some(0));
        assert_eq!(
            civil_to_utc_ms(1975, 6, 15, 12, 0, 0, 0),
            Some(172_065_600_000)
        );
        assert_eq!(civil_to_utc_ms(1969, 12, 31, 23, 59, 59, 500), Some(-500));
        assert_eq!(
            civil_to_utc_ms(2024, 2, 29, 0, 0, 0, 0),
            Some(1_709_164_800_000)
        );
        assert_eq!(civil_to_utc_ms(2023, 2, 29, 0, 0, 0, 0), None);
        assert_eq!(
            civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250),
            Some(1_775_835_045_250)
        );
    }

    #[test]
    fn nmea_parser_unfolds_1024_week_gps_rollover_verifies_checksum_and_handles_void_fix() {
        let mut parser = NmeaTimeParser::default();

        // 1. Rolled-over 2006-08-25T15:30:45.250Z + 1024 weeks (7168 days) == 2026-04-10T15:30:45.250Z!
        let rolled_rmc =
            nmea_with_checksum("GPRMC,153045.250,A,4304.38,N,08924.07,W,0.0,0.0,250806,,,A");
        let obs = parser.push_bytes(rolled_rmc.as_bytes(), 5_000);
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].source, TimeSource::Gnss);
        assert!(obs[0].valid);
        assert_eq!(obs[0].observed_mono_ms, 5_000);
        assert_eq!(obs[0].utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));
        assert_eq!(obs[0].uncertainty_ms, Some(100));

        // 2. Corrupted checksum MUST be rejected fail-closed!
        assert!(parser
            .push_bytes(
                b"$GPRMC,153045.250,A,4304.38,N,08924.07,W,0.0,0.0,250806,,,A*00\r\n",
                5_100
            )
            .is_empty());

        // 3. Void fix ('V') emits explicit invalidation observation!
        let void_rmc = nmea_with_checksum("GNRMC,153100,V,,,,,,,100426,,,N");
        let inv = parser.push_bytes(void_rmc.as_bytes(), 6_000);
        assert_eq!(inv, vec![TimeObservation::invalid(TimeSource::Gnss, 6_000)]);

        // 4. $GNZDA with 4-digit year and local zone offset (-06:00 -> -360 min)
        let zda = nmea_with_checksum("GNZDA,120000.00,10,04,2026,-06,00");
        let zobs = parser.push_bytes(zda.as_bytes(), 7_000);
        assert_eq!(zobs.len(), 1);
        assert_eq!(zobs[0].utc_ms, civil_to_utc_ms(2026, 4, 10, 12, 0, 0, 0));
        assert_eq!(zobs[0].utc_offset_min, Some(-360));

        // 5. $GNZDA negative-zero offset (-00:30 -> -30 min) and malformed optional TZ must not
        //    drop a valid UTC timestamp.
        let zda_neg_zero = nmea_with_checksum("GNZDA,120000.00,10,04,2026,-00,30");
        let zobs_nz = parser.push_bytes(zda_neg_zero.as_bytes(), 7_100);
        assert_eq!(zobs_nz.len(), 1);
        assert_eq!(zobs_nz[0].utc_offset_min, Some(-30));

        let zda_bad_tz = nmea_with_checksum("GNZDA,120000.00,10,04,2026,XX,YY");
        let zobs_bad = parser.push_bytes(zda_bad_tz.as_bytes(), 7_200);
        assert_eq!(zobs_bad.len(), 1);
        assert_eq!(
            zobs_bad[0].utc_ms,
            civil_to_utc_ms(2026, 4, 10, 12, 0, 0, 0)
        );
        assert_eq!(zobs_bad[0].utc_offset_min, None);

        // 6. Oversized >128 B garbage line discards ALL remaining bytes until CR/LF (never
        //    re-buffering a trailing suffix as a new sentence), while the next line parses cleanly.
        let mut oversized = vec![b'X'; 130];
        oversized.extend_from_slice(zda.as_bytes());
        assert!(parser.push_bytes(&oversized, 8_000).is_empty());
        let after = parser.push_bytes(zda.as_bytes(), 8_100);
        assert_eq!(after.len(), 1);

        // 7. Non-ASCII UTF-8 bytes with valid NMEA checksums (in tag, time, or date fields) and
        //    embedded '$'/'*' in body must return None fail-closed with zero char-boundary panic.
        assert!(parser.push_bytes(b"$a\xc3\xa9MC*05\r\n", 8_200).is_empty());
        assert!(parser.parse_sentence("$a\u{00e9}MC*05", 8_200).is_none());
        let bad_utf8_time = nmea_with_checksum("GPRMC,1\u{00e9}345,A,0,N,0,E,0,0,100426,,,A");
        assert!(parser
            .push_bytes(bad_utf8_time.as_bytes(), 8_300)
            .is_empty());
        let bad_utf8_dmy = nmea_with_checksum("GPRMC,120000,A,0,N,0,E,0,0,1\u{00e9}345,,,A");
        assert!(parser.push_bytes(bad_utf8_dmy.as_bytes(), 8_400).is_empty());
        let bad_nested = nmea_with_checksum("GP$RMC,120000,A,0,N,0,E,0,0,100426,,,A");
        assert!(parser.push_bytes(bad_nested.as_bytes(), 8_500).is_empty());
        assert!(parse_nmea_time("1\u{00e9}345").is_none());
        assert!(parse_nmea_dmy("1\u{00e9}345").is_none());
    }
}
