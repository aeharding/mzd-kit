// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 Public CAN vehicle warning telltales (`0x0102`, `0x0106`, `0x0143`, `0x0157`,
//! `0x0158`), TSR status (`0x014F`), and `0x0143` washer-level equipment / fixed-schedule inhibit.

use super::parking_dynamics::decode_parking_assistance;
use super::powertrain::PcmWarningStatus2Frame;
use super::wire::parse_continuation_pid_mask;
use mzd_protocol::{
    VehicleWarningsEvent, WARN_ACTIVE_BONNET, WARN_AFTER_RUN_COOL, WARN_AWD_4X4,
    WARN_BATTERY_CHARGING, WARN_BMS, WARN_BRAKE_SW_FAIL, WARN_COOLANT_TEMP_HIGH, WARN_DPF,
    WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC, WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE,
    WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG, WARN_GLOWPLUG, WARN_LOW_FUEL,
    WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL, WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE,
    WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL, WARN_RUNFLAT, WARN_SEDIMENT, WARN_SRC_0102,
    WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
use mzdd_core::bus::{HwBusEvent, MaintBusDelta};

/// Unpack all present 1-byte slots (`0..11`) from Mazda Gen-1 `0x0143` (`MSG_CLUSTER_WARNINGS`),
/// handling both the bulk `mask == 0x0001` (11 consecutive bytes) and bitmask `ff 0f` encodings.
fn unpack_cluster_warning_slots(payload: &[u8]) -> Option<[Option<u8>; 11]> {
    let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
    if mask == 0 {
        return None;
    }
    let mut slots = [None; 11];
    if mask == 0x0001 {
        if payload.len() < idx + 11 {
            return None;
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            *slot = Some(payload[idx + i]);
        }
        return Some(slots);
    }
    if payload.len() < idx + (mask.count_ones() as usize) {
        return None;
    }
    for (bit, slot) in slots.iter_mut().enumerate() {
        if (mask & (1u16 << bit)) != 0 {
            *slot = Some(*payload.get(idx)?);
            idx += 1;
        }
    }
    Some(slots)
}

/// Decoded Mazda Gen-1 Public CAN `0x0143` (`MSG_CLUSTER_WARNINGS`, 2B cont mask `ff 0f`, 13 B)
/// slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule / Canada flexible-oil inhibit flag
/// (`0` = flexible oil allowed, non-zero = fixed-schedule / flexible inhibited; NOT a live dash
/// maintenance wrench telltale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterWarningsFrame {
    /// Raw `0x0143` slot 1 (`MntSwtch_B_Actl`) byte (field name preserved for wire compatibility).
    pub maint_wrench_active: u8,
}

impl ClusterWarningsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let slots = unpack_cluster_warning_slots(payload)?;
        let v = slots[1]?;
        (v != 0xff).then_some(Self {
            maint_wrench_active: v,
        })
    }

    /// True when HEC reports fixed-schedule / Canada flexible-oil inhibit (`MntSwtch_B_Actl != 0`).
    #[inline]
    pub const fn fixed_schedule_inhibit(&self) -> bool {
        self.maint_wrench_active != 0
    }
}

