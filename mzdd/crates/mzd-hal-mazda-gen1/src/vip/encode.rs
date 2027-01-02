// SPDX-License-Identifier: GPL-3.0-or-later
//! Exhaustive translation from board-neutral [`HwBusCommand`] to Mazda Gen-1 20-byte [`VipMessage`].

use super::constants::{
    MSG_AM_AUDIO_SETTINGS, MSG_AM_GET_VOL_MGR, MSG_AM_SET_LAST_MODE, MSG_AM_SET_VOL_MGR,
    MSG_AM_SOURCE_SELECT, MSG_AM_VOLUME_MUTE, MSG_CAM_PWR_EN, MSG_CMU_CONTROL,
    MSG_GENERIC_VIP_POLL_REQ, MSG_HUD_LANE_TSR, MSG_HUD_NAV_DISPLAY, MSG_MAP_NORMAL_MODE,
    MSG_MAP_POWERDOWN_READY, MSG_MIC_PWR_EN, MSG_NAVI_COMPASS_SIGNAL, MSG_POWER_HOLD,
    MSG_RADIO_DIRECT_CONTROL, MSG_RADIO_TUNE_SEEK, VBS_CMD_PREFIX,
};
use super::wire::VipMessage;
use mzd_protocol::{AudioEqParam, MaintenanceAction, MaintenanceActionKind, RadioBand};
use mzdd_core::audio::AMP_MAX_VOLUME;
use mzdd_core::bus::{HwBusCommand, MaintenanceReleaseKind};
use mzdd_core::tuner::{AM_MIN_KHZ, AM_STEP_KHZ, FM_MIN_KHZ, FM_STEP_KHZ};

fn encode_tau_eq(param: AudioEqParam, value: i8) -> VipMessage {
    // Bass/Treble (-6..=+6) and Fade/Balance (-8..=+8) are signed two's-complement i8 centered at 0;
    // ASL (0x34) is unsigned 0..=7; Centerpoint (0x83) and AudioPilot (0x84) use 1 = Off, 2 = On.
    let (pid, wire_val) = match param {
        AudioEqParam::Bass => (0x2c, value.clamp(-6, 6) as u8),
        AudioEqParam::Treble => (0x2e, value.clamp(-6, 6) as u8),
        AudioEqParam::Fade => (0x30, value.clamp(-8, 8) as u8),
        AudioEqParam::Balance => (0x32, value.clamp(-8, 8) as u8),
        AudioEqParam::SpeedVolume => (0x34, value.clamp(0, 7) as u8),
        AudioEqParam::Centerpoint => (0x83, if value != 0 { 2 } else { 1 }),
        AudioEqParam::Audiopilot => (0x84, if value != 0 { 2 } else { 1 }),
    };
    VipMessage::new(MSG_AM_AUDIO_SETTINGS, &[VBS_CMD_PREFIX, pid, wire_val])
}

fn encode_radio_direct_tune(band: RadioBand, freq_khz: u32) -> VipMessage {
    // 1-based step (+ 1) and sub_band = 0x00 for both US FM and US AM (0x01 is EU/China AM LW).
    let (step, sub_band) = match band {
        RadioBand::Fm => (
            (((freq_khz.saturating_sub(FM_MIN_KHZ)) / FM_STEP_KHZ) + 1) as u16,
            0x00u8,
        ),
        RadioBand::Am => (
            (((freq_khz.saturating_sub(AM_MIN_KHZ)) / AM_STEP_KHZ) + 1) as u16,
            0x00u8,
        ),
    };
    let [slo, shi] = step.to_le_bytes();
    VipMessage::new(
        MSG_RADIO_DIRECT_CONTROL,
        &[VBS_CMD_PREFIX, 0x09, slo, shi, 0, 0, 0, sub_band],
    )
}

