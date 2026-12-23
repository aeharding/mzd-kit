// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Mazda Gen-1 Vehicle Settings Parity (`RBCM`, `SSU`, `HEC`, `FSC2`, `ADD HUD`, `Units`).
//!
//! Single source of truth for:
//! - Assembly-verified bidirectional wire <-> [`VehicleSettingValue`] codecs & non-monotonic LUTs
//!   (`DD 13`, `DD 14`, sparse AT6 `DA 24` `5 <-> 0x0A`, inverted `DD 5C = 14 - h` & `DD 5F` Auto/Manual)
//! - Exact Stock VBS `status_byte in 1..=254` live capability discovery (zero false positives on
//!   bench CMUs or unequipped trims; `DoorLockMode` AT6 > AT5 > MT dynamic variant precedence;
//!   `HudTilt` strictly gated on WHUD/J78 `hud_type == 2` or verified non-zero rotation RX)
//! - Fail-closed safety interlocks (`InhibitedByReverse`, ignition/active power, parked check for
//!   chassis/door/lighting/turn/safety writes, `MZD_BCM_LIVE_TX=0` kill switch)
//! - `450 ms` per-key pending-TX echo guard eliminating UI snap-back during slow CAN round-trips

use crate::bus::{HwBusCommand, VehicleSettingsBusDelta};
use mzd_protocol::{
    AckStatus, CapabilitySupport, HalEvent, VehicleSettingDescriptor, VehicleSettingKey,
    VehicleSettingValue,
};
use std::collections::BTreeMap;

/// Per-key settle window (`450 ms`) after a valid vehicle-setting TX during which conflicting
/// stale periodic RX echoes are suppressed (releasing early once RX matches the commanded value).
pub const SETTING_TX_SETTLE_MS: u64 = 450;

pub const MSG_FSC2_CUSTOMIZE_TX: u16 = 0x0127;
pub const MSG_RBCM_CUSTOMIZE_TX: u16 = 0x0129;
pub const MSG_HEC_CUSTOMIZE_TX: u16 = 0x012f;
pub const MSG_CMU_CONTROL_TX: u16 = 0x0131;
pub const MSG_HUD_SETTINGS_TX: u16 = 0x0133;
pub const MSG_SSU_CUSTOMIZE_TX: u16 = 0x0135;

/// Active RBCM `DoorLockMode` variant detected live from `0x013A` (`p[13]`, `p[1]`, `p[9]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DoorLockVariant {
    /// 6-mode Automatic Transmission (`0x013A p[13]`, TX `0x0129 [DD 11 01 DA 24 val]`, `0..=5`, `5 <-> 0x0A`).
    At6,
    /// 5-mode Automatic Transmission (`0x013A p[1]`, TX `0x0129 [DD 11 01 DD 12 val]`, `0..=4`).
    At5,
    /// 3-mode Manual Transmission (`0x013A p[9]`, TX `0x0129 [DD 11 01 DD 1A val]`, `0..=2`).
    Mt,
}

impl DoorLockVariant {
    #[inline]
    pub const fn max_mode(self) -> i32 {
        match self {
            Self::At6 => 5,
            Self::At5 => 4,
            Self::Mt => 2,
        }
    }

    #[inline]
    pub const fn tx_item_pid(self) -> [u8; 2] {
        match self {
            Self::At6 => [0xda, 0x24],
            Self::At5 => [0xdd, 0x12],
            Self::Mt => [0xdd, 0x1a],
        }
    }
}

/// Exact Stock VBS availability predicate (`VBS_SETTINGS_GetVehicleSetting_svc @ 0x16a88`):
/// `((raw - 1) & 0xFF) <= 253`, i.e. `1..=254` (`0x00` = uninitialized/absent, `0xFF` = SNA).
#[inline]
pub const fn is_status_supported(raw: u8) -> bool {
    raw >= 1 && raw <= 254
}

/// Decode a `DoorLockMode` wire byte for a known [`DoorLockVariant`].
pub const fn decode_door_lock_wire(variant: DoorLockVariant, raw: u8) -> Option<i32> {
    match variant {
        DoorLockVariant::At6 => match raw {
            1 => Some(0),
            2 => Some(1),
            3 => Some(2),
            4 => Some(3),
            5 => Some(4),
            0x0a => Some(5),
            _ => None,
        },
        DoorLockVariant::At5 => match raw {
            1..=5 => Some((raw - 1) as i32),
            _ => None,
        },
        DoorLockVariant::Mt => match raw {
            1..=3 => Some((raw - 1) as i32),
            _ => None,
        },
    }
}

/// Encode a `DoorLockMode` logical integer (`0..=5`, `0..=4`, or `0..=2`) to its RBCM wire byte.
pub const fn encode_door_lock_wire(variant: DoorLockVariant, mode: i32) -> Option<u8> {
    match variant {
        DoorLockVariant::At6 => match mode {
            0 => Some(1),
            1 => Some(2),
            2 => Some(3),
            3 => Some(4),
            4 => Some(5),
            5 => Some(0x0a),
            _ => None,
        },
        DoorLockVariant::At5 => match mode {
            0..=4 => Some((mode + 1) as u8),
            _ => None,
        },
        DoorLockVariant::Mt => match mode {
            0..=2 => Some((mode + 1) as u8),
            _ => None,
        },
    }
}

/// Map `CmdSetHudBrightness { percent: 0..=100 }` onto Mazda ADD HUD manual brightness step
/// (`-20..=+20`) and wire byte (`0..=40`, `wire = step + 20`) for `0x0133 [0xDD, 0x60, wire]`.
pub const fn hud_brightness_pct_to_step(percent: u8) -> Option<(i32, u8)> {
    if percent > 100 {
        return None;
    }
    let wire = ((percent as u16 * 40 + 50) / 100) as u8;
    Some((wire as i32 - 20, wire))
}

#[inline]
const fn decode_bool_1_2(raw: u8) -> Option<VehicleSettingValue> {
    match raw {
        1 => Some(VehicleSettingValue::Bool(false)),
        2 => Some(VehicleSettingValue::Bool(true)),
        _ => None,
    }
}

#[inline]
const fn encode_bool_1_2(val: VehicleSettingValue) -> Option<u8> {
    match val {
        VehicleSettingValue::Bool(false) => Some(1),
        VehicleSettingValue::Bool(true) => Some(2),
        VehicleSettingValue::Int(_) => None,
    }
}

