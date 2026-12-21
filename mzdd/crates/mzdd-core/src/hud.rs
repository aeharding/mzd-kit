// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic Mazda Active Driving Display (ADD HUD) Turn-by-Turn TX State Machine.
//!
//! Translates normalized [`mzd_protocol::HalCommand::SetHudNav`] / `ClearHud` commands into
//! exact Mazda Gen-1 VIP TX sequences verified against Stock `74.00.324A`/`74.00.333A`
//! (`svcjcinavi.so` + `libjcimod_navigation.so` + `_skin_jci_mazda.zip`):
//! - `0x0132 [0xDD, 0x58, 0x01]` (`HudNaviSignal`: emitted once per boot/wake before first display)
//! - `0x0145 [0xDE, 0x5E, ...]` (`HudNavPrimary`: `dirIcon 0..=60`, `dist × 10`, speed limit, `syncBit`)
//! - `0x0145 [0xDE, 0x5F, ...]` (`HudNavStreetPage`: 1..=5 UCS-2 pages, max 21 chars, 30-range allowlist)
//! - `0x0156 [0xFE, 0x62, 0..0]` (`HudClearLanes`: emitted in the exact 3-frame Clear sequence)

use crate::bus::HwBusCommand;

/// Maximum street-name length accepted by Stock `libjcimod_navigation.so` (`cmp r6, #21`).
pub const HUD_MAX_STREET_CHARS: usize = 21;
/// Wire `page_info` for empty/cleared street name: `(1 << 3) | 1 = 0x09` with `[0; 5]`.
pub const HUD_EMPTY_STREET_PAGE_INFO: u8 = 0x09;

// Wire distance units (`svcjcinavi.so @ 0x5bf20..0x5bf30`)
pub const HUD_DIST_UNIT_NONE: u8 = 0;
pub const HUD_DIST_UNIT_METERS: u8 = 1;
pub const HUD_DIST_UNIT_MILES: u8 = 2;
pub const HUD_DIST_UNIT_KILOMETERS: u8 = 3;
pub const HUD_DIST_UNIT_YARDS: u8 = 4;
pub const HUD_DIST_UNIT_FEET: u8 = 5;

// Wire speed-limit units (`svcjcinavi.so @ 0x5cd60..0x5cdb0` remapped table)
pub const HUD_SPEED_UNIT_NONE: u8 = 0;
pub const HUD_SPEED_UNIT_MPH: u8 = 1;
pub const HUD_SPEED_UNIT_KPH: u8 = 2;

/// `0x0132 [0xDD, 0x58, 0x01]` — NNG/Nav available handshake state.
pub const HUD_NAVI_SIGNAL_AVAILABLE: u8 = 0x01;

/// Right-hand traffic (CCW) 12 × 30° roundabout clock-face exit codes (`S00` 6:00 .. `S11` 7:00).
const ROUNDABOUT_RHT_CODES: [u8; 12] = [37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48];
/// Left-hand traffic (CW) 12 × 30° roundabout clock-face exit codes (`S00` 6:00 .. `S11` 7:00).
const ROUNDABOUT_LHT_CODES: [u8; 12] = [49, 60, 59, 58, 57, 56, 55, 54, 53, 52, 51, 50];

/// Exact 30 inclusive `[lo, hi]` UCS-2 (BMP) ranges from `svcjcinavi.so :: check_ucs2_s @ 0xaa630`.
const HUD_UCS2_ALLOWLIST: [(u16, u16); 30] = [
    (0x0020, 0x007E),
    (0x00A0, 0x00FF),
    (0x0100, 0x017F),
    (0x0180, 0x024F),
    (0x02C6, 0x02C7),
    (0x02D8, 0x02D9),
    (0x02DB, 0x02DD),
    (0x0384, 0x0386),
    (0x0388, 0x038A),
    (0x038C, 0x038C),
    (0x038E, 0x03A1),
    (0x03A3, 0x03CE),
    (0x0401, 0x040C),
    (0x040E, 0x044F),
    (0x0451, 0x045C),
    (0x045E, 0x045F),
    (0x0490, 0x0491),
    (0x04D8, 0x04D8),
    (0x2013, 0x2015),
    (0x2018, 0x201A),
    (0x201C, 0x201E),
    (0x2020, 0x2022),
    (0x2026, 0x2026),
    (0x2030, 0x2030),
    (0x2039, 0x203A),
    (0x20AC, 0x20AC),
    (0x20B1, 0x20B1),
    (0x2116, 0x2116),
    (0x2122, 0x2122),
    (0xFEFF, 0xFEFF),
];

