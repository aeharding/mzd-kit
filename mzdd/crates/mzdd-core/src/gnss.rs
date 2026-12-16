// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic NMEA-0183 GNSS epoch assembler (`mzd-kit#22` / `EvtGnssFix` `0x0017`).
//!
//! Strictly implements **"signals, not decisions"** with `#![forbid(unsafe_code)]`:
//! - Rejects corrupted `*XX` XOR checksums, non-ASCII / control bytes, and oversized lines fail-closed.
//! - Ignores proprietary/auxiliary sentences (`$PSTM*`, `$GPGSA`, `$GPGSV`, `$GPTXT`, `$PERD*`).
//! - Assembles 1 Hz epochs from `$xxRMC`, `$xxGGA`, `$xxVTG`, `$xxHDT`, and `$xxZDA` (supporting
//!   both ST Teseo II `STA8088` `RMC -> GGA -> VTG` and u-blox `GGA -> RMC -> VTG` orderings).
//! - Unfolds 1024-week GPS rollovers on both `utc_ms` and forwarded `$xxRMC` NMEA sentences below
//!   the API, and keeps void (`V` / quality `0`) epochs fail-closed (`fix_quality = Invalid`,
//!   coordinates cleared) while still reporting verified live NMEA lines for diagnostics.

#![forbid(unsafe_code)]

use crate::time::{
    civil_to_utc_ms, normalize_gps_week_rollover, NmeaTimeParser, MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS,
};
use mzd_protocol::{
    is_valid_gnss_nmea_sentence, GnssFixObservation, GnssFixQuality, TimeObservation, TimeSource,
    MAX_GNSS_NMEA_SENTENCE_BYTES,
};

const MAX_RAW_LINE_BYTES: usize = 128;

/// Completed 1 Hz GNSS epoch emitted by [`GnssNmeaParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GnssEpoch {
    pub fix: GnssFixObservation,
    pub time_obs: Option<TimeObservation>,
}

/// Pure safe bounded NMEA-0183 epoch assembler producing both [`GnssFixObservation`] (`0x0017`)
/// and [`TimeObservation`] (`0x0014`, `TimeSource::Gnss`).
#[derive(Debug, Clone)]
pub struct GnssNmeaParser {
    buf: Vec<u8>,
    rollover_floor_ms: i64,
    time_parser: NmeaTimeParser,
    pending: Option<PendingEpoch>,
}

#[derive(Debug, Clone)]
struct PendingEpoch {
    utc_hms: Option<String>,
    last_rx_mono_ms: u64,
    rmc_valid: Option<bool>,
    gga_quality: Option<GnssFixQuality>,
    satellites: u8,
    lat_e7: Option<i32>,
    lon_e7: Option<i32>,
    alt_mm: Option<i32>,
    geoid_sep_mm: Option<i32>,
    speed_cm_s: Option<u32>,
    heading_mdeg: Option<u32>,
    hdop_e2: Option<u16>,
    utc_ms: Option<i64>,
    time_obs: Option<TimeObservation>,
    nmea_gga: Option<String>,
    nmea_rmc: Option<String>,
    nmea_vtg: Option<String>,
    nmea_hdt: Option<String>,
}

impl PendingEpoch {
    fn new(now_mono_ms: u64, utc_hms: Option<String>) -> Self {
        Self {
            utc_hms,
            last_rx_mono_ms: now_mono_ms,
            rmc_valid: None,
            gga_quality: None,
            satellites: 0,
            lat_e7: None,
            lon_e7: None,
            alt_mm: None,
            geoid_sep_mm: None,
            speed_cm_s: None,
            heading_mdeg: None,
            hdop_e2: None,
            utc_ms: None,
            time_obs: None,
            nmea_gga: None,
            nmea_rmc: None,
            nmea_vtg: None,
            nmea_hdt: None,
        }
    }