fn encode_hud_nav_primary(
    dir_icon: u8,
    dist_x10: u16,
    dist_unit: u8,
    speed_limit: u16,
    speed_unit: u8,
    sync_bit: u8,
) -> VipMessage {
    let [dlo, dhi] = dist_x10.to_le_bytes();
    let [slo, shi] = speed_limit.to_le_bytes();
    VipMessage::new(
        MSG_HUD_NAV_DISPLAY,
        &[
            0xde,
            0x5e,
            dir_icon,
            dlo,
            dhi,
            dist_unit,
            slo,
            shi,
            speed_unit,
            sync_bit & 0x07,
        ],
    )
}

fn encode_hud_nav_street_page(page_info: u8, sync_bit: u8, chars: [u16; 5]) -> VipMessage {
    let mut buf = [0u8; 14];
    buf[0] = 0xde;
    buf[1] = 0x5f;
    buf[2] = page_info;
    buf[3] = sync_bit & 0x07;
    for (i, ch) in chars.iter().enumerate() {
        let [lo, hi] = ch.to_le_bytes();
        buf[4 + i * 2] = lo;
        buf[5 + i * 2] = hi;
    }
    VipMessage::new(MSG_HUD_NAV_DISPLAY, &buf)
}

fn encode_maintenance_action(act: MaintenanceAction) -> VipMessage {
    match act.kind() {
        Ok(MaintenanceActionKind::PollEngineConf) => {
            VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x21, 0x01])
        }
        // CRITICAL SAFETY INVARIANT: 0x03 = Reset Flexible Oil Life; 0x01 disables Flexible Oil
        // Monitor (Fixed mode). Always hardcode 0x03 here regardless of `act.value_u8`.
        Ok(MaintenanceActionKind::ResetOilDeterioration) => {
            VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x4a, 0x03])
        }
        Ok(MaintenanceActionKind::SetScheduledDist) => {
            let [d0, d1, d2, d3] = act.distance_u32.to_le_bytes();
            VipMessage::new(MSG_HUD_NAV_DISPLAY, &[0xd9, 0x30, d0, d1, d2, d3])
        }
        Ok(MaintenanceActionKind::SetScheduledPeriod) => {
            VipMessage::new(MSG_HUD_NAV_DISPLAY, &[0xd9, 0x31, act.value_u8])
        }
        Ok(MaintenanceActionKind::ResetScheduledMaint) => {
            VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x52, act.value_u8])
        }
        Ok(MaintenanceActionKind::ResetTireRotation) => {
            VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x53, act.value_u8])
        }
        Ok(MaintenanceActionKind::ResetOilChange) => {
            VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x54, act.value_u8])
        }
        Ok(MaintenanceActionKind::ResetAvgFuel) => {
            VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x4f, act.value_u8])
        }
        Ok(MaintenanceActionKind::SetOilMonitorMode) => VipMessage::new(
            MSG_CMU_CONTROL,
            &[0xdd, 0x4a, if act.value_u8 == 2 { 0x02 } else { 0x01 }],
        ),
        // Unreachable via MzdCoreEngine (which rejects unknown actions fail-closed): fall back to
        // read-only EngineConf poll rather than transmitting a write.
        Err(_) => VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x21, 0x01]),
    }
}

