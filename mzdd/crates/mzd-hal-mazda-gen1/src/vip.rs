// SPDX-License-Identifier: GPL-3.0-or-later
//! Renesas VIP MCU SPI Protocol (`/dev/spidev1.0`, 4 MHz Mode 3, 20-byte frames),
//! zero-alloc `pread` `GPIO42` IRQ, `DO_WDI` (`GPIO84`), ATOD battery (`0x0080`/`0x0081`),
//! and `HwBusCommand` <-> `VipMessage` translation for Mazda Connect Gen-1.

mod audio_tau;
mod body_safety;
mod constants;
mod eco;
mod encode;
mod gcc;
mod gcc_caps;
mod hud_settings;
mod ignition_illum;
mod link;
#[cfg(target_os = "linux")]
mod linux_spi;
mod parking_dynamics;
mod powertrain;
mod switches;
mod warnings;
mod wire;

#[cfg(test)]
mod tests;

pub use audio_tau::{
    decode_amp_status_1_bose, decode_sound_select_status, decode_tau_status, decode_vol_mgr_status,
    AmpStatus1, AmpStatus2, AmpStatus2LayoutTracker,
};
pub use body_safety::{
    decode_bsm_blind_spot_status, decode_ccm_information, decode_dsc_control_status,
    decode_fbcm_info_group, decode_gateway_information_1, decode_keyless_control_status,
    decode_rcm_airbag_seatbelt_status, decode_scbs_control_frame, decode_scbs_control_status,
    decode_smart_brake_system_status, decode_smart_keyless_key_id, decode_tpms_lamp_control,
    decode_wiper_lights_turn_status, ScbsControlFrame,
};
pub use constants::*;
pub use eco::{
    BatterySocFrame, DcdcControlFrame, IdmCylStateFrame, IeloopBarsFrame, IeloopFlowFrame,
    IeloopTotalsFrame, RegenControlFrame, SissGroupFrame, SissStatusFrame,
};
pub use encode::{encode_hw_command, format_hw_command_wire_hex};
pub use gcc::GccTelemetryFrame;
pub use hud_settings::{
    CcmCustomisedFrame, Fsc1CustomisedFrame, Fsc2CustomisedFrame, HecCustomised1Frame,
    HecCustomised2Frame, HecDispConfigFrame, HecDispStatusFrame, RbcmCustomisedFrame,
    SsuCustomisedFrame,
};
pub use ignition_illum::{
    decode_can_day_mode, decode_can_ignition, decode_hec_ignition_ctrl, decode_ignition_timer_5sec,
    encode_can_day_mode, HecIlluminationStatus, HEC_ILLUM_FLAG_CS_DENIED_BY_MONITOR,
    HEC_ILLUM_FLAG_DIMMER_CANCEL, HEC_ILLUM_FLAG_HEADLIGHTS_ACTIVE, HEC_ILLUM_FLAG_OIL_DTR,
    HEC_ILLUM_FLAG_PARKING_BRAKE, HEC_ILLUM_FLAG_REVERSE_LAMP, HEC_ILLUM_FLAG_SCBS_ENABLED,
};
pub use link::VipLinkState;
pub use parking_dynamics::{
    decode_lateral_accel_dynamics, decode_parking_assistance, decode_parking_sensor_info,
    decode_yaw_brake_dynamics,
};
pub use powertrain::{
    EngineConfFrame, EngineOilInfoFrame, EngineVehicleThrottleFrame, EpasControlFrame,
    FuelLevelFrame, PcmWarningStatus2Frame, PowerTrainDataFrame, TransGearFrame, WheelSpeedFrame,
};
pub use switches::{is_vip_switch_fault_msgid, map_vip_switch_msgid};
pub use warnings::{
    decode_cluster_warnings_telltales, decode_cluster_washer_level_equipped,
    decode_parking_assistance_warnings, decode_pcm_warning_status_1_warnings,
    decode_pcm_warning_status_2_warnings, decode_powertrain_group_warnings, decode_tsr_control,
    ClusterWarningsFrame,
};
pub use wire::{
    parse_continuation_pid_mask, startup_handshake_messages, AtodCalibration, DoorUnlockRule,
    VipFrame, VipMessage, VipSpiFramer, VIP_POWERDOWN_HOLD_RELEASE_DELAY_MS,
};

#[cfg(target_os = "linux")]
pub mod linux {
    pub use super::linux_spi::{
        open_gpio_falling_irq, open_gpio_input_file, pread_gpio_bool, probe_acc_on,
        probe_reverse_gpio, VipSpiBus, WdiKicker,
    };
}