    fn finish(self) -> GnssEpoch {
        let fix_quality = match (self.gga_quality, self.rmc_valid) {
            (_, Some(false)) => GnssFixQuality::Invalid,
            (Some(GnssFixQuality::Invalid), _) => GnssFixQuality::Invalid,
            (Some(q), _) => q,
            (None, Some(true)) => GnssFixQuality::Gps,
            (None, None) => GnssFixQuality::Invalid,
        };
        let valid_fix = !matches!(fix_quality, GnssFixQuality::Invalid)
            && self.lat_e7.is_some()
            && self.lon_e7.is_some();

        let mut nmea_sentences = Vec::with_capacity(4);
        for slot in [self.nmea_gga, self.nmea_rmc, self.nmea_vtg, self.nmea_hdt]
            .into_iter()
            .flatten()
        {
            if is_valid_gnss_nmea_sentence(&slot) {
                nmea_sentences.push(slot);
            }
        }

        let fix = if valid_fix {
            GnssFixObservation {
                observed_mono_ms: self.last_rx_mono_ms,
                utc_ms: self.utc_ms,
                fix_quality,
                satellites: self.satellites,
                lat_e7: self.lat_e7,
                lon_e7: self.lon_e7,
                alt_mm: self.alt_mm,
                geoid_sep_mm: self.geoid_sep_mm,
                speed_cm_s: self.speed_cm_s,
                heading_mdeg: self.heading_mdeg,
                hdop_e2: self.hdop_e2,
                nmea_sentences,
            }
        } else {
            // Fail closed on void/unfixed epochs: NEVER surface stale cached coordinates as valid,
            // while still preserving satellite count, HDOP, and verified raw NMEA for diagnostics.
            GnssFixObservation {
                observed_mono_ms: self.last_rx_mono_ms,
                utc_ms: None,
                fix_quality: GnssFixQuality::Invalid,
                satellites: self.satellites,
                lat_e7: None,
                lon_e7: None,
                alt_mm: None,
                geoid_sep_mm: None,
                speed_cm_s: None,
                heading_mdeg: None,
                hdop_e2: self.hdop_e2,
                nmea_sentences,
            }
        };

        let time_obs = match self.time_obs {
            Some(obs) => Some(obs),
            None if !valid_fix && self.gga_quality.is_some() => Some(TimeObservation::invalid(
                TimeSource::Gnss,
                self.last_rx_mono_ms,
            )),
            None => None,
        };

        GnssEpoch { fix, time_obs }
    }
}

impl Default for GnssNmeaParser {
    fn default() -> Self {
        Self::new(MAZDA_GEN1_GNSS_EPOCH_FLOOR_MS)
    }
}

impl GnssNmeaParser {
    pub fn new(rollover_floor_ms: i64) -> Self {
        Self {
            buf: Vec::with_capacity(MAX_RAW_LINE_BYTES),
            rollover_floor_ms,
            time_parser: NmeaTimeParser::new(rollover_floor_ms),
            pending: None,
        }
    }