/// Returns `true` iff `code` is in Stock `svcjcinavi.so :: check_ucs2_s` (30 inclusive BMP ranges).
#[inline]
pub fn is_valid_hud_ucs2(code: u16) -> bool {
    HUD_UCS2_ALLOWLIST
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&code))
}

/// Map a roundabout exit angle (`deg`: `0°` = 12:00 straight, `+90°` = 3:00 right, `-90°` = 9:00
/// left, `±180°` = 6:00 U-turn) and traffic handedness (`lht`) to its exact Mazda ADD HUD wire code
/// (`37..=48` RHT, `49..=60` LHT).
#[inline]
pub fn roundabout_angle_to_dir_icon(lht: bool, deg: i16) -> u8 {
    let section = ((((180 - i32::from(deg)).rem_euclid(360)) + 15) / 30) % 12;
    let idx = section as usize;
    if lht {
        ROUNDABOUT_LHT_CODES[idx]
    } else {
        ROUNDABOUT_RHT_CODES[idx]
    }
}

#[inline]
fn roundabout_exit_heuristic_to_dir_icon(lht: bool, exit_number: u32) -> u8 {
    let deg: i16 = match exit_number {
        0 => return 0,
        1 => {
            if lht {
                -90
            } else {
                90
            }
        }
        2 => 0,
        3 => {
            if lht {
                90
            } else {
                -90
            }
        }
        _ => 180,
    };
    roundabout_angle_to_dir_icon(lht, deg)
}

/// Map a normalized maneuver string from [`mzd_protocol::HalCommand::SetHudNav`] to its exact
/// Mazda Gen-1 ADD HUD `dirIcon` wire code (`0..=60`, `0` = Clear / None).
pub fn map_maneuver_to_dir_icon(maneuver: &str) -> u8 {
    let s = maneuver.trim();
    match s {
        "" | "NoTurn" | "OffRoute" => return 0,
        "Straight" => return 1,
        "Left" => return 2,
        "Right" => return 3,
        "SlightLeft" => return 4,
        "SlightRight" => return 5,
        "OnRamp" | "EnterMotorway" => return 6,
        "OffRampRight" => return 7,
        "Arrive" => return 8,
        "SharpRight" => return 9,
        "UTurnRight" => return 10,
        "SharpLeft" => return 11,
        "Waypoint" => return 12,
        "UTurnLeft" => return 13,
        "KeepRight" => return 14,
        "KeepLeft" => return 15,
        "MergeLeft" => return 16,
        "MergeRight" => return 17,
        "Ferry" | "BoardFerry" => return 18,
        "ExitFerry" | "LeaveFerry" => return 19,
        "OffRampLeft" => return 30,
        "ArriveLeft" => return 33,
        "ArriveRight" => return 34,
        _ => {}
    }

    if let Some(rest) = s.strip_prefix("RoundaboutAngle:") {
        let mut parts = rest.splitn(2, ':');
        let Some(side) = parts.next() else {
            return 0;
        };
        let Some(deg_s) = parts.next() else {
            return 0;
        };
        let lht = match side.trim() {
            "R" | "r" => false,
            "L" | "l" => true,
            _ => return 0,
        };
        if let Ok(deg) = deg_s.trim().parse::<i16>() {
            return roundabout_angle_to_dir_icon(lht, deg);
        }
        return 0;
    }

    if let Some(rest) = s.strip_prefix("RoundaboutExit:") {
        let mut parts = rest.splitn(2, ':');
        let Some(side) = parts.next() else {
            return 0;
        };
        let Some(n_s) = parts.next() else {
            return 0;
        };
        let lht = match side.trim() {
            "R" | "r" => false,
            "L" | "l" => true,
            _ => return 0,
        };
        if let Ok(n) = n_s.trim().parse::<u32>() {
            return roundabout_exit_heuristic_to_dir_icon(lht, n);
        }
        return 0;
    }

    // Legacy Rust `Debug` formatting fallback: `"RoundaboutExit { exit_number: n }"`
    if let Some(rest) = s.strip_prefix("RoundaboutExit") {
        if let Some(pos) = rest.find("exit_number:") {
            let after = rest[pos + "exit_number:".len()..].trim();
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<u32>() {
                return roundabout_exit_heuristic_to_dir_icon(false, n);
            }
        }
    }

    0
}