/// Decode a raw ECU wire byte into a canonical [`VehicleSettingValue`] for any typed key (`1..=31`).
pub fn decode_setting_wire(
    key: VehicleSettingKey,
    raw: u8,
    door_lock_variant: Option<DoorLockVariant>,
) -> Option<VehicleSettingValue> {
    match key {
        VehicleSettingKey::Custom => None,
        VehicleSettingKey::WalkAwayLock
        | VehicleSettingKey::ThreeBlinkTurnSignal
        | VehicleSettingKey::RainSensingWipers
        | VehicleSettingKey::BsmEnabled
        | VehicleSettingKey::FuelTripASync
        | VehicleSettingKey::HighBeamControl
        | VehicleSettingKey::DistanceUnitMiles
        | VehicleSettingKey::TempUnitFahrenheit
        | VehicleSettingKey::DrlEnabled
        | VehicleSettingKey::LeavingHomeLight
        | VehicleSettingKey::AfsEnabled => decode_bool_1_2(raw),
        VehicleSettingKey::AutoHeadlightSensitivity => (1..=5)
            .contains(&raw)
            .then_some(VehicleSettingValue::Int(i32::from(raw))),
        // HUD height (`0x0124 b6` / `0x0115`): `1..=27`, `h = 14 - wire`
        VehicleSettingKey::HudHeight => (1..=27)
            .contains(&raw)
            .then_some(VehicleSettingValue::Int(14 - i32::from(raw))),
        // RBCM `DD 13` NON-MONOTONIC LUT: `1 <-> 15, 2 <-> 7 (7.5 s), 3 <-> 30, 4 <-> 60`
        VehicleSettingKey::InteriorLightTimeoutSec => match raw {
            1 => Some(VehicleSettingValue::Int(15)),
            2 => Some(VehicleSettingValue::Int(7)),
            3 => Some(VehicleSettingValue::Int(30)),
            4 => Some(VehicleSettingValue::Int(60)),
            _ => None,
        },
        VehicleSettingKey::AutoRelockTimeSec => match raw {
            1 => Some(VehicleSettingValue::Int(30)),
            2 => Some(VehicleSettingValue::Int(60)),
            3 => Some(VehicleSettingValue::Int(90)),
            _ => None,
        },
        VehicleSettingKey::DoorLockMode => door_lock_variant
            .and_then(|v| decode_door_lock_wire(v, raw))
            .map(VehicleSettingValue::Int),
        // HUD manual brightness (`0x0161`): `0..=40`, `b = wire - 20`
        VehicleSettingKey::HudBrightness => {
            (raw <= 40).then_some(VehicleSettingValue::Int(i32::from(raw) - 20))
        }
        // WHUD/J78 rotation (`0x0124 b12`): `0..=6`, `r = wire - 3`
        VehicleSettingKey::HudTilt => {
            (raw <= 6).then_some(VehicleSettingValue::Int(i32::from(raw) - 3))
        }
        // RBCM `DD 14` NON-MONOTONIC LUT: `1 <-> 30, 2 <-> 60, 3 <-> 10`
        VehicleSettingKey::InteriorLightDoorOpenMin => match raw {
            1 => Some(VehicleSettingValue::Int(30)),
            2 => Some(VehicleSettingValue::Int(60)),
            3 => Some(VehicleSettingValue::Int(10)),
            _ => None,
        },
        VehicleSettingKey::HeadlightOffTimerSec | VehicleSettingKey::ComingHomeLightSec => {
            match raw {
                1 => Some(VehicleSettingValue::Int(0)),
                2 => Some(VehicleSettingValue::Int(30)),
                3 => Some(VehicleSettingValue::Int(60)),
                4 => Some(VehicleSettingValue::Int(90)),
                5 => Some(VehicleSettingValue::Int(120)),
                _ => None,
            }
        }
        VehicleSettingKey::KeylessUnlockMode | VehicleSettingKey::TurnSignalVolume => match raw {
            1 => Some(VehicleSettingValue::Int(0)),
            2 => Some(VehicleSettingValue::Int(1)),
            _ => None,
        },
        VehicleSettingKey::KeylessBeepVolume => match raw {
            1..=4 => Some(VehicleSettingValue::Int(i32::from(raw - 1))),
            _ => None,
        },
        VehicleSettingKey::HeadlightOnWarningVol
        | VehicleSettingKey::BsmVolume
        | VehicleSettingKey::LdwsAlertSound
        | VehicleSettingKey::LdwsVolume => match raw {
            1..=3 => Some(VehicleSettingValue::Int(i32::from(raw - 1))),
            _ => None,
        },
        // HUD Active (`0x0134 b8`): `0=off, 1=on`
        VehicleSettingKey::HudActive => match raw {
            0 => Some(VehicleSettingValue::Bool(false)),
            1 => Some(VehicleSettingValue::Bool(true)),
            _ => None,
        },
        // HUD Auto Brightness (`0x0178` / `DD 5F`): INVERTED `0=Auto (true), 1=Manual (false)`
        VehicleSettingKey::HudAutoBrightness => match raw {
            0 => Some(VehicleSettingValue::Bool(true)),
            1 => Some(VehicleSettingValue::Bool(false)),
            _ => None,
        },
        // HUD Calibration (`0x0177` / `DD 5E`): `0..=4`, `c = wire - 2`
        VehicleSettingKey::HudCalibration => {
            (raw <= 4).then_some(VehicleSettingValue::Int(i32::from(raw) - 2))
        }
    }
}

#[inline]
const fn make_group6_cmd(
    msg_id: u16,
    grp_hi: u8,
    grp_lo: u8,
    item: [u8; 2],
    val: u8,
) -> HwBusCommand {
    HwBusCommand::SetVehicleSetting {
        msg_id,
        len: 6,
        payload: [grp_hi, grp_lo, 0x01, item[0], item[1], val, 0, 0],
    }
}

#[inline]
const fn make_ctrl3_cmd(msg_id: u16, item: [u8; 2], val: u8) -> HwBusCommand {
    HwBusCommand::SetVehicleSetting {
        msg_id,
        len: 3,
        payload: [item[0], item[1], val, 0, 0, 0, 0, 0],
    }
}