    /// Feed raw UART bytes and append any completed GNSS epochs into `out`.
    pub fn push_bytes_into(&mut self, data: &[u8], now_mono_ms: u64, out: &mut Vec<GnssEpoch>) {
        for &b in data {
            if b == b'\r' || b == b'\n' {
                if !self.buf.is_empty() {
                    let len = self.buf.len().min(MAX_RAW_LINE_BYTES);
                    let mut line_copy = [0u8; MAX_RAW_LINE_BYTES];
                    line_copy[..len].copy_from_slice(&self.buf[..len]);
                    self.buf.clear();
                    if let Ok(line) = std::str::from_utf8(&line_copy[..len]) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            self.ingest_sentence(trimmed, now_mono_ms, out);
                        }
                    }
                }
            } else if b == b'$' {
                // Resync immediately on a new NMEA start delimiter (recovers mid-line UART attach).
                self.buf.clear();
                self.buf.push(b);
            } else if self.buf.len() < MAX_RAW_LINE_BYTES {
                if !self.buf.is_empty() {
                    self.buf.push(b);
                }
            } else {
                // Oversized/corrupt line: drop fail-closed until the next `$`.
                self.buf.clear();
            }
        }
    }

    /// Convenience wrapper returning completed epochs as a `Vec`.
    pub fn push_bytes(&mut self, data: &[u8], now_mono_ms: u64) -> Vec<GnssEpoch> {
        let mut out = Vec::new();
        self.push_bytes_into(data, now_mono_ms, &mut out);
        out
    }

    /// Flush a pending epoch when no new NMEA sentence arrived for `>= idle_ms`
    /// (supports receivers that omit `$xxVTG`).
    pub fn flush_if_idle(&mut self, now_mono_ms: u64, idle_ms: u64, out: &mut Vec<GnssEpoch>) {
        let should_flush = self
            .pending
            .as_ref()
            .is_some_and(|p| now_mono_ms.saturating_sub(p.last_rx_mono_ms) >= idle_ms);
        if should_flush {
            if let Some(p) = self.pending.take() {
                out.push(p.finish());
            }
        }
    }

    /// Unconditionally flush any pending epoch (useful on clean shutdown or tests).
    pub fn flush_pending(&mut self, out: &mut Vec<GnssEpoch>) {
        if let Some(p) = self.pending.take() {
            out.push(p.finish());
        }
    }

    fn ingest_sentence(&mut self, sentence: &str, now_mono_ms: u64, out: &mut Vec<GnssEpoch>) {
        if sentence.len() > MAX_GNSS_NMEA_SENTENCE_BYTES {
            return;
        }
        let Some(body) = verify_nmea_checksum(sentence) else {
            return;
        };
        let mut fields = body.split(',');
        let Some(tag) = fields.next() else {
            return;
        };
        if tag.len() != 5 || !tag.bytes().all(|b| b.is_ascii_uppercase()) {
            return;
        }
        let kind = &tag[2..5];
        match kind {
            "RMC" => self.ingest_rmc(sentence, body, now_mono_ms, out),
            "GGA" => self.ingest_gga(sentence, body, now_mono_ms, out),
            "VTG" => self.ingest_vtg(sentence, body, now_mono_ms, out),
            "HDT" => self.ingest_hdt(sentence, body, now_mono_ms),
            "ZDA" => self.ingest_zda(sentence, now_mono_ms),
            _ => {} // Silently ignore $PSTM*, $GPGSA, $GPGSV, $GPTXT, etc.
        }
    }

    fn ensure_epoch_for_timestamp(
        &mut self,
        utc_hms: Option<&str>,
        slot_occupied: impl Fn(&PendingEpoch) -> bool,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) -> &mut PendingEpoch {
        let need_new = match self.pending.as_ref() {
            None => true,
            Some(p) => {
                if slot_occupied(p) {
                    true
                } else {
                    match (p.utc_hms.as_deref(), utc_hms) {
                        (Some(prev), Some(cur)) if !prev.is_empty() && !cur.is_empty() => {
                            prev != cur
                        }
                        _ => false,
                    }
                }
            }
        };
        if need_new {
            if let Some(prev) = self.pending.take() {
                out.push(prev.finish());
            }
            let hms = utc_hms.filter(|s| !s.is_empty()).map(str::to_owned);
            self.pending = Some(PendingEpoch::new(now_mono_ms, hms));
        }
        let p = self.pending.as_mut().expect("pending epoch initialized");
        if p.utc_hms.is_none() {
            if let Some(hms) = utc_hms.filter(|s| !s.is_empty()) {
                p.utc_hms = Some(hms.to_owned());
            }
        }
        p.last_rx_mono_ms = now_mono_ms;
        p
    }

    fn ingest_rmc(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 10 {
            return;
        }
        let time_str = parts[1];
        let status = parts[2];
        let is_active = match status {
            "A" => true,
            "V" => false,
            _ => return,
        };
        let lat = parse_nmea_coord(parts[3], parts[4], true);
        let lon = parse_nmea_coord(parts[5], parts[6], false);
        let speed_cm_s = parse_knots_to_cm_s(parts[7]);
        let heading_mdeg = parse_heading_mdeg(parts[8]);
        let date_str = parts[9];

        let time_obs = self.time_parser.parse_sentence(sentence, now_mono_ms);
        let normalized_sentence = if is_active {
            normalize_rmc_rollover_sentence(sentence, time_str, date_str, self.rollover_floor_ms)
                .unwrap_or_else(|| sentence.to_owned())
        } else {
            sentence.to_owned()
        };

        let epoch = self.ensure_epoch_for_timestamp(
            Some(time_str),
            |p| p.nmea_rmc.is_some(),
            now_mono_ms,
            out,
        );
        epoch.rmc_valid = Some(is_active);
        epoch.nmea_rmc = Some(normalized_sentence);
        if let Some(obs) = time_obs {
            if obs.valid {
                epoch.utc_ms = obs.utc_ms;
            }
            epoch.time_obs = Some(obs);
        }
        if is_active {
            if let (Some(la), Some(lo)) = (lat, lon) {
                epoch.lat_e7 = Some(la);
                epoch.lon_e7 = Some(lo);
            }
            if let Some(s) = speed_cm_s {
                epoch.speed_cm_s.get_or_insert(s);
            }
            if let Some(h) = heading_mdeg {
                epoch.heading_mdeg.get_or_insert(h);
            }
        }
    }

    fn ingest_gga(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 12 {
            return;
        }
        let time_str = parts[1];
        let lat = parse_nmea_coord(parts[2], parts[3], true);
        let lon = parse_nmea_coord(parts[4], parts[5], false);
        let quality = match parts[6].parse::<u8>().ok() {
            Some(0) | None => GnssFixQuality::Invalid,
            Some(1) => GnssFixQuality::Gps,
            Some(2 | 4 | 5) => GnssFixQuality::Dgps,
            Some(6) => GnssFixQuality::DeadReckoning,
            Some(_) => GnssFixQuality::Gps,
        };
        let sats = parts[7].parse::<u8>().unwrap_or(0);
        let hdop_e2 = parse_hdop_e2(parts[8]);
        let alt_mm = parse_meters_to_mm(parts[9]);
        let geoid_sep_mm = parts.get(11).and_then(|s| parse_meters_to_mm(s));

        let epoch = self.ensure_epoch_for_timestamp(
            Some(time_str),
            |p| p.nmea_gga.is_some(),
            now_mono_ms,
            out,
        );
        epoch.gga_quality = Some(quality);
        epoch.satellites = sats;
        epoch.nmea_gga = Some(sentence.to_owned());
        if let Some(h) = hdop_e2 {
            epoch.hdop_e2 = Some(h);
        }
        if !matches!(quality, GnssFixQuality::Invalid) {
            if let (Some(la), Some(lo)) = (lat, lon) {
                epoch.lat_e7 = Some(la);
                epoch.lon_e7 = Some(lo);
            }
            if let Some(a) = alt_mm {
                epoch.alt_mm = Some(a);
            }
            if let Some(g) = geoid_sep_mm {
                epoch.geoid_sep_mm = Some(g);
            }
        }
    }

    fn ingest_vtg(
        &mut self,
        sentence: &str,
        body: &str,
        now_mono_ms: u64,
        out: &mut Vec<GnssEpoch>,
    ) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 8 {
            return;
        }
        let heading_mdeg = parse_heading_mdeg(parts[1]);
        // Prefer km/h field (index 7) for direct metric conversion, fall back to knots (index 5).
        let speed_cm_s = parse_kph_to_cm_s(parts[7]).or_else(|| parse_knots_to_cm_s(parts[5]));

        let Some(epoch) = self.pending.as_mut() else {
            return;
        };
        epoch.last_rx_mono_ms = now_mono_ms;
        epoch.nmea_vtg = Some(sentence.to_owned());
        if let Some(s) = speed_cm_s {
            epoch.speed_cm_s = Some(s);
        }
        if let Some(h) = heading_mdeg {
            // Do not overwrite an explicit true-heading $xxHDT if already present.
            if epoch.nmea_hdt.is_none() {
                epoch.heading_mdeg = Some(h);
            }
        }
        // ST Teseo II STA8088 (`RMC -> GGA -> VTG`) and u-blox (`GGA -> RMC -> VTG`) complete the
        // core navigation burst on `$xxVTG`: emit immediately with 0 ms idle wait!
        if epoch.nmea_rmc.is_some() && epoch.nmea_gga.is_some() {
            if let Some(done) = self.pending.take() {
                out.push(done.finish());
            }
        }
    }

    fn ingest_hdt(&mut self, sentence: &str, body: &str, now_mono_ms: u64) {
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 3 || parts[2] != "T" {
            return;
        }
        let Some(hdg) = parse_heading_mdeg(parts[1]) else {
            return;
        };
        let Some(epoch) = self.pending.as_mut() else {
            return;
        };
        epoch.last_rx_mono_ms = now_mono_ms;
        epoch.heading_mdeg = Some(hdg);
        epoch.nmea_hdt = Some(sentence.to_owned());
    }

    fn ingest_zda(&mut self, sentence: &str, now_mono_ms: u64) {
        let Some(obs) = self.time_parser.parse_sentence(sentence, now_mono_ms) else {
            return;
        };
        if let Some(epoch) = self.pending.as_mut() {
            epoch.last_rx_mono_ms = now_mono_ms;
            if obs.valid {
                epoch.utc_ms = obs.utc_ms;
            }
            epoch.time_obs = Some(obs);
        }
    }
}