/// Extract the washer-fluid level sensor equipment flag from Mazda Gen-1 Public CAN `0x0143`
/// (`MSG_CLUSTER_WARNINGS`, slot 5 = `p[7]` on `ff 0f` mask or `idx + 5` on bulk `0x0001`).
///
/// Returns `Some(false)` (`0` = unequipped), `Some(true)` (`1` = equipped), or `None` on SNA /
/// out-of-range (`>= 2`) or when slot 5 is absent from the PID mask.
pub fn decode_cluster_washer_level_equipped(payload: &[u8]) -> Option<bool> {
    let slots = unpack_cluster_warning_slots(payload)?;
    match slots[5]? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Decode Mazda Gen-1 Public CAN `0x014F` (`MSG_TSR_CONTROL`, `3 B`, `p[0] == 0x01`).
/// Extracts `(tsr_mode, tsr_status)` from `(p[1], p[2])`, failing closed on SNA (`0xFF`).
pub fn decode_tsr_control(payload: &[u8]) -> Option<(u8, u8)> {
    if payload.len() < 3 || payload[0] != 0x01 || payload[1] == 0xff || payload[2] == 0xff {
        return None;
    }
    Some((payload[1], payload[2]))
}

/// Decode Mazda Gen-1 Public CAN `0x0157` (`MSG_PCM_WARNING_STATUS_2`, `16 B`, `p[0] == 0x01`)
/// powertrain telltales into a `WARN_SRC_0157` delta for `EvtVehicleWarnings` (`0x0022`).
/// Intentionally omits `p[15]` (platform-specific cold-start lamp that toggles on healthy cars).
pub fn decode_pcm_warning_status_2_warnings(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    if payload.len() < 16 || payload[0] != 0x01 {
        return None;
    }
    const DECODED_IDXS: [usize; 12] = [1, 2, 3, 4, 5, 6, 7, 9, 10, 12, 13, 14];
    if DECODED_IDXS.iter().any(|&i| payload[i] == 0xff) {
        return None;
    }
    let mut bits = 0u64;
    if payload[1] == 1 || payload[1] == 2 {
        bits |= WARN_MIL;
    }
    if payload[2] == 1 {
        bits |= WARN_GLOWPLUG;
    }
    if payload[3] == 1 {
        bits |= WARN_BATTERY_CHARGING;
    }
    if payload[4] == 1 {
        bits |= WARN_FUEL_CAP_OFF;
    }
    if payload[5] == 1 {
        bits |= WARN_OIL_PRESSURE;
    }
    if payload[6] == 1 {
        bits |= WARN_FUEL_FILTER;
    }
    if payload[7] == 1 {
        bits |= WARN_OIL_DETERIORATE;
    }
    if payload[9] == 1 {
        bits |= WARN_DPF;
    }
    if payload[10] == 1 {
        bits |= WARN_SEDIMENT;
    }
    if payload[12] == 1 || payload[12] == 2 {
        bits |= WARN_OIL_LEVEL;
    }
    if payload[13] == 1 || payload[13] == 2 {
        bits |= WARN_ETC;
    }
    if payload[14] == 1 {
        bits |= WARN_AFTER_RUN_COOL;
    }
    Some(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157,
        warning_bits_lo: bits,
        ..VehicleWarningsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0106` (`MSG_PCM_WARNING_STATUS_1`, `14 B`, `p[0] == 0x01`)
/// powertrain warnings into a `WARN_SRC_0106` delta for `EvtVehicleWarnings` (`0x0022`).
pub fn decode_pcm_warning_status_1_warnings(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    const DECODED_IDXS: [usize; 5] = [4, 5, 8, 10, 11];
    if DECODED_IDXS.iter().any(|&i| payload[i] == 0xff) {
        return None;
    }
    let mut bits = 0u64;
    if payload[4] == 1 {
        bits |= WARN_GLOBAL_CONFIG;
    }
    if payload[5] == 1 {
        bits |= WARN_OIL_PSOL;
    }
    if payload[8] == 1 {
        bits |= WARN_BRAKE_SW_FAIL;
    }
    if payload[10] == 1 {
        bits |= WARN_BMS;
    }
    if payload[11] == 1 {
        bits |= WARN_REGEN_BRK_FAIL;
    }
    Some(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0106,
        warning_bits_lo: bits,
        ..VehicleWarningsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0143` (`MSG_CLUSTER_WARNINGS`, `ff 0f` 13 B or `0x0001` 12 B)
/// cluster telltales into a `WARN_SRC_0143` delta for `EvtVehicleWarnings` (`0x0022`).
///
/// Requires all 5 decoded warning slots (bits 2, 3, 4, 6, 8) to be present and non-SNA (`!= 0xFF`)
/// so partial frames never clear unrelated warnings.
pub fn decode_cluster_warnings_telltales(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    let slots = unpack_cluster_warning_slots(payload)?;
    let (Some(coolant), Some(freeze), Some(low_fuel), Some(tpms), Some(awd)) =
        (slots[2], slots[3], slots[4], slots[6], slots[8])
    else {
        return None;
    };
    if [coolant, freeze, low_fuel, tpms, awd].contains(&0xff) {
        return None;
    }
    let mut bits = 0u64;
    if coolant == 1 || coolant == 2 {
        bits |= WARN_COOLANT_TEMP_HIGH;
    }
    if freeze == 1 {
        bits |= WARN_FREEZE_ICE;
    }
    if low_fuel == 1 {
        bits |= WARN_LOW_FUEL;
    }
    if (1..=5).contains(&tpms) {
        bits |= WARN_TPMS;
    }
    if awd != 0 {
        bits |= WARN_AWD_4X4;
    }
    Some(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0143,
        warning_bits_lo: bits,
        coolant_warn_raw: coolant,
        tpms_state_raw: tpms,
        ..VehicleWarningsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0102` (`MSG_PARKING_ASSISTANCE`, `10 B`, `p[0] == 0x01`)
/// EPB/bonnet/EVP/run-flat telltales into a `WARN_SRC_0102` delta for `EvtVehicleWarnings`.
pub fn decode_parking_assistance_warnings(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    if payload.len() < 10 || payload[0] != 0x01 {
        return None;
    }
    if payload[1..=6].contains(&0xff) {
        return None;
    }
    let mut bits = 0u64;
    if payload[1] == 2 {
        bits |= WARN_EPB_RED;
    }
    if payload[2] == 1 {
        bits |= WARN_EPB_MALFUNCTION;
    }
    if payload[3] == 3 {
        bits |= WARN_ACTIVE_BONNET;
    }
    if payload[4] == 1 || payload[5] == 1 {
        bits |= WARN_EVP_MALFUNCTION;
    }
    if payload[6] == 1 {
        bits |= WARN_RUNFLAT;
    }
    Some(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0102,
        warning_bits_lo: bits,
        epb_disp_raw: payload[2],
        ..VehicleWarningsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0158` (`MSG_POWERTRAIN_WARNINGS`, `8 B`, `p[0] == 0x1F`)
/// powertrain group telltales (`p[1]` oil-level, `p[3]` over-rev) into a `WARN_SRC_0158` delta.
pub fn decode_powertrain_group_warnings(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    if payload.len() < 8 || payload[0] != 0x1f {
        return None;
    }
    if payload[1] == 0xff || payload[3] == 0xff {
        return None;
    }
    let mut bits = 0u64;
    if payload[1] == 1 {
        bits |= WARN_OIL_LEVEL_PT;
    }
    if payload[3] == 1 {
        bits |= WARN_OVER_REV;
    }
    Some(VehicleWarningsEvent {
        valid_mask: WARN_SRC_0158,
        warning_bits_lo: bits,
        ..VehicleWarningsEvent::default()
    })
}

pub(super) fn rx_cluster_warnings(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(cw) = ClusterWarningsFrame::decode(p) {
        out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
            maint_wrench_active: Some(cw.maint_wrench_active),
            ..MaintBusDelta::default()
        }));
    }
    if let Some(eq) = decode_cluster_washer_level_equipped(p) {
        out.push(HwBusEvent::WasherLevelEquipped(eq));
    }
    if let Some(warn) = decode_cluster_warnings_telltales(p) {
        out.push(HwBusEvent::VehicleWarningsUpdate(warn));
    }
}

pub(super) fn rx_parking_assistance(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(parking) = decode_parking_assistance(p) {
        out.push(HwBusEvent::ParkingSensorsUpdate(parking));
    }
    if let Some(warn) = decode_parking_assistance_warnings(p) {
        out.push(HwBusEvent::VehicleWarningsUpdate(warn));
    }
}

pub(super) fn rx_pcm_warning_status_1(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(warn) = decode_pcm_warning_status_1_warnings(p) {
        out.push(HwBusEvent::VehicleWarningsUpdate(warn));
    }
}

pub(super) fn rx_pcm_warning_status_2(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(w2) = PcmWarningStatus2Frame::decode(p) {
        out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
            oil_deterioration_warn: w2.oil_deterioration_warn,
            oil_deterioration_reset_echo: w2.oil_deterioration_reset_echo,
            oil_deterioration_active: w2.oil_deterioration_active,
            ..MaintBusDelta::default()
        }));
    }
    if let Some(warn) = decode_pcm_warning_status_2_warnings(p) {
        out.push(HwBusEvent::VehicleWarningsUpdate(warn));
    }
}

pub(super) fn rx_tsr_control(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some((tsr_mode, tsr_status)) = decode_tsr_control(p) {
        out.push(HwBusEvent::TsrStatus {
            tsr_mode,
            tsr_status,
        });
    }
}

pub(super) fn rx_powertrain_warnings(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(warn) = decode_powertrain_group_warnings(p) {
        out.push(HwBusEvent::VehicleWarningsUpdate(warn));
    }
}