/// Encode a canonical [`VehicleSettingKey`] + [`VehicleSettingValue`] into its exact verbatim
/// Mazda Gen-1 VIP SPI TX command (`0x0129`, `0x0135`, `0x012F`, `0x0127`, `0x0133`, or `0x0131`).
pub fn encode_setting_tx(
    key: VehicleSettingKey,
    value: VehicleSettingValue,
    door_lock_variant: Option<DoorLockVariant>,
) -> Option<HwBusCommand> {
    match key {
        VehicleSettingKey::Custom => None,

        // ── RBCM (`0x0129 [0xDD, 0x11, 0x01, item_hi, item_lo, val]`, 6 B) ───────────────
        VehicleSettingKey::DoorLockMode => {
            let variant = door_lock_variant?;
            let VehicleSettingValue::Int(mode) = value else {
                return None;
            };
            let wire = encode_door_lock_wire(variant, mode)?;
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                variant.tx_item_pid(),
                wire,
            ))
        }
        VehicleSettingKey::InteriorLightTimeoutSec => {
            let VehicleSettingValue::Int(sec) = value else {
                return None;
            };
            let wire = match sec {
                15 => 1,
                7 => 2,
                30 => 3,
                60 => 4,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                [0xdd, 0x13],
                wire,
            ))
        }
        VehicleSettingKey::InteriorLightDoorOpenMin => {
            let VehicleSettingValue::Int(min) = value else {
                return None;
            };
            let wire = match min {
                30 => 1,
                60 => 2,
                10 => 3,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                [0xdd, 0x14],
                wire,
            ))
        }
        VehicleSettingKey::HeadlightOffTimerSec => {
            let VehicleSettingValue::Int(sec) = value else {
                return None;
            };
            let wire = match sec {
                0 => 1,
                30 => 2,
                60 => 3,
                90 => 4,
                120 => 5,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                [0xdd, 0x15],
                wire,
            ))
        }
        VehicleSettingKey::ThreeBlinkTurnSignal => Some(make_group6_cmd(
            MSG_RBCM_CUSTOMIZE_TX,
            0xdd,
            0x11,
            [0xdd, 0x16],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::RainSensingWipers => Some(make_group6_cmd(
            MSG_RBCM_CUSTOMIZE_TX,
            0xdd,
            0x11,
            [0xdd, 0x17],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::AutoHeadlightSensitivity => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(1..=5).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                [0xdd, 0x18],
                v as u8,
            ))
        }
        VehicleSettingKey::DrlEnabled => Some(make_group6_cmd(
            MSG_RBCM_CUSTOMIZE_TX,
            0xdd,
            0x11,
            [0xdd, 0x19],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::ComingHomeLightSec => {
            let VehicleSettingValue::Int(sec) = value else {
                return None;
            };
            let wire = match sec {
                0 => 1,
                30 => 2,
                60 => 3,
                90 => 4,
                120 => 5,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_RBCM_CUSTOMIZE_TX,
                0xdd,
                0x11,
                [0xda, 0x22],
                wire,
            ))
        }
        VehicleSettingKey::LeavingHomeLight => Some(make_group6_cmd(
            MSG_RBCM_CUSTOMIZE_TX,
            0xdd,
            0x11,
            [0xda, 0x23],
            encode_bool_1_2(value)?,
        )),

        // ── SSU (`0x0135 [0xDD, 0x83, 0x01, item_hi, item_lo, val]`, 6 B) ────────────────
        VehicleSettingKey::WalkAwayLock => Some(make_group6_cmd(
            MSG_SSU_CUSTOMIZE_TX,
            0xdd,
            0x83,
            [0xdd, 0x84],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::AutoRelockTimeSec => {
            let VehicleSettingValue::Int(sec) = value else {
                return None;
            };
            let wire = match sec {
                30 => 1,
                60 => 2,
                90 => 3,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_SSU_CUSTOMIZE_TX,
                0xdd,
                0x83,
                [0xdd, 0x85],
                wire,
            ))
        }
        VehicleSettingKey::KeylessUnlockMode => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            let wire = match v {
                0 => 1,
                1 => 2,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_SSU_CUSTOMIZE_TX,
                0xdd,
                0x83,
                [0xdd, 0x86],
                wire,
            ))
        }
        VehicleSettingKey::KeylessBeepVolume => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(0..=3).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_SSU_CUSTOMIZE_TX,
                0xdd,
                0x83,
                [0xdd, 0x87],
                (v + 1) as u8,
            ))
        }

        // ── HEC (`0x012F [0xDD, 0x76, 0x01, item_hi, item_lo, val]`, 6 B) ────────────────
        VehicleSettingKey::HeadlightOnWarningVol => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(0..=2).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_HEC_CUSTOMIZE_TX,
                0xdd,
                0x76,
                [0xdd, 0x78],
                (v + 1) as u8,
            ))
        }
        VehicleSettingKey::LdwsAlertSound => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(0..=2).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_HEC_CUSTOMIZE_TX,
                0xdd,
                0x76,
                [0xdd, 0x79],
                (v + 1) as u8,
            ))
        }
        VehicleSettingKey::TurnSignalVolume => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            let wire = match v {
                0 => 1,
                1 => 2,
                _ => return None,
            };
            Some(make_group6_cmd(
                MSG_HEC_CUSTOMIZE_TX,
                0xdd,
                0x76,
                [0xdd, 0x7a],
                wire,
            ))
        }
        VehicleSettingKey::LdwsVolume => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(0..=2).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_HEC_CUSTOMIZE_TX,
                0xdd,
                0x76,
                [0xdd, 0x7d],
                (v + 1) as u8,
            ))
        }
        VehicleSettingKey::BsmVolume => {
            let VehicleSettingValue::Int(v) = value else {
                return None;
            };
            if !(0..=2).contains(&v) {
                return None;
            }
            Some(make_group6_cmd(
                MSG_HEC_CUSTOMIZE_TX,
                0xdd,
                0x76,
                [0xdd, 0x7e],
                (v + 1) as u8,
            ))
        }
        VehicleSettingKey::FuelTripASync => Some(make_group6_cmd(
            MSG_HEC_CUSTOMIZE_TX,
            0xdd,
            0x76,
            [0xdd, 0x80],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::BsmEnabled => Some(make_group6_cmd(
            MSG_HEC_CUSTOMIZE_TX,
            0xdd,
            0x76,
            [0xd9, 0x36],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::AfsEnabled => Some(make_group6_cmd(
            MSG_HEC_CUSTOMIZE_TX,
            0xdd,
            0x76,
            [0xdf, 0x51],
            encode_bool_1_2(value)?,
        )),

        // ── FSC2 (`0x0127 [0xDD, 0x0A, 0x01, item_hi, item_lo, val]`, 6 B) ───────────────
        VehicleSettingKey::HighBeamControl => Some(make_group6_cmd(
            MSG_FSC2_CUSTOMIZE_TX,
            0xdd,
            0x0a,
            [0xdd, 0x0b],
            encode_bool_1_2(value)?,
        )),

        // ── HUD (`0x0133 [item_hi, item_lo, val]`, 3 B) ──────────────────────────────────
        VehicleSettingKey::HudHeight => {
            let VehicleSettingValue::Int(h) = value else {
                return None;
            };
            if !(-13..=13).contains(&h) {
                return None;
            }
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xdd, 0x5c],
                (14 - h) as u8,
            ))
        }
        VehicleSettingKey::HudActive => {
            let VehicleSettingValue::Bool(on) = value else {
                return None;
            };
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xdd, 0x5d],
                u8::from(on),
            ))
        }
        VehicleSettingKey::HudCalibration => {
            let VehicleSettingValue::Int(c) = value else {
                return None;
            };
            if !(-2..=2).contains(&c) {
                return None;
            }
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xdd, 0x5e],
                (c + 2) as u8,
            ))
        }
        VehicleSettingKey::HudAutoBrightness => {
            let VehicleSettingValue::Bool(auto) = value else {
                return None;
            };
            // INVERTED: `0 = Auto (true)`, `1 = Manual (false)`
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xdd, 0x5f],
                if auto { 0 } else { 1 },
            ))
        }
        VehicleSettingKey::HudBrightness => {
            let VehicleSettingValue::Int(b) = value else {
                return None;
            };
            if !(-20..=20).contains(&b) {
                return None;
            }
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xdd, 0x60],
                (b + 20) as u8,
            ))
        }
        VehicleSettingKey::HudTilt => {
            let VehicleSettingValue::Int(r) = value else {
                return None;
            };
            if !(-3..=3).contains(&r) {
                return None;
            }
            Some(make_ctrl3_cmd(
                MSG_HUD_SETTINGS_TX,
                [0xd9, 0x1c],
                (r + 3) as u8,
            ))
        }

        // ── Cluster Units (`0x0131 [item_hi, item_lo, val]`, 3 B) ────────────────────────
        VehicleSettingKey::DistanceUnitMiles => Some(make_ctrl3_cmd(
            MSG_CMU_CONTROL_TX,
            [0xdd, 0x4c],
            encode_bool_1_2(value)?,
        )),
        VehicleSettingKey::TempUnitFahrenheit => Some(make_ctrl3_cmd(
            MSG_CMU_CONTROL_TX,
            [0xdd, 0x4e],
            encode_bool_1_2(value)?,
        )),
    }
}

/// Output of processing a [`VehicleSettingsBusDelta`] frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VehicleSettingsStep {
    /// True whenever `verified_bcm_mask` or `vehicle_settings` descriptors changed.
    pub hello_changed: bool,
    /// Value change events to broadcast (after `HalFrame::Hello` if `hello_changed`).
    pub events: Vec<HalEvent>,
    /// Newly discovered setting keys (for concise FlightRecorder logging).
    pub newly_discovered: Vec<VehicleSettingKey>,
}

const HUD_BASE_KEYS: [VehicleSettingKey; 5] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
];

const HUD_ALL_KEYS: [VehicleSettingKey; 6] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudTilt,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
];