fn verify_nmea_checksum(sentence: &str) -> Option<&str> {
    if !sentence.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return None;
    }
    let rest = sentence.strip_prefix('$')?;
    let (body, hex) = rest.split_once('*')?;
    if hex.len() != 2 || body.contains('$') || body.contains('*') {
        return None;
    }
    let expected = u8::from_str_radix(hex, 16).ok()?;
    let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
    (actual == expected).then_some(body)
}

/// Convert NMEA `DDMM.MMMMM` (lat) or `DDDMM.MMMMM` (lon) + hemisphere into `1e-7` degrees.
fn parse_nmea_coord(raw: &str, hemi: &str, is_lat: bool) -> Option<i32> {
    if raw.is_empty() {
        return None;
    }
    let deg_digits = if is_lat { 2 } else { 3 };
    let dot_pos = raw.find('.').unwrap_or(raw.len());
    if dot_pos < deg_digits + 2 {
        return None;
    }
    let deg_split = dot_pos - 2;
    if deg_split != deg_digits {
        return None;
    }
    let deg: f64 = raw[..deg_split].parse().ok()?;
    let min: f64 = raw[deg_split..].parse().ok()?;
    if !deg.is_finite() || !min.is_finite() || deg < 0.0 || !(0.0..60.0).contains(&min) {
        return None;
    }
    let sign = match (is_lat, hemi) {
        (true, "N") | (false, "E") => 1.0,
        (true, "S") | (false, "W") => -1.0,
        _ => return None,
    };
    let val = sign * (deg + min / 60.0);
    let max_abs = if is_lat { 90.0 } else { 180.0 };
    if val.abs() > max_abs {
        return None;
    }
    let scaled = (val * 1e7).round();
    let max_e7 = if is_lat { 900_000_000 } else { 1_800_000_000 };
    let e7 = (scaled as i64).clamp(-max_e7, max_e7) as i32;
    Some(e7)
}