/// Translate a board-neutral [`HwBusCommand`] into its exact Mazda Gen-1 20-byte [`VipMessage`].
pub fn encode_hw_command(cmd: HwBusCommand) -> VipMessage {
    match cmd {
        HwBusCommand::PowerHold(en) => VipMessage::ascii_bool(MSG_POWER_HOLD, en),
        HwBusCommand::MicPower(en) => VipMessage::ascii_bool(MSG_MIC_PWR_EN, en),
        HwBusCommand::CameraPower(en) => VipMessage::ascii_bool(MSG_CAM_PWR_EN, en),
        HwBusCommand::NormalMode => VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        HwBusCommand::PowerdownReady => VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true),
        HwBusCommand::ClearPowerdownReady => VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, false),
        HwBusCommand::TauMute { muted, mute_type } => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[
                VBS_CMD_PREFIX,
                0x24,
                if muted { 0x02 } else { 0x01 },
                mute_type,
            ],
        ),
        HwBusCommand::TauVolume(level) => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x25, level.min(AMP_MAX_VOLUME)],
        ),
        HwBusCommand::TauSourceSelect { new_src, old_src } => VipMessage::new(
            MSG_AM_SOURCE_SELECT,
            &[VBS_CMD_PREFIX, 0x68, new_src, old_src],
        ),
        HwBusCommand::TauNaviInterrupt(active) => VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            // 0x01 = InterruptOff, 0x02 = InterruptOn (locks physical volume knob to AMP_NAVI_VOL
            // while preserving Media volume and Bose's single hardware duck on Ch 1 Right).
            &[VBS_CMD_PREFIX, 0x4d, if active { 0x02 } else { 0x01 }, 0x01],
        ),
        HwBusCommand::TauSetLastMode {
            active,
            prev,
            broadcast,
        } => VipMessage::new(MSG_AM_SET_LAST_MODE, &[active, prev, broadcast]),
        HwBusCommand::TauQueryStatus => VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x95, 0x01]),
        HwBusCommand::TauGetPromptVolumes => VipMessage::new(MSG_AM_GET_VOL_MGR, &[0xff]),
        HwBusCommand::TauSetPromptVolumes {
            bthf_vol,
            ringtone_vol,
            navi_vol,
        } => VipMessage::new(
            MSG_AM_SET_VOL_MGR,
            &[
                bthf_vol.min(AMP_MAX_VOLUME),
                ringtone_vol.min(AMP_MAX_VOLUME),
                navi_vol.min(AMP_MAX_VOLUME),
            ],
        ),
        HwBusCommand::TauEq { param, value } => encode_tau_eq(param, value),
        HwBusCommand::RadioDirectTune { band, freq_khz } => {
            encode_radio_direct_tune(band, freq_khz)
        }
        HwBusCommand::RadioSeek { up } => VipMessage::new(
            MSG_RADIO_TUNE_SEEK,
            &[VBS_CMD_PREFIX, 0x03, if up { 0x02 } else { 0x03 }],
        ),
        HwBusCommand::HudNaviSignal { state } => {
            VipMessage::new(MSG_NAVI_COMPASS_SIGNAL, &[0xdd, 0x58, state])
        }
        HwBusCommand::HudNavPrimary {
            dir_icon,
            dist_x10,
            dist_unit,
            speed_limit,
            speed_unit,
            sync_bit,
        } => encode_hud_nav_primary(
            dir_icon,
            dist_x10,
            dist_unit,
            speed_limit,
            speed_unit,
            sync_bit,
        ),
        HwBusCommand::HudNavStreetPage {
            page_info,
            sync_bit,
            chars,
        } => encode_hud_nav_street_page(page_info, sync_bit, chars),
        HwBusCommand::HudClearLanes => {
            VipMessage::new(MSG_HUD_LANE_TSR, &[0xfe, 0x62, 0, 0, 0, 0, 0, 0, 0, 0])
        }
        HwBusCommand::MaintenanceAction(act) => encode_maintenance_action(act),
        HwBusCommand::MaintenanceRelease(kind) => match kind {
            MaintenanceReleaseKind::OilMonitor => {
                VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x4a, 0x00])
            }
            MaintenanceReleaseKind::AvgFuel => {
                VipMessage::new(MSG_CMU_CONTROL, &[0xdd, 0x4f, 0x00])
            }
        },
        HwBusCommand::SetVehicleSetting {
            msg_id,
            len,
            payload,
        } => {
            let n = usize::from(len).min(payload.len());
            VipMessage::new(msg_id, &payload[..n])
        }
    }
}

/// Single-source wire-hex formatter for outbound [`HwBusCommand`]s (`0187:a04d0201`, `01b4:...`),
/// wired into [`mzdd_core::engine::EngineConfig::bus_tx_wire_fmt`] so flight-recorder logs
/// can never drift from [`encode_hw_command`].
pub fn format_hw_command_wire_hex(cmd: HwBusCommand) -> String {
    encode_hw_command(cmd).format_wire_hex()
}