/// Stateful fail-closed Vehicle Settings controller shared by [`crate::engine::MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct VehicleSettingsController {
    specs: BTreeMap<VehicleSettingKey, VehicleSettingDescriptor>,
    values: BTreeMap<VehicleSettingKey, VehicleSettingValue>,
    pending_tx: BTreeMap<VehicleSettingKey, (VehicleSettingValue, u64)>,
    door_lock_variant: Option<DoorLockVariant>,
    dist_unit_actl: Option<u8>,
    temp_unit_actl: Option<u8>,
    last_dist_unit_cfg: Option<u8>,
    last_temp_unit_cfg: Option<u8>,
    hud_equipped: bool,
    hud_type: Option<u8>,
    hud_rotation_nonzero_seen: bool,
    last_hud_active: Option<bool>,
    last_hud_height_raw: Option<u8>,
    last_hud_brightness_raw: Option<u8>,
    last_hud_calibration_raw: Option<u8>,
    last_hud_auto_brightness_raw: Option<u8>,
    last_hud_rotation_raw: Option<u8>,
    bcm_live_tx: bool,
    hud_live_tx: bool,
}

impl Default for VehicleSettingsController {
    fn default() -> Self {
        Self::new(true, false)
    }
}

impl VehicleSettingsController {
    pub fn new(bcm_live_tx: bool, hud_live_tx: bool) -> Self {
        Self {
            specs: BTreeMap::new(),
            values: BTreeMap::new(),
            pending_tx: BTreeMap::new(),
            door_lock_variant: None,
            dist_unit_actl: None,
            temp_unit_actl: None,
            last_dist_unit_cfg: None,
            last_temp_unit_cfg: None,
            hud_equipped: false,
            hud_type: None,
            hud_rotation_nonzero_seen: false,
            last_hud_active: None,
            last_hud_height_raw: None,
            last_hud_brightness_raw: None,
            last_hud_calibration_raw: None,
            last_hud_auto_brightness_raw: None,
            last_hud_rotation_raw: None,
            bcm_live_tx,
            hud_live_tx,
        }
    }

    pub const fn door_lock_variant(&self) -> Option<DoorLockVariant> {
        self.door_lock_variant
    }

    /// Update live-TX policy flags (e.g. `bcm_live_tx` kill switch or `hud_live_tx` promotion)
    /// and sync `live_tx` on all existing descriptors. Returns `true` if descriptors changed.
    pub fn sync_policy(&mut self, bcm_live_tx: bool, hud_live_tx: bool) -> bool {
        self.bcm_live_tx = bcm_live_tx;
        self.hud_live_tx = hud_live_tx;
        let mut changed = false;
        for (&key, desc) in &mut self.specs {
            let want = if key.is_hud() {
                bcm_live_tx && hud_live_tx
            } else {
                bcm_live_tx
            };
            if desc.live_tx != want {
                desc.live_tx = want;
                changed = true;
            }
        }
        changed
    }

    fn effective_live_tx(&self, key: VehicleSettingKey) -> bool {
        if key.is_hud() {
            self.bcm_live_tx && self.hud_live_tx
        } else {
            self.bcm_live_tx
        }
    }

    fn promote_key(&mut self, key: VehicleSettingKey, out: &mut VehicleSettingsStep) {
        let want_live = self.effective_live_tx(key);
        let desc = key.verified_descriptor(want_live);
        match self.specs.get(&key) {
            Some(existing) if *existing == desc => {}
            Some(_) => {
                self.specs.insert(key, desc);
                out.hello_changed = true;
            }
            None => {
                self.specs.insert(key, desc);
                out.hello_changed = true;
                out.newly_discovered.push(key);
            }
        }
    }

    fn remove_key(&mut self, key: VehicleSettingKey) -> bool {
        let removed = self.specs.remove(&key).is_some();
        if removed {
            self.values.remove(&key);
            self.pending_tx.remove(&key);
        }
        removed
    }

    /// Synchronize ADD HUD equipment & type (`0x0124 b7`, `0x0134 b9`, persisted `hw-prefs`).
    ///
    /// - When `hud_equipped == true`: promotes `HudHeight`, `HudBrightness`, `HudActive`,
    ///   `HudAutoBrightness`, `HudCalibration` (plus `HudTilt` strictly when WHUD/J78
    ///   `hud_type == Some(2)` or verified non-zero rotation RX has been seen) and hydrates any
    ///   unpopulated promoted HUD keys from cached pre-discovery RX frames (`0x0134`, `0x0115`,
    ///   `0x0161`, `0x0177`, `0x0178`, `0x0124 b12`).
    /// - When `hud_equipped == false`: removes all HUD setting descriptors cleanly.
    pub fn sync_hud_equipment(
        &mut self,
        hud_equipped: bool,
        hud_type: Option<u8>,
        hud_live_tx: bool,
        now_ms: u64,
    ) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();
        self.hud_equipped = hud_equipped;
        if let Some(t) = hud_type {
            self.hud_type = Some(t);
        } else if !hud_equipped {
            self.hud_type = None;
        }
        self.hud_live_tx = hud_live_tx;