fn parse_meters_to_mm(s: &str) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    let m: f64 = s.parse().ok()?;
    if !m.is_finite() || m.abs() > 1_000_000.0 {
        return None;
    }
    Some((m * 1000.0).round() as i32)
}

fn parse_knots_to_cm_s(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let kts: f64 = s.parse().ok()?;
    if !kts.is_finite() || kts < 0.0 || kts > 10_000.0 {
        return None;
    }
    // 1 international knot = 1852 m / 3600 s = 51.444444... cm/s
    Some((kts * (185_200.0 / 3_600.0)).round() as u32)
}

fn parse_kph_to_cm_s(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let kph: f64 = s.parse().ok()?;
    if !kph.is_finite() || kph < 0.0 || kph > 20_000.0 {
        return None;
    }
    Some((kph * (100_000.0 / 3_600.0)).round() as u32)
}

fn parse_heading_mdeg(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let deg: f64 = s.parse().ok()?;
    if !deg.is_finite() || !(0.0..=360.0).contains(&deg) {
        return None;
    }
    Some(((deg * 1000.0).round() as u32).min(360_000))
}

fn parse_hdop_e2(s: &str) -> Option<u16> {
    if s.is_empty() {
        return None;
    }
    let h: f64 = s.parse().ok()?;
    if !h.is_finite() || h < 0.0 {
        return None;
    }
    Some((h * 100.0).round().min(f64::from(u16::MAX)) as u16)
}

