// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Gen-1 VIP ignition, day/night mode, GPIO status (`0x00C0`), safe-shutdown (`0x00E1`),
//! and HEC cluster illumination (`0x0118`) decoders.

use super::wire::validate_slot0_1b_mask;
use mzd_protocol::IgnitionState;
use mzdd_core::bus::{HwBusEvent, VipGpioStatusSnapshot, VipPowerDiagEvent};

/// Decode Mazda Gen-1 VIP `0x00E0` (`MSG_CAN_DAY_MODE`) payload byte 0 into `night_mode`:
/// `bit 0 == 1` is `BrightMode_Day` (`night_mode = false`), `bit 0 == 0` is `BrightMode_Night` (`true`).
#[inline]
pub const fn decode_can_day_mode(b0: u8) -> bool {
    (b0 & 0x01) == 0
}

/// Encode `night_mode` into Mazda Gen-1 VIP `0x00E0` (`MSG_CAN_DAY_MODE`) payload byte 0
/// (`0x01 = BrightMode_Day`, `0x00 = BrightMode_Night`).
#[inline]
pub const fn encode_can_day_mode(night_mode: bool) -> u8 {
    if night_mode {
        0x00
    } else {
        0x01
    }
}

/// Decode Mazda Gen-1 VIP `0x00E2` (`MSG_CAN_IGNITION`) 1-bit boolean payload byte 0
/// (`bit 0 == 1` -> `IgnitionState::Run`, `bit 0 == 0` -> `IgnitionState::Off`).
#[inline]
pub const fn decode_can_ignition(b0: u8) -> IgnitionState {
    if (b0 & 0x01) != 0 {
        IgnitionState::Run
    } else {
        IgnitionState::Off
    }
}

/// Decode Mazda Gen-1 HEC `0x0118[9]` (`ignition_ctrl_raw`) into normalized [`IgnitionState`]:
/// `0 -> Off`, `2 -> Acc`, `4 | 5 -> Run`, `6 -> Start`, other/SNA -> `None`.
#[inline]
pub const fn decode_hec_ignition_ctrl(raw: u8) -> Option<IgnitionState> {
    match raw {
        0 => Some(IgnitionState::Off),
        2 => Some(IgnitionState::Acc),
        4 | 5 => Some(IgnitionState::Run),
        6 => Some(IgnitionState::Start),
        _ => None,
    }
}

/// Decode Mazda Gen-1 Public CAN `0x0167` (`MSG_IGNITION_STATUS_5SEC`, `2 B`, 1-byte PID mask).
///
/// Slot 0 (`payload[0] & 0x01`) carries the 5-second settled ignition status (`0=Off`, `2=Acc`,
/// `4=IG_ON/KOEO`, `5=Engine Running`, `6=Start/Cranking`). Slots 1 (`0x02`, 10 s) and 2 (`0x04`,
/// 6 s) return `None` cleanly; SNA (`0xFF`) and unrecognized values fail closed.
pub fn decode_ignition_timer_5sec(payload: &[u8]) -> Option<u8> {
    if !validate_slot0_1b_mask(payload, 2) {
        return None;
    }
    let raw = payload[1];
    decode_hec_ignition_ctrl(raw).map(|_| raw)
}

pub const HEC_ILLUM_FLAG_REVERSE_LAMP: u8 = 1 << 0;
pub const HEC_ILLUM_FLAG_PARKING_BRAKE: u8 = 1 << 1;
pub const HEC_ILLUM_FLAG_HEADLIGHTS_ACTIVE: u8 = 1 << 2;
pub const HEC_ILLUM_FLAG_DIMMER_CANCEL: u8 = 1 << 3;
pub const HEC_ILLUM_FLAG_SCBS_ENABLED: u8 = 1 << 4;
pub const HEC_ILLUM_FLAG_OIL_DTR: u8 = 1 << 5;
pub const HEC_ILLUM_FLAG_CS_DENIED_BY_MONITOR: u8 = 1 << 6;

/// Decoded Mazda Gen-1 Public CAN `0x0118` (`MSG_HEC_ILLUMINATION_STATUS`, 11 bytes):
/// - `payload[0]`: PID bitmask (`0x1F` on live vehicles; bit 0 required)
/// - `payload[1]`: raw un-debounced CAN reverse-lamp status (NEVER feed into `ReverseRaw`!)
/// - `payload[2]`: parking brake active (`0=released`, `1=applied`)
/// - `payload[3]`: headlight / exterior illumination active (`0/1`)
/// - `payload[4]`: instrument-cluster dimmer percentage (`28..=100` in 20 steps)
/// - `payload[5]`: dimmer cancel / daylight override switch (`0/1`)
/// - `payload[6]`: SCBS / low-speed braking enabled (`0/1`)
/// - `payload[7]`: oil deterioration reset / DTR flag (`0/1`)
/// - `payload[9]`: HEC ignition control status (`0=Off`, `2=Acc`, `4=Run/IG-ON`, `5=Run/Engine`, `6=Start`)
/// - `payload[10]`: city safety denied-by-monitor flag (`0/1`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HecIlluminationStatus {
    pub dimmer_pct: u8,
    pub ignition_ctrl_raw: u8,
    pub flags: u8,
}