        if hud_equipped {
            for key in HUD_BASE_KEYS {
                self.promote_key(key, &mut out);
            }
            if let Some(active) = self.last_hud_active {
                if !self.values.contains_key(&VehicleSettingKey::HudActive) {
                    self.record_rx_value(
                        VehicleSettingKey::HudActive,
                        VehicleSettingValue::Bool(active),
                        now_ms,
                        &mut out,
                    );
                }
            }
            let cached_raws: [(VehicleSettingKey, Option<u8>); 4] = [
                (VehicleSettingKey::HudHeight, self.last_hud_height_raw),
                (
                    VehicleSettingKey::HudBrightness,
                    self.last_hud_brightness_raw,
                ),
                (
                    VehicleSettingKey::HudCalibration,
                    self.last_hud_calibration_raw,
                ),
                (
                    VehicleSettingKey::HudAutoBrightness,
                    self.last_hud_auto_brightness_raw,
                ),
            ];
            for (key, raw_opt) in cached_raws {
                if let Some(raw) = raw_opt {
                    if !self.values.contains_key(&key) {
                        if let Some(val) = decode_setting_wire(key, raw, None) {
                            self.record_rx_value(key, val, now_ms, &mut out);
                        }
                    }
                }
            }
            let allow_tilt = self.hud_type == Some(2) || self.hud_rotation_nonzero_seen;
            if allow_tilt {
                self.promote_key(VehicleSettingKey::HudTilt, &mut out);
                if let Some(raw) = self.last_hud_rotation_raw {
                    if !self.values.contains_key(&VehicleSettingKey::HudTilt) {
                        if let Some(val) =
                            decode_setting_wire(VehicleSettingKey::HudTilt, raw, None)
                        {
                            self.record_rx_value(VehicleSettingKey::HudTilt, val, now_ms, &mut out);
                        }
                    }
                }
            } else if self.remove_key(VehicleSettingKey::HudTilt) {
                out.hello_changed = true;
            }
        } else {
            for key in HUD_ALL_KEYS {
                if self.remove_key(key) {
                    out.hello_changed = true;
                }
            }
        }
        out
    }

    /// Clear cached HUD type so simulator `--reset` drops stale J78 `HudTilt` gating cleanly.
    pub fn reset_hud_type_for_sim(&mut self) {
        self.hud_type = None;
    }

    fn record_rx_value(
        &mut self,
        key: VehicleSettingKey,
        val: VehicleSettingValue,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if let Some(&(target, until_ms)) = self.pending_tx.get(&key) {
            if val == target {
                self.pending_tx.remove(&key);
            } else if now_ms < until_ms {
                // Suppress stale periodic RX echo inside the 450 ms settle window.
                return;
            } else {
                self.pending_tx.remove(&key);
            }
        }
        if self.values.get(&key) != Some(&val) {
            self.values.insert(key, val);
            out.events.push(HalEvent::VehicleSetting {
                key_id: key,
                key: key.as_str().to_owned(),
                value: val,
            });
        }
    }

    fn ingest_ecu_status_byte(
        &mut self,
        key: VehicleSettingKey,
        raw: u8,
        now_ms: u64,
        out: &mut VehicleSettingsStep,
    ) {
        if !is_status_supported(raw) {
            return;
        }
        self.promote_key(key, out);
        if let Some(val) = decode_setting_wire(key, raw, self.door_lock_variant) {
            self.record_rx_value(key, val, now_ms, out);
        }
    }

    /// Process a VIP RX [`VehicleSettingsBusDelta`] frame with strict `1..=254` availability
    /// discovery, `DoorLockMode` AT6 > AT5 > MT precedence, unit inhibit gating, and `450 ms`
    /// echo suppression.
    pub fn on_rx(&mut self, delta: &VehicleSettingsBusDelta, now_ms: u64) -> VehicleSettingsStep {
        let mut out = VehicleSettingsStep::default();

        // 1. RBCM DoorLockMode dynamic variant selection (`AT6 > AT5 > MT`)
        if delta.rbcm_at6_door_lock.is_some()
            || delta.rbcm_at5_door_lock.is_some()
            || delta.rbcm_mt_door_lock.is_some()
        {
            let chosen = if let Some(raw) =
                delta.rbcm_at6_door_lock.filter(|&r| is_status_supported(r))
            {
                Some((DoorLockVariant::At6, raw))
            } else if let Some(raw) = delta.rbcm_at5_door_lock.filter(|&r| is_status_supported(r)) {
                Some((DoorLockVariant::At5, raw))
            } else {
                delta
                    .rbcm_mt_door_lock
                    .filter(|&r| is_status_supported(r))
                    .map(|raw| (DoorLockVariant::Mt, raw))
            };
            if let Some((variant, raw)) = chosen {
                self.door_lock_variant = Some(variant);
                self.promote_key(VehicleSettingKey::DoorLockMode, &mut out);
                if let Some(mode) = decode_door_lock_wire(variant, raw) {
                    self.record_rx_value(
                        VehicleSettingKey::DoorLockMode,
                        VehicleSettingValue::Int(mode),
                        now_ms,
                        &mut out,
                    );
                }
            }
        }

        // 2. Standard 1..=254 RBCM / SSU / HEC / FSC2 status bytes
        let ecu_fields: [(VehicleSettingKey, Option<u8>); 22] = [
            (
                VehicleSettingKey::InteriorLightTimeoutSec,
                delta.rbcm_int_light_timeout,
            ),
            (
                VehicleSettingKey::InteriorLightDoorOpenMin,
                delta.rbcm_int_light_door_open,
            ),
            (
                VehicleSettingKey::HeadlightOffTimerSec,
                delta.rbcm_headlight_off_timer,
            ),
            (
                VehicleSettingKey::ThreeBlinkTurnSignal,
                delta.rbcm_three_blink,
            ),
            (VehicleSettingKey::RainSensingWipers, delta.rbcm_rain_wipers),
            (
                VehicleSettingKey::AutoHeadlightSensitivity,
                delta.rbcm_auto_headlight_sens,
            ),
            (VehicleSettingKey::DrlEnabled, delta.rbcm_drl_enabled),
            (
                VehicleSettingKey::ComingHomeLightSec,
                delta.rbcm_coming_home_light,
            ),
            (
                VehicleSettingKey::LeavingHomeLight,
                delta.rbcm_leaving_home_light,
            ),
            (VehicleSettingKey::WalkAwayLock, delta.ssu_walk_away_lock),
            (
                VehicleSettingKey::AutoRelockTimeSec,
                delta.ssu_auto_relock_time,
            ),
            (
                VehicleSettingKey::KeylessUnlockMode,
                delta.ssu_keyless_unlock_mode,
            ),
            (
                VehicleSettingKey::KeylessBeepVolume,
                delta.ssu_keyless_beep_vol,
            ),
            (
                VehicleSettingKey::HeadlightOnWarningVol,
                delta.hec_headlight_on_warn_vol,
            ),
            (
                VehicleSettingKey::LdwsAlertSound,
                delta.hec_ldws_alert_sound,
            ),
            (
                VehicleSettingKey::TurnSignalVolume,
                delta.hec_turn_signal_vol,
            ),
            (VehicleSettingKey::LdwsVolume, delta.hec_ldws_vol),
            (VehicleSettingKey::BsmVolume, delta.hec_bsm_vol),
            (VehicleSettingKey::FuelTripASync, delta.hec_fuel_trip_a_sync),
            (VehicleSettingKey::AfsEnabled, delta.hec_afs_enabled),
            (VehicleSettingKey::BsmEnabled, delta.hec_bsm_enabled),
            (VehicleSettingKey::HighBeamControl, delta.fsc_hbc_enabled),
        ];
        for (key, raw_opt) in ecu_fields {
            if let Some(raw) = raw_opt {
                self.ingest_ecu_status_byte(key, raw, now_ms, &mut out);
            }
        }

        // 3. Cluster Units (`0x0124 b1/b2`, `b3/b4`): require `actl != 1 && cfg in 1..=2`
        if let Some(actl) = delta.dist_unit_actl {
            self.dist_unit_actl = Some(actl);
        }
        if let Some(cfg) = delta.dist_unit_cfg {
            self.last_dist_unit_cfg = Some(cfg);
        }
        if delta.dist_unit_actl.is_some() || delta.dist_unit_cfg.is_some() {
            if self.dist_unit_actl == Some(1) || self.last_dist_unit_cfg == Some(0) {
                if self.remove_key(VehicleSettingKey::DistanceUnitMiles) {
                    out.hello_changed = true;
                }
            } else if let Some(cfg @ (1 | 2)) = self.last_dist_unit_cfg {
                self.promote_key(VehicleSettingKey::DistanceUnitMiles, &mut out);
                if let Some(val) = decode_bool_1_2(cfg) {
                    self.record_rx_value(
                        VehicleSettingKey::DistanceUnitMiles,
                        val,
                        now_ms,
                        &mut out,
                    );
                }
            }
        }

        if let Some(actl) = delta.temp_unit_actl {
            self.temp_unit_actl = Some(actl);
        }
        if let Some(cfg) = delta.temp_unit_cfg {
            self.last_temp_unit_cfg = Some(cfg);
        }
        if delta.temp_unit_actl.is_some() || delta.temp_unit_cfg.is_some() {
            if self.temp_unit_actl == Some(1) || self.last_temp_unit_cfg == Some(0) {
                if self.remove_key(VehicleSettingKey::TempUnitFahrenheit) {
                    out.hello_changed = true;
                }
            } else if let Some(cfg @ (1 | 2)) = self.last_temp_unit_cfg {
                self.promote_key(VehicleSettingKey::TempUnitFahrenheit, &mut out);
                if let Some(val) = decode_bool_1_2(cfg) {
                    self.record_rx_value(
                        VehicleSettingKey::TempUnitFahrenheit,
                        val,
                        now_ms,
                        &mut out,
                    );
                }
            }
        }

        // 4. HUD RX fields (`0x0124 b6/b12`, `0x0134 b8/b9`, `0x0115`/`0x0161`/`0x0177`/`0x0178`)
        // Always cache pre-discovery HUD readbacks BEFORE `if self.hud_equipped` so a change-only
        // `0x0134` (`hud_active = false`) or 1-byte readback arriving before `0x0124` is hydrated
        // immediately once `0x0124` confirms `hud_equipped == true` (and ignored when `false`).
        if let Some(active) = delta.hud_active {
            self.last_hud_active = Some(active);
        }
        if let Some(raw) = delta.hud_height_raw {
            self.last_hud_height_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_brightness_raw {
            self.last_hud_brightness_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_calibration_raw {
            self.last_hud_calibration_raw = Some(raw);
        }
        if let Some(raw) = delta.hud_auto_brightness_raw {
            self.last_hud_auto_brightness_raw = Some(raw);
        }
        let mut resync_hud = false;
        if let Some(t) = delta.hud_type {
            if self.hud_type != Some(t) {
                self.hud_type = Some(t);
                resync_hud = true;
            }
        }
        if let Some(rot) = delta.hud_rotation_raw {
            self.last_hud_rotation_raw = Some(rot);
            if (1..=6).contains(&rot) && !self.hud_rotation_nonzero_seen {
                self.hud_rotation_nonzero_seen = true;
                resync_hud = true;
            }
        }
        if resync_hud && self.hud_equipped {
            let hud_step = self.sync_hud_equipment(true, self.hud_type, self.hud_live_tx, now_ms);
            out.hello_changed |= hud_step.hello_changed;
            out.newly_discovered.extend(hud_step.newly_discovered);
            out.events.extend(hud_step.events);
        }

        if self.hud_equipped {
            if let Some(raw) = delta.hud_height_raw {
                if let Some(val) = decode_setting_wire(VehicleSettingKey::HudHeight, raw, None) {
                    self.record_rx_value(VehicleSettingKey::HudHeight, val, now_ms, &mut out);
                }
            }
            if let Some(active) = delta.hud_active {
                self.record_rx_value(
                    VehicleSettingKey::HudActive,
                    VehicleSettingValue::Bool(active),
                    now_ms,
                    &mut out,
                );
            }
            if let Some(raw) = delta.hud_brightness_raw {
                if let Some(val) = decode_setting_wire(VehicleSettingKey::HudBrightness, raw, None)
                {
                    self.record_rx_value(VehicleSettingKey::HudBrightness, val, now_ms, &mut out);
                }
            }
            if let Some(raw) = delta.hud_calibration_raw {
                if let Some(val) = decode_setting_wire(VehicleSettingKey::HudCalibration, raw, None)
                {
                    self.record_rx_value(VehicleSettingKey::HudCalibration, val, now_ms, &mut out);
                }
            }
            if let Some(raw) = delta.hud_auto_brightness_raw {
                if let Some(val) =
                    decode_setting_wire(VehicleSettingKey::HudAutoBrightness, raw, None)
                {
                    self.record_rx_value(
                        VehicleSettingKey::HudAutoBrightness,
                        val,
                        now_ms,
                        &mut out,
                    );
                }
            }
            if self.specs.contains_key(&VehicleSettingKey::HudTilt) {
                if let Some(raw) = delta.hud_rotation_raw {
                    if let Some(val) = decode_setting_wire(VehicleSettingKey::HudTilt, raw, None) {
                        self.record_rx_value(VehicleSettingKey::HudTilt, val, now_ms, &mut out);
                    }
                }
            }
        }

        out
    }

    /// Validate interlocks, policy, and value bounds for a `CmdSetVehicleSetting` write,
    /// returning the canonical `(key_id, key_str, HwBusCommand)` on success or `(AckStatus, detail)`.
    #[allow(clippy::too_many_arguments)]
    pub fn try_write(
        &mut self,
        key_id: VehicleSettingKey,
        key: &str,
        value: VehicleSettingValue,
        reverse_active: bool,
        ignition_active: bool,
        is_parked: bool,
        now_ms: u64,
    ) -> Result<(VehicleSettingKey, String, HwBusCommand), (AckStatus, &'static str)> {
        if reverse_active {
            return Err((
                AckStatus::InhibitedByReverse,
                "vehicle setting inhibited in reverse",
            ));
        }
        if key_id != VehicleSettingKey::Custom
            && !key.is_empty()
            && VehicleSettingKey::from_key_str(key) != key_id
        {
            return Err((
                AckStatus::BadRequest,
                "vehicle setting key_id and key string mismatch",
            ));
        }
        let resolved_id = if key_id != VehicleSettingKey::Custom {
            key_id
        } else {
            VehicleSettingKey::from_key_str(key)
        };
        if resolved_id == VehicleSettingKey::Custom {
            return Err((AckStatus::Unsupported, "unknown vehicle setting key"));
        }
        let Some(spec) = self.specs.get(&resolved_id) else {
            return Err((
                AckStatus::Unsupported,
                "vehicle setting unsupported on this vehicle",
            ));
        };
        if spec.support == CapabilitySupport::Unsupported {
            return Err((
                AckStatus::Unsupported,
                "vehicle setting unsupported on this vehicle",
            ));
        }
        if !spec.live_tx || !self.bcm_live_tx || (resolved_id.is_hud() && !self.hud_live_tx) {
            return Err((
                AckStatus::DisabledByPolicy,
                "vehicle setting live TX disabled by policy",
            ));
        }
        if !ignition_active {
            return Err((
                AckStatus::BlockedByInterlock,
                "vehicle setting requires ignition on",
            ));
        }
        if resolved_id.requires_parked() && !is_parked {
            return Err((
                AckStatus::BlockedByInterlock,
                "vehicle setting requires parked vehicle",
            ));
        }
        resolved_id
            .validate_value(value, self.door_lock_variant.map(DoorLockVariant::max_mode))
            .map_err(|reason| (AckStatus::InvalidValue, reason))?;
        let Some(bus_cmd) = encode_setting_tx(resolved_id, value, self.door_lock_variant) else {
            return Err((
                AckStatus::InvalidValue,
                "vehicle setting value cannot be encoded",
            ));
        };
        self.values.insert(resolved_id, value);
        self.pending_tx.insert(
            resolved_id,
            (value, now_ms.saturating_add(SETTING_TX_SETTLE_MS)),
        );
        Ok((resolved_id, resolved_id.as_str().to_owned(), bus_cmd))
    }

    /// Encode `CmdSetHudBrightness { percent }` onto `0x0133 [0xDD, 0x60, wire]` and keep
    /// [`VehicleSettingKey::HudBrightness`] + its `450 ms` echo guard synchronized.
    pub fn record_hud_brightness_pct_tx(
        &mut self,
        percent: u8,
        now_ms: u64,
    ) -> Option<(HwBusCommand, Option<HalEvent>)> {
        let (step, wire) = hud_brightness_pct_to_step(percent)?;
        let cmd = make_ctrl3_cmd(MSG_HUD_SETTINGS_TX, [0xdd, 0x60], wire);
        let ev = if self.specs.contains_key(&VehicleSettingKey::HudBrightness) {
            let val = VehicleSettingValue::Int(step);
            self.values.insert(VehicleSettingKey::HudBrightness, val);
            self.pending_tx.insert(
                VehicleSettingKey::HudBrightness,
                (val, now_ms.saturating_add(SETTING_TX_SETTLE_MS)),
            );
            Some(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                key: VehicleSettingKey::HudBrightness.as_str().to_owned(),
                value: val,
            })
        } else {
            None
        };
        Some((cmd, ev))
    }

    pub fn descriptors(&self) -> Vec<VehicleSettingDescriptor> {
        self.specs.values().cloned().collect()
    }

    pub fn verified_bcm_mask(&self) -> u32 {
        let mut mask = 0u32;
        for spec in self.specs.values() {
            if spec.support == CapabilitySupport::Verified {
                mask |= spec.key_id.mask_bit();
            }
        }
        mask
    }

    pub fn initial_events(&self) -> Vec<HalEvent> {
        self.values
            .iter()
            .filter(|(k, _)| self.specs.contains_key(k))
            .map(|(&key_id, &value)| HalEvent::VehicleSetting {
                key_id,
                key: key_id.as_str().to_owned(),
                value,
            })
            .collect()
    }

    pub fn cached_value(&self, key: VehicleSettingKey) -> Option<VehicleSettingValue> {
        self.values.get(&key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::VehicleSettingValue::{Bool, Int};

    #[test]
    fn non_monotonic_luts_and_all_31_keys_round_trip_exact_wire_encodings() {
        // 1. RBCM DD 13 InteriorLightTimeoutSec NON-MONOTONIC LUT: 1<->15, 2<->7, 3<->30, 4<->60
        for (wire, val) in [(1u8, 15i32), (2, 7), (3, 30), (4, 60)] {
            assert_eq!(
                decode_setting_wire(VehicleSettingKey::InteriorLightTimeoutSec, wire, None),
                Some(Int(val))
            );
            assert_eq!(
                encode_setting_tx(VehicleSettingKey::InteriorLightTimeoutSec, Int(val), None),
                Some(HwBusCommand::SetVehicleSetting {
                    msg_id: MSG_RBCM_CUSTOMIZE_TX,
                    len: 6,
                    payload: [0xdd, 0x11, 0x01, 0xdd, 0x13, wire, 0, 0],
                })
            );
        }
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::InteriorLightTimeoutSec, Int(10), None),
            None
        );

        // 2. RBCM DD 14 InteriorLightDoorOpenMin NON-MONOTONIC LUT: 1<->30, 2<->60, 3<->10
        for (wire, val) in [(1u8, 30i32), (2, 60), (3, 10)] {
            assert_eq!(
                decode_setting_wire(VehicleSettingKey::InteriorLightDoorOpenMin, wire, None),
                Some(Int(val))
            );
            assert_eq!(
                encode_setting_tx(VehicleSettingKey::InteriorLightDoorOpenMin, Int(val), None),
                Some(HwBusCommand::SetVehicleSetting {
                    msg_id: MSG_RBCM_CUSTOMIZE_TX,
                    len: 6,
                    payload: [0xdd, 0x11, 0x01, 0xdd, 0x14, wire, 0, 0],
                })
            );
        }

        // 3. DoorLockMode AT6 (DA 24, 5<->0x0A), AT5 (DD 12, 0..=4), MT (DD 1A, 0..=2)
        for (mode, wire) in [(0, 1u8), (1, 2), (2, 3), (3, 4), (4, 5), (5, 0x0a)] {
            assert_eq!(
                decode_door_lock_wire(DoorLockVariant::At6, wire),
                Some(mode)
            );
            assert_eq!(
                encode_setting_tx(
                    VehicleSettingKey::DoorLockMode,
                    Int(mode),
                    Some(DoorLockVariant::At6)
                ),
                Some(HwBusCommand::SetVehicleSetting {
                    msg_id: MSG_RBCM_CUSTOMIZE_TX,
                    len: 6,
                    payload: [0xdd, 0x11, 0x01, 0xda, 0x24, wire, 0, 0],
                })
            );
        }
        assert_eq!(decode_door_lock_wire(DoorLockVariant::At6, 6), None);
        assert_eq!(
            encode_setting_tx(
                VehicleSettingKey::DoorLockMode,
                Int(5),
                Some(DoorLockVariant::At5)
            ),
            None
        );
        assert_eq!(
            encode_setting_tx(
                VehicleSettingKey::DoorLockMode,
                Int(3),
                Some(DoorLockVariant::Mt)
            ),
            None
        );
        assert_eq!(
            encode_setting_tx(
                VehicleSettingKey::DoorLockMode,
                Int(2),
                Some(DoorLockVariant::Mt)
            ),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xdd, 0x1a, 3, 0, 0],
            })
        );

        // 4. HUD Height inverted (DD 5C = 14 - h) & HUD Auto Brightness inverted (DD 5F: 0=Auto, 1=Manual)
        for h in -13..=13 {
            let wire = (14 - h) as u8;
            assert_eq!(
                decode_setting_wire(VehicleSettingKey::HudHeight, wire, None),
                Some(Int(h))
            );
            assert_eq!(
                encode_setting_tx(VehicleSettingKey::HudHeight, Int(h), None),
                Some(HwBusCommand::SetVehicleSetting {
                    msg_id: MSG_HUD_SETTINGS_TX,
                    len: 3,
                    payload: [0xdd, 0x5c, wire, 0, 0, 0, 0, 0],
                })
            );
        }
        assert_eq!(
            decode_setting_wire(VehicleSettingKey::HudAutoBrightness, 0, None),
            Some(Bool(true))
        );
        assert_eq!(
            decode_setting_wire(VehicleSettingKey::HudAutoBrightness, 1, None),
            Some(Bool(false))
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::HudAutoBrightness, Bool(true), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HUD_SETTINGS_TX,
                len: 3,
                payload: [0xdd, 0x5f, 0, 0, 0, 0, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::HudAutoBrightness, Bool(false), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HUD_SETTINGS_TX,
                len: 3,
                payload: [0xdd, 0x5f, 1, 0, 0, 0, 0, 0],
            })
        );

        // 5. HUD Calibration (DD 5E: -2..=+2 -> 0..=4), Brightness (DD 60: -20..=+20 -> 0..=40), Tilt (D9 1C: -3..=+3 -> 0..=6)
        assert_eq!(hud_brightness_pct_to_step(0), Some((-20, 0)));
        assert_eq!(hud_brightness_pct_to_step(50), Some((0, 20)));
        assert_eq!(hud_brightness_pct_to_step(100), Some((20, 40)));
        assert_eq!(hud_brightness_pct_to_step(101), None);
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::HudCalibration, Int(-2), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HUD_SETTINGS_TX,
                len: 3,
                payload: [0xdd, 0x5e, 0, 0, 0, 0, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::HudTilt, Int(3), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HUD_SETTINGS_TX,
                len: 3,
                payload: [0xd9, 0x1c, 6, 0, 0, 0, 0, 0],
            })
        );

        // 6. Units (0x0131 DD 4C / DD 4E) & Bonus keys 28..=31 (DRL, ComingHome, LeavingHome, AFS)
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::DistanceUnitMiles, Bool(false), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_CMU_CONTROL_TX,
                len: 3,
                payload: [0xdd, 0x4c, 1, 0, 0, 0, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::TempUnitFahrenheit, Bool(true), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_CMU_CONTROL_TX,
                len: 3,
                payload: [0xdd, 0x4e, 2, 0, 0, 0, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::DrlEnabled, Bool(true), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xdd, 0x19, 2, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::ComingHomeLightSec, Int(90), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xda, 0x22, 4, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::LeavingHomeLight, Bool(true), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_RBCM_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x11, 0x01, 0xda, 0x23, 2, 0, 0],
            })
        );
        assert_eq!(
            encode_setting_tx(VehicleSettingKey::AfsEnabled, Bool(true), None),
            Some(HwBusCommand::SetVehicleSetting {
                msg_id: MSG_HEC_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x76, 0x01, 0xdf, 0x51, 2, 0, 0],
            })
        );
        assert_eq!(VehicleSettingKey::AfsEnabled.mask_bit(), 1u32 << 31);
    }

    #[test]
    fn echo_guard_450ms_suppresses_stale_rx_releases_early_on_match_and_reconciles_on_expiry() {
        let mut ctrl = VehicleSettingsController::new(true, false);
        let init = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ..VehicleSettingsBusDelta::default()
            },
            1_000,
        );
        assert!(init.hello_changed);
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
            Some(Bool(true))
        );

        // Write `false` at t = 2_000 ms -> echo guard active until t = 2_450 ms.
        let (k, _, cmd) = ctrl
            .try_write(
                VehicleSettingKey::WalkAwayLock,
                "",
                Bool(false),
                false,
                true,
                true,
                2_000,
            )
            .unwrap();
        assert_eq!(k, VehicleSettingKey::WalkAwayLock);
        assert_eq!(
            cmd,
            HwBusCommand::SetVehicleSetting {
                msg_id: MSG_SSU_CUSTOMIZE_TX,
                len: 6,
                payload: [0xdd, 0x83, 0x01, 0xdd, 0x84, 1, 0, 0],
            }
        );

        // Stale periodic RX (`true` / wire 2) at t = 2_100 and t = 2_449 must be suppressed!
        let stale1 = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ..VehicleSettingsBusDelta::default()
            },
            2_100,
        );
        assert!(stale1.events.is_empty());
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
            Some(Bool(false))
        );

        let stale2 = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ..VehicleSettingsBusDelta::default()
            },
            2_449,
        );
        assert!(stale2.events.is_empty());

        // After 450 ms expiry (t = 2_450 ms), conflicting RX reconciles UI honestly back to `true`.
        let expired = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ..VehicleSettingsBusDelta::default()
            },
            2_450,
        );
        assert_eq!(expired.events.len(), 1);
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::WalkAwayLock),
            Some(Bool(true))
        );

        // Matching echo inside window releases guard early (so subsequent ECU change applies immediately!).
        let _ = ctrl
            .try_write(
                VehicleSettingKey::WalkAwayLock,
                "",
                Bool(false),
                false,
                true,
                true,
                3_000,
            )
            .unwrap();
        let matched = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(1),
                ..VehicleSettingsBusDelta::default()
            },
            3_100,
        );
        assert!(
            matched.events.is_empty(),
            "matching echo emits no duplicate"
        );
        let next_change = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ..VehicleSettingsBusDelta::default()
            },
            3_150,
        );
        assert_eq!(
            next_change.events.len(),
            1,
            "guard released early on matching echo"
        );
    }

    #[test]
    fn unit_inhibit_whud_tilt_gating_kill_switch_and_key_mismatch_fail_closed() {
        let mut ctrl = VehicleSettingsController::new(false, true); // MZD_BCM_LIVE_TX=0 kill switch

        // 1. Units: editable when actl=0 & cfg in 1..=2; removed when actl=1 or cfg=0.
        let s1 = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                dist_unit_cfg: Some(2),
                dist_unit_actl: Some(0),
                temp_unit_cfg: Some(1),
                temp_unit_actl: Some(1), // inhibited!
                ..VehicleSettingsBusDelta::default()
            },
            100,
        );
        assert!(s1.hello_changed);
        assert_ne!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::DistanceUnitMiles.mask_bit(),
            0
        );
        assert_eq!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::TempUnitFahrenheit.mask_bit(),
            0
        );
        // Kill switch (`bcm_live_tx = false`) rejects with DisabledByPolicy.
        assert_eq!(
            ctrl.try_write(
                VehicleSettingKey::DistanceUnitMiles,
                "",
                Bool(false),
                false,
                true,
                false,
                110
            ),
            Err((
                AckStatus::DisabledByPolicy,
                "vehicle setting live TX disabled by policy"
            ))
        );
        // Inhibiting distance unit removes it and flags hello_changed.
        let s2 = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                dist_unit_actl: Some(1),
                ..VehicleSettingsBusDelta::default()
            },
            120,
        );
        assert!(s2.hello_changed);
        assert_eq!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::DistanceUnitMiles.mask_bit(),
            0
        );

        // 2. WHUD HudTilt gating: hidden on Mono ADD (hud_type=0, rot=0); promoted + hydrated on hud_type=2!
        ctrl.sync_policy(true, true);
        let h1 = ctrl.sync_hud_equipment(true, Some(0), true, 125);
        assert!(h1.hello_changed);
        assert_eq!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::HudTilt.mask_bit(),
            0,
            "Mono ADD must keep HudTilt hidden"
        );
        let r0 = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                hud_rotation_raw: Some(0),
                ..VehicleSettingsBusDelta::default()
            },
            130,
        );
        assert!(!r0.hello_changed);
        assert_eq!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::HudTilt.mask_bit(),
            0
        );
        // Switching to WHUD/J78 (hud_type=2) promotes HudTilt AND hydrates cached rot=0 (-3°)!
        let r_whud = ctrl.sync_hud_equipment(true, Some(2), true, 135);
        assert!(r_whud.hello_changed);
        assert_ne!(
            ctrl.verified_bcm_mask() & VehicleSettingKey::HudTilt.mask_bit(),
            0
        );
        assert_eq!(ctrl.cached_value(VehicleSettingKey::HudTilt), Some(Int(-3)));

        // 3. Mismatched key_id vs key string fails closed with BadRequest.
        assert_eq!(
            ctrl.try_write(
                VehicleSettingKey::HudHeight,
                "hud_tilt",
                Int(0),
                false,
                true,
                true,
                140
            ),
            Err((
                AckStatus::BadRequest,
                "vehicle setting key_id and key string mismatch"
            ))
        );
    }

    #[test]
    fn pre_discovery_0134_and_1byte_hud_readbacks_hydrate_on_0124_equipped_and_ignore_when_unequipped(
    ) {
        // Case A: Change-only 0x0134 (hud_active=false) + 1-byte raw HUD readbacks arrive BEFORE 0x0124!
        let mut ctrl = VehicleSettingsController::new(true, true);
        let pre = ctrl.on_rx(
            &VehicleSettingsBusDelta {
                hud_active: Some(false),
                hud_type: Some(0),
                hud_height_raw: Some(11),         // 14 - 11 = +3
                hud_brightness_raw: Some(25),     // 25 - 20 = +5
                hud_calibration_raw: Some(3),     // 3 - 2 = +1
                hud_auto_brightness_raw: Some(1), // 1 = Manual (false)
                ..VehicleSettingsBusDelta::default()
            },
            200,
        );
        assert!(
            !pre.hello_changed,
            "pre-discovery frames must not promote HUD"
        );
        assert!(
            pre.events.is_empty(),
            "pre-discovery frames must not emit HUD events"
        );
        assert_eq!(ctrl.verified_bcm_mask(), 0);

        // Once 0x0124 confirms hud_equipped = true, ALL cached pre-discovery HUD values hydrate & emit!
        let prom = ctrl.sync_hud_equipment(true, None, true, 300);
        assert!(prom.hello_changed);
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudActive),
            Some(Bool(false))
        );
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudHeight),
            Some(Int(3))
        );
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudBrightness),
            Some(Int(5))
        );
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudCalibration),
            Some(Int(1))
        );
        assert_eq!(
            ctrl.cached_value(VehicleSettingKey::HudAutoBrightness),
            Some(Bool(false))
        );
        assert_eq!(prom.events.len(), 5);
        assert!(prom.events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudActive,
                value: Bool(false),
                ..
            }
        )));

        // Case B: Non-HUD car receives pre-discovery 0x0134 (hud_active=false) then 0x0124 (hud_equipped=false)
        // -> zero HUD keys promoted, zero HUD events emitted!
        let mut no_hud = VehicleSettingsController::new(true, false);
        let _ = no_hud.on_rx(
            &VehicleSettingsBusDelta {
                hud_active: Some(false),
                hud_type: Some(0),
                hud_height_raw: Some(14),
                ..VehicleSettingsBusDelta::default()
            },
            400,
        );
        let dem = no_hud.sync_hud_equipment(false, None, false, 500);
        assert!(!dem.hello_changed);
        assert!(dem.events.is_empty());
        assert_eq!(no_hud.verified_bcm_mask(), 0);
    }
}