/// Convert signed days since `1970-01-01` back to proleptic Gregorian `(year, month, day)`
/// (Howard Hinnant's exact inverse civil-calendar formula).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// If a valid `$xxRMC` sentence carries a 1024-week rolled-over date (`< rollover_floor_ms`),
/// rewrite its `DDMMYY` field to the unfolded date and recompute the `*XX` XOR checksum so
/// downstream consumers receive a consistent modern date.
fn normalize_rmc_rollover_sentence(
    sentence: &str,
    time_str: &str,
    date_str: &str,
    rollover_floor_ms: i64,
) -> Option<String> {
    if date_str.len() != 6 || time_str.len() < 6 {
        return None;
    }
    let hour: u32 = time_str[0..2].parse().ok()?;
    let min: u32 = time_str[2..4].parse().ok()?;
    let sec: u32 = time_str[4..6].parse().ok()?;
    let day: u32 = date_str[0..2].parse().ok()?;
    let month: u32 = date_str[2..4].parse().ok()?;
    let yy: u32 = date_str[4..6].parse().ok()?;
    let year = if yy >= 80 {
        1900 + yy as i32
    } else {
        2000 + yy as i32
    };
    let raw_utc = civil_to_utc_ms(year, month, day, hour, min, sec, 0)?;
    let unfolded = normalize_gps_week_rollover(raw_utc, rollover_floor_ms);
    if unfolded == raw_utc {
        return None;
    }
    let days = unfolded.div_euclid(86_400_000);
    let (ny, nm, nd) = civil_from_days(days);
    let new_dmy = format!("{nd:02}{nm:02}{:02}", ny.rem_euclid(100));

    let body = verify_nmea_checksum(sentence)?;
    let mut parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 10 {
        return None;
    }
    parts[9] = &new_dmy;
    let new_body = parts.join(",");
    let csum = new_body.bytes().fold(0u8, |acc, b| acc ^ b);
    let rebuilt = format!("${new_body}*{csum:02X}");
    is_valid_gnss_nmea_sentence(&rebuilt).then_some(rebuilt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_nmea(body: &str) -> String {
        let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{c:02X}\r\n")
    }

    #[test]
    fn sta8088_live_void_epoch_stays_fail_closed_and_ignores_proprietary_pstm() {
        let mut p = GnssNmeaParser::default();
        // Verbatim ST Teseo II STA8088 indoor bench stream (no antenna, RMC->GGA->VTG->GSA->GSV + $PSTM*).
        let stream = concat!(
            "$PSTMCPU,100,-1,98*4E\r\n",
            "$GPRMC,182957.000,V,3414.41764,N,07752.90102,W,0.0,0.0,060726,,,N*6E\r\n",
            "$GPGGA,182957.000,3414.41764,N,07752.90102,W,0,00,99.0,006.99,M,-33.8,M,,*63\r\n",
            "$GPVTG,0.0,T,,M,0.0,N,0.0,K,N*02\r\n",
            "$GPGSA,A,1,,,,,,,,,,,,,99.0,99.0,99.0*00\r\n",
        );
        let epochs = p.push_bytes(stream.as_bytes(), 12_000);
        assert_eq!(epochs.len(), 1);
        let ep = &epochs[0];
        assert_eq!(ep.fix.fix_quality, GnssFixQuality::Invalid);
        assert!(!ep.fix.has_valid_fix());
        assert_eq!(ep.fix.lat_e7, None);
        assert_eq!(ep.fix.lon_e7, None);
        assert_eq!(ep.fix.utc_ms, None);
        assert_eq!(ep.fix.satellites, 0);
        assert_eq!(ep.fix.hdop_e2, Some(9_900));
        // Verified NMEA lines preserved (GGA, RMC, VTG), zero $PSTM* or $GPGSA leaked.
        assert_eq!(ep.fix.nmea_sentences.len(), 3);
        assert!(ep.fix.nmea_sentences[0].starts_with("$GPGGA,"));
        assert!(ep.fix.nmea_sentences[1].starts_with("$GPRMC,"));
        assert!(ep.fix.nmea_sentences[2].starts_with("$GPVTG,"));
        assert_eq!(
            ep.time_obs,
            Some(TimeObservation::invalid(TimeSource::Gnss, 12_000))
        );
    }

    #[test]
    fn sta8088_valid_fix_unfolds_1024_week_rollover_and_rejects_corrupt_checksum() {
        let mut p = GnssNmeaParser::default();
        // Corrupt checksum MUST be rejected fail-closed.
        let corrupt =
            "$GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A*00\r\n";
        assert!(p.push_bytes(corrupt.as_bytes(), 5_000).is_empty());

        // Rolled-over 2006-08-25 + 1024 weeks == 2026-04-10!
        let mut stream = String::new();
        stream.push_str("garbage_before_sync");
        stream.push_str(&make_nmea(
            "GPRMC,153045.250,A,3414.41764,N,07752.90102,W,12.50,180.25,250806,,,A",
        ));
        stream.push_str(&make_nmea(
            "GPGGA,153045.250,3414.41764,N,07752.90102,W,1,09,1.25,12.34,M,-33.80,M,,",
        ));
        stream.push_str(&make_nmea("GPVTG,180.25,T,,M,12.50,N,23.15,K,A"));

        let epochs = p.push_bytes(stream.as_bytes(), 25_000);
        assert_eq!(epochs.len(), 1);
        let ep = &epochs[0];
        assert!(ep.fix.has_valid_fix());
        assert_eq!(ep.fix.fix_quality, GnssFixQuality::Gps);
        assert_eq!(ep.fix.satellites, 9);
        assert_eq!(ep.fix.lat_e7, Some(342_402_940));
        assert_eq!(ep.fix.lon_e7, Some(-778_816_837));
        assert_eq!(ep.fix.alt_mm, Some(12_340));
        assert_eq!(ep.fix.geoid_sep_mm, Some(-33_800));
        assert_eq!(ep.fix.speed_cm_s, Some(643)); // 23.15 kph -> 643 cm/s
        assert_eq!(ep.fix.heading_mdeg, Some(180_250));
        assert_eq!(ep.fix.hdop_e2, Some(125));
        assert_eq!(ep.fix.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));
        // Forwarded $GPRMC sentence has its date unfolded to 100426 with valid recomputed checksum!
        let rmc = ep
            .fix
            .nmea_sentences
            .iter()
            .find(|s| s.starts_with("$GPRMC,"))
            .expect("rmc present");
        assert!(rmc.contains(",100426,"), "expected unfolded date in {rmc}");
        assert!(is_valid_gnss_nmea_sentence(rmc));

        let tobs = ep.time_obs.expect("time obs emitted");
        assert_eq!(tobs.source, TimeSource::Gnss);
        assert!(tobs.valid);
        assert_eq!(tobs.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250));
    }

    #[test]
    fn ublox_order_and_idle_flush_without_vtg_work_cleanly() {
        let mut p = GnssNmeaParser::default();
        let mut s = String::new();
        s.push_str(&make_nmea(
            "GNGGA,120000.00,4304.3800,N,08924.0700,W,2,11,0.95,260.5,M,-34.2,M,,",
        ));
        s.push_str(&make_nmea(
            "GNRMC,120000.00,A,4304.3800,N,08924.0700,W,0.0,90.0,100426,,,D",
        ));
        s.push_str(&make_nmea("GPHDT,91.5,T"));

        // Without VTG, epoch stays buffered until idle timeout or next timestamp.
        let mut out = Vec::new();
        p.push_bytes_into(s.as_bytes(), 1_000, &mut out);
        assert!(out.is_empty());
        p.flush_if_idle(1_100, 150, &mut out);
        assert!(out.is_empty());
        p.flush_if_idle(1_160, 150, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].fix.fix_quality, GnssFixQuality::Dgps);
        assert_eq!(out[0].fix.satellites, 11);
        assert_eq!(out[0].fix.heading_mdeg, Some(91_500)); // HDT overrides RMC course
        assert_eq!(out[0].fix.nmea_sentences.len(), 3);
    }
}