/// Format `(dist_x10, dist_unit)` for VIP `0x0145 0xDE5E`.
///
/// - `dir_icon == 0` -> `(0, 0)`
/// - Arrive (`8`, `33`, `34`) at `distance_m == 0` -> `(0, 0)` (clean flag without `"0 ft"`)
/// - Imperial (`use_imperial == true`): `>= 161 m` -> `mi × 10` (`unit = 2`), `< 161 m` -> rounded
///   feet (`50 ft` steps `>= 100 ft`, `10 ft` steps `< 100 ft`, min `10 ft` if `distance_m > 0`)
///   `× 10` (`unit = 5`)
/// - Metric (`use_imperial == false`): `>= 1000 m` -> `km × 10` (`unit = 3`), `< 1000 m` -> rounded
///   meters (`10 m` steps `>= 100 m`, `5 m` steps `< 100 m`, min `5 m` if `distance_m > 0`) `× 10`
///   (`unit = 1`).
pub fn format_hud_distance(dir_icon: u8, distance_m: u32, use_imperial: bool) -> (u16, u8) {
    if dir_icon == 0 {
        return (0, HUD_DIST_UNIT_NONE);
    }
    if matches!(dir_icon, 8 | 33 | 34) && distance_m == 0 {
        return (0, HUD_DIST_UNIT_NONE);
    }
    if use_imperial {
        if distance_m >= 161 {
            let mi_x10 = ((f64::from(distance_m) / 1609.344) * 10.0)
                .round()
                .clamp(1.0, 9999.0) as u16;
            (mi_x10, HUD_DIST_UNIT_MILES)
        } else {
            let ft = (f64::from(distance_m) * 3.280_839_9).round() as u32;
            let ft_rounded = if distance_m == 0 {
                0
            } else if ft >= 100 {
                ((ft + 25) / 50) * 50
            } else {
                (((ft + 5) / 10) * 10).max(10)
            };
            let dist_x10 = ft_rounded.saturating_mul(10).min(u32::from(u16::MAX)) as u16;
            (dist_x10, HUD_DIST_UNIT_FEET)
        }
    } else if distance_m >= 1_000 {
        let km_x10 = ((u64::from(distance_m) + 50) / 100).clamp(10, 9999) as u16;
        (km_x10, HUD_DIST_UNIT_KILOMETERS)
    } else {
        let m_rounded = if distance_m == 0 {
            0
        } else if distance_m >= 100 {
            ((distance_m + 5) / 10) * 10
        } else {
            (((distance_m + 2) / 5) * 5).max(5)
        };
        let dist_x10 = m_rounded.saturating_mul(10).min(u32::from(u16::MAX)) as u16;
        (dist_x10, HUD_DIST_UNIT_METERS)
    }
}

/// Format `(speed_limit, speed_unit)` for VIP `0x0145 0xDE5E` (`1 = MPH`, `2 = km/h`, `0 = None`).
pub fn format_hud_speed_limit(speed_limit_kph: Option<u16>, use_imperial: bool) -> (u16, u8) {
    let Some(kph) = speed_limit_kph else {
        return (0, HUD_SPEED_UNIT_NONE);
    };
    if kph == 0 {
        return (0, HUD_SPEED_UNIT_NONE);
    }
    if use_imperial {
        let mph = (f64::from(kph) * 0.621_371_192).round().clamp(1.0, 250.0) as u16;
        (mph, HUD_SPEED_UNIT_MPH)
    } else {
        (kph.clamp(1, 300), HUD_SPEED_UNIT_KPH)
    }
}