impl HecIlluminationStatus {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 11 || (payload[0] & 0x01) == 0 {
            return None;
        }
        let mut flags = 0u8;
        if payload[1] != 0 {
            flags |= HEC_ILLUM_FLAG_REVERSE_LAMP;
        }
        if payload[2] != 0 {
            flags |= HEC_ILLUM_FLAG_PARKING_BRAKE;
        }
        if payload[3] != 0 {
            flags |= HEC_ILLUM_FLAG_HEADLIGHTS_ACTIVE;
        }
        if payload[5] != 0 {
            flags |= HEC_ILLUM_FLAG_DIMMER_CANCEL;
        }
        if payload[6] != 0 {
            flags |= HEC_ILLUM_FLAG_SCBS_ENABLED;
        }
        if payload[7] != 0 {
            flags |= HEC_ILLUM_FLAG_OIL_DTR;
        }
        if payload[10] != 0 {
            flags |= HEC_ILLUM_FLAG_CS_DENIED_BY_MONITOR;
        }
        Some(Self {
            dimmer_pct: payload[4].min(100),
            ignition_ctrl_raw: payload[9],
            flags,
        })
    }

    #[inline]
    pub const fn reverse_lamp(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_REVERSE_LAMP) != 0
    }

    #[inline]
    pub const fn parking_brake(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_PARKING_BRAKE) != 0
    }

    #[inline]
    pub const fn headlights_active(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_HEADLIGHTS_ACTIVE) != 0
    }

    #[inline]
    pub const fn dimmer_cancel(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_DIMMER_CANCEL) != 0
    }

    #[inline]
    pub const fn scbs_enabled(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_SCBS_ENABLED) != 0
    }

    #[inline]
    pub const fn oil_dtr_flag(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_OIL_DTR) != 0
    }

    #[inline]
    pub const fn cs_denied_by_monitor(&self) -> bool {
        (self.flags & HEC_ILLUM_FLAG_CS_DENIED_BY_MONITOR) != 0
    }
}

pub(super) fn rx_vbs_ready(_p: &[u8], out: &mut Vec<HwBusEvent>) {
    out.push(HwBusEvent::VbsReady);
}

pub(super) fn rx_safe_shutdown(_p: &[u8], out: &mut Vec<HwBusEvent>) {
    out.push(HwBusEvent::SafeShutdown);
}

pub(super) fn rx_can_ignition(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&b0) = p.first() {
        // Emit IgnitionChanged ONLY — never synthesize AccChanged(false) from 0x00e2 = [0x00]
        // (ACC-only mode / bench CMU without CAN keeps ACC ON).
        out.push(HwBusEvent::IgnitionChanged(decode_can_ignition(b0)));
    }
}

pub(super) fn rx_ignition_timer_5sec(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(raw) = decode_ignition_timer_5sec(p) {
        out.push(HwBusEvent::IgnitionTimer5SecRaw(raw));
    }
}

pub(super) fn rx_vip_self_reset(p: &[u8], out: &mut Vec<HwBusEvent>) {
    // Gen-1 VIP emits 1-byte or 2-byte `u16 LE` reset reason frames; accept both while failing
    // closed on empty payloads.
    let reason = match *p {
        [lo, hi, ..] => u16::from_le_bytes([lo, hi]),
        [lo] => u16::from(lo),
        [] => return,
    };
    out.push(HwBusEvent::VipPowerDiag(
        VipPowerDiagEvent::SelfResetReason(reason),
    ));
}

pub(super) fn rx_public_can_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if p.len() >= 2 {
        out.push(HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PublicCanStatus {
                state: p[0],
                aux: p[1],
            },
        ));
    }
}

pub(super) fn rx_private_can_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if p.len() >= 2 {
        out.push(HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PrivateCanStatus {
                state: p[0],
                aux: p[1],
            },
        ));
    }
}

pub(super) fn rx_power_hold_ack(p: &[u8], out: &mut Vec<HwBusEvent>) {
    if let Some(&raw) = p.first() {
        out.push(HwBusEvent::VipPowerDiag(VipPowerDiagEvent::PowerHoldAck(
            raw,
        )));
    }
}

pub(super) fn rx_gpio_status(p: &[u8], out: &mut Vec<HwBusEvent>) {
    // Verified live Mazda Gen-1 `0x00c0` layout: b0=mic_pg, b1=cam_pg, b2=usb_pg,
    // b3=debounced reverse, b6=usb_en_fb, b7=can_inhibit.
    if let Some(&rev) = p.get(3) {
        out.push(HwBusEvent::ReverseRaw(rev == 1));
    }
    if let Some(raw) = p.get(..8).and_then(|s| <[u8; 8]>::try_from(s).ok()) {
        out.push(HwBusEvent::VipPowerDiag(VipPowerDiagEvent::GpioStatus(
            VipGpioStatusSnapshot { raw },
        )));
    }
}