/// Sanitize an optional UTF-8 street name into at most `21` Mazda ADD HUD UCS-2 (`u16`) code units:
/// 1. Transliterate common typography (`‘’` -> `'`, `“”` -> `"`, `–—` -> `-`, NBSP/tabs -> `' '`).
/// 2. Filter strictly against the 30-range `svcjcinavi.so :: check_ucs2_s` BMP allowlist (dropping
///    control characters and non-BMP glyphs/emoji).
/// 3. Collapse consecutive ASCII spaces, trim leading/trailing spaces, clamp to `21` chars, and
///    trim any trailing space left by clamping.
pub fn sanitize_hud_street(road: Option<&str>) -> Vec<u16> {
    let Some(raw) = road else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(HUD_MAX_STREET_CHARS);
    let mut prev_space = true; // trims leading spaces automatically
    for ch in raw.chars() {
        let mapped = match ch {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            '\u{2013}' | '\u{2014}' => '-',
            '\u{00A0}' | '\t' | '\r' | '\n' => ' ',
            other => other,
        };
        let cp = u32::from(mapped);
        if cp > u32::from(u16::MAX) {
            continue;
        }
        let u = cp as u16;
        if !is_valid_hud_ucs2(u) {
            continue;
        }
        if u == 0x0020 {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(u);
        if out.len() >= HUD_MAX_STREET_CHARS {
            break;
        }
    }
    while out.last() == Some(&0x0020) {
        out.pop();
    }
    out
}

/// Encode sanitized UCS-2 street code units (`0..=21`) into `1..=5` `0x0145 0xDE5F` page commands.
pub fn encode_hud_street_pages(chars: &[u16], sync_bit: u8) -> Vec<HwBusCommand> {
    let sb = sync_bit & 0x07;
    let clamped_len = chars.len().min(HUD_MAX_STREET_CHARS);
    if clamped_len == 0 {
        return vec![HwBusCommand::HudNavStreetPage {
            page_info: HUD_EMPTY_STREET_PAGE_INFO,
            sync_bit: sb,
            chars: [0; 5],
        }];
    }
    let num_pages = clamped_len.div_ceil(5);
    let mut pages = Vec::with_capacity(num_pages);
    for page_idx in 0..num_pages {
        let page_num = (page_idx + 1) as u8;
        let page_info = (((clamped_len as u8) & 0x1F) << 3) | (page_num & 0x07);
        let mut chunk = [0u16; 5];
        let start = page_idx * 5;
        let end = (start + 5).min(clamped_len);
        chunk[..(end - start)].copy_from_slice(&chars[start..end]);
        pages.push(HwBusCommand::HudNavStreetPage {
            page_info,
            sync_bit: sb,
            chars: chunk,
        });
    }
    pages
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HudActiveState {
    dir_icon: u8,
    dist_x10: u16,
    dist_unit: u8,
    speed_limit: u16,
    speed_unit: u8,
    street_ucs2: Vec<u16>,
}

/// Result of [`HudTxController::update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudUpdateEmission {
    pub cmds: Vec<HwBusCommand>,
    pub cleared: bool,
    pub dir_icon: u8,
    pub dist_x10: u16,
    pub dist_unit: u8,
    pub speed_limit: u16,
    pub speed_unit: u8,
    pub sync_bit: u8,
    pub street_display: String,
}

/// Stateful Mazda ADD HUD VIP TX controller managing:
/// - one-shot `0x0132 [0xDD, 0x58, 0x01]` (`HudNaviSignal`) handshake per boot/wake,
/// - rolling `syncBit` (`1..=7`, `0` exclusively on Clear),
/// - deduplication of identical consecutive guidance states,
/// - `0xDE5E` -> `0xDE5F` page emission ordering (re-emitting `0xDE5E` alone on pure countdown
///   ticks when `syncBit` is unchanged), and
/// - exact 3-frame Clear sequence (`DE5E` zeros -> `DE5F 0x09` zeros -> `FE62` zeros).
#[derive(Debug, Default, Clone)]
pub struct HudTxController {
    navi_signal_sent: bool,
    sync_bit: u8,
    active: Option<HudActiveState>,
}

impl HudTxController {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub const fn sync_bit(&self) -> u8 {
        self.sync_bit
    }

    pub const fn navi_signal_sent(&self) -> bool {
        self.navi_signal_sent
    }

    /// Mark that the vehicle/HUD entered ACC-OFF or sleep so `0x0132 DD58 0x01` is re-emitted
    /// cleanly before the first active guidance frame on the next drive.
    pub fn on_power_sleep(&mut self) {
        self.navi_signal_sent = false;
    }

    /// Reset all controller state silently without emitting VIP commands (e.g. non-HUD demotion).
    pub fn reset(&mut self) {
        self.navi_signal_sent = false;
        self.sync_bit = 0;
        self.active = None;
    }

    fn bump_sync_bit(&mut self) -> u8 {
        self.sync_bit = if self.sync_bit == 0 || self.sync_bit >= 7 {
            1
        } else {
            self.sync_bit + 1
        };
        self.sync_bit
    }

    /// Process a normalized `SetHudNav` update and emit any required VIP bus commands.
    pub fn update(
        &mut self,
        maneuver: &str,
        distance_m: u32,
        road: Option<&str>,
        speed_limit_kph: Option<u16>,
        use_imperial: bool,
    ) -> HudUpdateEmission {
        let dir_icon = map_maneuver_to_dir_icon(maneuver);
        let (dist_x10, dist_unit) = format_hud_distance(dir_icon, distance_m, use_imperial);
        let (speed_limit, speed_unit) = format_hud_speed_limit(speed_limit_kph, use_imperial);
        let street_ucs2 = sanitize_hud_street(road);

        // `NoTurn` / empty maneuver with no street or speed limit behaves as a clean HUD clear.
        if dir_icon == 0 && speed_limit == 0 && street_ucs2.is_empty() {
            let cmds = self.clear();
            return HudUpdateEmission {
                cleared: !cmds.is_empty(),
                cmds,
                dir_icon: 0,
                dist_x10: 0,
                dist_unit: 0,
                speed_limit: 0,
                speed_unit: 0,
                sync_bit: 0,
                street_display: String::new(),
            };
        }

        let next = HudActiveState {
            dir_icon,
            dist_x10,
            dist_unit,
            speed_limit,
            speed_unit,
            street_ucs2,
        };

        if self.active.as_ref() == Some(&next) {
            return HudUpdateEmission {
                cmds: Vec::new(),
                cleared: false,
                dir_icon: next.dir_icon,
                dist_x10: next.dist_x10,
                dist_unit: next.dist_unit,
                speed_limit: next.speed_limit,
                speed_unit: next.speed_unit,
                sync_bit: self.sync_bit,
                street_display: String::from_utf16_lossy(&next.street_ucs2),
            };
        }

        let need_sync_bump = match self.active.as_ref() {
            None => true,
            Some(prev) => {
                prev.street_ucs2 != next.street_ucs2
                    || (next.street_ucs2.is_empty() && prev.dir_icon != next.dir_icon)
            }
        };

        let sync_bit = if need_sync_bump {
            self.bump_sync_bit()
        } else {
            self.sync_bit
        };

        let mut cmds = Vec::with_capacity(if need_sync_bump { 7 } else { 2 });
        if !self.navi_signal_sent {
            self.navi_signal_sent = true;
            cmds.push(HwBusCommand::HudNaviSignal {
                state: HUD_NAVI_SIGNAL_AVAILABLE,
            });
        }
        cmds.push(HwBusCommand::HudNavPrimary {
            dir_icon: next.dir_icon,
            dist_x10: next.dist_x10,
            dist_unit: next.dist_unit,
            speed_limit: next.speed_limit,
            speed_unit: next.speed_unit,
            sync_bit,
        });
        if need_sync_bump {
            cmds.extend(encode_hud_street_pages(&next.street_ucs2, sync_bit));
        }

        let street_display = String::from_utf16_lossy(&next.street_ucs2);
        self.active = Some(next);

        HudUpdateEmission {
            cmds,
            cleared: false,
            dir_icon,
            dist_x10,
            dist_unit,
            speed_limit,
            speed_unit,
            sync_bit,
            street_display,
        }
    }

    /// Emit the exact Stock 3-frame Clear sequence (`DE5E` zeros -> `DE5F 0x09` zeros -> `FE62`
    /// zeros) if guidance is currently active on the HUD; idempotent no-op when already cleared.
    pub fn clear(&mut self) -> Vec<HwBusCommand> {
        if self.active.is_none() {
            return Vec::new();
        }
        self.active = None;
        self.sync_bit = 0;
        vec![
            HwBusCommand::HudNavPrimary {
                dir_icon: 0,
                dist_x10: 0,
                dist_unit: 0,
                speed_limit: 0,
                speed_unit: 0,
                sync_bit: 0,
            },
            HwBusCommand::HudNavStreetPage {
                page_info: HUD_EMPTY_STREET_PAGE_INFO,
                sync_bit: 0,
                chars: [0; 5],
            },
            HwBusCommand::HudClearLanes,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maneuver_mapping_covers_all_standard_and_roundabout_clock_face_codes() {
        assert_eq!(map_maneuver_to_dir_icon(""), 0);
        assert_eq!(map_maneuver_to_dir_icon("NoTurn"), 0);
        assert_eq!(map_maneuver_to_dir_icon("Straight"), 1);
        assert_eq!(map_maneuver_to_dir_icon("Left"), 2);
        assert_eq!(map_maneuver_to_dir_icon("Right"), 3);
        assert_eq!(map_maneuver_to_dir_icon("SlightLeft"), 4);
        assert_eq!(map_maneuver_to_dir_icon("SlightRight"), 5);
        assert_eq!(map_maneuver_to_dir_icon("OnRamp"), 6);
        assert_eq!(map_maneuver_to_dir_icon("EnterMotorway"), 6);
        assert_eq!(map_maneuver_to_dir_icon("OffRampRight"), 7);
        assert_eq!(map_maneuver_to_dir_icon("Arrive"), 8);
        assert_eq!(map_maneuver_to_dir_icon("SharpRight"), 9);
        assert_eq!(map_maneuver_to_dir_icon("UTurnRight"), 10);
        assert_eq!(map_maneuver_to_dir_icon("SharpLeft"), 11);
        assert_eq!(map_maneuver_to_dir_icon("Waypoint"), 12);
        assert_eq!(map_maneuver_to_dir_icon("UTurnLeft"), 13);
        assert_eq!(map_maneuver_to_dir_icon("KeepRight"), 14);
        assert_eq!(map_maneuver_to_dir_icon("KeepLeft"), 15);
        assert_eq!(map_maneuver_to_dir_icon("MergeLeft"), 16);
        assert_eq!(map_maneuver_to_dir_icon("MergeRight"), 17);
        assert_eq!(map_maneuver_to_dir_icon("Ferry"), 18);
        assert_eq!(map_maneuver_to_dir_icon("BoardFerry"), 18);
        assert_eq!(map_maneuver_to_dir_icon("ExitFerry"), 19);
        assert_eq!(map_maneuver_to_dir_icon("LeaveFerry"), 19);
        assert_eq!(map_maneuver_to_dir_icon("OffRampLeft"), 30);
        assert_eq!(map_maneuver_to_dir_icon("ArriveLeft"), 33);
        assert_eq!(map_maneuver_to_dir_icon("ArriveRight"), 34);

        // Exact 12-sector RHT and LHT clock-face mapping (`L1 §1.2`)
        let expected = [
            (180i16, 37u8, 49u8), // S00 6:00 U-turn
            (150, 38, 60),        // S01 5:00
            (120, 39, 59),        // S02 4:00
            (90, 40, 58),         // S03 3:00 right
            (60, 41, 57),         // S04 2:00
            (30, 42, 56),         // S05 1:00
            (0, 43, 55),          // S06 12:00 straight
            (-30, 44, 54),        // S07 11:00
            (-60, 45, 53),        // S08 10:00
            (-90, 46, 52),        // S09 9:00 left
            (-120, 47, 51),       // S10 8:00
            (-150, 48, 50),       // S11 7:00
            (-180, 37, 49),       // S00 wrap
        ];
        for (deg, rht, lht) in expected {
            assert_eq!(
                map_maneuver_to_dir_icon(&format!("RoundaboutAngle:R:{deg}")),
                rht,
                "RHT angle {deg}"
            );
            assert_eq!(
                map_maneuver_to_dir_icon(&format!("RoundaboutAngle:L:{deg}")),
                lht,
                "LHT angle {deg}"
            );
        }

        // RoundaboutExit 4-way fallback (RHT, LHT, and legacy Debug string)
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:R:1"), 40);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:R:2"), 43);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:R:3"), 46);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:R:4"), 37);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:L:1"), 52);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:L:2"), 55);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:L:3"), 58);
        assert_eq!(map_maneuver_to_dir_icon("RoundaboutExit:L:5"), 49);
        assert_eq!(
            map_maneuver_to_dir_icon("RoundaboutExit { exit_number: 2 }"),
            43
        );
        assert_eq!(
            map_maneuver_to_dir_icon("RoundaboutExit { exit_number: 1 }"),
            40
        );
    }

    #[test]
    fn distance_and_speed_limit_formatting_imperial_and_metric() {
        assert_eq!(format_hud_distance(0, 500, true), (0, HUD_DIST_UNIT_NONE));
        assert_eq!(format_hud_distance(8, 0, true), (0, HUD_DIST_UNIT_NONE));
        assert_eq!(format_hud_distance(33, 0, false), (0, HUD_DIST_UNIT_NONE));

        // Imperial miles (>= 161 m) and feet (< 161 m)
        assert_eq!(format_hud_distance(3, 161, true), (1, HUD_DIST_UNIT_MILES)); // 0.1 mi
        assert_eq!(
            format_hud_distance(3, 1609, true),
            (10, HUD_DIST_UNIT_MILES)
        ); // 1.0 mi
        assert_eq!(
            format_hud_distance(3, 150, true),
            (5000, HUD_DIST_UNIT_FEET)
        ); // 500 ft * 10
        assert_eq!(format_hud_distance(3, 25, true), (800, HUD_DIST_UNIT_FEET)); // 82 ft -> 80 ft * 10
        assert_eq!(format_hud_distance(3, 1, true), (100, HUD_DIST_UNIT_FEET)); // min 10 ft * 10
        assert_eq!(format_hud_distance(3, 0, true), (0, HUD_DIST_UNIT_FEET));

        // Metric km (>= 1000 m) and m (< 1000 m)
        assert_eq!(
            format_hud_distance(2, 1_000, false),
            (10, HUD_DIST_UNIT_KILOMETERS)
        ); // 1.0 km
        assert_eq!(
            format_hud_distance(2, 2_460, false),
            (25, HUD_DIST_UNIT_KILOMETERS)
        ); // 2.5 km
        assert_eq!(
            format_hud_distance(2, 346, false),
            (3500, HUD_DIST_UNIT_METERS)
        ); // 350 m * 10
        assert_eq!(
            format_hud_distance(2, 42, false),
            (400, HUD_DIST_UNIT_METERS)
        ); // 40 m * 10
        assert_eq!(format_hud_distance(2, 1, false), (50, HUD_DIST_UNIT_METERS)); // min 5 m * 10

        // Speed limits
        assert_eq!(format_hud_speed_limit(None, true), (0, HUD_SPEED_UNIT_NONE));
        assert_eq!(
            format_hud_speed_limit(Some(0), true),
            (0, HUD_SPEED_UNIT_NONE)
        );
        assert_eq!(
            format_hud_speed_limit(Some(89), true),
            (55, HUD_SPEED_UNIT_MPH)
        );
        assert_eq!(
            format_hud_speed_limit(Some(105), true),
            (65, HUD_SPEED_UNIT_MPH)
        );
        assert_eq!(
            format_hud_speed_limit(Some(100), false),
            (100, HUD_SPEED_UNIT_KPH)
        );
    }

    #[test]
    fn ucs2_sanitization_transliteration_clamp_and_pagination() {
        // Smart quotes, en/em-dash, NBSP, emoji, control chars, and whitespace collapse
        let s = sanitize_hud_street(Some(
            "  O\u{2019}Hare \u{2014} \u{1F697}Main\u{00A0}\u{00A0}St\x07  ",
        ));
        assert_eq!(String::from_utf16_lossy(&s), "O'Hare - Main St");

        // Latin-1/Greek/Cyrillic allowed; CJK & emoji stripped
        let multi = sanitize_hud_street(Some("Café \u{03A9} \u{041F} 東京 🚗"));
        assert_eq!(String::from_utf16_lossy(&multi), "Café \u{03A9} \u{041F}");

        // 21-char clamp + 5-page pagination
        let long = sanitize_hud_street(Some("1234567890123456789012345"));
        assert_eq!(long.len(), 21);
        let pages = encode_hud_street_pages(&long, 3);
        assert_eq!(pages.len(), 5);
        assert_eq!(
            pages[0],
            HwBusCommand::HudNavStreetPage {
                page_info: (21 << 3) | 1,
                sync_bit: 3,
                chars: [
                    b'1' as u16,
                    b'2' as u16,
                    b'3' as u16,
                    b'4' as u16,
                    b'5' as u16
                ],
            }
        );
        assert_eq!(
            pages[4],
            HwBusCommand::HudNavStreetPage {
                page_info: (21 << 3) | 5,
                sync_bit: 3,
                chars: [b'1' as u16, 0, 0, 0, 0],
            }
        );

        // Empty string -> exact 1 page with page_info=0x09 and [0; 5]
        let empty_pages = encode_hud_street_pages(&[], 2);
        assert_eq!(
            empty_pages,
            vec![HwBusCommand::HudNavStreetPage {
                page_info: 0x09,
                sync_bit: 2,
                chars: [0; 5],
            }]
        );
    }

    #[test]
    fn hud_tx_controller_handshake_sync_bit_wrap_dedup_and_clear_sequence() {
        let mut ctrl = HudTxController::default();

        // 1. First active display emits 0x0132 DD58 0x01 -> DE5E (sync=1) -> DE5F pages (sync=1).
        let em1 = ctrl.update("Right", 403, Some("Main St"), Some(56), true);
        assert!(!em1.cleared);
        assert_eq!(em1.sync_bit, 1);
        assert_eq!(
            em1.cmds,
            vec![
                HwBusCommand::HudNaviSignal { state: 0x01 },
                HwBusCommand::HudNavPrimary {
                    dir_icon: 3,
                    dist_x10: 3, // 403 m = 0.2504 mi -> 0.3 mi
                    dist_unit: HUD_DIST_UNIT_MILES,
                    speed_limit: 35,
                    speed_unit: HUD_SPEED_UNIT_MPH,
                    sync_bit: 1,
                },
                HwBusCommand::HudNavStreetPage {
                    page_info: (7 << 3) | 1,
                    sync_bit: 1,
                    chars: [
                        b'M' as u16,
                        b'a' as u16,
                        b'i' as u16,
                        b'n' as u16,
                        b' ' as u16
                    ],
                },
                HwBusCommand::HudNavStreetPage {
                    page_info: (7 << 3) | 2,
                    sync_bit: 1,
                    chars: [b'S' as u16, b't' as u16, 0, 0, 0],
                },
            ]
        );

        // 2. Identical consecutive update deduplicates to zero frames.
        let dup = ctrl.update("Right", 403, Some("Main St"), Some(56), true);
        assert!(dup.cmds.is_empty());

        // 3. Pure distance countdown tick holds sync_bit=1 and emits ONLY DE5E (no DE5F resend, no 0x0132).
        let tick = ctrl.update("Right", 150, Some("Main St"), Some(56), true);
        assert_eq!(tick.sync_bit, 1);
        assert_eq!(
            tick.cmds,
            vec![HwBusCommand::HudNavPrimary {
                dir_icon: 3,
                dist_x10: 5000,
                dist_unit: HUD_DIST_UNIT_FEET,
                speed_limit: 35,
                speed_unit: HUD_SPEED_UNIT_MPH,
                sync_bit: 1,
            }]
        );

        // 4. Street changes increment sync_bit 2..7 -> wraps 7 -> 1 (NEVER 0 on active updates).
        for (i, expected_sync) in [2u8, 3, 4, 5, 6, 7, 1, 2].into_iter().enumerate() {
            let st = format!("Road {i}");
            let em = ctrl.update("Left", 200, Some(&st), None, true);
            assert_eq!(em.sync_bit, expected_sync);
            assert_eq!(em.cmds.len(), 3); // DE5E + 2 DE5F pages (6 chars)
        }

        // 5. Empty street + dir_icon change bumps sync_bit cleanly (2 -> 3 -> 4).
        let empty1 = ctrl.update("Straight", 300, None, None, false);
        assert_eq!(empty1.sync_bit, 3);
        let empty2 = ctrl.update("Left", 300, None, None, false);
        assert_eq!(empty2.sync_bit, 4);

        // 6. Clear emits exact 3-frame sequence with sync_bit=0, and second clear is a no-op.
        let clr = ctrl.clear();
        assert_eq!(
            clr,
            vec![
                HwBusCommand::HudNavPrimary {
                    dir_icon: 0,
                    dist_x10: 0,
                    dist_unit: 0,
                    speed_limit: 0,
                    speed_unit: 0,
                    sync_bit: 0,
                },
                HwBusCommand::HudNavStreetPage {
                    page_info: 0x09,
                    sync_bit: 0,
                    chars: [0; 5],
                },
                HwBusCommand::HudClearLanes,
            ]
        );
        assert_eq!(ctrl.sync_bit(), 0);
        assert!(!ctrl.is_active());
        assert!(ctrl.clear().is_empty());

        // 7. After power sleep, next active display re-emits 0x0132 DD58 0x01 with sync_bit=1.
        ctrl.on_power_sleep();
        let after_wake = ctrl.update("Arrive", 0, None, None, true);
        assert_eq!(after_wake.sync_bit, 1);
        assert_eq!(
            after_wake.cmds[0],
            HwBusCommand::HudNaviSignal { state: 0x01 }
        );
        assert_eq!(
            after_wake.cmds[1],
            HwBusCommand::HudNavPrimary {
                dir_icon: 8,
                dist_x10: 0,
                dist_unit: HUD_DIST_UNIT_NONE,
                speed_limit: 0,
                speed_unit: HUD_SPEED_UNIT_NONE,
                sync_bit: 1,
            }
        );
    }
}
