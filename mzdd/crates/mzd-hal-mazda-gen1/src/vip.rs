// SPDX-License-Identifier: GPL-3.0-or-later
//! Renesas VIP MCU SPI Protocol (`/dev/spidev1.0`, 4 MHz Mode 3, 20-byte frames),
//! zero-alloc `pread` `GPIO42` IRQ, `DO_WDI` (`GPIO84`), ATOD battery (`0x0080`/`0x0081`),
//! and `HwBusCommand` <-> `VipMessage` translation for Mazda Connect Gen-1.

use mzd_protocol::{
    calibrate_accel_cm_s2, calibrate_brake_pressure_kpa, calibrate_yaw_rate_deg_s_x10,
    AudioEqParam, AudioStream, BodyLightingWipersEvent, CarKey, IgnitionState, KeylessDriverEvent,
    MaintenanceActionKind, MzdInputEvent, ParkingSensorsEvent, PowertrainTelemetry, RadioBand,
    RotaryId, SafetyAdasEvent, VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent,
    VehicleGear, VehicleWarningsEvent, ADAS_FAULT_ACC_FAIL, ADAS_FAULT_DRSS_FAIL,
    ADAS_FAULT_PCS_FAIL, ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_SCBS_BLOCKED,
    ADAS_FAULT_SCBS_UNAVAIL, BODY_VALID_DOORS, BODY_VALID_FBCM, BODY_VALID_LIGHTS_WIPERS,
    BODY_VALID_STOP_HAZARD, BSM_RCTA_BSM_BUZZER, BSM_RCTA_BSM_OFF, BSM_RCTA_BUZZER, BSM_RCTA_LEFT,
    BSM_RCTA_OFF, BSM_RCTA_RIGHT, DOOR_AJAR_DRIVER, DOOR_AJAR_PASSENGER, DOOR_AJAR_REAR_LEFT,
    DOOR_AJAR_REAR_RIGHT, DSC_ACTIVE_ABS, DSC_ACTIVE_BRAKE_ASSIST, DSC_ACTIVE_BRAKE_LAMP_REQ,
    DSC_ACTIVE_DSC, DSC_ACTIVE_TCS, DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL,
    DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, EXT_LAMP_FRONT_FOG, EXT_LAMP_HEADLIGHT_FAULT,
    EXT_LAMP_HIGH_BEAM, EXT_LAMP_PARK, EXT_LAMP_REAR_FOG, EXT_LAMP_STOP, KEYLESS_START_KEY_UNSEEN,
    KEYLESS_VALID_START_KEY, KEYLESS_VALID_STATUS, KEY_FLAG_BATTERY_LOW, KEY_FLAG_BUZZER,
    KEY_FLAG_GREEN, KEY_FLAG_NOT_FOUND, KEY_FLAG_POWER_NOT_OFF, KEY_FLAG_SYSTEM_CHECK,
    MAX_PLAUSIBLE_BATTERY_MV, MIN_PLAUSIBLE_BATTERY_MV, OCCUPANT_AIRBAG_WARN,
    OCCUPANT_BUCKLE_DRIVER, OCCUPANT_BUCKLE_PASSENGER, OCCUPANT_CRASH_FUEL_CUTOFF,
    OCCUPANT_DEPLOY_FRONT, OCCUPANT_DEPLOY_REAR, PARKING_STATUS_ACTIVE, PARKING_STATUS_DISP_REQ,
    PARKING_STATUS_ERROR, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, SAFETY_VALID_BSM,
    SAFETY_VALID_CCM, SAFETY_VALID_DSC, SAFETY_VALID_RCM, SAFETY_VALID_SCBS,
    SAFETY_VALID_SMARTBRAKE, SAFETY_VALID_TPMS, TURN_HAZARD_ESS, TURN_HAZARD_HAZARD,
    TURN_HAZARD_LEFT, TURN_HAZARD_RIGHT, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEHICLE_CLOCK_IG_TIMER_SNA,
    VEHICLE_CLOCK_POWER_MODE_SNA, VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF02, VEH_CAP_BLK_BF03,
    VEH_CAP_BLK_BF04, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF06, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF08,
    VEH_CAP_BLK_BF09, VEH_CAP_BLK_BF10, VEH_CAP_BLK_BF11_P1, VEH_CAP_BLK_BF11_P2, VEH_CAP_BLK_C103,
    VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AA_OEM,
    VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_FEAT_BISG, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM,
    VEH_CAP_FEAT_CARPLAY_OEM, VEH_CAP_FEAT_DRIVER_ID_UI, VEH_CAP_FEAT_FSC_LKA,
    VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP, VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS,
    VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW, VEH_CAP_FEAT_TOP_VIEW, WARN_ACTIVE_BONNET,
    WARN_AFTER_RUN_COOL, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_BMS, WARN_BRAKE_SW_FAIL,
    WARN_COOLANT_TEMP_HIGH, WARN_DPF, WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC,
    WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE, WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG,
    WARN_GLOWPLUG, WARN_LOW_FUEL, WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL,
    WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE, WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL,
    WARN_RUNFLAT, WARN_SEDIMENT, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157,
    WARN_SRC_0158, WARN_TPMS,
};
use mzdd_core::audio::AMP_MAX_VOLUME;
use mzdd_core::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, EcoBusDelta, HwBusCommand, HwBusEvent, MaintBusDelta,
    SoundSelectStatusSnapshot, TauStatusSnapshot, VehicleSettingsBusDelta,
};
use mzdd_core::tuner::{AM_MIN_KHZ, AM_STEP_KHZ, FM_MIN_KHZ, FM_STEP_KHZ};
use std::collections::VecDeque;

pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3;
pub const VIP_IRQ_GPIO: u32 = 42;
pub const HW_WDI_GPIO: u32 = 84;
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
pub const HW_REVERSE_GPIO: u32 = 43;
pub const HW_RS485_BUF_EN_GPIO: u32 = 102;
pub const HW_ACC_SENSE_GPIO: u32 = 106;
pub const VIP_FRAME_LEN: usize = 20;

pub const FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

// Core VIP MsgIDs
pub const MSG_SYS_HELLO: u16 = 0x0002;
pub const MSG_HB_RESP: u16 = 0x0030;
pub const MSG_HB_REQ: u16 = 0x0031;
/// Stock `74.00.324A` (`libjcimod_can`/`libjcimod_bcm`) Public CAN bus status notification
/// (NOT ACC power state; retained name for API compatibility — never decode as `AccChanged`).
pub const MSG_SYS_POWER_STATE: u16 = 0x0041;
pub const MSG_POWER_HOLD: u16 = 0x0043;
/// Stock `74.00.324A` (`libjcimod_can`/`libjcimod_bcm`) Private CAN bus status notification
/// (NOT ACC power state; retained name for API compatibility — never decode as `AccChanged`).
pub const MSG_POWER_MODE: u16 = 0x0044;
pub const MSG_MIC_PWR_EN: u16 = 0x004a;
pub const MSG_CAM_PWR_EN: u16 = 0x004b;
pub const MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const MSG_ATOD_REQUEST_1: u16 = 0x0080;
pub const MSG_ATOD_RESPONSE_1: u16 = 0x0081;
pub const MSG_VOLUME_ROTARY_CW: u16 = 0x0084;
pub const MSG_VOLUME_ROTARY_CCW: u16 = 0x0085;
pub const MSG_COMMANDER_ROTARY_CW: u16 = 0x0086;
pub const MSG_COMMANDER_ROTARY_CCW: u16 = 0x0087;
pub const MSG_ALL_BUTTONS_RELEASED: u16 = 0x008a;
pub const MSG_GPIO_STATUS: u16 = 0x00c0;
pub const MSG_CAN_DAY_MODE: u16 = 0x00e0;
pub const MSG_SAFE_SHUTDOWN: u16 = 0x00e1;
pub const MSG_CAN_IGNITION: u16 = 0x00e2;
pub const MSG_WHEEL_SPEED: u16 = 0x0100;
pub const MSG_WIPER_LIGHTS_TURN_STATUS: u16 = 0x0101;
pub const MSG_PARKING_ASSISTANCE: u16 = 0x0102;
pub const MSG_DSC_CONTROL_STATUS: u16 = 0x0104;
pub const MSG_KEYLESS_CONTROL_STATUS: u16 = 0x0105;
pub const MSG_PCM_WARNING_STATUS_1: u16 = 0x0106;
pub const MSG_POWERTRAIN_DATA: u16 = 0x0107;
pub const MSG_EATC_SIS_GROUP: u16 = 0x0108;
pub const MSG_SCBS_CONTROL_STATUS: u16 = 0x010c;
pub const MSG_RCM_AIRBAG_SEATBELT_STATUS: u16 = 0x010d;
pub const MSG_SMART_BRAKE_SYSTEM_STATUS: u16 = 0x010e;
pub const MSG_BSM_BLIND_SPOT_STATUS: u16 = 0x0110;
pub const MSG_REGEN_CONTROL: u16 = 0x0112;
pub const MSG_PARKING_SENSOR_INFO: u16 = 0x0114;
pub const MSG_HUD_TILT_STATUS: u16 = 0x0115;
pub const MSG_YAW_RATE_BRAKE_CONTROL: u16 = 0x0116;
pub const MSG_HEC_ILLUMINATION_STATUS: u16 = 0x0118;
pub const MSG_EPAS_CONTROL: u16 = 0x0119;
pub const MSG_TRANS_GEAR_ENGINE_INFO: u16 = 0x011a;
pub const MSG_HEC_MULTI_SWITCH_FUEL: u16 = 0x011b;
pub const MSG_EATC_ENGINE_INFO: u16 = 0x011e;
pub const MSG_TPMS_LAMP_CONTROL: u16 = 0x0120;
pub const MSG_ENGINE_CONF: u16 = 0x0121;
pub const MSG_GATEWAY_INFORMATION_1: u16 = 0x0122;
pub const MSG_GCC_TELEMETRY: u16 = 0x0123;
pub const MSG_HEC_DISP_CONFIG: u16 = 0x0124;
pub const MSG_FSC2_CUSTOMIZE_TX: u16 = 0x0127;
pub const MSG_RBCM_CUSTOMIZE_TX: u16 = 0x0129;
pub const MSG_HEC_CUSTOMIZE_TX: u16 = 0x012f;
pub const MSG_CMU_CONTROL: u16 = 0x0131;
pub const MSG_NAVI_COMPASS_SIGNAL: u16 = 0x0132;
pub const MSG_HUD_SETTINGS_TX: u16 = 0x0133;
pub const MSG_HEC_DISP_STATUS: u16 = 0x0134;
pub const MSG_SSU_CUSTOMIZE_TX: u16 = 0x0135;
pub const MSG_HEC_CUSTOMISED_1: u16 = 0x0139;
pub const MSG_RBCM_CUSTOMISED: u16 = 0x013a;
pub const MSG_SSU_CUSTOMISED: u16 = 0x013b;
pub const MSG_FSC2_CUSTOMISED: u16 = 0x013f;
pub const MSG_CLUSTER_WARNINGS: u16 = 0x0143;
pub const MSG_VBS_READY: u16 = 0x0144;
pub const MSG_HUD_NAV_DISPLAY: u16 = 0x0145;
pub const MSG_IELOOP_BARS: u16 = 0x0147;
pub const MSG_IELOOP_TOTALS: u16 = 0x0149;
pub const MSG_TSR_CONTROL: u16 = 0x014f;
pub const MSG_CCM_INFORMATION: u16 = 0x0151;
pub const MSG_DCDC_CONTROL: u16 = 0x0153;
pub const MSG_HUD_LANE_TSR: u16 = 0x0156;
pub const MSG_PCM_WARNING_STATUS_2: u16 = 0x0157;
pub const MSG_POWERTRAIN_WARNINGS: u16 = 0x0158;
pub const MSG_SISS_GROUP: u16 = 0x0159;
pub const MSG_ENGINE_VEHICLE_THROTTLE: u16 = 0x015b;
pub const MSG_SPI_COMM_READY: u16 = 0x0160;
pub const MSG_HUD_BRIGHTNESS_STATUS: u16 = 0x0161;
pub const MSG_FBCM_INFO_GROUP: u16 = 0x0162;
pub const MSG_IGNITION_STATUS_5SEC: u16 = 0x0167;
pub const MSG_PT_BMS_INFO: u16 = 0x0169;
pub const MSG_HEC_CUSTOMISED_2: u16 = 0x016e;
pub const MSG_IDM_CYL_STATE: u16 = 0x0175;
pub const MSG_SMART_KEYLESS_KEY_ID: u16 = 0x0176;
pub const MSG_HUD_CALIBRATION_STATUS: u16 = 0x0177;
pub const MSG_HUD_AUTO_BRIGHT_STATUS: u16 = 0x0178;
pub const MSG_IELOOP_FLOW: u16 = 0x0179;
pub const MSG_AM_VOLUME_MUTE: u16 = 0x0187;
pub const MSG_AM_AUDIO_SETTINGS: u16 = 0x0189;
pub const MSG_RADIO_TUNE_SEEK: u16 = 0x0192;
pub const MSG_TAU_STATUS: u16 = 0x0195;
pub const MSG_RADIO_STATUS: u16 = 0x0196;
pub const MSG_RADIO_CHANNEL: u16 = 0x0198;
pub const MSG_AMP_STATUS_2: u16 = 0x019b;
pub const MSG_AMP_STATUS_1: u16 = 0x019c;
pub const MSG_SOUND_SELECT_STATUS: u16 = 0x019d;
pub const MSG_RADIO_DIRECT_CONTROL: u16 = 0x01a1;
pub const MSG_ENTERTAINMENT_MUTE_STATUS: u16 = 0x01aa;
pub const MSG_AM_SOURCE_SELECT: u16 = 0x01b4;
pub const MSG_GENERIC_VIP_POLL_REQ: u16 = 0x01d5;
pub const MSG_AM_SET_LAST_MODE: u16 = 0x0240;
pub const MSG_AM_GET_LAST_MODE: u16 = 0x0241;
pub const MSG_LAST_MODE_STATUS: u16 = 0x0242;
pub const MSG_AM_SET_VOL_MGR: u16 = 0x0243;
pub const MSG_AM_GET_VOL_MGR: u16 = 0x0244;
pub const MSG_AM_VOL_MGR_STATUS: u16 = 0x0245;

pub const VBS_CMD_PREFIX: u8 = 0xa0;
pub const ATOD_BATTERY_CHANNEL: u8 = 0x03;
/// Zero-speed bias (`100.00 km/h` offset in `0.01 km/h` units: `0x2710` = `0.00 km/h`)
/// used by Mazda Gen-1 Public CAN `0x0100` (`MSG_WHEEL_SPEED`).
pub const WHEEL_SPEED_OFFSET_RAW: u16 = 10_000;
/// Zero-angle bias (`1600.0°` offset in `0.1°` units: `0x3E80` = `0.0°`) used by Ford/Mazda
/// 15-bit `SteWhlComp_An_Est` (`0x0119` bit 0, PID `0xD904`; fault/SNA `>= 0x7FFE`).
pub const STEERING_ANGLE_OFFSET_RAW: u16 = 16_000;
/// Physical steering rack clamp (`±780.0°` = `±7800` in `0.1°` units) for `0xD904`.
pub const STEERING_ANGLE_MAX_ABS_X10: i32 = 7_800;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying diagnostic
/// running status (`p[2..=3]`), ignition-on timer (`p[4..=5]` `u16 LE`, `1 s/LSB`; SNA `0xFFFF`),
/// and battery state-of-charge (`p[6]`) (`payload[0..2] == [0x00, 0xBF]`, `len >= 7`).
pub const GCC_SUBOP_DIAG_IG_TIMER: u16 = 0xbf00;
/// `0x0123` sub-opcode carrying destination market (`p[2]`) and drive type (`p[3]`) (`len >= 4`).
pub const GCC_SUBOP_DEST_DRIVE: u16 = 0xbf01;
/// `0x0123` sub-opcode carrying ABS/DSC chassis trim (`len >= 8`).
pub const GCC_SUBOP_CHASSIS_DSC: u16 = 0xbf02;
/// `0x0123` sub-opcode carrying exterior lighting & liftgate trim (`len >= 6`).
pub const GCC_SUBOP_LIGHT_LIFTGATE: u16 = 0xbf03;
/// `0x0123` sub-opcode carrying EPAS and Parking Sensor Module (`p[7]`) trim (`len >= 12`).
pub const GCC_SUBOP_EPAS_PSM: u16 = 0xbf04;
/// `0x0123` sub-opcode carrying PCS / MRCC (`p[2]`) trim (`len >= 9`).
pub const GCC_SUBOP_PCS_MRCC: u16 = 0xbf05;
/// `0x0123` sub-opcode carrying FSC (`p[2]`), RVM (`p[3]`), and LKA (`p[8]`) trim (`len >= 10`).
pub const GCC_SUBOP_FSC_RVM_LKA: u16 = 0xbf06;
/// `0x0123` sub-opcode carrying ACU and Blind-Spot Monitoring (`p[6]`) trim (`len >= 11`).
pub const GCC_SUBOP_ACU_BSM: u16 = 0xbf07;
/// `0x0123` sub-opcode carrying HVAC / EATC equipment trim (`len >= 7`).
pub const GCC_SUBOP_HVAC_EATC: u16 = 0xbf08;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying as-built
/// ASC (`p[2]`) and ICA (`p[7]`, `4 | 5` = Gen-2 camera-based SCBS) types
/// (`payload[0..2] == [0x09, 0xBF]`, `len >= 12`).
pub const GCC_SUBOP_ASC_ICA: u16 = 0xbf09;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying as-built
/// i-ELOOP (`REGEN_Types`), Bose amp (`AMP_Types`), and mild-hybrid (`BISG_Types`) flags
/// (`payload[0..2] == [0x10, 0xBF]`, `len >= 14`).
pub const GCC_SUBOP_REGEN_AMP_ROOF: u16 = 0xbf10;
/// `0x0123` sub-opcode carrying paginated CMU connectivity/camera/DriverID UI config
/// (`p[2] == 0x01`, `len >= 16`; `p[2] == 0x11`, `len >= 12`).
pub const GCC_SUBOP_CMU_CONNECTIVITY: u16 = 0xbf11;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying global runtime
/// (`0.1 s/LSB` deciseconds), power mode, and coarse `250 mV`-step CAN supply voltage
/// (`payload[0..2] == [0x00, 0xC0]`).
pub const GCC_SUBOP_RUNTIME_VOLTAGE: u16 = 0xc000;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying total odometer
/// (`u32 LE` km) and outside ambient temperature (`b6 - 40` °C) (`payload[0..2] == [0x01, 0xC0]`).
pub const GCC_SUBOP_ODOMETER_AMBIENT: u16 = 0xc001;
/// Little-endian 16-bit sub-opcode inside `0x0123` (`MSG_GCC_TELEMETRY`) carrying vehicle model,
/// body style, gearbox, steering side, and `EngineFuelCap` at `payload[5]`
/// (`payload[0..2] == [0x03, 0xC1]`, `len >= 9`).
pub const GCC_SUBOP_VEHICLE_SPEC: u16 = 0xc103;
/// `0x0123` sub-opcode carrying factory tire circumference in millimeters (`u16 LE p[2..=3]`, `len >= 4`).
pub const GCC_SUBOP_TIRE_CIRCUMFERENCE: u16 = 0xc104;

/// Decoded 20-byte VIP SPI message (stack-allocated, zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VipMessage {
    pub msg_id: u16,
    pub len: u8,
    pub payload: [u8; 16],
}

impl VipMessage {
    pub const fn new(msg_id: u16, data: &[u8]) -> Self {
        let mut payload = [0u8; 16];
        let n = if data.len() > 16 { 16 } else { data.len() };
        let mut i = 0;
        while i < n {
            payload[i] = data[i];
            i += 1;
        }
        Self {
            msg_id,
            len: n as u8,
            payload,
        }
    }

    #[inline]
    pub fn payload_slice(&self) -> &[u8] {
        &self.payload[..usize::from(self.len).min(16)]
    }

    /// Format this VIP frame as compact `<msgid_hex>:<payload_hex>` (e.g. `0187:a04d0201`)
    /// for flight-recorder wire telemetry.
    pub fn format_wire_hex(&self) -> String {
        format!(
            "{:04x}:{}",
            self.msg_id,
            mzdd_core::bus::format_hex_bytes(self.payload_slice())
        )
    }

    pub fn encode(&self) -> [u8; VIP_FRAME_LEN] {
        let mut frame = [0u8; VIP_FRAME_LEN];
        let id_bytes = self.msg_id.to_le_bytes();
        frame[0] = id_bytes[0];
        frame[1] = id_bytes[1];
        let n = usize::from(self.len).min(16);
        frame[2] = n as u8;
        frame[3..3 + n].copy_from_slice(&self.payload[..n]);
        let mut sum: u8 = 0;
        for &b in &frame[..19] {
            sum = sum.wrapping_add(b);
        }
        frame[19] = sum;
        frame
    }

    pub const fn empty(msg_id: u16) -> Self {
        Self::new(msg_id, &[])
    }

    pub const fn ascii_bool(msg_id: u16, enabled: bool) -> Self {
        Self::new(msg_id, &[if enabled { b'1' } else { b'0' }])
    }
}

/// Exact ordered Mazda Gen-1 VIP SPI cold-boot / hot-kexec startup handshake frames
/// (verified against stock `/jci/vim/vim_app` and live bench/vehicle captures):
/// 1. `MSG_HB_RESP` (`0x0030`, empty) — feeds the VIP watchdog first on hot-kexec
/// 2. `MSG_POWER_HOLD` (`0x0043`, `"1"`)
/// 3. `MSG_MAP_NORMAL_MODE` (`0x0050`, `"1"`)
/// 4. `MSG_MAP_POWERDOWN_READY` (`0x0051`, `"0"`)
/// 5. `MSG_SYS_HELLO` (`0x0002`, empty)
/// 6. `MSG_SPI_COMM_READY` (`0x0160`, empty)
pub const fn startup_handshake_messages() -> [VipMessage; 6] {
    [
        VipMessage::empty(MSG_HB_RESP),
        VipMessage::ascii_bool(MSG_POWER_HOLD, true),
        VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, false),
        VipMessage::empty(MSG_SYS_HELLO),
        VipMessage::empty(MSG_SPI_COMM_READY),
    ]
}

/// Translate a board-neutral [`HwBusCommand`] into its exact Mazda Gen-1 20-byte [`VipMessage`].
pub fn encode_hw_command(cmd: HwBusCommand) -> VipMessage {
    match cmd {
        HwBusCommand::PowerHold(en) => VipMessage::ascii_bool(MSG_POWER_HOLD, en),
        HwBusCommand::MicPower(en) => VipMessage::ascii_bool(MSG_MIC_PWR_EN, en),
        HwBusCommand::CameraPower(en) => VipMessage::ascii_bool(MSG_CAM_PWR_EN, en),
        HwBusCommand::NormalMode => VipMessage::ascii_bool(MSG_MAP_NORMAL_MODE, true),
        HwBusCommand::PowerdownReady => VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true),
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
            // Real-car Wave 18A vs Wave 19 Bose hardware proof (`realcar-wave19-logs/boot-001`
            // `mzdd-flight-recorder.txt:55-70`):
            // - `0x01 = InterruptOff`
            // - `0x02 = InterruptOn` (Bose locks physical volume knob strictly to `AMP_NAVI_VOL`
            //   while leaving `Media` untouched, and applies Bose's single hardware duck on Ch 1
            //   Right while Ch 0 Left carries Nav via `SetNavSplit` 20 ms pre-split!).
            // - `0x03 = InterruptDuckingOff` caused Bose to drop `n1 -> n0` on physical knob turn
            //   and adjust `Media` instead of `Nav`.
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
        HwBusCommand::TauEq { param, value } => {
            // Stock `libjcimod_am` `VBS_AM_SetAudioProfile_svc` (`0x4704..0x4e54`) + 517/517 live
            // Bose `0x019C` captures: Bass/Treble (`-6..=+6`) and Fade/Balance (`-8..=+8`) are
            // signed two's-complement `i8` centered at `0`; ASL (`0x34`) is unsigned `0..=7`;
            // Centerpoint (`0x83`) and AudioPilot (`0x84`) use `1 = Off`, `2 = On`.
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
        HwBusCommand::RadioDirectTune { band, freq_khz } => {
            // Stock `libjcimod_radio` `FMfreqStepConversion`/`AMfreqStepConversion` +
            // `DirectControl_svc` (`0x16ac4`, `0x17028`): 1-based step (`+ 1`) and
            // `sub_band = 0x00` for BOTH US FM and US AM (`0x01` is EU/China AM LW).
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
        HwBusCommand::RadioSeek { up } => VipMessage::new(
            MSG_RADIO_TUNE_SEEK,
            &[VBS_CMD_PREFIX, 0x03, if up { 0x01 } else { 0x02 }],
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
        } => {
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
        HwBusCommand::HudNavStreetPage {
            page_info,
            sync_bit,
            chars,
        } => {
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
        HwBusCommand::HudClearLanes => {
            VipMessage::new(MSG_HUD_LANE_TSR, &[0xfe, 0x62, 0, 0, 0, 0, 0, 0, 0, 0])
        }
        HwBusCommand::MaintenanceAction(act) => match act.kind() {
            Ok(MaintenanceActionKind::PollEngineConf) => {
                VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x21, 0x01])
            }
            // CRITICAL SAFETY INVARIANT (Stock `libjcimod_vwm:0x16324`, `svcjcivwm:0x31540`):
            // `0x03` = Reset Flexible Oil Life; `0x01` disables Flexible Oil Monitor (Fixed mode)!
            // Always hardcode `0x03` here regardless of `act.value_u8`.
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
            // Unreachable via MzdCoreEngine (which rejects unknown actions fail-closed),
            // fall back to read-only EngineConf poll rather than transmitting a write.
            Err(_) => VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x21, 0x01]),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipFrame {
    Idle,
    Ack,
    Nack,
    Data(VipMessage),
    InvalidChecksum,
}

impl VipFrame {
    pub fn decode(raw: &[u8; VIP_FRAME_LEN]) -> Self {
        if raw[0] == 0x00 && raw[1] == 0x00 && raw[2] == 0x00 {
            return Self::Idle;
        }
        if raw[0] == 0xc1 && raw[1] == 0x03 {
            return Self::Ack;
        }
        if raw[0] == 0xc2 && raw[1] == 0x03 {
            return Self::Nack;
        }
        let mut sum: u8 = 0;
        for &b in &raw[..19] {
            sum = sum.wrapping_add(b);
        }
        if sum != raw[19] {
            return Self::InvalidChecksum;
        }
        let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
        let len = raw[2].min(16);
        let mut payload = [0u8; 16];
        payload[..usize::from(len)].copy_from_slice(&raw[3..3 + usize::from(len)]);
        Self::Data(VipMessage {
            msg_id,
            len,
            payload,
        })
    }
}

pub fn parse_continuation_pid_mask(data: &[u8]) -> Option<(u16, usize)> {
    let b0 = *data.first()?;
    if (b0 & 0x80) != 0 {
        let b1 = *data.get(1)?;
        // Verified against Stock `MODCAN_GetDataTwoPIDMask @ 0x9550..0x9b68`:
        // `b0` bits `0..7` carry PIDs `0..=6` (bit 7 is continuation) and all 8 bits of `b1`
        // carry PIDs `7..=14` (15-bit mask total).
        Some((u16::from(b0 & 0x7f) | (u16::from(b1) << 7), 2))
    } else {
        Some((u16::from(b0 & 0x7f), 1))
    }
}

#[inline]
const fn decode_amp_bool_flag(val: u8) -> Option<bool> {
    match val {
        0 => Some(false),
        1 => Some(true),
        _ => None, // SNA (e.g. 0xFF) or invalid
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus2 {
    pub event_mute: Option<bool>,
    pub sw_mute: Option<bool>,
    pub system_mute: Option<bool>,
    pub bthf_vol_active: Option<bool>,
    pub ringtone_vol_active: Option<bool>,
    pub navi_vol_active: Option<bool>,
    pub volume: Option<u8>,
}

impl AmpStatus2 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut out = Self::default();
        for bit in 0u16..12 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    // Verified against 411/411 real-car Bose 0x019b frames across Drives 7/8/9a &
                    // Wave 18A: mask is `ff 1f` (0x0FFF, all 12 bits present). Bits 0/1/2 are mute
                    // booleans; bits 5/6/7 (`AMP_BTHF_VOL`, `AMP_RINGTONE_VOL`, `AMP_NAVI_VOL`) are
                    // 1-byte boolean active-group flags (`0=inactive`, `1=active`, other=SNA); bit 11
                    // (`AMP_VOL`) carries the single shared `0..=63` volume of the active group.
                    0 => out.event_mute = decode_amp_bool_flag(val),
                    1 => out.sw_mute = decode_amp_bool_flag(val),
                    2 => out.system_mute = decode_amp_bool_flag(val),
                    5 => out.bthf_vol_active = decode_amp_bool_flag(val),
                    6 => out.ringtone_vol_active = decode_amp_bool_flag(val),
                    7 => out.navi_vol_active = decode_amp_bool_flag(val),
                    11 if val <= AMP_MAX_VOLUME => out.volume = Some(val),
                    _ => {}
                }
            }
        }
        Some(out)
    }

    pub const fn to_snapshot(&self) -> AmpStatus2Snapshot {
        AmpStatus2Snapshot {
            event_mute: self.event_mute,
            sw_mute: self.sw_mute,
            system_mute: self.system_mute,
            bthf_vol_active: self.bthf_vol_active,
            ringtone_vol_active: self.ringtone_vol_active,
            navi_vol_active: self.navi_vol_active,
            volume: self.volume,
            raw_len: 0,
            raw_payload: [0u8; 16],
        }
    }

    /// Stateless single-frame active group resolution (`Nav > Call > Voice > Media`).
    /// Full stateful partial-mask sticky tracking lives in `AudioController::on_amp_status2`.
    pub const fn resolve_stream(&self) -> AudioStream {
        if matches!(self.navi_vol_active, Some(true)) {
            AudioStream::Nav
        } else if matches!(self.bthf_vol_active, Some(true)) {
            AudioStream::Call
        } else if matches!(self.ringtone_vol_active, Some(true)) {
            AudioStream::Voice
        } else {
            AudioStream::Media
        }
    }
}

/// Decoded Mazda Gen-1 Private CAN `0x019c` (`MSG_AMP_STATUS_1`) 8-PID amp & EQ status frame.
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x1646c`, `libjcimod_am @ 0x9960..0xaca4`)
/// and live Bose Mazda3 captures (`ff 01 01 01 01 00 ff 00 00 00`):
/// - `b0` (`0xA0B4`): AudioPilot (`0=off, 1=on`)
/// - `b1` (`0xA0B5`): Centerpoint (`0=off, 1=on`)
/// - `b2` (`0xA0B6`): Bose external amp flag (`0=Standard, 1=Bose`)
/// - `b3` (`0xA0A8`): Bass (`i8 -6..=+6`)
/// - `b4` (`0xA0A9`): Treble (`i8 -6..=+6`)
/// - `b5` (`0xA0AA`): Balance (`i8 -8..=+8`)
/// - `b6` (`0xA0AB`): Fade (`i8 -8..=+8`)
/// - `b7` (`0xA0AC`): Non-Bose SpeedVolume / ALC (`u8 0..=7`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus1 {
    pub audiopilot: Option<bool>,
    pub centerpoint: Option<bool>,
    pub bose_amp: Option<bool>,
    pub bass: Option<i8>,
    pub treble: Option<i8>,
    pub balance: Option<i8>,
    pub fade: Option<i8>,
    pub speed_volume: Option<u8>,
}

impl AmpStatus1 {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        let mut st = Self::default();
        for bit in 0u16..8 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 => st.audiopilot = decode_amp_bool_flag(val),
                    1 => st.centerpoint = decode_amp_bool_flag(val),
                    2 => st.bose_amp = decode_amp_bool_flag(val),
                    3 => {
                        let v = val as i8;
                        st.bass = AudioEqParam::Bass.is_valid(v).then_some(v);
                    }
                    4 => {
                        let v = val as i8;
                        st.treble = AudioEqParam::Treble.is_valid(v).then_some(v);
                    }
                    5 => {
                        let v = val as i8;
                        st.balance = AudioEqParam::Balance.is_valid(v).then_some(v);
                    }
                    6 => {
                        let v = val as i8;
                        st.fade = AudioEqParam::Fade.is_valid(v).then_some(v);
                    }
                    7 => {
                        st.speed_volume = (val <= 7).then_some(val);
                    }
                    _ => {}
                }
            }
        }
        Some(st)
    }

    pub const fn to_snapshot(&self) -> AmpStatus1Snapshot {
        AmpStatus1Snapshot {
            audiopilot: self.audiopilot,
            centerpoint: self.centerpoint,
            bose_amp: self.bose_amp,
            bass: self.bass,
            treble: self.treble,
            balance: self.balance,
            fade: self.fade,
            speed_volume: self.speed_volume,
        }
    }
}

pub fn decode_amp_status_1_bose(payload: &[u8]) -> Option<bool> {
    AmpStatus1::decode(payload).and_then(|st| st.bose_amp)
}

/// Decode Mazda Gen-1 Public CAN `0x0124` (`MSG_HEC_DISP_CONFIG`, 2-byte continuation PID mask,
/// 16 B on full mask `ff 3f` = 13 PIDs with bit 9 `u16 LE` cumulative fuel).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x28ad4..0x28b50`) and 48/48 live-car
/// frames (`ff 3f 04 02 00 02 00 00 0e 01 01 19 03 00 01 00`):
/// - `b1` (`payload[3]`): `DistncUnitCnfg_D_Init` (`0=unconfigured, 1=km, 2=mi`)
/// - `b2` (`payload[4]`): `DistncUnit_Actl` (`0=editable, 1=inhibited`)
/// - `b3` (`payload[5]`): `TempUnitCnfg_D_Init` (`0=unconfigured, 1=°C, 2=°F`)
/// - `b4` (`payload[6]`): `TempUnit_Actl` (`0=editable, 1=inhibited`)
/// - `b5` (`payload[7]`): `AvgFuelEco_Rst_HEC` (`0/1` cluster trip-A avg-fuel reset)
/// - `b6` (`payload[8]`): `HUD_Tilt_Level` (`1..=27`, `height = 14 - wire`; live `0x0e = 14 -> 0`)
/// - `b7` (`payload[9]`): `HUD_Equip_B_Status` (`0=Not equipped, 1=Equipped`)
/// - `b9` (`payload[11..13]`): `CmltAvlFuelE_D_HEC` (`u16 LE`, `0.01 L/100km`, NOT HUD brightness!)
/// - `b11` (`payload[14]`): `HUD_VERSION_D_STATUS` (`0=Lane Table A, !=0=Lane Table B`)
/// - `b12` (`payload[15]`): `HUD_Rotation_Level` (`0..=6`, `tilt = wire - 3`; WHUD/J78 only)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecDispConfigFrame {
    pub dist_unit_cfg: Option<u8>,
    pub dist_unit_actl: Option<u8>,
    pub temp_unit_cfg: Option<u8>,
    pub temp_unit_actl: Option<u8>,
    pub avg_fuel_rst_hec: Option<bool>,
    pub hud_height_raw: Option<u8>,
    pub hud_equipped: Option<bool>,
    pub cluster_avg_fuel_raw: Option<u16>,
    pub hud_version_status: Option<u8>,
    pub hud_rotation_raw: Option<u8>,
}

impl HecDispConfigFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        const BIT_WIDTHS: [usize; 13] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 1, 1, 1];
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for (bit, &width) in BIT_WIDTHS.iter().enumerate() {
            if (mask & (1u16 << bit)) != 0 {
                let slice = payload.get(idx..idx + width)?;
                idx += width;
                match bit {
                    1 => {
                        let v = slice[0];
                        out.dist_unit_cfg = (v <= 2).then_some(v);
                    }
                    2 => {
                        let v = slice[0];
                        out.dist_unit_actl = (v != 0xff).then_some(v);
                    }
                    3 => {
                        let v = slice[0];
                        out.temp_unit_cfg = (v <= 2).then_some(v);
                    }
                    4 => {
                        let v = slice[0];
                        out.temp_unit_actl = (v != 0xff).then_some(v);
                    }
                    5 => out.avg_fuel_rst_hec = decode_amp_bool_flag(slice[0]),
                    6 => {
                        let v = slice[0];
                        out.hud_height_raw = (1..=27).contains(&v).then_some(v);
                    }
                    7 => out.hud_equipped = decode_amp_bool_flag(slice[0]),
                    9 => {
                        let v = u16::from_le_bytes([slice[0], slice[1]]);
                        out.cluster_avg_fuel_raw = (v != 0xffff).then_some(v);
                    }
                    11 => {
                        let v = slice[0];
                        out.hud_version_status = (v != 0xff).then_some(v);
                    }
                    12 => {
                        let v = slice[0];
                        out.hud_rotation_raw = (v <= 6).then_some(v);
                    }
                    _ => {}
                }
            }
        }
        if out.dist_unit_cfg.is_none()
            && out.dist_unit_actl.is_none()
            && out.temp_unit_cfg.is_none()
            && out.temp_unit_actl.is_none()
            && out.avg_fuel_rst_hec.is_none()
            && out.hud_height_raw.is_none()
            && out.hud_equipped.is_none()
            && out.cluster_avg_fuel_raw.is_none()
            && out.hud_version_status.is_none()
            && out.hud_rotation_raw.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decode Mazda Gen-1 Public CAN `0x0134` (`MSG_HEC_DISP_STATUS`, 2-byte continuation PID mask,
/// 14 B on full mask `ff 1f` = 12 × 1 B PIDs).
///
/// Verified against Stock `74.00.324A` (`MODCAN_GetDataTwoPIDMask @ 0x9550..0x9b68`, `0x28b9c..0x29680`)
/// and 25/25 live-car frames (`ff 1f 00 00 00 00 00 00 00 00 01 00 00 00`):
/// - `b8` (`payload[1] & 0x02`, `payload[10]` on full mask): `HUD_ACTIVE_B` (`0=inactive, 1=active`)
/// - `b9` (`payload[1] & 0x04`, `payload[11]` on full mask): `MULTIDISPLD_HUD_TYPE` (`0=Mono, 1=Color, 2=J78`)
/// - `b11` (`payload[1] & 0x10`, `payload[13]` on full mask): `AVGFUELUNITCNFG_D_INIT` (fuel unit config)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecDispStatusFrame {
    pub hud_active: Option<bool>,
    pub hud_type: Option<u8>,
    pub fuel_unit_cfg: Option<u8>,
}

impl HecDispStatusFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..12 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    8 => out.hud_active = decode_amp_bool_flag(val),
                    9 => out.hud_type = (val != 0xff).then_some(val),
                    11 => out.fuel_unit_cfg = (val != 0xff).then_some(val),
                    _ => {}
                }
            }
        }
        if out.hud_active.is_none() && out.hud_type.is_none() && out.fuel_unit_cfg.is_none() {
            return None;
        }
        Some(out)
    }
}

/// Decode Mazda Gen-1 `0x0195` (`MSG_TAU_STATUS`, CAN0 `0x411[4..5]`, 1-byte mask `0x7f`).
///
/// Verified against `vip.bin @ 0x0efef8`, `libjcimod_can @ 0x147e0`, and 49/49 real-car frames
/// (`7f 00 01 01 01 00 00 00`). Rejects empty payloads, continuation-bit masks (`0x80`), zero
/// masks, or truncated payloads shorter than `1 + (mask & 0x7f).count_ones()`.
pub fn decode_tau_status(payload: &[u8]) -> Option<TauStatusSnapshot> {
    let mask = *payload.first()?;
    if (mask & 0x80) != 0 || (mask & 0x7f) == 0 {
        return None;
    }
    let needed = 1 + (mask & 0x7f).count_ones() as usize;
    if payload.len() < needed {
        return None;
    }
    let mut idx = 1usize;
    let mut slots = [None; 7];
    for (bit, slot) in slots.iter_mut().enumerate() {
        if (mask & (1u8 << bit)) != 0 {
            *slot = Some(payload[idx]);
            idx += 1;
        }
    }
    Some(
        TauStatusSnapshot {
            tau_type: slots[0],
            dest_code: slots[1],
            xm_config: slots[2],
            connect_standby: slots[3],
            rses_connect: slots[4],
            aux_connect: slots[5],
            dab_config: slots[6],
            ..TauStatusSnapshot::default()
        }
        .with_raw(payload),
    )
}

/// Decode Mazda Gen-1 `0x019D` (`MSG_SOUND_SELECT_STATUS`, CAN0 `0x419`, 4 B `[0x01, active_src, interrupt_idx, ducking_state]`).
///
/// Verified against `vip.bin @ 0x0f27a4` & `0x0f6168`, `libjcimod_can @ 0x135ec`, and 51/51
/// real-car frames (`01 10 00 00` = `CMUMEDIA`). Rejects truncated payloads (`< 4 B`),
/// continuation masks (`0x80`), or masks without bit 0 (`0x01`).
pub fn decode_sound_select_status(payload: &[u8]) -> Option<SoundSelectStatusSnapshot> {
    if payload.len() < 4 {
        return None;
    }
    let mask = payload[0];
    if (mask & 0x80) != 0 || (mask & 0x01) == 0 {
        return None;
    }
    Some(
        SoundSelectStatusSnapshot {
            active_src: payload[1],
            interrupt_idx: payload[2],
            ducking_state: payload[3],
            ..SoundSelectStatusSnapshot::default()
        }
        .with_raw(&payload[..4]),
    )
}

/// Decode VIP VolMgr prompt-volume snapshot `0x0245` (`[bthf_vol, ringtone_vol, navi_vol]`).
/// Rejects truncated payloads (`< 3 B`) or any out-of-range / SNA slot (`> AMP_MAX_VOLUME = 63`).
pub fn decode_vol_mgr_status(payload: &[u8]) -> Option<(u8, u8, u8)> {
    if payload.len() < 3 {
        return None;
    }
    let bthf = payload[0];
    let ringtone = payload[1];
    let navi = payload[2];
    if bthf > AMP_MAX_VOLUME || ringtone > AMP_MAX_VOLUME || navi > AMP_MAX_VOLUME {
        return None;
    }
    Some((bthf, ringtone, navi))
}

/// Decoded Mazda Gen-1 Public CAN `0x0100` (`MSG_WHEEL_SPEED`) 4-wheel speed frame.
///
/// Wire layout (9 bytes when all 4 wheels present):
/// `[mask, fl_lo, fl_hi, fr_lo, fr_hi, rl_lo, rl_hi, rr_lo, rr_hi]`
/// where bits `0..=3` of `mask` select FL/FR/RL/RR and each `u16 LE` value encodes
/// `(raw - 10_000) * 0.01 km/h` (`0x2710` = `0.00 km/h`; `0xFFFF` or `< 10_000` is SNA/invalid).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WheelSpeedFrame {
    pub front_left_kph_x100: Option<u16>,
    pub front_right_kph_x100: Option<u16>,
    pub rear_left_kph_x100: Option<u16>,
    pub rear_right_kph_x100: Option<u16>,
}

impl WheelSpeedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()? & 0x0f;
        if mask == 0 {
            return None;
        }
        let needed = 1 + 2 * (mask.count_ones() as usize);
        if payload.len() < needed {
            return None;
        }
        let mut idx = 1usize;
        let mut wheels = [None; 4];
        let mut valid_count = 0u8;
        for (bit, slot) in wheels.iter_mut().enumerate() {
            if (mask & (1u8 << bit)) != 0 {
                let raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
                idx += 2;
                if raw != 0xffff && raw >= WHEEL_SPEED_OFFSET_RAW {
                    *slot = Some(raw - WHEEL_SPEED_OFFSET_RAW);
                    valid_count += 1;
                }
            }
        }
        if valid_count == 0 {
            return None;
        }
        Some(Self {
            front_left_kph_x100: wheels[0],
            front_right_kph_x100: wheels[1],
            rear_left_kph_x100: wheels[2],
            rear_right_kph_x100: wheels[3],
        })
    }

    /// Mean speed across all valid wheels, rounded to `0.1 km/h` (`speed_kph_x10`).
    pub fn speed_kph_x10(&self) -> u16 {
        let mut sum: u32 = 0;
        let mut count: u32 = 0;
        for w in [
            self.front_left_kph_x100,
            self.front_right_kph_x100,
            self.rear_left_kph_x100,
            self.rear_right_kph_x100,
        ]
        .into_iter()
        .flatten()
        {
            sum += u32::from(w);
            count += 1;
        }
        if count == 0 {
            return 0;
        }
        let avg_x100 = (sum + count / 2) / count;
        ((avg_x100 + 5) / 10).min(u32::from(u16::MAX)) as u16
    }
}

/// Decode Mazda Gen-1 VIP `0x00E0` (`MSG_CAN_DAY_MODE`) payload byte 0 into `night_mode`.
///
/// Stock `74.00.324A` (`vim_app` -> `lvds_service::LVDS_getBrightnessModeCAN`) and 173/173
/// live-vehicle paired `0x00E0`/`0x0118` captures: `bit 0 == 1` is `BrightMode_Day`
/// (`night_mode = false`), `bit 0 == 0` is `BrightMode_Night` (`night_mode = true`).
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

/// Decode Mazda Gen-1 VIP `0x00E2` (`MSG_CAN_IGNITION`) 1-bit boolean payload byte 0.
///
/// Stock `74.00.324A` (`vim_app` `GPIOMON_ProcessEvent:1fb94`, `cmp r3, #1`) and 27/27 real-car
/// frames confirm `0x00E2` is a 1-bit boolean (`bit 0 == 1` Ignition ON -> `IgnitionState::Run`,
/// `bit 0 == 0` Ignition OFF -> `IgnitionState::Off`), NOT a 4-state key-position enum.
#[inline]
pub const fn decode_can_ignition(b0: u8) -> IgnitionState {
    if (b0 & 0x01) != 0 {
        IgnitionState::Run
    } else {
        IgnitionState::Off
    }
}

/// Decode Mazda Gen-1 HEC `0x0118[9]` (`ignition_ctrl_raw`) into normalized [`IgnitionState`].
///
/// Verified across 31 real-car drives (`454` `0x0118` frames) + Stock `74.00.324A`
/// (`VBS_BCM_IgnitionControl_Status`):
/// - `0` -> `Off`
/// - `2` -> `Acc`
/// - `4` -> `Run` (ignition ON, engine stopped: `371/371` frames at `0 RPM`)
/// - `5` -> `Run` (ignition ON, engine running: `83/83` frames at `592..1920 RPM`)
/// - `6` -> `Start` (cranking / starter engaged)
/// - Other / SNA -> `None`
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

/// Decoded Mazda Gen-1 Public CAN `0x0118` (`MSG_HEC_ILLUMINATION_STATUS`, 11 bytes).
///
/// Carries HEC instrument-cluster illumination, parking brake, SCBS, ignition control, and
/// un-debounced CAN reverse-lamp status:
/// - `payload[0]`: PID bitmask (`0x1F` on live vehicles; bit 0 required)
/// - `payload[1]`: raw un-debounced CAN reverse-lamp status (leads VIP `0x00C0[3]` by ~430 ms and
///   pulses 37–59 ms while sweeping an automatic shifter through R — NEVER feed into `ReverseRaw`!)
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
    pub reverse_lamp: bool,
    pub parking_brake: bool,
    pub headlights_active: bool,
    pub dimmer_pct: u8,
    pub dimmer_cancel: bool,
    pub scbs_enabled: bool,
    pub oil_dtr_flag: bool,
    pub ignition_ctrl_raw: u8,
    pub cs_denied_by_monitor: bool,
}

impl HecIlluminationStatus {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 11 {
            return None;
        }
        let mask = payload[0];
        if (mask & 0x01) == 0 {
            return None;
        }
        Some(Self {
            reverse_lamp: payload[1] != 0,
            parking_brake: payload[2] != 0,
            headlights_active: payload[3] != 0,
            dimmer_pct: payload[4].min(100),
            dimmer_cancel: payload[5] != 0,
            scbs_enabled: payload[6] != 0,
            oil_dtr_flag: payload[7] != 0,
            ignition_ctrl_raw: payload[9],
            cs_denied_by_monitor: payload[10] != 0,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x011A` (`MSG_TRANS_GEAR_ENGINE_INFO`).
///
/// Uses a 1-byte PID bitmask at `payload[0]`:
/// - `bit 0` (`0x01`, 4 bytes): `[engine_load, fault_status, neutral_switch, clutch_switch]`
/// - `bit 1` (`0x02`, 8 bytes): `[od_hold_sport, od_flash, telltale_flash, quick_manual,
///   gear_pos_trg, gear_display_mode, desired_gear, change_lever_pos]`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransGearFrame {
    pub engine_load: Option<u8>,
    pub neutral_switch: Option<bool>,
    pub clutch_switch: Option<bool>,
    pub gear_pos_trg: Option<u8>,
    pub desired_gear: Option<u8>,
    pub lever_pos_raw: Option<u8>,
    pub lever_gear: VehicleGear,
}

impl TransGearFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x03) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        if (mask & 0x01) != 0 {
            let blk = payload.get(idx..idx + 4)?;
            out.engine_load = Some(blk[0]);
            out.neutral_switch = Some(blk[2] != 0);
            out.clutch_switch = Some(blk[3] != 0);
            idx += 4;
        }
        if (mask & 0x02) != 0 {
            let blk = payload.get(idx..idx + 8)?;
            out.gear_pos_trg = Some(blk[4]);
            out.desired_gear = Some(blk[6]);
            let lever = blk[7];
            out.lever_pos_raw = Some(lever);
            out.lever_gear = match lever {
                1 => VehicleGear::Park,
                2 => VehicleGear::Reverse,
                3 => VehicleGear::Neutral,
                4 => VehicleGear::Drive,
                5 | 6 => VehicleGear::Low,
                _ => VehicleGear::Unknown,
            };
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x015B` (`MSG_ENGINE_VEHICLE_THROTTLE`, 12 bytes).
///
/// Verified across `1,428` live car frames (`mask = 0x2F`, `len = 12`):
/// - `payload[0]`: PID bitmask (`(mask & 0x0F) == 0x0F`, live `0x2F`)
/// - `payload[1..3]` (`u16 LE`): `pcm_speed_kph_x100` (`raw * 0.01 km/h`; SNA `>= 0xFFFE`)
/// - `payload[3..5]` (`u16 LE`): `rpm_raw` -> `rpm = raw * 2` (SNA `>= 0xFFFE`)
/// - `payload[5..7]` (`u16 LE`): `accel_pedal_raw` (SNA `>= 0xFFFE`)
/// - `payload[7]`: `accel_pedal_qf` (`3` = valid on live car)
/// - `payload[11]`: `speed_qf` (`3` = valid on live car)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineVehicleThrottleFrame {
    pub pcm_speed_kph_x100: Option<u16>,
    pub rpm: Option<u16>,
    pub accel_pedal_raw: Option<u16>,
    pub accel_pedal_qf: u8,
    pub speed_qf: u8,
}

impl EngineVehicleThrottleFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 12 {
            return None;
        }
        let mask = payload[0];
        if (mask & 0x0f) != 0x0f {
            return None;
        }
        let spd_raw = u16::from_le_bytes([payload[1], payload[2]]);
        let rpm_raw = u16::from_le_bytes([payload[3], payload[4]]);
        let ped_raw = u16::from_le_bytes([payload[5], payload[6]]);
        let pcm_speed_kph_x100 = (spd_raw < 0xfffe).then_some(spd_raw);
        let rpm = (rpm_raw < 0xfffe).then_some(rpm_raw.saturating_mul(2));
        let accel_pedal_raw = (ped_raw < 0xfffe).then_some(ped_raw);
        if pcm_speed_kph_x100.is_none() && rpm.is_none() && accel_pedal_raw.is_none() {
            return None;
        }
        Some(Self {
            pcm_speed_kph_x100,
            rpm,
            accel_pedal_raw,
            accel_pedal_qf: payload[7],
            speed_qf: payload[11],
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            engine_rpm: self.rpm,
            pcm_speed_kph_x100: self.pcm_speed_kph_x100,
            accel_pedal_raw: self.accel_pedal_raw,
            coolant_temp_c: None,
            baro_kpa: None,
            odometer_km: None,
            ambient_temp_c: None,
            can_battery_mv: None,
            fuel_level_raw: None,
            steering_torque: None,
            epas_assist_power: None,
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0107` (`MSG_POWERTRAIN_DATA`, 5 bytes).
///
/// Verified across `3,694` live car frames (`mask = 0x0F`, `len = 5`):
/// - `payload[0]`: PID bitmask (`(mask & 0x0F) == 0x0F`)
/// - `payload[1]`: `coolant_raw` -> `coolant_temp_c = i16::from(raw) - 40` °C (SNA `0xFF`)
/// - `payload[2]`: rolling odometer pulse counter (`0..=255`)
/// - `payload[3]`: fuel injection pulse counter (`0..=255`)
/// - `payload[4]`: `baro_raw` -> `baro_kpa = u16::from(raw) * 2` kPa (SNA `0x00`/`0xFF`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerTrainDataFrame {
    pub coolant_temp_c: Option<i16>,
    pub odo_roll_count: u8,
    pub fuel_pulse: u8,
    pub baro_kpa: Option<u16>,
}

impl PowerTrainDataFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 5 {
            return None;
        }
        let mask = payload[0];
        if (mask & 0x0f) != 0x0f {
            return None;
        }
        let coolant_raw = payload[1];
        let baro_raw = payload[4];
        Some(Self {
            coolant_temp_c: (coolant_raw != 0xff).then_some(i16::from(coolant_raw) - 40),
            odo_roll_count: payload[2],
            fuel_pulse: payload[3],
            baro_kpa: (baro_raw != 0 && baro_raw != 0xff).then_some(u16::from(baro_raw) * 2),
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            engine_rpm: None,
            pcm_speed_kph_x100: None,
            accel_pedal_raw: None,
            coolant_temp_c: self.coolant_temp_c,
            baro_kpa: self.baro_kpa,
            odometer_km: None,
            ambient_temp_c: None,
            can_battery_mv: None,
            fuel_level_raw: None,
            steering_torque: None,
            epas_assist_power: None,
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0123` (`MSG_GCC_TELEMETRY`, little-endian `u16` sub-opcode).
///
/// Verified across `3,687` live car frames (`payload[0..2]` is `u16 LE`, NOT big-endian):
/// - `0xBF00` (`[0x00, 0xBF]`, `len >= 7`): `ig_on_timer_s` (`u16 LE@4`, `1 s/LSB`; SNA `0xFFFF`).
/// - `0xBF09` (`[0x09, 0xBF]`, `len >= 12`): `asc_type` (`payload[2]`) and `ica_type` (`payload[7]`;
///   `4 | 5` = Gen-2 camera-based SCBS).
/// - `0xBF10` (`[0x10, 0xBF]`, `len >= 14`): `regen_type` (`payload[2]`), `amp_type` (`payload[7]`),
///   `bisg_type` (`payload[13]`) as-built equipment flags.
/// - `0xC000` (`[0x00, 0xC0]`, `len >= 8`): `global_real_time_ds` (`u32 LE@2`, `0.1 s/LSB`
///   deciseconds; SNA `0xFFFF_FFFF` -> `None` per Stock `libjcimod_vwm @ 0x1b554`),
///   `power_mode_raw` (`payload[6]`), and coarse `250 mV`-step CAN supply voltage
///   (`payload[7] * 250` mV, plausibility guarded `5000..=20000` mV so it stays separate from
///   the calibrated 18 mV ATOD ADC rail).
/// - `0xC001` (`[0x01, 0xC0]`, `len >= 7`): `odometer_km` (`u32 LE@2`, SNA `>= 0xFFFF_FFFE`) and
///   outside ambient temperature (`payload[6] - 40` °C, SNA `0xFF`).
/// - `0xC103` (`[0x03, 0xC1]`, `len >= 9`): `engine_fuel_cap` (`payload[5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GccTelemetryFrame {
    DiagIgTimer {
        ig_on_timer_s: u16,
    },
    DestDrive {
        destination_region: Option<u8>,
        drive_type: Option<u8>,
    },
    ChassisDsc,
    LightLiftgate,
    EpasPsm {
        psm_type: u8,
    },
    PcsMrcc {
        pcs_mrcc_type: u8,
    },
    FscRvmLka {
        fsc_type: Option<u8>,
        rvm_type: Option<u8>,
        lka_type: Option<u8>,
    },
    AcuBsm {
        bsm_type: u8,
    },
    HvacEatc,
    AscIca {
        asc_type: Option<u8>,
        ica_type: Option<u8>,
    },
    RuntimeVoltage {
        global_real_time_ds: Option<u32>,
        power_mode_raw: u8,
        supply_voltage_mv: Option<u16>,
    },
    OdometerAmbient {
        odometer_km: Option<u32>,
        ambient_temp_c: Option<i16>,
    },
    RegenAmpRoof {
        regen_type: Option<u8>,
        amp_type: Option<u8>,
        bisg_type: Option<u8>,
    },
    CmuConnectivityPage1 {
        top_view: Option<bool>,
        rear_wide_view: Option<bool>,
        destination_1: Option<u8>,
        driver_id_ui: Option<bool>,
        carplay_oem: Option<bool>,
    },
    CmuConnectivityPage2 {
        android_auto_oem: bool,
    },
    VehicleSpec {
        brand: Option<u8>,
        vehicle_type: Option<u16>,
        engine_fuel_cap: Option<u8>,
        body_style: Option<u8>,
        gearbox_type: Option<u8>,
        steering_wheel_location: Option<u8>,
    },
    TireCircumference {
        tire_circumference_mm: u16,
    },
}

impl GccTelemetryFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let lo = *payload.first()?;
        let hi = *payload.get(1)?;
        match u16::from_le_bytes([lo, hi]) {
            GCC_SUBOP_DIAG_IG_TIMER => {
                if payload.len() < 7 {
                    return None;
                }
                let raw_ig = u16::from_le_bytes([payload[4], payload[5]]);
                if raw_ig == VEHICLE_CLOCK_IG_TIMER_SNA {
                    return None;
                }
                Some(Self::DiagIgTimer {
                    ig_on_timer_s: raw_ig,
                })
            }
            GCC_SUBOP_DEST_DRIVE => {
                if payload.len() < 4 || (payload[2] == 0xff && payload[3] == 0xff) {
                    return None;
                }
                Some(Self::DestDrive {
                    destination_region: (payload[2] != 0xff).then_some(payload[2]),
                    drive_type: (payload[3] != 0xff).then_some(payload[3]),
                })
            }
            GCC_SUBOP_CHASSIS_DSC => (payload.len() >= 8
                && !payload[2..8].iter().all(|&b| b == 0xff))
            .then_some(Self::ChassisDsc),
            GCC_SUBOP_LIGHT_LIFTGATE => (payload.len() >= 6
                && !payload[2..6].iter().all(|&b| b == 0xff))
            .then_some(Self::LightLiftgate),
            GCC_SUBOP_EPAS_PSM => {
                if payload.len() < 12 || payload[7] == 0xff {
                    return None;
                }
                Some(Self::EpasPsm {
                    psm_type: payload[7],
                })
            }
            GCC_SUBOP_PCS_MRCC => {
                if payload.len() < 9 || payload[2] == 0xff {
                    return None;
                }
                Some(Self::PcsMrcc {
                    pcs_mrcc_type: payload[2],
                })
            }
            GCC_SUBOP_FSC_RVM_LKA => {
                if payload.len() < 10 {
                    return None;
                }
                let fsc_type = (payload[2] != 0xff).then_some(payload[2]);
                let rvm_type = (payload[3] != 0xff).then_some(payload[3]);
                let lka_type = (payload[8] != 0xff).then_some(payload[8]);
                if fsc_type.is_none() && lka_type.is_none() {
                    return None;
                }
                Some(Self::FscRvmLka {
                    fsc_type,
                    rvm_type,
                    lka_type,
                })
            }
            GCC_SUBOP_ACU_BSM => {
                if payload.len() < 11 || payload[6] == 0xff {
                    return None;
                }
                Some(Self::AcuBsm {
                    bsm_type: payload[6],
                })
            }
            GCC_SUBOP_HVAC_EATC => (payload.len() >= 7
                && !payload[2..7].iter().all(|&b| b == 0xff))
            .then_some(Self::HvacEatc),
            GCC_SUBOP_ASC_ICA => {
                if payload.len() < 12 {
                    return None;
                }
                let asc_type = (payload[2] != 0xff).then_some(payload[2]);
                let ica_type = (payload[7] != 0xff).then_some(payload[7]);
                if asc_type.is_none() && ica_type.is_none() {
                    return None;
                }
                Some(Self::AscIca { asc_type, ica_type })
            }
            GCC_SUBOP_REGEN_AMP_ROOF => {
                if payload.len() < 14 {
                    return None;
                }
                let regen_type = (payload[2] != 0xff).then_some(payload[2]);
                let amp_type = (payload[7] != 0xff).then_some(payload[7]);
                let bisg_type = (payload[13] != 0xff).then_some(payload[13]);
                if regen_type.is_none() && amp_type.is_none() && bisg_type.is_none() {
                    return None;
                }
                Some(Self::RegenAmpRoof {
                    regen_type,
                    amp_type,
                    bisg_type,
                })
            }
            GCC_SUBOP_CMU_CONNECTIVITY => {
                let page = *payload.get(2)?;
                match page {
                    0x01 if payload.len() >= 16 => {
                        let opt_equip = |b: u8| (b != 0xff).then_some(b != 0);
                        let top_view = opt_equip(payload[5]);
                        let rear_wide_view = opt_equip(payload[6]);
                        let destination_1 = (payload[7] != 0xff).then_some(payload[7]);
                        let driver_id_ui = opt_equip(payload[12]);
                        let carplay_oem = opt_equip(payload[15]);
                        if top_view.is_none()
                            && rear_wide_view.is_none()
                            && destination_1.is_none()
                            && driver_id_ui.is_none()
                            && carplay_oem.is_none()
                        {
                            return None;
                        }
                        Some(Self::CmuConnectivityPage1 {
                            top_view,
                            rear_wide_view,
                            destination_1,
                            driver_id_ui,
                            carplay_oem,
                        })
                    }
                    0x11 if payload.len() >= 12 && payload[4] != 0xff => {
                        Some(Self::CmuConnectivityPage2 {
                            android_auto_oem: (1..=0xfe).contains(&payload[4]),
                        })
                    }
                    _ => None,
                }
            }
            GCC_SUBOP_RUNTIME_VOLTAGE => {
                if payload.len() < 8 {
                    return None;
                }
                let raw_grt = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
                let global_real_time_ds = (raw_grt != u32::MAX).then_some(raw_grt);
                let power_mode_raw = payload[6];
                let raw_v = payload[7];
                let mv = u16::from(raw_v).saturating_mul(250);
                let supply_voltage_mv = (raw_v != 0
                    && raw_v != 0xff
                    && (MIN_PLAUSIBLE_BATTERY_MV..=MAX_PLAUSIBLE_BATTERY_MV).contains(&mv))
                .then_some(mv);
                Some(Self::RuntimeVoltage {
                    global_real_time_ds,
                    power_mode_raw,
                    supply_voltage_mv,
                })
            }
            GCC_SUBOP_ODOMETER_AMBIENT => {
                if payload.len() < 7 {
                    return None;
                }
                let odo_raw = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
                let odometer_km = (odo_raw < 0xffff_fffe).then_some(odo_raw);
                let amb_raw = payload[6];
                let ambient_temp_c = (amb_raw != 0xff).then_some(i16::from(amb_raw) - 40);
                if odometer_km.is_none() && ambient_temp_c.is_none() {
                    return None;
                }
                Some(Self::OdometerAmbient {
                    odometer_km,
                    ambient_temp_c,
                })
            }
            GCC_SUBOP_VEHICLE_SPEC => {
                if payload.len() < 9 || payload[2..9].iter().all(|&b| b == 0xff) {
                    return None;
                }
                let raw_vtype = u16::from_le_bytes([payload[3], payload[4]]);
                Some(Self::VehicleSpec {
                    brand: (payload[2] != 0xff).then_some(payload[2]),
                    vehicle_type: (raw_vtype != u16::MAX).then_some(raw_vtype),
                    engine_fuel_cap: (payload[5] != 0xff).then_some(payload[5]),
                    body_style: (payload[6] != 0xff).then_some(payload[6]),
                    gearbox_type: (payload[7] != 0xff).then_some(payload[7]),
                    steering_wheel_location: (payload[8] != 0xff).then_some(payload[8]),
                })
            }
            GCC_SUBOP_TIRE_CIRCUMFERENCE => {
                if payload.len() < 4 {
                    return None;
                }
                let mm = u16::from_le_bytes([payload[2], payload[3]]);
                if mm == 0 || mm == u16::MAX {
                    return None;
                }
                Some(Self::TireCircumference {
                    tire_circumference_mm: mm,
                })
            }
            _ => None,
        }
    }

    /// Translate as-built / trim GCC sub-blocks (`0xBF01..=0xBF11`, `0xC103`, `0xC104`) into a
    /// partial [`VehicleCapabilitiesEvent`] delta (`EvtVehicleCapabilities`, `0x0018`).
    pub fn to_capabilities_delta(&self) -> Option<VehicleCapabilitiesEvent> {
        match *self {
            Self::DestDrive {
                destination_region,
                drive_type,
            } => {
                let (Some(destination_region), Some(drive_type)) = (destination_region, drive_type)
                else {
                    return None;
                };
                Some(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF01,
                    destination_region,
                    drive_type,
                    ..VehicleCapabilitiesEvent::default()
                })
            }
            Self::ChassisDsc => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF02,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::LightLiftgate => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF03,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::EpasPsm { psm_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF04,
                feature_flags: if psm_type != 0 { VEH_CAP_FEAT_PSM } else { 0 },
                psm_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::PcsMrcc { pcs_mrcc_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF05,
                feature_flags: if pcs_mrcc_type != 0 {
                    VEH_CAP_FEAT_MRCC_PCS
                } else {
                    0
                },
                pcs_mrcc_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::FscRvmLka {
                fsc_type, lka_type, ..
            } => {
                let has_fsc_lka =
                    matches!(fsc_type, Some(1..=0xfe)) || matches!(lka_type, Some(1..=0xfe));
                if !has_fsc_lka && (fsc_type.is_none() || lka_type.is_none()) {
                    return None;
                }
                Some(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF06,
                    feature_flags: if has_fsc_lka { VEH_CAP_FEAT_FSC_LKA } else { 0 },
                    ..VehicleCapabilitiesEvent::default()
                })
            }
            Self::AcuBsm { bsm_type } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF07,
                feature_flags: if bsm_type != 0 { VEH_CAP_FEAT_BSM } else { 0 },
                bsm_type,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::HvacEatc => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF08,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::AscIca { .. } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF09,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::RegenAmpRoof {
                regen_type,
                amp_type,
                bisg_type,
            } => {
                let (Some(regen_type), Some(amp_type), Some(bisg_type)) =
                    (regen_type, amp_type, bisg_type)
                else {
                    return None;
                };
                let mut feat = 0u32;
                if amp_type == 2 {
                    feat |= VEH_CAP_FEAT_BOSE;
                }
                if regen_type == 2 {
                    feat |= VEH_CAP_FEAT_IELOOP;
                }
                if (1..=0xfe).contains(&bisg_type) {
                    feat |= VEH_CAP_FEAT_BISG;
                }
                Some(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF10,
                    feature_flags: feat,
                    amp_type,
                    regen_type,
                    ..VehicleCapabilitiesEvent::default()
                })
            }
            Self::CmuConnectivityPage1 {
                top_view,
                rear_wide_view,
                destination_1,
                driver_id_ui,
                carplay_oem,
            } => {
                let (
                    Some(top_view),
                    Some(rear_wide_view),
                    Some(destination_1),
                    Some(driver_id_ui),
                    Some(carplay_oem),
                ) = (
                    top_view,
                    rear_wide_view,
                    destination_1,
                    driver_id_ui,
                    carplay_oem,
                )
                else {
                    return None;
                };
                let mut feat = 0u32;
                if top_view {
                    feat |= VEH_CAP_FEAT_TOP_VIEW;
                }
                if rear_wide_view {
                    feat |= VEH_CAP_FEAT_REAR_WIDE_VIEW;
                }
                if driver_id_ui {
                    feat |= VEH_CAP_FEAT_DRIVER_ID_UI;
                }
                if carplay_oem {
                    feat |= VEH_CAP_FEAT_CARPLAY_OEM;
                }
                Some(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
                    feature_flags: feat,
                    destination_region: destination_1,
                    ..VehicleCapabilitiesEvent::default()
                })
            }
            Self::CmuConnectivityPage2 { android_auto_oem } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_BF11_P2,
                feature_flags: if android_auto_oem {
                    VEH_CAP_FEAT_AA_OEM
                } else {
                    0
                },
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::VehicleSpec {
                brand,
                vehicle_type,
                engine_fuel_cap,
                body_style,
                gearbox_type,
                steering_wheel_location,
            } => {
                let (
                    Some(brand),
                    Some(vehicle_type),
                    Some(fuel_capability),
                    Some(body_style),
                    Some(gearbox_type),
                    Some(steering_wheel_location),
                ) = (
                    brand,
                    vehicle_type,
                    engine_fuel_cap,
                    body_style,
                    gearbox_type,
                    steering_wheel_location,
                )
                else {
                    return None;
                };
                Some(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_C103,
                    feature_flags: if steering_wheel_location == 0x01 {
                        VEH_CAP_FEAT_LHD
                    } else {
                        0
                    },
                    vehicle_type,
                    brand,
                    body_style,
                    fuel_capability,
                    gearbox_type,
                    ..VehicleCapabilitiesEvent::default()
                })
            }
            Self::TireCircumference {
                tire_circumference_mm,
            } => Some(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_C104,
                tire_circumference_mm,
                ..VehicleCapabilitiesEvent::default()
            }),
            Self::DiagIgTimer { .. }
            | Self::RuntimeVoltage { .. }
            | Self::OdometerAmbient { .. } => None,
        }
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        match *self {
            Self::RuntimeVoltage {
                supply_voltage_mv, ..
            } => PowertrainTelemetry {
                engine_rpm: None,
                pcm_speed_kph_x100: None,
                accel_pedal_raw: None,
                coolant_temp_c: None,
                baro_kpa: None,
                odometer_km: None,
                ambient_temp_c: None,
                can_battery_mv: supply_voltage_mv,
                fuel_level_raw: None,
                steering_torque: None,
                epas_assist_power: None,
            },
            Self::OdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => PowertrainTelemetry {
                engine_rpm: None,
                pcm_speed_kph_x100: None,
                accel_pedal_raw: None,
                coolant_temp_c: None,
                baro_kpa: None,
                odometer_km,
                ambient_temp_c,
                can_battery_mv: None,
                fuel_level_raw: None,
                steering_torque: None,
                epas_assist_power: None,
            },
            Self::DiagIgTimer { .. }
            | Self::DestDrive { .. }
            | Self::ChassisDsc
            | Self::LightLiftgate
            | Self::EpasPsm { .. }
            | Self::PcsMrcc { .. }
            | Self::FscRvmLka { .. }
            | Self::AcuBsm { .. }
            | Self::HvacEatc
            | Self::AscIca { .. }
            | Self::RegenAmpRoof { .. }
            | Self::CmuConnectivityPage1 { .. }
            | Self::CmuConnectivityPage2 { .. }
            | Self::VehicleSpec { .. }
            | Self::TireCircumference { .. } => PowertrainTelemetry {
                engine_rpm: None,
                pcm_speed_kph_x100: None,
                accel_pedal_raw: None,
                coolant_temp_c: None,
                baro_kpa: None,
                odometer_km: None,
                ambient_temp_c: None,
                can_battery_mv: None,
                fuel_level_raw: None,
                steering_torque: None,
                epas_assist_power: None,
            },
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0147` (`MSG_IELOOP_BARS`, 1B mask `0x07`, 4 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IeloopBarsFrame {
    pub regen_bar_lvl: Option<u8>,
    pub cap_charge_bar_lvl: Option<u8>,
    pub cap_to_elec_active: Option<u8>,
}

impl IeloopBarsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x07) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..3 {
            if (mask & (1u8 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 if val <= 15 => out.regen_bar_lvl = Some(val),
                    1 if val <= 15 => out.cap_charge_bar_lvl = Some(val),
                    2 if val <= 1 => out.cap_to_elec_active = Some(val),
                    _ => {}
                }
            }
        }
        if out.regen_bar_lvl.is_none()
            && out.cap_charge_bar_lvl.is_none()
            && out.cap_to_elec_active.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0149` (`MSG_IELOOP_TOTALS`, 1B mask `0x0F`, 9 B = 4 × u16 LE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IeloopTotalsFrame {
    pub svd_fuel_rate_raw: Option<u16>,
    pub svd_fuel_ieloop_raw: Option<u16>,
    pub regen_power_iel_raw: Option<u16>,
    pub elec_load_iel_raw: Option<u16>,
}

impl IeloopTotalsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x0f) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..4 {
            if (mask & (1u8 << bit)) != 0 {
                let slice = payload.get(idx..idx + 2)?;
                idx += 2;
                let v = u16::from_le_bytes([slice[0], slice[1]]);
                match bit {
                    0 => out.svd_fuel_rate_raw = Some(v),
                    1 => out.svd_fuel_ieloop_raw = Some(v),
                    2 => out.regen_power_iel_raw = Some(v),
                    3 => out.elec_load_iel_raw = Some(v),
                    _ => {}
                }
            }
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0179` (`MSG_IELOOP_FLOW`, 1B mask `0x01`, 3 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IeloopFlowFrame {
    pub energy_flow_state: Option<u8>,
    pub cap_soc_level: Option<u8>,
}

impl IeloopFlowFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 3 {
            return None;
        }
        let energy_flow_state = (payload[1] <= 15).then_some(payload[1]);
        let cap_soc_level = (payload[2] <= 8).then_some(payload[2]);
        if energy_flow_state.is_none() && cap_soc_level.is_none() {
            return None;
        }
        Some(Self {
            energy_flow_state,
            cap_soc_level,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0112` (`MSG_REGEN_CONTROL`, 1B mask, `b1:0xDC11` 5 B).
///
/// Guards against `mask == 0x01` (`2 B` `VWM_STATE_OF_REGEN_PID` frames) and handles both
/// `mask == 0x02` (`b1` at `payload[1..6]`) and `mask == 0x03` (`b0` 1 B + `b1` at `payload[2..7]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegenControlFrame {
    pub regen_ctl_stat: Option<u8>,
    pub cap_soc_pct_warn: Option<u8>,
}

impl RegenControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + usize::from((mask & 0x01) != 0);
        if payload.len() < off + 5 {
            return None;
        }
        let regen_ctl_stat = (payload[off] != 0xff).then_some(payload[off]);
        let cap_soc_pct_warn = (payload[off + 1] <= 100).then_some(payload[off + 1]);
        if regen_ctl_stat.is_none() && cap_soc_pct_warn.is_none() {
            return None;
        }
        Some(Self {
            regen_ctl_stat,
            cap_soc_pct_warn,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0153` (`MSG_DCDC_CONTROL`, CAN `0x20A`, 13 B with
/// 2-byte continuation mask `[0xFF, 0x0F]` -> 11 × 1-byte fields `bit 0..=10`).
///
/// Verified against `vip.bin @ 0x0ea5a0..0x0ea61d`, `libjcimod_vwm.so .rodata 0x218eb..0x21eb6`,
/// and `1,947` live real-car frames (`car_vip_corpus.txt`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DcdcControlFrame {
    pub forced_termination: Option<bool>,
    pub dcdc_ctl_start: Option<bool>,
    pub dir_cnnct_rly: Option<bool>,
    pub rstrt_swtch_ctl: Option<bool>,
    pub dcdc_out_u_rq: Option<u8>,
    pub capa_dchrg_rq: Option<bool>,
    pub dcdc_soc_chrg_over_u_rq: Option<u8>,
}

impl DcdcControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..11 {
            if (mask & (1u16 << bit)) != 0 {
                let val = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 => out.forced_termination = decode_amp_bool_flag(val),
                    1 => out.dcdc_ctl_start = decode_amp_bool_flag(val),
                    2 => out.dir_cnnct_rly = decode_amp_bool_flag(val),
                    3 => out.rstrt_swtch_ctl = decode_amp_bool_flag(val),
                    4 => out.dcdc_out_u_rq = (val != 0xff).then_some(val),
                    5 => out.capa_dchrg_rq = decode_amp_bool_flag(val),
                    10 => out.dcdc_soc_chrg_over_u_rq = (val != 0xff).then_some(val),
                    _ => {}
                }
            }
        }
        if out.forced_termination.is_none()
            && out.dcdc_ctl_start.is_none()
            && out.dir_cnnct_rly.is_none()
            && out.rstrt_swtch_ctl.is_none()
            && out.dcdc_out_u_rq.is_none()
            && out.capa_dchrg_rq.is_none()
            && out.dcdc_soc_chrg_over_u_rq.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0108` (`MSG_EATC_SIS_GROUP`, strictly `mask=0x01` 8 B SISS).
///
/// Explicitly ignores `mask == 0x02` (`len = 9`) EATC HVAC frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SissStatusFrame {
    pub siss_status: u8,
    pub lamp_green: bool,
    pub lamp_amber: bool,
    pub siss_engine_state: u8,
    pub deny_dpf: bool,
    pub deny_nrange: bool,
}

impl SissStatusFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 8 {
            return None;
        }
        Some(Self {
            siss_status: payload[1],
            lamp_green: payload[3] != 0,
            lamp_amber: payload[4] != 0,
            siss_engine_state: payload[5],
            deny_dpf: payload[6] != 0,
            deny_nrange: payload[7] != 0,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0159` (`MSG_SISS_GROUP`, 2B cont mask `ff 1f`, 15 B).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SissGroupFrame {
    pub deny_batt: Option<bool>,
    pub deny_ac: Option<bool>,
    pub deny_key_cabin: Option<bool>,
    pub deny_steer: Option<bool>,
    pub deny_brake: Option<bool>,
    pub pt_ready: Option<bool>,
    pub ready: Option<bool>,
}

impl SissGroupFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        const BIT_WIDTHS: [usize; 12] = [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 1];
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for (bit, &width) in BIT_WIDTHS.iter().enumerate() {
            if (mask & (1u16 << bit)) != 0 {
                let slice = payload.get(idx..idx + width)?;
                idx += width;
                match bit {
                    2 => out.deny_batt = decode_amp_bool_flag(slice[0]),
                    4 => out.deny_ac = decode_amp_bool_flag(slice[0]),
                    5 => out.deny_key_cabin = decode_amp_bool_flag(slice[0]),
                    6 => out.deny_steer = decode_amp_bool_flag(slice[0]),
                    7 => out.deny_brake = decode_amp_bool_flag(slice[0]),
                    8 => out.pt_ready = decode_amp_bool_flag(slice[0]),
                    11 => out.ready = decode_amp_bool_flag(slice[0]),
                    _ => {}
                }
            }
        }
        if out.deny_batt.is_none()
            && out.deny_ac.is_none()
            && out.deny_key_cabin.is_none()
            && out.deny_steer.is_none()
            && out.deny_brake.is_none()
            && out.pt_ready.is_none()
            && out.ready.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0175` (`MSG_IDM_CYL_STATE`, 1B mask, `b1:0xD802` 3 B packed).
///
/// Handles both `mask == 0x02` (`payload[1..4]`) and `mask == 0x03` (`payload[2..5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdmCylStateFrame {
    pub siss_engine_state: Option<u8>,
    pub cyl_state: Option<u8>,
}

impl IdmCylStateFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + usize::from((mask & 0x01) != 0);
        if payload.len() < off + 3 {
            return None;
        }
        let siss_engine_state = (payload[off + 1] != 0xff).then_some(payload[off + 1]);
        let cyl_state = (payload[off + 2] <= 3).then_some(payload[off + 2]);
        if siss_engine_state.is_none() && cyl_state.is_none() {
            return None;
        }
        Some(Self {
            siss_engine_state,
            cyl_state,
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0121` (`MSG_ENGINE_CONF`, 1B mask `b0:0xDC25`, `b1:0xCB14`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineConfFrame {
    pub fuel_type: Option<u8>,
    pub ols_variant: Option<u8>,
}

impl EngineConfFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x03) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        for bit in 0u8..2 {
            if (mask & (1u8 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                match bit {
                    0 if v != 0xff => out.fuel_type = Some(v),
                    1 if v != 0xff => out.ols_variant = Some(v),
                    _ => {}
                }
            }
        }
        if out.fuel_type.is_none() && out.ols_variant.is_none() {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0139` (`MSG_HEC_CUSTOMISED_1`, 2B cont mask `ff 7f`, 16 B).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x2a078`) and 25/25 live-car frames
/// (`ff 7f 02 03 01 02 03 03 02 03 00 01 00 00 00 00`):
/// - `b1` (`p[3]`): `HeadlightOnWarningVol` (`DD 78`)
/// - `b2` (`p[4]`): `LdwsAlertSound` (`DD 79`)
/// - `b3` (`p[5]`): `TurnSignalVolume` (`DD 7A`)
/// - `b6` (`p[8]`): `LdwsVolume` (`DD 7D`)
/// - `b7` (`p[9]`): `BsmVolume` (`DD 7E`)
/// - `b9` (`p[11]`): `FuelTripASync` (`DD 80`, also `EcoBusDelta::trip_reset_sync_mode` `0..=2`)
/// - `b12` (`p[14]`): `AfsEnabled` (`DF 51`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecCustomised1Frame {
    pub trip_reset_sync_mode: Option<u8>,
    pub headlight_on_warn_vol: Option<u8>,
    pub ldws_alert_sound: Option<u8>,
    pub turn_signal_vol: Option<u8>,
    pub ldws_vol: Option<u8>,
    pub bsm_vol: Option<u8>,
    pub fuel_trip_a_sync: Option<u8>,
    pub afs_enabled: Option<u8>,
}

impl HecCustomised1Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        let mut out = Self::default();
        for bit in 0u16..14 {
            if (mask & (1u16 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                match bit {
                    1 => out.headlight_on_warn_vol = Some(v),
                    2 => out.ldws_alert_sound = Some(v),
                    3 => out.turn_signal_vol = Some(v),
                    6 => out.ldws_vol = Some(v),
                    7 => out.bsm_vol = Some(v),
                    9 => {
                        out.fuel_trip_a_sync = Some(v);
                        if v <= 2 {
                            out.trip_reset_sync_mode = Some(v);
                        }
                    }
                    12 => out.afs_enabled = Some(v),
                    _ => {}
                }
            }
        }
        if out.trip_reset_sync_mode.is_none()
            && out.headlight_on_warn_vol.is_none()
            && out.ldws_alert_sound.is_none()
            && out.turn_signal_vol.is_none()
            && out.ldws_vol.is_none()
            && out.bsm_vol.is_none()
            && out.fuel_trip_a_sync.is_none()
            && out.afs_enabled.is_none()
        {
            return None;
        }
        Some(out)
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013A` (`MSG_RBCM_CUSTOMISED`, 15 B, `payload[1..=14]`).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x1d240`, reads `[r4,#0x7..#0x14]`
/// directly — NOT `TwoPIDMask` `payload[2..]`) and 25/25 live-car frames
/// (`01 03 01 01 05 02 02 02 00 00 08 00 00 00 00`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RbcmCustomisedFrame {
    pub at5_door_lock: u8,
    pub int_light_timeout: u8,
    pub int_light_door_open: u8,
    pub headlight_off_timer: u8,
    pub three_blink: u8,
    pub rain_wipers: u8,
    pub auto_headlight_sens: u8,
    pub drl_enabled: u8,
    pub mt_door_lock: u8,
    pub coming_home_light: u8,
    pub leaving_home_light: u8,
    pub at6_door_lock: u8,
}

impl RbcmCustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 15 || (payload[0] & 0x01) == 0 {
            return None;
        }
        Some(Self {
            at5_door_lock: payload[1],
            int_light_timeout: payload[2],
            int_light_door_open: payload[3],
            headlight_off_timer: payload[4],
            three_blink: payload[5],
            rain_wipers: payload[6],
            auto_headlight_sens: payload[7],
            drl_enabled: payload[8],
            mt_door_lock: payload[9],
            coming_home_light: payload[11],
            leaving_home_light: payload[12],
            at6_door_lock: payload[13],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013B` (`MSG_SSU_CUSTOMISED`, 5 B, `payload[1..=4]`).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x1cef8`, reads `[r4,#0x7..#0xa]`)
/// and 25/25 live-car frames (`0f 02 02 01 03`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SsuCustomisedFrame {
    pub walk_away_lock: u8,
    pub auto_relock_time: u8,
    pub keyless_unlock_mode: u8,
    pub keyless_beep_vol: u8,
}

impl SsuCustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 5 || payload[0] == 0 {
            return None;
        }
        Some(Self {
            walk_away_lock: payload[1],
            auto_relock_time: payload[2],
            keyless_unlock_mode: payload[3],
            keyless_beep_vol: payload[4],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x016E` (`MSG_HEC_CUSTOMISED_2`, 1B mask, `b1:0xD919` 6 B).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x29e5c`/`0x29fa4`) and 25/25 live-car
/// frames (`02 00 00 00 00 00 00`): handles both `mask == 0x02` (`b1` at `payload[1..=6]`,
/// `BsmEnabled` at `payload[6]`) and `mask == 0x03` (`b0` 10 B response + `b1` at `payload[11..=16]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HecCustomised2Frame {
    pub bsm_enabled: u8,
}

impl HecCustomised2Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + if (mask & 0x01) != 0 { 10 } else { 0 };
        if payload.len() < off + 6 {
            return None;
        }
        Some(Self {
            bsm_enabled: payload[off + 5],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x013F` (`MSG_FSC2_CUSTOMISED`, 3 B, `PID 0xFE78`).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x283f8`, reads `[r4,#0x7..#0x8]`)
/// and 25/25 live-car frames (`03 02 01`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Fsc2CustomisedFrame {
    pub hbc_enabled: u8,
    pub hbc_sens: u8,
}

impl Fsc2CustomisedFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 3 || (payload[0] & 0x01) == 0 {
            return None;
        }
        Some(Self {
            hbc_enabled: payload[1],
            hbc_sens: payload[2],
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x011E` (`MSG_EATC_ENGINE_INFO`, 1B mask, `b1:0xD920` 10 B).
///
/// Handles both `mask == 0x02` (`b1` at `payload[1..11]`) and `mask == 0x03` (`b0` 2 B + `b1` at
/// `payload[3..13]`), strictly ignoring `mask == 0x01` (`3 B` EATC-only frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineOilInfoFrame {
    pub oil_deteriorate_lvl: u8,
    pub oil_level_monitor: Option<u8>,
    pub oil_level_sens_warn: Option<u8>,
}

impl EngineOilInfoFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x02) == 0 {
            return None;
        }
        let off = 1 + if (mask & 0x01) != 0 { 2 } else { 0 };
        if payload.len() < off + 10 {
            return None;
        }
        Some(Self {
            oil_deteriorate_lvl: payload[off + 5],
            oil_level_monitor: (payload[off + 8] != 0xff).then_some(payload[off + 8]),
            oil_level_sens_warn: decode_amp_bool_flag(payload[off + 9]).map(u8::from),
        })
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0157` (`MSG_PCM_WARNING_STATUS_2`, 1B mask `0x01`, 16 B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmWarningStatus2Frame {
    pub oil_deterioration_warn: Option<u8>,
    pub oil_deterioration_reset_echo: Option<u8>,
    pub oil_deterioration_active: Option<u8>,
}

impl PcmWarningStatus2Frame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x80) != 0 || (mask & 0x01) == 0 || payload.len() < 16 {
            return None;
        }
        let oil_deterioration_warn = (payload[7] != 0xff).then_some(payload[7]);
        let oil_deterioration_reset_echo = (payload[8] != 0xff).then_some(payload[8]);
        let oil_deterioration_active = (payload[11] != 0xff).then_some(payload[11]);
        if oil_deterioration_warn.is_none()
            && oil_deterioration_reset_echo.is_none()
            && oil_deterioration_active.is_none()
        {
            return None;
        }
        Some(Self {
            oil_deterioration_warn,
            oil_deterioration_reset_echo,
            oil_deterioration_active,
        })
    }
}

/// Validates a single-byte PID mask (`payload[0]`) with slot 0 (`bit 0`) set and the 2-byte
/// continuation bit (`0x80`) clear, used by single-byte PID-mask Public CAN frames (`0x0101`
/// `0x0F`, `0x0151` `0x7F`, `0x0167`).
#[inline]
fn validate_slot0_1b_mask(payload: &[u8], min_len: usize) -> bool {
    payload.len() >= min_len && (payload[0] & 0x80) == 0 && (payload[0] & 0x01) != 0
}

/// Decode Mazda Gen-1 Public CAN `0x0105` (`KeyLessControl_Status`, `14 B`, `p[0] == 0x01`).
pub fn decode_keyless_control_status(payload: &[u8]) -> Option<KeylessDriverEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut key_flags = 0u8;
    if payload[4] != 0 {
        key_flags |= KEY_FLAG_GREEN;
    }
    if payload[9] != 0 {
        key_flags |= KEY_FLAG_BATTERY_LOW;
    }
    if payload[10] != 0 {
        key_flags |= KEY_FLAG_NOT_FOUND;
    }
    if payload[8] != 0 {
        key_flags |= KEY_FLAG_POWER_NOT_OFF;
    }
    if payload[3] != 0 {
        key_flags |= KEY_FLAG_BUZZER;
    }
    if payload[13] != 0 {
        key_flags |= KEY_FLAG_SYSTEM_CHECK;
    }
    Some(KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_STATUS,
        engine_start_key: KEYLESS_START_KEY_UNSEEN,
        transmitter_no: payload[11],
        door_lock_state: payload[12],
        key_flags,
        lamp_key_red: payload[5],
        escl_display: payload[6],
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0176` (`SmartKeyless_Status` `Eng_StartKey`, `2 B`, `p[0] == 0x01`).
///
/// Maps `0 = Unknown`, `1..=5 = Driver 1..=5`, and clamps any value `> 5` to `0`.
pub fn decode_smart_keyless_key_id(payload: &[u8]) -> Option<KeylessDriverEvent> {
    if payload.len() < 2 || payload[0] != 0x01 {
        return None;
    }
    let start_key = if payload[1] <= 5 {
        u16::from(payload[1])
    } else {
        0
    };
    Some(KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_START_KEY,
        engine_start_key: start_key,
        ..KeylessDriverEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0122` (`GatewayInformation1`, `6 B`, `p[0] == 0x01`).
///
/// Door byte order: `p[1]` Rear-Right, `p[2]` Rear-Left, `p[3]` Front-Passenger,
/// `p[4]` Front-Driver, `p[5]` Rear Fog indicator. Trunk/hood ajar are not exposed on Gen-1 VIP.
pub fn decode_gateway_information_1(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if payload.len() < 6 || payload[0] != 0x01 {
        return None;
    }
    let mut doors = 0u8;
    if payload[4] != 0 {
        doors |= DOOR_AJAR_DRIVER;
    }
    if payload[3] != 0 {
        doors |= DOOR_AJAR_PASSENGER;
    }
    if payload[2] != 0 {
        doors |= DOOR_AJAR_REAR_LEFT;
    }
    if payload[1] != 0 {
        doors |= DOOR_AJAR_REAR_RIGHT;
    }
    let ext_lamps = if payload[5] != 0 {
        EXT_LAMP_REAR_FOG
    } else {
        0
    };
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS,
        doors_ajar_mask: doors,
        exterior_lamp_mask: ext_lamps,
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0101` (`WiperControl_Status`, `15 B`, bulk `p[0] = 0x0F`).
pub fn decode_wiper_lights_turn_status(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if !validate_slot0_1b_mask(payload, 15) {
        return None;
    }
    let mut turn_hazard = 0u8;
    if payload[2] != 0 {
        turn_hazard |= TURN_HAZARD_LEFT;
    }
    if payload[1] != 0 {
        turn_hazard |= TURN_HAZARD_RIGHT;
    }
    if payload[3] != 0 {
        turn_hazard |= TURN_HAZARD_ESS;
    }
    let mut ext_lamps = 0u8;
    if payload[8] != 0 {
        ext_lamps |= EXT_LAMP_PARK;
    }
    if payload[4] != 0 {
        ext_lamps |= EXT_LAMP_HIGH_BEAM;
    }
    if payload[6] != 0 {
        ext_lamps |= EXT_LAMP_FRONT_FOG;
    }
    if payload[7] != 0 {
        ext_lamps |= EXT_LAMP_REAR_FOG;
    }
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_LIGHTS_WIPERS,
        turn_hazard_mask: turn_hazard,
        exterior_lamp_mask: ext_lamps,
        headlight_mode: payload[5],
        rls_headlight_req: payload[10],
        front_wiper_state: payload[12],
        rls_wiper_req: payload[13],
        // On 0x0101 fluid-level signals (`0=Normal`, `1=Low`, `2=Unused/Not-Equipped`, `3=SNA`),
        // only `== 1` asserts an active low-fluid warning.
        washer_fluid_level: u8::from(payload[11] == 1),
        brake_fluid_level: u8::from(payload[14] == 1),
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0120` (`TPMSLamp_Control`, `7 B`, `p[0] == 0x01`).
///
/// Produces both the body hazard/stop-lamp delta (`BODY_VALID_STOP_HAZARD`) and the indirect ABS
/// TPMS warning delta (`SAFETY_VALID_TPMS`).
pub fn decode_tpms_lamp_control(
    payload: &[u8],
) -> Option<(BodyLightingWipersEvent, SafetyAdasEvent)> {
    if payload.len() < 7 || payload[0] != 0x01 {
        return None;
    }
    let body = BodyLightingWipersEvent {
        valid_mask: BODY_VALID_STOP_HAZARD,
        turn_hazard_mask: if payload[5] != 0 {
            TURN_HAZARD_HAZARD
        } else {
            0
        },
        exterior_lamp_mask: if payload[6] != 0 { EXT_LAMP_STOP } else { 0 },
        ..BodyLightingWipersEvent::default()
    };
    let safety = SafetyAdasEvent {
        valid_mask: SAFETY_VALID_TPMS,
        tpms_buzzer: u8::from(payload[1] == 1),
        tpms_display: if matches!(payload[2], 1 | 2) {
            payload[2]
        } else {
            0
        },
        tpms_lamp: if matches!(payload[3], 1 | 2) {
            payload[3]
        } else {
            0
        },
        ..SafetyAdasEvent::default()
    };
    Some((body, safety))
}

/// Decode Mazda Gen-1 Public CAN `0x0162` (`FBCM_InfoGroup`, `9 B`, `p[0] == 0x01`).
pub fn decode_fbcm_info_group(payload: &[u8]) -> Option<BodyLightingWipersEvent> {
    if payload.len() < 9 || payload[0] != 0x01 {
        return None;
    }
    Some(BodyLightingWipersEvent {
        valid_mask: BODY_VALID_FBCM,
        exterior_lamp_mask: if payload[8] == 1 {
            EXT_LAMP_HEADLIGHT_FAULT
        } else {
            0
        },
        rear_wiper_active: u8::from(payload[1] != 0),
        oil_pressure_warn: if matches!(payload[7], 1 | 2) {
            payload[7]
        } else {
            0
        },
        ..BodyLightingWipersEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x010D` (`RCM_Control_Status`, `11 B`, `p[0] == 0x01`).
///
/// `OCCUPANT_CRASH_FUEL_CUTOFF` is asserted strictly when `payload[1] == 0x0A` (`6` is normal).
pub fn decode_rcm_airbag_seatbelt_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 11 || payload[0] != 0x01 {
        return None;
    }
    let mut occ = 0u8;
    if payload[9] != 0 {
        occ |= OCCUPANT_BUCKLE_DRIVER;
    }
    if payload[10] != 0 {
        occ |= OCCUPANT_BUCKLE_PASSENGER;
    }
    if payload[6] != 0 {
        occ |= OCCUPANT_AIRBAG_WARN;
    }
    if payload[1] == 0x0A {
        occ |= OCCUPANT_CRASH_FUEL_CUTOFF;
    }
    if payload[3] != 0 {
        occ |= OCCUPANT_DEPLOY_FRONT;
    }
    if payload[4] != 0 {
        occ |= OCCUPANT_DEPLOY_REAR;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_RCM,
        occupant_flags: occ,
        rcm_ril_req: payload[5],
        pad_ind: payload[7],
        ocs_status: payload[8],
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0110` (`BSM_Control`, `14 B`, `p[0] == 0x01`).
pub fn decode_bsm_blind_spot_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut flags = 0u8;
    if payload[1] != 0 {
        flags |= BSM_RCTA_BSM_BUZZER;
    }
    if payload[2] != 0 {
        flags |= BSM_RCTA_BSM_OFF;
    }
    if payload[8] != 0 || payload[9] != 0 {
        flags |= BSM_RCTA_LEFT;
    }
    if payload[6] != 0 || payload[7] != 0 {
        flags |= BSM_RCTA_RIGHT;
    }
    if payload[10] != 0 {
        flags |= BSM_RCTA_BUZZER;
    }
    if payload[11] != 0 {
        flags |= BSM_RCTA_OFF;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_BSM,
        bsm_warn_right: payload[3],
        bsm_warn_left: payload[4],
        bsm_status: payload[5],
        rcta_status: payload[12],
        bsm_rcta_flags: flags,
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0104` (`DSCControl_Status`, `14 B`, `p[0] == 0x01`).
pub fn decode_dsc_control_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 14 || payload[0] != 0x01 {
        return None;
    }
    let mut flags = 0u8;
    if payload[1] != 0 {
        flags |= DSC_ACTIVE_ABS;
    }
    if payload[2] != 0 {
        flags |= DSC_ACTIVE_BRAKE_ASSIST;
    }
    if payload[3] != 0 {
        flags |= DSC_ACTIVE_DSC;
    }
    if payload[5] != 0 {
        flags |= DSC_ACTIVE_TCS;
    }
    if payload[11] != 0 {
        flags |= DSC_ACTIVE_BRAKE_LAMP_REQ;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_DSC,
        dsc_active_flags: flags,
        abs_lamp: payload[10],
        slip_lamp: payload[13],
        ..SafetyAdasEvent::default()
    })
}

/// Decoded Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`).
///
/// `safety.adas_fault_flags` excludes uncorroborated `ADAS_FAULT_CAM_OVERTEMP` (`p[10]`): on
/// healthy 2014–2016 Gen-1 IR-laser SCBS vehicles (`ICA_Types == 2`), `p[10]` toggles `0 <-> 1`
/// continuously at ~5 Hz. `cam_overtemp_raw` is delivered separately so `MzdCoreEngine` sets
/// `ADAS_FAULT_CAM_OVERTEMP` strictly when corroborated by Stock VWM predicates (`LDW_Status_Lamp
/// == 3`, `HBC_Status_Lamp == 3`, or `LowSpeedCMbBOnOff == 1` with `ICA_Types in {4, 5}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScbsControlFrame {
    pub safety: SafetyAdasEvent,
    pub cam_overtemp_raw: bool,
}

/// Decode Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`) with raw
/// `Camera_high_temperature` (`p[10]`) separated for corroboration.
pub fn decode_scbs_control_frame(payload: &[u8]) -> Option<ScbsControlFrame> {
    if payload.len() < 12 || payload[0] != 0x01 {
        return None;
    }
    let mut faults = 0u8;
    if payload[3] == 1 {
        faults |= ADAS_FAULT_SCBS_UNAVAIL;
    }
    if payload[2] == 1 {
        faults |= ADAS_FAULT_SCBS_BLOCKED;
    }
    Some(ScbsControlFrame {
        safety: SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SCBS,
            scbs_status: payload[11],
            adas_fault_flags: faults,
            ..SafetyAdasEvent::default()
        },
        cam_overtemp_raw: payload[10] == 1,
    })
}

/// Decode Mazda Gen-1 Public CAN `0x010C` (`SCBS_Control`, `12 B`, `p[0] == 0x01`).
///
/// Uncorroborated `p[10]` (`Camera_high_temperature`) is never promoted directly into
/// `adas_fault_flags`; use [`decode_scbs_control_frame`] when feeding `MzdCoreEngine`.
pub fn decode_scbs_control_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    decode_scbs_control_frame(payload).map(|f| f.safety)
}

/// Decode Mazda Gen-1 Public CAN `0x010E` (`SmartBrake_System`, `15 B`, `p[0] == 0x01`).
pub fn decode_smart_brake_system_status(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if payload.len() < 15 || payload[0] != 0x01 {
        return None;
    }
    let mut faults = 0u8;
    if payload[13] == 1 {
        faults |= ADAS_FAULT_ACC_FAIL;
    }
    if payload[14] == 1 {
        faults |= ADAS_FAULT_PCS_FAIL;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_SMARTBRAKE,
        adas_lamps_acc_ldw_hbc: [payload[1], payload[2], payload[3]],
        adas_fault_flags: faults,
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0151` (`CCM_Information`, `9 B`, bulk `p[0] = 0x7F`).
pub fn decode_ccm_information(payload: &[u8]) -> Option<SafetyAdasEvent> {
    if !validate_slot0_1b_mask(payload, 9) {
        return None;
    }
    let mut faults = 0u8;
    if (1..=7).contains(&payload[5]) {
        faults |= ADAS_FAULT_RADAR_BLOCKED;
    }
    if payload[2] == 1 {
        faults |= ADAS_FAULT_DRSS_FAIL;
    }
    Some(SafetyAdasEvent {
        valid_mask: SAFETY_VALID_CCM,
        adas_fault_flags: faults,
        ..SafetyAdasEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0114` (`ParkingSensorInfo`, `11 B`, `p[0] == 0x01`, `PID 0xDA20`).
///
/// Normalizes Mazda's wire zone order (`p[3]=FC, p[4]=FR, p[5]=FL, p[6]=RC, p[7]=RR, p[8]=RL`)
/// into `[front_l, front_c, front_r, rear_l, rear_c, rear_r]`.
pub fn decode_parking_sensor_info(payload: &[u8]) -> Option<ParkingSensorsEvent> {
    if payload.len() < 11 || payload[0] != 0x01 {
        return None;
    }
    let mut status_flags = 0u8;
    if payload[1] != 0 {
        status_flags |= PARKING_STATUS_ACTIVE;
    }
    if payload[2] != 0 {
        status_flags |= PARKING_STATUS_ERROR;
    }
    if payload[10] != 0 {
        status_flags |= PARKING_STATUS_DISP_REQ;
    }
    Some(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114,
        status_flags,
        sys_variation: payload[9],
        zones: [
            payload[5], payload[3], payload[4], payload[8], payload[6], payload[7],
        ],
        ..ParkingSensorsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0102` (`ParkingAssistance`, `10 B`, `p[0] == 0x01`, `PID 0xFE01`).
pub fn decode_parking_assistance(payload: &[u8]) -> Option<ParkingSensorsEvent> {
    if payload.len() < 10 || payload[0] != 0x01 {
        return None;
    }
    Some(ParkingSensorsEvent {
        valid_mask: PARKING_VALID_VIEW_0102,
        view_system_status: payload[7],
        camera_view_status: payload[9],
        ..ParkingSensorsEvent::default()
    })
}

/// Decode Mazda Gen-1 Public CAN `0x0116` (`YawRate_BrakeControl`, HS-CAN `0x078`, 1-byte PID mask
/// `0x07`, 10 B full frame = 3 × 3-byte PIDs: yaw sum/count, longitudinal accel, brake pressure).
///
/// Returns `(delta, source_mask)` where `source_mask` contains all sensors present in `payload[0]`
/// so SNA values (`qf != 3`, `sample_count == 0`, out-of-range) clear stale validity bits in
/// `MzdCoreEngine` without affecting `0x0169` lateral acceleration.
pub fn decode_yaw_brake_dynamics(payload: &[u8]) -> Option<(VehicleDynamicsEvent, u32)> {
    let mask = *payload.first()?;
    if (mask & 0x80) != 0 || (mask & 0x07) == 0 {
        return None;
    }
    let needed = 1 + 3 * ((mask & 0x07).count_ones() as usize);
    if payload.len() < needed {
        return None;
    }
    let mut idx = 1usize;
    let mut ev = VehicleDynamicsEvent::default();
    let mut source_mask = 0u32;

    if (mask & 0x01) != 0 {
        source_mask |= DYNAMICS_VALID_YAW;
        let sum_raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
        let cnt = payload[idx + 2];
        idx += 3;
        ev.yaw_rate_sum_raw = sum_raw;
        ev.yaw_sample_count = cnt;
        if let Some(yaw_x10) = calibrate_yaw_rate_deg_s_x10(sum_raw, cnt) {
            ev.yaw_rate_deg_s_x10 = yaw_x10;
            ev.valid_mask |= DYNAMICS_VALID_YAW;
        }
    }
    if (mask & 0x02) != 0 {
        source_mask |= DYNAMICS_VALID_LONG_ACCEL;
        let qf = payload[idx];
        let raw = u16::from_le_bytes([payload[idx + 1], payload[idx + 2]]);
        idx += 3;
        ev.long_accel_qf = qf;
        ev.long_accel_raw = raw;
        if let Some(cm_s2) = calibrate_accel_cm_s2(raw, qf) {
            ev.long_accel_cm_s2 = cm_s2;
            ev.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
        }
    }
    if (mask & 0x04) != 0 {
        source_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        let raw = u16::from_le_bytes([payload[idx], payload[idx + 1]]);
        let qf = payload[idx + 2];
        ev.brake_pressure_raw = raw;
        ev.brake_pressure_qf = qf;
        if let Some(kpa) = calibrate_brake_pressure_kpa(raw, qf) {
            ev.brake_pressure_kpa = kpa;
            ev.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        }
    }

    Some((ev, source_mask))
}

/// Decode Mazda Gen-1 Public CAN `0x0169` (`PT_BMS_Info` / `0xD902` Lateral Acceleration, HS-CAN
/// `0x079`, strictly `4 B` with `p[0] == 0x02`).
///
/// Strictly rejects `p[0] == 0x01` (BMS-only) and unknown masks so non-IMU payloads are never
/// misinterpreted as lateral acceleration.
pub fn decode_lateral_accel_dynamics(payload: &[u8]) -> Option<(VehicleDynamicsEvent, u32)> {
    if payload.len() < 4 || payload[0] != 0x02 {
        return None;
    }
    let qf = payload[1];
    let raw = u16::from_le_bytes([payload[2], payload[3]]);
    let mut ev = VehicleDynamicsEvent {
        lat_accel_qf: qf,
        lat_accel_raw: raw,
        ..VehicleDynamicsEvent::default()
    };
    if let Some(cm_s2) = calibrate_accel_cm_s2(raw, qf) {
        ev.lat_accel_cm_s2 = cm_s2;
        ev.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
    }
    Some((ev, DYNAMICS_VALID_LAT_ACCEL))
}

/// Decoded Mazda Gen-1 Public CAN `0x0143` (`MSG_CLUSTER_WARNINGS`, 2B cont mask `ff 0f`, 13 B).
///
/// Extracts `MntSwtch_B_Actl` (`payload[3]` on full mask `ff 0f` = `0x07FF`, 11 × 1 B fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterWarningsFrame {
    pub maint_wrench_active: u8,
}

impl ClusterWarningsFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
        if mask == 0 {
            return None;
        }
        if mask == 0x0001 && payload.len() >= idx + 11 {
            let v = payload[idx + 1];
            return (v != 0xff).then_some(Self {
                maint_wrench_active: v,
            });
        }
        for bit in 0u16..11 {
            if (mask & (1u16 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                if bit == 1 && v != 0xff {
                    return Some(Self {
                        maint_wrench_active: v,
                    });
                }
            }
        }
        None
    }
}

/// Extract the washer-fluid level sensor equipment flag from Mazda Gen-1 Public CAN `0x0143`
/// (`MSG_CLUSTER_WARNINGS`, slot 5 = `p[7]` on `ff 0f` mask or `idx + 5` on bulk `0x0001`).
///
/// Returns `Some(false)` (`0` = unequipped), `Some(true)` (`1` = equipped), or `None` on SNA /
/// out-of-range (`>= 2`) or when slot 5 is absent from the PID mask.
pub fn decode_cluster_washer_level_equipped(payload: &[u8]) -> Option<bool> {
    let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
    if mask == 0 {
        return None;
    }
    let raw = if mask == 0x0001 {
        if payload.len() < idx + 11 {
            return None;
        }
        payload[idx + 5]
    } else {
        if (mask & (1u16 << 5)) == 0 {
            return None;
        }
        let mut found = None;
        for bit in 0u16..11 {
            if (mask & (1u16 << bit)) != 0 {
                let v = *payload.get(idx)?;
                idx += 1;
                if bit == 5 {
                    found = Some(v);
                    break;
                }
            }
        }
        found?
    };
    match raw {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Decode Mazda Gen-1 Public CAN `0x014F` (`MSG_TSR_CONTROL`, `3 B`, `p[0] == 0x01`).
///
/// Extracts `(tsr_mode, tsr_status)` from `(p[1], p[2])`, failing closed on wrong mask,
/// truncated length, or SNA (`0xFF`) in either byte.
pub fn decode_tsr_control(payload: &[u8]) -> Option<(u8, u8)> {
    if payload.len() < 3 || payload[0] != 0x01 || payload[1] == 0xff || payload[2] == 0xff {
        return None;
    }
    Some((payload[1], payload[2]))
}

/// Decode Mazda Gen-1 Public CAN `0x0157` (`MSG_PCM_WARNING_STATUS_2`, `16 B`, `p[0] == 0x01`)
/// powertrain telltales into a `WARN_SRC_0157` delta for `EvtVehicleWarnings` (`0x0022`).
///
/// Fails closed if any decoded telltale byte is SNA (`0xFF`). Intentionally omits `p[15]`
/// (platform-specific cold-start lamp that toggles continuously on healthy vehicles).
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
///
/// Strictly decodes only the 5 verified warning bytes (`p[4]`, `p[5]`, `p[8]`, `p[10]`, `p[11]`),
/// ignoring non-warning status bytes (`p[1]`, `p[7]`, `p[12]`), and fails closed on SNA (`0xFF`).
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
/// so partial frames never clear unrelated warnings. `WARN_COOLANT_TEMP_HIGH` asserts strictly on
/// red overheat (`1` solid or `2` flash), never on blue cold-coolant (`3`, exposed via
/// `coolant_warn_raw`).
pub fn decode_cluster_warnings_telltales(payload: &[u8]) -> Option<VehicleWarningsEvent> {
    const REQUIRED_BITS: u16 = (1 << 2) | (1 << 3) | (1 << 4) | (1 << 6) | (1 << 8);
    let (mask, mut idx) = parse_continuation_pid_mask(payload)?;
    if mask == 0 {
        return None;
    }
    let (coolant, freeze, low_fuel, tpms, awd) = if mask == 0x0001 {
        if payload.len() < idx + 11 {
            return None;
        }
        (
            payload[idx + 2],
            payload[idx + 3],
            payload[idx + 4],
            payload[idx + 6],
            payload[idx + 8],
        )
    } else {
        if (mask & REQUIRED_BITS) != REQUIRED_BITS {
            return None;
        }
        if payload.len() < idx + (mask.count_ones() as usize) {
            return None;
        }
        let mut slots = [0xffu8; 11];
        for (bit, slot) in slots.iter_mut().enumerate() {
            if (mask & (1u16 << bit)) != 0 {
                *slot = *payload.get(idx)?;
                idx += 1;
            }
        }
        (slots[2], slots[3], slots[4], slots[6], slots[8])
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
///
/// Fails closed if any of `p[1..=6]` is SNA (`0xFF`).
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
///
/// Strictly ignores `p[4]` (coolant quality factor, `0x03` on healthy vehicles) and fails closed
/// on wrong mask, truncated length, or SNA (`0xFF`) in `p[1]` / `p[3]`.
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

/// Decoded Mazda Gen-1 Public CAN `0x011B` (`MSG_HEC_MULTI_SWITCH_FUEL`, `mask == 0x04`, 2 bytes).
///
/// Verified across `898` live car fuel frames (`mask = 0x04`, `len = 2`, PID `0xD912`). Strictly
/// rejects `0x011B` frames with other bitmasks (such as `mask = 0x01`, `len = 4`) and SNA `0xFF`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuelLevelFrame {
    pub fuel_level_raw: u8,
}

impl FuelLevelFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        if payload.len() < 2 || payload[0] != 0x04 {
            return None;
        }
        let raw = payload[1];
        if raw == 0xff {
            return None;
        }
        Some(Self {
            fuel_level_raw: raw,
        })
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            engine_rpm: None,
            pcm_speed_kph_x100: None,
            accel_pedal_raw: None,
            coolant_temp_c: None,
            baro_kpa: None,
            odometer_km: None,
            ambient_temp_c: None,
            can_battery_mv: None,
            fuel_level_raw: Some(self.fuel_level_raw),
            steering_torque: None,
            epas_assist_power: None,
        }
    }
}

/// Decoded Mazda Gen-1 Public CAN `0x0119` (`MSG_EPAS_CONTROL`, PID bitmask at `payload[0]`).
///
/// PID layout verified against Stock `libjcimod_can.so` (`MODCAN_DataReadyToParse_Public`) and
/// `1,715` live car frames:
/// - `bit 0` (`0x01`, PID `0xD904`, 2 B `u16 LE`): `SteWhlComp_An_Est` compensated steering wheel
///   angle (`deg_x10 = raw - 16000`, `0.1°` units; fault/SNA `>= 0x7FFE`, physical sanity
///   `±780.0°`). Note: on captured Gen-1 Mazda3 trims (`mask = 0x7E`, `1,715 / 1,715` frames),
///   `bit 0` is unset (`0`), so `steering_deg_x10` stays `None` and is NEVER fabricated from
///   trailing bytes.
/// - `bit 1` (`0x02`, PID `0xD90C`, 1 B): `epas_assist_power` (`0..=36` observed during sharp turns)
/// - `bit 2` (`0x04`, PID `0xD90D`, 1 B): `steering_torque` (`(raw as i16 - 128) as i8`, `0x80 = 0`,
///   verified negative right / positive left against `0x0100` `FR - FL` turns)
/// - `bit 3` (`0x08`, PID `0xD90F`, 1 B): `epas_angle_status`
/// - `bit 4` (`0x10`, PID `0xDA13`, 3 B): `[epas_cont_status, epas_over_temp, epas_warn_buzzer]`
///
/// Trailing bytes `payload[7..10]` on `mask = 0x7E` frames are intentionally ignored because
/// across `1,714 / 1,715` real-car frames they retain stale `0x0116[7..10]` brake-pressure buffer
/// bleed from the VIP gateway staging buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EpasControlFrame {
    pub steering_deg_x10: Option<i16>,
    pub epas_assist_power: Option<u8>,
    pub steering_torque: Option<i8>,
    pub epas_angle_status: Option<u8>,
    pub epas_cont_status: Option<u8>,
    pub epas_over_temp: Option<u8>,
    pub epas_warn_buzzer: Option<u8>,
}

impl EpasControlFrame {
    pub fn decode(payload: &[u8]) -> Option<Self> {
        let mask = *payload.first()?;
        if (mask & 0x1f) == 0 {
            return None;
        }
        let mut idx = 1usize;
        let mut out = Self::default();
        if (mask & 0x01) != 0 {
            let b = payload.get(idx..idx + 2)?;
            idx += 2;
            let raw = u16::from_le_bytes([b[0], b[1]]);
            if raw < 0x7ffe {
                let deg_x10 = i32::from(raw) - i32::from(STEERING_ANGLE_OFFSET_RAW);
                if (-STEERING_ANGLE_MAX_ABS_X10..=STEERING_ANGLE_MAX_ABS_X10).contains(&deg_x10) {
                    out.steering_deg_x10 = Some(deg_x10 as i16);
                }
            }
        }
        if (mask & 0x02) != 0 {
            out.epas_assist_power = Some(*payload.get(idx)?);
            idx += 1;
        }
        if (mask & 0x04) != 0 {
            let raw = *payload.get(idx)?;
            out.steering_torque = Some((i16::from(raw) - 128) as i8);
            idx += 1;
        }
        if (mask & 0x08) != 0 {
            out.epas_angle_status = Some(*payload.get(idx)?);
            idx += 1;
        }
        if (mask & 0x10) != 0 {
            let blk = payload.get(idx..idx + 3)?;
            out.epas_cont_status = Some(blk[0]);
            out.epas_over_temp = Some(blk[1]);
            out.epas_warn_buzzer = Some(blk[2]);
        }
        Some(out)
    }

    pub const fn to_powertrain_delta(&self) -> PowertrainTelemetry {
        PowertrainTelemetry {
            engine_rpm: None,
            pcm_speed_kph_x100: None,
            accel_pedal_raw: None,
            coolant_temp_c: None,
            baro_kpa: None,
            odometer_km: None,
            ambient_temp_c: None,
            can_battery_mv: None,
            fuel_level_raw: None,
            steering_torque: self.steering_torque,
            epas_assist_power: self.epas_assist_power,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtodCalibration {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub scale_num: u32,
    pub scale_den: u32,
    pub offset_mv: i32,
}

impl Default for AtodCalibration {
    fn default() -> Self {
        // Two-point DPS-150 bench-verified Mazda Gen-1 CMU calibration
        // (matching `bsp/mazda-gen1/atod-calibration.json`: 18.367 mV/LSB + 186 mV).
        Self {
            msg_id: MSG_ATOD_RESPONSE_1,
            byte_offset: 0,
            scale_num: 18_367,
            scale_den: 1_000,
            offset_mv: 186,
        }
    }
}

impl AtodCalibration {
    pub fn decode_mv(&self, msg: &VipMessage) -> Option<u16> {
        if msg.msg_id != self.msg_id || self.scale_den == 0 {
            return None;
        }
        let p = msg.payload_slice();
        let off = usize::from(self.byte_offset);
        let lo = *p.get(off)?;
        let hi = *p.get(off + 1)?;
        let raw = u16::from_le_bytes([lo, hi]);
        if raw == 0 || raw == 0xffff {
            return None;
        }
        let den = u64::from(self.scale_den);
        let scaled = ((u64::from(raw) * u64::from(self.scale_num) + den / 2) / den) as i64
            + i64::from(self.offset_mv);
        if scaled < 5_000 || scaled > i64::from(MAX_PLAUSIBLE_BATTERY_MV) {
            return None;
        }
        Some(scaled as u16)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoorUnlockRule {
    pub msg_id: u16,
    pub byte_offset: u8,
    pub mask: u8,
}

impl DoorUnlockRule {
    pub fn matches(&self, msg: &VipMessage) -> bool {
        if msg.msg_id != self.msg_id || self.mask == 0 {
            return false;
        }
        msg.payload_slice()
            .get(usize::from(self.byte_offset))
            .is_some_and(|&b| (b & self.mask) != 0)
    }
}

/// Per-IRQ Renesas VIP SPI wire framer replicating `IUC_SPI_ReTransmission`:
/// - Exactly one 20-byte full-duplex transfer per `GPIO42` falling-edge IRQ
/// - Sends `FRAME_ACK` / `FRAME_NACK` on the NEXT IRQ after RX `Data` / `InvalidChecksum`
/// - Retries unacknowledged TX data once before advancing `in_flight`
/// - Tracks `vip_link_ready` once VIP returns `Ack` or `Data`.
#[derive(Debug, Default)]
pub struct VipSpiFramer {
    tx_ctrl_kind: u8, // 0=normal, 1=ACK, 2=NACK
    awaiting_ack: bool,
    in_flight: Option<VipMessage>,
    send_count: u8,
    tx_queue: VecDeque<VipMessage>,
    vip_link_ready: bool,
}

impl VipSpiFramer {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(64),
            ..Self::default()
        }
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() < 64 {
            self.tx_queue.push_back(msg);
        }
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn tx_queue_len(&self) -> usize {
        self.tx_queue.len() + usize::from(self.in_flight.is_some())
    }

    pub const fn is_link_ready(&self) -> bool {
        self.vip_link_ready
    }

    /// Build the 20-byte TX buffer for the next VIP `GPIO42` IRQ transfer.
    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none() {
                if let Some(msg) = self.tx_queue.pop_front() {
                    self.in_flight = Some(msg);
                    self.send_count = 0;
                }
            }
            if let Some(ref msg) = self.in_flight {
                return (msg.encode(), true);
            }
        }
        (FRAME_IDLE, false)
    }

    /// Decode the 20-byte RX buffer from `SPI_IOC_MESSAGE(1)` and advance ACK/retry state.
    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipFrame {
        let decoded = VipFrame::decode(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipFrame::Ack) || self.send_count > 1);

        match decoded {
            VipFrame::Idle | VipFrame::Nack => {
                self.tx_ctrl_kind = 0;
            }
            VipFrame::Ack => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = 0;
            }
            VipFrame::InvalidChecksum => {
                self.tx_ctrl_kind = 2; // send NACK next IRQ
            }
            VipFrame::Data(_) => {
                self.vip_link_ready = true;
                self.tx_ctrl_kind = 1; // send ACK next IRQ
            }
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }

        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        decoded
    }
}

/// Stateful Renesas VIP SPI protocol decoder producing board-neutral [`HwBusEvent`]s.
#[derive(Debug)]
pub struct VipLinkState {
    pub tx_queue: VecDeque<VipMessage>,
    pressed_buttons: Vec<CarKey>,
    atod_cal: AtodCalibration,
    /// Explicit board opt-in only. A 3-byte payload is otherwise a truncated status.
    pub short_sound_select: bool,
    door_rule: Option<DoorUnlockRule>,
    input_seq: u32,
    last_dimmer_level: u8,
    last_0134_hud_active: Option<bool>,
    last_0134_hud_type: Option<u8>,
    /// Bitmask covering `0x008b..=0x00bb` (49 IDs) for once-per-ID loud logging of
    /// unmapped VIP switch / resistor-ladder fault MsgIDs (zero heap allocations).
    unmapped_switch_logged_mask: u64,
}

impl Default for VipLinkState {
    fn default() -> Self {
        Self::new()
    }
}

impl VipLinkState {
    pub fn new() -> Self {
        Self {
            tx_queue: VecDeque::with_capacity(32),
            pressed_buttons: Vec::with_capacity(8),
            atod_cal: AtodCalibration::default(),
            short_sound_select: false,
            door_rule: None,
            input_seq: 0,
            last_dimmer_level: 0,
            last_0134_hud_active: None,
            last_0134_hud_type: None,
            unmapped_switch_logged_mask: 0,
        }
    }

    /// Bitmask of unrecognized/fault VIP switch MsgIDs (`0x008b..=0x00bb`) already logged
    /// since startup (`bit = 1u64 << (msg_id - 0x008b)`).
    #[inline]
    pub const fn unmapped_switch_seen_mask(&self) -> u64 {
        self.unmapped_switch_logged_mask
    }

    pub fn enqueue(&mut self, msg: VipMessage) {
        if self.tx_queue.len() >= 64 {
            let _ = self.tx_queue.pop_front();
        }
        self.tx_queue.push_back(msg);
    }

    pub fn enqueue_startup_handshake(&mut self) {
        for msg in startup_handshake_messages() {
            self.enqueue(msg);
        }
    }

    pub fn next_tx_frame(&mut self) -> Option<VipMessage> {
        self.tx_queue.pop_front()
    }

    fn next_seq(&mut self) -> u32 {
        self.input_seq = self.input_seq.wrapping_add(1);
        self.input_seq
    }

    #[must_use = "forward decoded VIP bus events into MzdCoreEngine::on_bus_events"]
    pub fn handle_rx(&mut self, msg: VipMessage, now_ms: u64) -> Vec<HwBusEvent> {
        let mut out = Vec::new();
        if let Some(rule) = self.door_rule {
            if rule.matches(&msg) {
                out.push(HwBusEvent::DoorUnlockWake);
            }
        }
        if let Some(mv) = self.atod_cal.decode_mv(&msg) {
            out.push(HwBusEvent::BatteryMv(mv));
        }

        let p = msg.payload_slice();
        match msg.msg_id {
            MSG_SYS_HELLO => {
                // Mirror vim_app / GpioChip.ko + VBS/TAU startup handshake (verified against
                // Stock `74.00.324A` and live Bose vehicle captures): reply with SPI Comm Ready
                // (0x0160), Mic enable (0x004a), VBS Ready (0x0144 [0x01]), generic VIP snapshot
                // poll for TAU status (0x01d5 [0x95, 0x01]), Stock LastMode query (0x0241 [0xFF]),
                // and Stock VolMgr prompt-volume query (0x0244 [0xFF]).
                // Note: 0x0144/0x01d5/0x0241/0x0244 are observe-only/handshake probes — actual TAU
                // source select (`0x01b4`) and unmute (`0x0187`) remain strictly gated by
                // `TauRouteGate::poll_route(now_ms, !stealth_dark && acc_on)`.
                // Never echo MSG_SYS_HELLO back or disturb active CameraPowerPolicy.
                self.enqueue(VipMessage::empty(MSG_SPI_COMM_READY));
                self.enqueue(VipMessage::ascii_bool(MSG_MIC_PWR_EN, true));
                self.enqueue(VipMessage::new(MSG_VBS_READY, &[0x01]));
                self.enqueue(VipMessage::new(MSG_GENERIC_VIP_POLL_REQ, &[0x95, 0x01]));
                self.enqueue(VipMessage::new(MSG_AM_GET_LAST_MODE, &[0xff]));
                self.enqueue(VipMessage::new(MSG_AM_GET_VOL_MGR, &[0xff]));
                out.push(HwBusEvent::BusHello);
            }
            MSG_HB_REQ => {
                self.enqueue(VipMessage::new(MSG_HB_RESP, &[]));
                out.push(HwBusEvent::HeartbeatRequest);
            }
            MSG_VBS_READY => out.push(HwBusEvent::VbsReady),
            // Note: `0x0041` (`Public CAN Status`) and `0x0044` (`Private CAN Status`) in Stock
            // `74.00.324A` (`libjcimod_can`/`libjcimod_bcm`) are CAN bus health notifications —
            // NEVER decode them as `AccChanged(true/false)`! ACC power state is owned strictly by
            // hardware `GPIO106` (`DI_ACC_SENSE`) + `0x00E1` (`MSG_SAFE_SHUTDOWN`).
            MSG_SAFE_SHUTDOWN => out.push(HwBusEvent::SafeShutdown),
            MSG_CAN_IGNITION => {
                if let Some(&b0) = p.first() {
                    // Emit IgnitionChanged ONLY — never synthesize AccChanged(false) from
                    // 0x00e2 = [0x00] (ACC-only mode / bench CMU without CAN keeps ACC ON).
                    out.push(HwBusEvent::IgnitionChanged(decode_can_ignition(b0)));
                }
            }
            MSG_CAN_DAY_MODE => {
                if let Some(&b0) = p.first() {
                    let dimmer_level = p.get(1).copied().unwrap_or(self.last_dimmer_level);
                    out.push(HwBusEvent::Illumination {
                        night_mode: decode_can_day_mode(b0),
                        dimmer_level,
                    });
                }
            }
            MSG_HEC_ILLUMINATION_STATUS => {
                // `0x0118` carries HEC cluster dimmer, parking brake, headlights/dimmer-cancel,
                // ignition control status (`payload[9]`), and un-debounced CAN reverse lamp
                // (`payload[1]`). NEVER emit `HwBusEvent::ReverseRaw` here: `0x0118[1]` leads VIP
                // `0x00C0[3]` by ~430 ms and pulses 37–59 ms during AT P<->D sweeps, so mixing
                // both into `ReverseRaw` causes phase-skew cancellation. Reverse is strictly owned
                // by hardware `GPIO43` (`DI_VIP_SHIFTR`) + debounced VIP `0x00C0[3]`.
                // Emit `DimmerLevel` before `Illumination` so cluster dimmer-only tweaks do not
                // re-trigger `on_can_illumination` while warm boots without a fresh `0x00E0`
                // still settle immediately to the exact day/night state.
                if let Some(hec) = HecIlluminationStatus::decode(p) {
                    self.last_dimmer_level = hec.dimmer_pct;
                    out.push(HwBusEvent::ParkingBrake(hec.parking_brake));
                    out.push(HwBusEvent::DimmerLevel(hec.dimmer_pct));
                    out.push(HwBusEvent::Illumination {
                        night_mode: hec.headlights_active && !hec.dimmer_cancel,
                        dimmer_level: hec.dimmer_pct,
                    });
                    if let Some(ign) = decode_hec_ignition_ctrl(hec.ignition_ctrl_raw) {
                        out.push(HwBusEvent::IgnitionChanged(ign));
                        out.push(HwBusEvent::IgnitionCtrlRaw(hec.ignition_ctrl_raw));
                    }
                    out.push(HwBusEvent::ScbsOnOff(hec.scbs_enabled));
                }
            }
            MSG_IGNITION_STATUS_5SEC => {
                if let Some(raw) = decode_ignition_timer_5sec(p) {
                    out.push(HwBusEvent::IgnitionTimer5SecRaw(raw));
                }
            }
            MSG_GPIO_STATUS => {
                // Verified live Mazda Gen-1 `0x00c0` layout: byte[1]=cam_pg, byte[3]=reverse.
                if let Some(&rev) = p.get(3) {
                    out.push(HwBusEvent::ReverseRaw(rev == 1));
                }
            }
            MSG_WHEEL_SPEED => {
                if let Some(ws) = WheelSpeedFrame::decode(p) {
                    out.push(HwBusEvent::WheelSpeed {
                        speed_kph_x10: ws.speed_kph_x10(),
                        gear: VehicleGear::Unknown,
                    });
                }
            }
            MSG_TRANS_GEAR_ENGINE_INFO => {
                if let Some(tf) = TransGearFrame::decode(p) {
                    if tf.lever_gear != VehicleGear::Unknown {
                        out.push(HwBusEvent::GearChanged(tf.lever_gear));
                    }
                }
            }
            MSG_ENGINE_VEHICLE_THROTTLE => {
                if let Some(f) = EngineVehicleThrottleFrame::decode(p) {
                    let delta = f.to_powertrain_delta();
                    if !delta.is_empty() {
                        out.push(HwBusEvent::Powertrain(delta));
                    }
                }
            }
            MSG_POWERTRAIN_DATA => {
                if let Some(f) = PowerTrainDataFrame::decode(p) {
                    let delta = f.to_powertrain_delta();
                    if !delta.is_empty() {
                        out.push(HwBusEvent::Powertrain(delta));
                    }
                    if f.odo_roll_count != 0xff || f.fuel_pulse != 0xff {
                        out.push(HwBusEvent::EcoPulses {
                            odo_roll_count: f.odo_roll_count,
                            fuel_pulse: f.fuel_pulse,
                        });
                    }
                }
            }
            MSG_EATC_SIS_GROUP => {
                if let Some(siss) = SissStatusFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        siss_status: Some(siss.siss_status),
                        siss_engine_state: Some(siss.siss_engine_state),
                        istop_lamp_green: Some(siss.lamp_green),
                        istop_lamp_amber: Some(siss.lamp_amber),
                        istop_deny_dpf: Some(siss.deny_dpf),
                        istop_deny_nrange: Some(siss.deny_nrange),
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_REGEN_CONTROL => {
                if let Some(rc) = RegenControlFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        regen_ctl_stat: rc.regen_ctl_stat,
                        cap_soc_pct_warn: rc.cap_soc_pct_warn,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_EATC_ENGINE_INFO => {
                if let Some(oil) = EngineOilInfoFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        oil_deteriorate_lvl: Some(oil.oil_deteriorate_lvl),
                        ..EcoBusDelta::default()
                    }));
                    out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
                        oil_deteriorate_raw: Some(oil.oil_deteriorate_lvl),
                        oil_level_monitor: oil.oil_level_monitor,
                        oil_level_sens_warn: oil.oil_level_sens_warn,
                        ..MaintBusDelta::default()
                    }));
                }
            }
            MSG_ENGINE_CONF => {
                if let Some(ec) = EngineConfFrame::decode(p) {
                    if ec.fuel_type.is_some() {
                        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                            fuel_type_primary: ec.fuel_type,
                            ..EcoBusDelta::default()
                        }));
                    }
                    out.push(HwBusEvent::MaintUpdate(MaintBusDelta {
                        fuel_type: ec.fuel_type,
                        ols_variant: ec.ols_variant,
                        ..MaintBusDelta::default()
                    }));
                }
            }
            MSG_GCC_TELEMETRY => {
                if let Some(f) = GccTelemetryFrame::decode(p) {
                    match f {
                        GccTelemetryFrame::DiagIgTimer { ig_on_timer_s } => {
                            out.push(HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                                observed_mono_ms: now_ms,
                                ig_on_timer_s,
                                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                                ..VehicleClockEvent::default()
                            }));
                        }
                        GccTelemetryFrame::AscIca {
                            ica_type: Some(ica),
                            ..
                        } => {
                            out.push(HwBusEvent::IcaType(ica));
                        }
                        GccTelemetryFrame::RuntimeVoltage {
                            global_real_time_ds,
                            power_mode_raw,
                            ..
                        } => {
                            if let Some(ds) = global_real_time_ds {
                                out.push(HwBusEvent::GlobalRealTimeDs(ds));
                            }
                            let mut flags = 0u8;
                            if global_real_time_ds.is_some() {
                                flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
                            }
                            let pm = if power_mode_raw != VEHICLE_CLOCK_POWER_MODE_SNA {
                                flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
                                power_mode_raw
                            } else {
                                0
                            };
                            if flags != 0 {
                                out.push(HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                                    observed_mono_ms: now_ms,
                                    global_real_time_ds: global_real_time_ds.unwrap_or(0),
                                    ig_on_timer_s: 0,
                                    flags,
                                    power_mode_raw: pm,
                                }));
                            }
                        }
                        GccTelemetryFrame::RegenAmpRoof {
                            regen_type,
                            bisg_type,
                            ..
                        } => {
                            if regen_type.is_some() || bisg_type.is_some() {
                                out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                                    regen_type,
                                    bisg_type,
                                    ..EcoBusDelta::default()
                                }));
                            }
                        }
                        GccTelemetryFrame::VehicleSpec {
                            engine_fuel_cap: Some(fuel_cap),
                            ..
                        } => {
                            out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                                fuel_type_fallback: Some(fuel_cap),
                                ..EcoBusDelta::default()
                            }));
                        }
                        _ => {}
                    }
                    if let Some(cap_delta) = f.to_capabilities_delta() {
                        out.push(HwBusEvent::VehicleCapabilitiesUpdate(cap_delta));
                    }
                    let delta = f.to_powertrain_delta();
                    if !delta.is_empty() {
                        out.push(HwBusEvent::Powertrain(delta));
                    }
                }
            }
            MSG_HEC_DISP_CONFIG => {
                if let Some(cfg) = HecDispConfigFrame::decode(p) {
                    if cfg.hud_equipped.is_some()
                        || cfg.hud_version_status.is_some()
                        || cfg.dist_unit_cfg.is_some()
                    {
                        out.push(HwBusEvent::HudEquipment {
                            equipped: cfg.hud_equipped,
                            active: None,
                            hud_type: None,
                            version_status: cfg.hud_version_status,
                            dist_unit_cfg: cfg.dist_unit_cfg,
                        });
                    }
                    let eco = EcoBusDelta {
                        dist_unit_cfg: cfg.dist_unit_cfg,
                        avg_fuel_rst_hec: cfg.avg_fuel_rst_hec,
                        cluster_avg_fuel_raw: cfg.cluster_avg_fuel_raw,
                        ..EcoBusDelta::default()
                    };
                    if !eco.is_empty() {
                        out.push(HwBusEvent::EcoUpdate(eco));
                    }
                    let vs = VehicleSettingsBusDelta {
                        dist_unit_cfg: cfg.dist_unit_cfg,
                        dist_unit_actl: cfg.dist_unit_actl,
                        temp_unit_cfg: cfg.temp_unit_cfg,
                        temp_unit_actl: cfg.temp_unit_actl,
                        hud_height_raw: cfg.hud_height_raw,
                        hud_rotation_raw: cfg.hud_rotation_raw,
                        ..VehicleSettingsBusDelta::default()
                    };
                    if !vs.is_empty() {
                        out.push(HwBusEvent::VehicleSettingsRx(vs));
                    }
                }
            }
            MSG_HEC_DISP_STATUS => {
                if let Some(st) = HecDispStatusFrame::decode(p) {
                    if st.hud_active.is_some() || st.hud_type.is_some() {
                        out.push(HwBusEvent::HudEquipment {
                            equipped: None,
                            active: st.hud_active,
                            hud_type: st.hud_type,
                            version_status: None,
                            dist_unit_cfg: None,
                        });
                    }
                    if st.fuel_unit_cfg.is_some() {
                        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                            fuel_unit_cfg: st.fuel_unit_cfg,
                            ..EcoBusDelta::default()
                        }));
                    }
                    if st.hud_active.is_some() || st.hud_type.is_some() {
                        if let Some(active) = st.hud_active {
                            self.last_0134_hud_active = Some(active);
                        }
                        if let Some(hud_type) = st.hud_type {
                            self.last_0134_hud_type = Some(hud_type);
                        }
                        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                            hud_active: st.hud_active,
                            hud_type: st.hud_type,
                            ..VehicleSettingsBusDelta::default()
                        }));
                        if let (Some(active), Some(hud_type)) =
                            (self.last_0134_hud_active, self.last_0134_hud_type)
                        {
                            out.push(HwBusEvent::VehicleCapabilitiesUpdate(
                                VehicleCapabilitiesEvent {
                                    observed_blocks_mask: VEH_CAP_BLK_HEC_0134,
                                    feature_flags: if active { VEH_CAP_FEAT_HUD_ACTIVE } else { 0 },
                                    hud_type,
                                    ..VehicleCapabilitiesEvent::default()
                                },
                            ));
                        }
                    }
                }
            }
            MSG_HEC_CUSTOMISED_1 => {
                if let Some(hc) = HecCustomised1Frame::decode(p) {
                    if let Some(mode) = hc.trip_reset_sync_mode {
                        out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                            trip_reset_sync_mode: Some(mode),
                            ..EcoBusDelta::default()
                        }));
                    }
                    let vs = VehicleSettingsBusDelta {
                        hec_headlight_on_warn_vol: hc.headlight_on_warn_vol,
                        hec_ldws_alert_sound: hc.ldws_alert_sound,
                        hec_turn_signal_vol: hc.turn_signal_vol,
                        hec_ldws_vol: hc.ldws_vol,
                        hec_bsm_vol: hc.bsm_vol,
                        hec_fuel_trip_a_sync: hc.fuel_trip_a_sync,
                        hec_afs_enabled: hc.afs_enabled,
                        ..VehicleSettingsBusDelta::default()
                    };
                    if !vs.is_empty() {
                        out.push(HwBusEvent::VehicleSettingsRx(vs));
                    }
                }
            }
            MSG_RBCM_CUSTOMISED => {
                if let Some(r) = RbcmCustomisedFrame::decode(p) {
                    out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                        rbcm_at5_door_lock: Some(r.at5_door_lock),
                        rbcm_int_light_timeout: Some(r.int_light_timeout),
                        rbcm_int_light_door_open: Some(r.int_light_door_open),
                        rbcm_headlight_off_timer: Some(r.headlight_off_timer),
                        rbcm_three_blink: Some(r.three_blink),
                        rbcm_rain_wipers: Some(r.rain_wipers),
                        rbcm_auto_headlight_sens: Some(r.auto_headlight_sens),
                        rbcm_drl_enabled: Some(r.drl_enabled),
                        rbcm_mt_door_lock: Some(r.mt_door_lock),
                        rbcm_coming_home_light: Some(r.coming_home_light),
                        rbcm_leaving_home_light: Some(r.leaving_home_light),
                        rbcm_at6_door_lock: Some(r.at6_door_lock),
                        ..VehicleSettingsBusDelta::default()
                    }));
                }
            }
            MSG_SSU_CUSTOMISED => {
                if let Some(s) = SsuCustomisedFrame::decode(p) {
                    out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                        ssu_walk_away_lock: Some(s.walk_away_lock),
                        ssu_auto_relock_time: Some(s.auto_relock_time),
                        ssu_keyless_unlock_mode: Some(s.keyless_unlock_mode),
                        ssu_keyless_beep_vol: Some(s.keyless_beep_vol),
                        ..VehicleSettingsBusDelta::default()
                    }));
                }
            }
            MSG_HEC_CUSTOMISED_2 => {
                if let Some(h2) = HecCustomised2Frame::decode(p) {
                    out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                        hec_bsm_enabled: Some(h2.bsm_enabled),
                        ..VehicleSettingsBusDelta::default()
                    }));
                }
            }
            MSG_FSC2_CUSTOMISED => {
                if let Some(f2) = Fsc2CustomisedFrame::decode(p) {
                    out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                        fsc_hbc_enabled: Some(f2.hbc_enabled),
                        ..VehicleSettingsBusDelta::default()
                    }));
                }
            }
            // Dedicated 1-byte raw HUD readbacks (`libjcimod_can @ 0xf2bc..0xf51c`, `payload[0]`, no mask)
            MSG_HUD_TILT_STATUS => {
                if let Some(&v) = p.first() {
                    if (1..=27).contains(&v) {
                        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                            hud_height_raw: Some(v),
                            ..VehicleSettingsBusDelta::default()
                        }));
                    }
                }
            }
            MSG_HUD_BRIGHTNESS_STATUS => {
                if let Some(&v) = p.first() {
                    if v <= 40 {
                        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                            hud_brightness_raw: Some(v),
                            ..VehicleSettingsBusDelta::default()
                        }));
                    }
                }
            }
            MSG_HUD_CALIBRATION_STATUS => {
                if let Some(&v) = p.first() {
                    if v <= 4 {
                        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                            hud_calibration_raw: Some(v),
                            ..VehicleSettingsBusDelta::default()
                        }));
                    }
                }
            }
            MSG_HUD_AUTO_BRIGHT_STATUS => {
                if let Some(&v) = p.first() {
                    if v <= 1 {
                        out.push(HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                            hud_auto_brightness_raw: Some(v),
                            ..VehicleSettingsBusDelta::default()
                        }));
                    }
                }
            }
            MSG_CLUSTER_WARNINGS => {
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
            MSG_WIPER_LIGHTS_TURN_STATUS => {
                if let Some(body) = decode_wiper_lights_turn_status(p) {
                    out.push(HwBusEvent::BodyLightingWipersUpdate(body));
                    if p[9] != 0xff {
                        out.push(HwBusEvent::VehicleCapabilitiesUpdate(
                            VehicleCapabilitiesEvent {
                                observed_blocks_mask: VEH_CAP_BLK_WIPER_0101,
                                feature_flags: if p[9] != 0 {
                                    VEH_CAP_FEAT_AUTO_LIGHT_OFF
                                } else {
                                    0
                                },
                                ..VehicleCapabilitiesEvent::default()
                            },
                        ));
                    }
                }
            }
            MSG_PARKING_ASSISTANCE => {
                if let Some(parking) = decode_parking_assistance(p) {
                    out.push(HwBusEvent::ParkingSensorsUpdate(parking));
                }
                if let Some(warn) = decode_parking_assistance_warnings(p) {
                    out.push(HwBusEvent::VehicleWarningsUpdate(warn));
                }
            }
            MSG_PCM_WARNING_STATUS_1 => {
                if let Some(warn) = decode_pcm_warning_status_1_warnings(p) {
                    out.push(HwBusEvent::VehicleWarningsUpdate(warn));
                }
            }
            MSG_TSR_CONTROL => {
                if let Some((tsr_mode, tsr_status)) = decode_tsr_control(p) {
                    out.push(HwBusEvent::TsrStatus {
                        tsr_mode,
                        tsr_status,
                    });
                }
            }
            MSG_POWERTRAIN_WARNINGS => {
                if let Some(warn) = decode_powertrain_group_warnings(p) {
                    out.push(HwBusEvent::VehicleWarningsUpdate(warn));
                }
            }
            MSG_PARKING_SENSOR_INFO => {
                if let Some(parking) = decode_parking_sensor_info(p) {
                    out.push(HwBusEvent::ParkingSensorsUpdate(parking));
                }
            }
            MSG_YAW_RATE_BRAKE_CONTROL => {
                if let Some((delta, source_mask)) = decode_yaw_brake_dynamics(p) {
                    out.push(HwBusEvent::VehicleDynamicsUpdate { delta, source_mask });
                }
            }
            MSG_PT_BMS_INFO => {
                if let Some((delta, source_mask)) = decode_lateral_accel_dynamics(p) {
                    out.push(HwBusEvent::VehicleDynamicsUpdate { delta, source_mask });
                }
            }
            MSG_DSC_CONTROL_STATUS => {
                if let Some(safety) = decode_dsc_control_status(p) {
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_KEYLESS_CONTROL_STATUS => {
                if let Some(k) = decode_keyless_control_status(p) {
                    out.push(HwBusEvent::KeylessDriverUpdate(k));
                }
            }
            MSG_SCBS_CONTROL_STATUS => {
                if let Some(frame) = decode_scbs_control_frame(p) {
                    out.push(HwBusEvent::ScbsControlUpdate {
                        safety: frame.safety,
                        cam_overtemp_raw: frame.cam_overtemp_raw,
                    });
                }
            }
            MSG_RCM_AIRBAG_SEATBELT_STATUS => {
                if let Some(safety) = decode_rcm_airbag_seatbelt_status(p) {
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_SMART_BRAKE_SYSTEM_STATUS => {
                if let Some(safety) = decode_smart_brake_system_status(p) {
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_BSM_BLIND_SPOT_STATUS => {
                if let Some(safety) = decode_bsm_blind_spot_status(p) {
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_TPMS_LAMP_CONTROL => {
                if let Some((body, safety)) = decode_tpms_lamp_control(p) {
                    out.push(HwBusEvent::BodyLightingWipersUpdate(body));
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_GATEWAY_INFORMATION_1 => {
                if let Some(body) = decode_gateway_information_1(p) {
                    out.push(HwBusEvent::BodyLightingWipersUpdate(body));
                }
            }
            MSG_CCM_INFORMATION => {
                if let Some(safety) = decode_ccm_information(p) {
                    out.push(HwBusEvent::SafetyAdasUpdate(safety));
                }
            }
            MSG_FBCM_INFO_GROUP => {
                if let Some(body) = decode_fbcm_info_group(p) {
                    out.push(HwBusEvent::BodyLightingWipersUpdate(body));
                }
            }
            MSG_SMART_KEYLESS_KEY_ID => {
                if let Some(k) = decode_smart_keyless_key_id(p) {
                    out.push(HwBusEvent::KeylessDriverUpdate(k));
                }
            }
            MSG_IELOOP_BARS => {
                if let Some(bars) = IeloopBarsFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        regen_bar_lvl: bars.regen_bar_lvl,
                        cap_charge_bar_lvl: bars.cap_charge_bar_lvl,
                        cap_to_elec_active: bars.cap_to_elec_active,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_IELOOP_TOTALS => {
                if let Some(tot) = IeloopTotalsFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        svd_fuel_rate_raw: tot.svd_fuel_rate_raw,
                        svd_fuel_ieloop_raw: tot.svd_fuel_ieloop_raw,
                        regen_power_iel_raw: tot.regen_power_iel_raw,
                        elec_load_iel_raw: tot.elec_load_iel_raw,
                        is_continuous_tick: true,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_DCDC_CONTROL => {
                if let Some(dcdc) = DcdcControlFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        dcdc_forced_term: dcdc.forced_termination,
                        dcdc_ctl_start: dcdc.dcdc_ctl_start,
                        dcdc_dir_cnnct_rly: dcdc.dir_cnnct_rly,
                        dcdc_rstrt_swtch: dcdc.rstrt_swtch_ctl,
                        dcdc_out_u_rq: dcdc.dcdc_out_u_rq,
                        dcdc_capa_dchrg: dcdc.capa_dchrg_rq,
                        dcdc_soc_chrg_over_u_rq: dcdc.dcdc_soc_chrg_over_u_rq,
                        is_continuous_tick: true,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_PCM_WARNING_STATUS_2 => {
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
            MSG_SISS_GROUP => {
                if let Some(sg) = SissGroupFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        istop_deny_batt: sg.deny_batt,
                        istop_deny_ac: sg.deny_ac,
                        istop_deny_key_cabin: sg.deny_key_cabin,
                        istop_deny_steer: sg.deny_steer,
                        istop_deny_brake: sg.deny_brake,
                        istop_pt_ready: sg.pt_ready,
                        istop_ready: sg.ready,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_IDM_CYL_STATE => {
                if let Some(cyl) = IdmCylStateFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        siss_engine_state: cyl.siss_engine_state,
                        cyl_state: cyl.cyl_state,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_IELOOP_FLOW => {
                if let Some(fl) = IeloopFlowFrame::decode(p) {
                    out.push(HwBusEvent::EcoUpdate(EcoBusDelta {
                        energy_flow_state: fl.energy_flow_state,
                        cap_soc_level: fl.cap_soc_level,
                        ..EcoBusDelta::default()
                    }));
                }
            }
            MSG_HEC_MULTI_SWITCH_FUEL => {
                if let Some(f) = FuelLevelFrame::decode(p) {
                    out.push(HwBusEvent::Powertrain(f.to_powertrain_delta()));
                }
            }
            MSG_EPAS_CONTROL => {
                if let Some(epas) = EpasControlFrame::decode(p) {
                    if let Some(deg_x10) = epas.steering_deg_x10 {
                        out.push(HwBusEvent::SteeringAngle(deg_x10));
                    }
                    let delta = epas.to_powertrain_delta();
                    if !delta.is_empty() {
                        out.push(HwBusEvent::Powertrain(delta));
                    }
                }
            }
            MSG_TAU_STATUS => {
                if let Some(snap) = decode_tau_status(p) {
                    if snap.has_any_field() {
                        out.push(HwBusEvent::TauStatus(snap));
                    }
                }
            }
            MSG_AMP_STATUS_2 => {
                if let Some(st) = AmpStatus2::decode(p) {
                    let snap = st.to_snapshot().with_raw(p);
                    if snap.has_any_field() {
                        out.push(HwBusEvent::AmpStatus2(snap));
                    }
                }
            }
            MSG_AMP_STATUS_1 => {
                if let Some(st) = AmpStatus1::decode(p) {
                    let snap = st.to_snapshot();
                    if snap.has_any_field() {
                        out.push(HwBusEvent::AmpStatus1(snap));
                    }
                }
            }
            MSG_SOUND_SELECT_STATUS => {
                if let Some(snap) = decode_sound_select_status(p) {
                    out.push(HwBusEvent::SoundSelectStatus(snap));
                } else if self.short_sound_select {
                    // Preserve the strict 4-byte decoder above. Short reports only
                    // establish a source, never a synthesized ducking state.
                    if let [0x01, src @ (0x03 | 0x10 | 0x13 | 0x18), 0x00] = p {
                        out.push(HwBusEvent::SoundSource(*src));
                    }
                }
            }
            MSG_RADIO_STATUS => {
                if let [0x03, 0..=3, stereo @ 0..=1] = p {
                    out.push(HwBusEvent::RadioStereo(*stereo == 1));
                }
            }
            MSG_RADIO_CHANNEL => {
                // Full 0x0198 only. A zero step (seen while playing CMU media),
                // transient seek/scan modes and other bands cannot resolve a tune.
                if p.len() == 13 && p[0] == 0x07 && matches!(p[1], 0x00 | 0x80) && p[2] == 0 {
                    let step = u16::from_le_bytes([p[3], p[4]]);
                    if step != 0 {
                        out.push(HwBusEvent::FmChannel(step));
                    }
                }
            }
            MSG_ENTERTAINMENT_MUTE_STATUS => {
                if let Some(&b0) = p.first() {
                    if b0 == 0x01 || b0 == 0x02 {
                        out.push(HwBusEvent::EntertainmentMute(b0 == 0x02));
                    }
                }
            }
            MSG_LAST_MODE_STATUS => {
                if p.len() >= 5 {
                    out.push(HwBusEvent::LastMode {
                        ent_muted: p[0] == 0x02,
                        active_src: p[1],
                        prev_src: p[2],
                        broadcast_src: p[3],
                        current_src: p[4],
                    });
                }
            }
            MSG_AM_VOL_MGR_STATUS => {
                if let Some((bthf_vol, ringtone_vol, navi_vol)) = decode_vol_mgr_status(p) {
                    out.push(HwBusEvent::PromptVolumes {
                        bthf_vol,
                        ringtone_vol,
                        navi_vol,
                    });
                }
            }
            MSG_VOLUME_ROTARY_CW
            | MSG_VOLUME_ROTARY_CCW
            | MSG_COMMANDER_ROTARY_CW
            | MSG_COMMANDER_ROTARY_CCW => {
                let steps = i16::from(p.first().copied().unwrap_or(1).clamp(1, 16));
                let (id, delta) = match msg.msg_id {
                    MSG_VOLUME_ROTARY_CW => (RotaryId::Volume, steps),
                    MSG_VOLUME_ROTARY_CCW => (RotaryId::Volume, -steps),
                    MSG_COMMANDER_ROTARY_CW => (RotaryId::Commander, steps),
                    _ => (RotaryId::Commander, -steps),
                };
                let seq = self.next_seq();
                out.push(HwBusEvent::Input(MzdInputEvent::rotary(
                    now_ms as u32,
                    id,
                    delta,
                    seq,
                )));
            }
            MSG_ALL_BUTTONS_RELEASED => {
                let released = std::mem::take(&mut self.pressed_buttons);
                for key in released {
                    let seq = self.next_seq();
                    out.push(HwBusEvent::Input(MzdInputEvent::button(
                        now_ms as u32,
                        key,
                        false,
                        seq,
                    )));
                }
            }
            0x008b..=0x00bb => {
                let key = map_vip_switch_msgid(msg.msg_id);
                let pressed = p.first().copied().unwrap_or(1) != 0;
                if let Some(key) = key {
                    if pressed {
                        if !self.pressed_buttons.contains(&key) && self.pressed_buttons.len() < 24 {
                            self.pressed_buttons.push(key);
                            out.push(HwBusEvent::VipSwitchRaw {
                                msg_id: msg.msg_id,
                                key: Some(key),
                                pressed: true,
                            });
                            let seq = self.next_seq();
                            out.push(HwBusEvent::Input(MzdInputEvent::button(
                                now_ms as u32,
                                key,
                                true,
                                seq,
                            )));
                        }
                    } else if let Some(pos) = self.pressed_buttons.iter().position(|&k| k == key) {
                        self.pressed_buttons.remove(pos);
                        out.push(HwBusEvent::VipSwitchRaw {
                            msg_id: msg.msg_id,
                            key: Some(key),
                            pressed: false,
                        });
                        let seq = self.next_seq();
                        out.push(HwBusEvent::Input(MzdInputEvent::button(
                            now_ms as u32,
                            key,
                            false,
                            seq,
                        )));
                    }
                } else {
                    out.push(HwBusEvent::VipSwitchRaw {
                        msg_id: msg.msg_id,
                        key: None,
                        pressed,
                    });
                    let bit = 1u64 << (msg.msg_id - 0x008b);
                    if (self.unmapped_switch_logged_mask & bit) == 0 {
                        self.unmapped_switch_logged_mask |= bit;
                        if is_vip_switch_fault_msgid(msg.msg_id) {
                            eprintln!(
                                "mzd-vip: switch resistor-ladder fault/reserved MsgID 0x{:04x} (len={} payload={:02x?})",
                                msg.msg_id, msg.len, p
                            );
                        } else {
                            eprintln!(
                                "mzd-vip: unrecognized VIP switch MsgID 0x{:04x} (len={} payload={:02x?}); unmapped to CarKey",
                                msg.msg_id, msg.len, p
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// Returns `true` for Mazda Gen-1 SW1..SW3 resistor-ladder fault/gap MsgIDs (`0x0095..=0x0097`,
/// `0x00a2..=0x00a4`, `0x00af..=0x00b1`) inside the `0x008b..=0x00bb` switch range.
#[inline]
pub const fn is_vip_switch_fault_msgid(msg_id: u16) -> bool {
    matches!(
        msg_id,
        0x0095..=0x0097 | 0x00a2..=0x00a4 | 0x00af..=0x00b1
    )
}

/// Live-verified Mazda Gen-1 SW1..SW4 resistor-ladder MsgID map (fault IDs stay `None`).
///
/// Key provenance verified against Stock `74.00.324A` (`TUIMAPPER_CheckCMU3Buttons` 3-button
/// diagnostic chord `Music + Favorites + Mute` + `libjciuiasystem.so::buttonList` + live car logs):
/// - `0x0090` (`SW1Button6`): steering-wheel Mute (`CarKey::SwcMute`)
/// - `0x0091` (`SW1Button7`, Stock `vim_app` default): steering-wheel Vol- (`CarKey::SwcVolDown`)
/// - `0x0092` (`SW1Button8`, Stock `vim_app` default): steering-wheel Seek+ (`CarKey::SwcTrackNext`)
/// - `0x0093` (`SW1Button9`, Stock `vim_app` default): steering-wheel Seek- (`CarKey::SwcTrackPrev`)
/// - `0x0094` (`SW1Button10`, `KEY_SLASH`): center-console Volume-Knob Mute push (`CarKey::SwcMute`)
/// - `0x00a7` (`SW3Button3`, `KEY_E`): center-console Music `♪` (`CarKey::Music`)
/// - `0x00a8` (`SW3Button4`, `KEY_R`): center-console Nav `▲` (`CarKey::Nav`)
/// - `0x00a9` (`SW3Button5`, `KEY_T`): center-console Favorites `★` (`CarKey::Favorites`; `0x00b6`
///   retained as a backwards-compatibility alias)
/// - `0x00b2` (`SW4Button1`, `KEY_HOME`): center-console Home (`CarKey::Home`)
/// - `0x00b3` (`SW4Button2`, `KEY_BACKSPACE`): center-console Back (`CarKey::Back`)
pub const fn map_vip_switch_msgid(msg_id: u16) -> Option<CarKey> {
    match msg_id {
        0x008b => Some(CarKey::SwcVolDown),
        0x008c => Some(CarKey::SwcVolUp),
        0x008d => Some(CarKey::SwcTrackNext),
        0x008e => Some(CarKey::SwcTrackPrev),
        0x008f => Some(CarKey::Music),
        0x0090 | 0x0094 => Some(CarKey::SwcMute),
        0x0091 => Some(CarKey::SwcVolDown),
        0x0092 => Some(CarKey::SwcTrackNext),
        0x0093 => Some(CarKey::SwcTrackPrev),
        0x0098 => Some(CarKey::SwcVoice),
        0x0099 => Some(CarKey::SwcCallAnswer),
        0x009a => Some(CarKey::SwcCallHangup),
        0x009b => Some(CarKey::Back),
        0x009d => Some(CarKey::CommanderUp),
        0x009e => Some(CarKey::CommanderPush),
        0x009f => Some(CarKey::CommanderDown),
        0x00a0 => Some(CarKey::CommanderLeft),
        0x00a1 => Some(CarKey::CommanderRight),
        0x00a7 => Some(CarKey::Music),
        0x00a8 => Some(CarKey::Nav),
        0x00a9 | 0x00b6 => Some(CarKey::Favorites),
        0x00aa => Some(CarKey::CommanderUp),
        0x00ab => Some(CarKey::CommanderPush),
        0x00ac => Some(CarKey::CommanderDown),
        0x00ad => Some(CarKey::CommanderLeft),
        0x00ae => Some(CarKey::CommanderRight),
        0x00b2 => Some(CarKey::Home),
        0x00b3 => Some(CarKey::Back),
        0x00b4 => Some(CarKey::Nav),
        0x00b5 => Some(CarKey::Music),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use mzdd_core::HalError;
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    const SPI_IOC_WR_MODE: libc::c_ulong = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: libc::c_ulong = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: libc::c_ulong = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: libc::c_ulong = 0x4020_6b00;

    #[repr(C)]
    #[derive(Default)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        tx_nbits: u8,
        rx_nbits: u8,
        word_delay_usecs: u8,
        pad: u8,
    }

    /// Zero-allocation 1-syscall sysfs GPIO read via `pread(fd, buf, 2, 0)`.
    #[inline]
    pub fn pread_gpio_bool(fd: RawFd) -> Option<bool> {
        let mut buf = [0u8; 2];
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n <= 0 {
            return None;
        }
        match buf[0] {
            b'1' => Some(true),
            b'0' => Some(false),
            _ => None,
        }
    }

    pub fn open_gpio_input_file(gpio: u32) -> Option<File> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
        if !dir.exists() {
            let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
        }
        let _ = fs::write(dir.join("direction"), "in\n");
        File::open(dir.join("value")).ok()
    }

    pub fn open_gpio_falling_irq(gpio: u32) -> Option<File> {
        let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
        if !dir.exists() {
            if let Err(e) = fs::write("/sys/class/gpio/export", format!("{gpio}\n")) {
                eprintln!("mzd-vip: GPIO{gpio} IRQ export failed: {e}");
            }
        }
        if let Err(e) = fs::write(dir.join("direction"), "in\n") {
            eprintln!("mzd-vip: GPIO{gpio} IRQ direction=in failed: {e}");
            return None;
        }
        if let Err(e) = fs::write(dir.join("active_low"), "0\n") {
            eprintln!("mzd-vip: GPIO{gpio} IRQ active_low=0 failed: {e}");
        }
        if let Err(e) = fs::write(dir.join("edge"), "falling\n") {
            eprintln!("mzd-vip: GPIO{gpio} IRQ edge=falling failed: {e}");
            return None;
        }
        let file = match File::open(dir.join("value")) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("mzd-vip: GPIO{gpio} IRQ value open failed: {e}");
                return None;
            }
        };
        let _ = pread_gpio_bool(file.as_raw_fd()); // clear initial pending edge
        Some(file)
    }

    pub fn probe_acc_on() -> bool {
        match open_gpio_input_file(HW_ACC_SENSE_GPIO).and_then(|f| pread_gpio_bool(f.as_raw_fd())) {
            Some(raw_high) => !raw_high,
            None => true,
        }
    }

    pub fn probe_reverse_gpio() -> bool {
        open_gpio_input_file(HW_REVERSE_GPIO)
            .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
            .unwrap_or(false)
    }

    /// Hardware `DO_WDI` (`GPIO84`) watchdog kicker (`300 us` high pulse every `400 ms`).
    pub struct WdiKicker {
        value_path: PathBuf,
        last_kick: Option<Instant>,
        seq: u32,
        write_failed: bool,
    }

    impl WdiKicker {
        pub fn open() -> Self {
            let dir = PathBuf::from(format!("/sys/class/gpio/gpio{HW_WDI_GPIO}"));
            if !dir.exists() {
                if let Err(e) = fs::write("/sys/class/gpio/export", format!("{HW_WDI_GPIO}\n")) {
                    eprintln!("mzd-vip: DO_WDI gpio{HW_WDI_GPIO} export failed: {e}");
                }
            }
            if let Err(e) = fs::write(dir.join("direction"), "out\n") {
                eprintln!("mzd-vip: DO_WDI gpio{HW_WDI_GPIO} direction=out failed: {e}");
            }
            let value_path = dir.join("value");
            let mut k = Self {
                value_path,
                last_kick: None,
                seq: 0,
                write_failed: false,
            };
            let _ = k.kick_if_due();
            k
        }

        pub fn kick_if_due(&mut self) -> Option<u32> {
            let due = self.last_kick.map_or(true, |t| {
                t.elapsed() >= Duration::from_millis(u64::from(mzd_protocol::WDI_PERIOD_MS))
            });
            if !due {
                return None;
            }
            let r1 = fs::write(&self.value_path, "1\n");
            thread::sleep(Duration::from_micros(300));
            let r0 = fs::write(&self.value_path, "0\n");
            match (r1, r0) {
                (Ok(()), Ok(())) => {
                    if self.write_failed {
                        eprintln!(
                            "mzd-vip: DO_WDI {} writes recovered",
                            self.value_path.display()
                        );
                        self.write_failed = false;
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    if !self.write_failed {
                        eprintln!(
                            "mzd-vip: DO_WDI {} pulse failed: {e}",
                            self.value_path.display()
                        );
                        self.write_failed = true;
                    }
                }
            }
            self.last_kick = Some(Instant::now());
            self.seq = self.seq.wrapping_add(1);
            Some(self.seq)
        }
    }

    /// Full-duplex 20-byte Linux `/dev/spidev1.0` VIP SPI bus with interrupt-driven `GPIO42`
    /// falling-edge `poll(POLLPRI)` + zero-alloc `pread` fallback (`cs_change = 0`).
    pub struct VipSpiBus {
        file: File,
        irq_file: Option<File>,
        has_edge_irq: bool,
    }

    impl VipSpiBus {
        pub fn open(dev: &str, irq_gpio: u32) -> Result<Self, HalError> {
            let file = OpenOptions::new().read(true).write(true).open(dev)?;
            let fd = file.as_raw_fd();
            let mode = VIP_SPI_MODE;
            let bpw: u8 = 8;
            let speed = VIP_SPI_SPEED_HZ;
            unsafe {
                if libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                if libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bpw) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                if libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
            }
            let (irq_file, has_edge_irq) = match open_gpio_falling_irq(irq_gpio) {
                Some(f) => (Some(f), true),
                None => match open_gpio_input_file(irq_gpio) {
                    Some(f) => {
                        eprintln!(
                            "mzd-vip: WARNING: GPIO{irq_gpio} falling-edge IRQ unavailable; falling back to 4ms level polling"
                        );
                        (Some(f), false)
                    }
                    None => {
                        eprintln!(
                            "mzd-vip: WARNING: GPIO{irq_gpio} IRQ input unavailable; VIP slave IRQ wakeups degraded"
                        );
                        (None, false)
                    }
                },
            };
            Ok(Self {
                file,
                irq_file,
                has_edge_irq,
            })
        }

        #[inline]
        pub fn is_irq_low(&self) -> bool {
            self.irq_file
                .as_ref()
                .and_then(|f| pread_gpio_bool(f.as_raw_fd()))
                .map(|high| !high)
                .unwrap_or(false)
        }

        /// Wait for VIP falling-edge IRQ on `GPIO42` (`poll(POLLPRI | POLLERR)` up to `timeout_ms`).
        ///
        /// Falls back to bounded 4 ms `is_irq_low()` polling if sysfs edge interrupts are
        /// unavailable (`!has_edge_irq`), and requires `POLLPRI` when `poll()` returns `> 0` so
        /// `POLLERR`/`POLLNVAL` without `POLLPRI` can never spin at 100% CPU.
        pub fn wait_irq(&self, timeout_ms: i32) -> bool {
            let Some(ref f) = self.irq_file else {
                thread::sleep(Duration::from_millis(timeout_ms.max(1) as u64));
                return false;
            };
            if !self.has_edge_irq {
                let wait_ms = (timeout_ms.max(1) as u64).min(4);
                thread::sleep(Duration::from_millis(wait_ms));
                return self.is_irq_low();
            }
            let mut pfd = libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLPRI | libc::POLLERR,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                let _ = pread_gpio_bool(f.as_raw_fd());
                if (pfd.revents & libc::POLLPRI) != 0 {
                    return true;
                }
                // Unexpected POLLERR/POLLNVAL without POLLPRI: avoid 100% CPU busy-spin.
                thread::sleep(Duration::from_millis(4));
                return self.is_irq_low();
            }
            if rc == 0 {
                return self.is_irq_low();
            }
            thread::sleep(Duration::from_millis(1));
            false
        }

        pub fn transfer(
            &mut self,
            tx: &[u8; VIP_FRAME_LEN],
        ) -> Result<[u8; VIP_FRAME_LEN], HalError> {
            let mut rx = [0u8; VIP_FRAME_LEN];
            let xfer = SpiIocTransfer {
                tx_buf: tx.as_ptr() as usize as u64,
                rx_buf: rx.as_mut_ptr() as usize as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                bits_per_word: 8,
                // Mainline Linux spidev: cs_change=0 deasserts CS cleanly after each 20-byte frame!
                cs_change: 0,
                ..Default::default()
            };
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &xfer) };
            if rc < 0 {
                return Err(HalError::Io(std::io::Error::last_os_error()));
            }
            Ok(rx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vip_frame_codec_command_encoder_and_switch_map() {
        let msg = encode_hw_command(HwBusCommand::CameraPower(true));
        assert_eq!(msg.msg_id, MSG_CAM_PWR_EN);
        assert_eq!(msg.payload_slice(), b"1");
        let wire = msg.encode();
        assert_eq!(VipFrame::decode(&wire), VipFrame::Data(msg));
        let mut bad = wire;
        bad[19] ^= 0x01;
        assert_eq!(VipFrame::decode(&bad), VipFrame::InvalidChecksum);

        let eq = encode_hw_command(HwBusCommand::TauEq {
            param: AudioEqParam::Bass,
            value: 2,
        });
        assert_eq!(eq.msg_id, MSG_AM_AUDIO_SETTINGS);
        assert_eq!(eq.payload_slice(), &[0xa0, 0x2c, 2]);

        assert_eq!(map_vip_switch_msgid(0x00b3), Some(CarKey::Back));
        assert_eq!(map_vip_switch_msgid(0x00a8), Some(CarKey::Nav));
        assert_eq!(map_vip_switch_msgid(0x0095), None);
    }

    #[test]
    fn vip_startup_handshake_atod_channel3_poll_and_framer_ack_cycle() {
        let mut framer = VipSpiFramer::new();
        framer.enqueue_startup_handshake();
        assert_eq!(framer.tx_queue_len(), 6);
        assert!(!framer.is_link_ready());

        // Exact cold-boot handshake order: HB_RESP, POWER_HOLD("1"), NORMAL_MODE("1"),
        // POWERDOWN_READY("0"), SYS_HELLO, SPI_COMM_READY.
        let expected: [(u16, &[u8]); 6] = [
            (MSG_HB_RESP, &[]),
            (MSG_POWER_HOLD, b"1"),
            (MSG_MAP_NORMAL_MODE, b"1"),
            (MSG_MAP_POWERDOWN_READY, b"0"),
            (MSG_SYS_HELLO, &[]),
            (MSG_SPI_COMM_READY, &[]),
        ];
        for (exp_id, exp_payload) in expected {
            let (tx, sent_data) = framer.next_tx_frame();
            assert!(sent_data);
            assert_eq!(
                VipFrame::decode(&tx),
                VipFrame::Data(VipMessage::new(exp_id, exp_payload))
            );
            assert_eq!(framer.on_rx_frame(&FRAME_IDLE, sent_data), VipFrame::Idle);

            let (tx2, sent2) = framer.next_tx_frame();
            assert!(!sent2);
            assert_eq!(tx2, FRAME_IDLE);
            assert_eq!(framer.on_rx_frame(&FRAME_ACK, sent2), VipFrame::Ack);
            assert!(framer.is_link_ready());
        }
        assert_eq!(framer.tx_queue_len(), 0);

        // Bench-verified 12 V battery ADC channel poll: MSG_ATOD_REQUEST_1 (0x0080) with [0x03]
        // -> VIP responds with 0x0081 raw ADC count -> ~13.80 V
        let atod_req = VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]);
        assert_eq!(atod_req.payload_slice(), &[ATOD_BATTERY_CHANNEL]);
        framer.enqueue(atod_req);
        let (tx_atod, sent_atod) = framer.next_tx_frame();
        assert!(sent_atod);
        assert_eq!(VipFrame::decode(&tx_atod), VipFrame::Data(atod_req));

        // VIP sends 0x0081 with raw LE u16 = 741 (741 * 18367 / 1000 + 186 = 13796 mV)
        let rx_atod_msg = VipMessage::new(MSG_ATOD_RESPONSE_1, &741u16.to_le_bytes());
        let decoded = framer.on_rx_frame(&rx_atod_msg.encode(), sent_atod);
        assert_eq!(decoded, VipFrame::Data(rx_atod_msg));
        // Next IRQ must transmit FRAME_ACK!
        let (ack_wire, ack_sent_data) = framer.next_tx_frame();
        assert!(!ack_sent_data);
        assert_eq!(ack_wire, FRAME_ACK);

        let mut link = VipLinkState::new();
        let evs = link.handle_rx(rx_atod_msg, 5_000);
        assert_eq!(evs, vec![HwBusEvent::BatteryMv(13_796)]);

        // VIP 0x00e2 = [0x00] (ACC-only / bench no-CAN) must emit IgnitionChanged(Off) ONLY,
        // never a synthetic AccChanged(false)!
        let ign_off = VipMessage::new(MSG_CAN_IGNITION, &[0x00]);
        assert_eq!(
            link.handle_rx(ign_off, 5_100),
            vec![HwBusEvent::IgnitionChanged(IgnitionState::Off)]
        );
    }

    #[test]
    fn replay_cold_boot_handshake_acc_only_0x00e2_and_bose_0x019b_boot_burst_deglitching() {
        use mzd_protocol::{HalEvent, InterlockBlock, VolumeEventOrigin};
        use mzdd_core::engine::{DrmFailoverMode, EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // 1. Cold-boot VIP SPI handshake + ATOD battery + ACC-only 0x00e2=[0x00]
        let mut framer = VipSpiFramer::new();
        framer.enqueue_startup_handshake();
        let mut link = VipLinkState::new();
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                stock_backup_verified: true,
                ..EngineConfig::default()
            },
            rev,
        );

        // Drain 6-frame startup handshake with VIP ACKs
        for _ in 0..6 {
            let (_tx, sent) = framer.next_tx_frame();
            assert!(sent);
            let _ = framer.on_rx_frame(&FRAME_IDLE, true);
            let (_tx2, sent2) = framer.next_tx_frame();
            assert!(!sent2);
            assert_eq!(framer.on_rx_frame(&FRAME_ACK, false), VipFrame::Ack);
        }
        assert!(framer.is_link_ready());

        // Replay raw 20-byte wire frames from real Mazda3 CMU captures:
        // t=50ms: MSG_SYS_HELLO (0x0002), MSG_VBS_READY (0x0144), MSG_ATOD_RESPONSE_1 (0x0081, 13.8V)
        let trace_boot = [
            (50u64, VipMessage::empty(MSG_SYS_HELLO).encode()),
            (60u64, VipMessage::empty(MSG_VBS_READY).encode()),
            (
                80u64,
                VipMessage::new(MSG_ATOD_RESPONSE_1, &741u16.to_le_bytes()).encode(),
            ),
            // ACC-only mode / bench CMU without CAN: 0x00e2 = [0x00] MUST NOT trigger AccOff!
            (90u64, VipMessage::new(MSG_CAN_IGNITION, &[0x00]).encode()),
        ];
        let mut last_lc = None;
        for (ts, wire) in trace_boot {
            let VipFrame::Data(msg) = VipFrame::decode(&wire) else {
                panic!("expected valid VIP wire frame");
            };
            let evs = link.handle_rx(msg, ts);
            let out = eng.on_bus_events(&evs, ts);
            for e in out.hal_events {
                if matches!(e, HalEvent::Lifecycle { .. }) {
                    last_lc = Some(e);
                }
            }
        }
        assert!(eng.snapshot(95).is_hal_ready());
        assert!(eng.snapshot(95).is_acc_on());
        assert!(!eng.power.quiescing);
        assert!(matches!(
            last_lc,
            Some(HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: true,
                interlock_block: InterlockBlock::None,
                ..
            })
        ));

        // 2. Bose 0x019c (AmpTypes=1) + double-0x019b boot burst (< 500 ms) -> ZERO unsolicited HUD!
        // AmpStatus1: bit 2 = 1 (mask 0x04, val 0x01 -> Bose)
        let amp1 = VipMessage::new(MSG_AMP_STATUS_1, &[0x04, 0x01]);
        let _ = eng.on_bus_events(&link.handle_rx(amp1, 95), 95);
        assert!(eng.audio.is_bose());

        // AmpStatus2 continuation PID mask: bit 11 (volume) = (0x80 | 0x00, 0x10)
        // bit 7 (navi_vol_active) + bit 11 (volume) = (0x80 | 0x00, 0x11)
        let burst1 = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x10, 24]);
        let burst2 = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x10, 26]);
        let out_b1 = eng.on_bus_events(&link.handle_rx(burst1, 100), 100);
        let out_b2 = eng.on_bus_events(&link.handle_rx(burst2, 240), 240);
        for out in [&out_b1, &out_b2] {
            let ui = out
                .hal_events
                .iter()
                .find_map(|e| match e {
                    HalEvent::VolumeUi(u) => Some(*u),
                    _ => None,
                })
                .expect("VolumeUiEvent emitted");
            assert!(
                !ui.user_initiated,
                "Bose 0x019b boot burst MUST NOT flag user_initiated"
            );
            assert_eq!(ui.event_origin, VolumeEventOrigin::HardwareSync);
        }
        assert_eq!(eng.audio.media_volume(), 26);

        // Stream switch echo to Nav (t=2000ms): real-car Bose `bit 7` (`navi_vol_active = 1`) +
        // `bit 11` (`volume = 28`) updates Nav volume silently (`user_initiated == false`).
        let nav_echo = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x11, 0x01, 28]);
        let out_nav = eng.on_bus_events(&link.handle_rx(nav_echo, 2_000), 2_000);
        let nav_ui = out_nav
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("nav echo VolumeUi");
        assert!(!nav_ui.user_initiated);
        assert_eq!(nav_ui.display_stream, AudioStream::Nav);

        // Real volume knob turn 55 ms later (t=2055ms) updates state + emits EvtVolumeUi(user_initiated=true)
        // and NEVER forwards a raw input event on input.sock!
        let knob_cw = VipMessage::new(MSG_VOLUME_ROTARY_CW, &[2]);
        let out_knob = eng.on_bus_events(&link.handle_rx(knob_cw, 2_055), 2_055);
        assert!(
            out_knob.input_events.is_empty(),
            "Volume knob MUST be consumed in L1 and never emitted on input.sock"
        );
        let knob_ui = out_knob
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("knob VolumeUi");
        assert!(knob_ui.user_initiated);
        assert_eq!(knob_ui.event_origin, VolumeEventOrigin::UserKnob);
        assert_eq!(knob_ui.display_stream, AudioStream::Nav);
        assert_eq!(knob_ui.latched_stream, AudioStream::Nav);
        assert_eq!(knob_ui.level, 30);

        // Pressing SWC Mute while latched to Nav: music-only mute displays Media while keeping Nav latch,
        // and NEVER forwards a raw button event on input.sock!
        let swc_mute = VipMessage::new(0x0090, &[1]);
        let out_mute = eng.on_bus_events(&link.handle_rx(swc_mute, 2_100), 2_100);
        assert!(
            out_mute.input_events.is_empty(),
            "SwcMute MUST be consumed in L1 and never emitted on input.sock"
        );
        let mute_ui = out_mute
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("mute VolumeUi");
        assert!(mute_ui.user_initiated);
        assert_eq!(mute_ui.event_origin, VolumeEventOrigin::UserMute);
        assert_eq!(mute_ui.display_stream, AudioStream::Media);
        assert_eq!(mute_ui.latched_stream, AudioStream::Nav);
        assert!(mute_ui.music_muted);

        // 3. Reverse via VIP 0x00c0 (byte[3]=1) debounces 180 ms and arms ReverseCamera failover,
        //    then exits immediately when byte[3]=0.
        let gpio_rev = VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 1]);
        let _ = eng.on_bus_events(&link.handle_rx(gpio_rev, 3_000), 3_000);
        assert!(!eng.snapshot(3_100).is_reverse());
        let out_rev = eng.tick(3_180);
        assert!(eng.snapshot(3_180).is_reverse());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
        assert!(out_rev.bus_tx.contains(&HwBusCommand::CameraPower(true)));

        let gpio_fwd = VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 0]);
        let _ = eng.on_bus_events(&link.handle_rx(gpio_fwd, 3_500), 3_500);
        assert!(!eng.snapshot(3_500).is_reverse());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // 4. Public/Private CAN status (`0x0041` / `0x0044`) MUST NEVER drop ACC; genuine ACC OFF
        //    via hardware `GPIO106` (`DI_ACC_SENSE`) debounces ACC_OFF_DEBOUNCE_MS (500 ms), then quiesces!
        use mzdd_core::power::ACC_OFF_DEBOUNCE_MS;
        assert!(link
            .handle_rx(VipMessage::new(MSG_SYS_POWER_STATE, &[0x02]), 3_900)
            .is_empty());
        assert!(link
            .handle_rx(VipMessage::new(MSG_POWER_MODE, &[0x02]), 3_950)
            .is_empty());
        assert!(eng.snapshot(3_950).is_acc_on());
        let _ = eng.on_gpio106_acc(false, 4_000);
        assert!(!eng.snapshot(4_000).is_acc_on());
        assert!(
            !eng.power.quiescing,
            "ACC-OFF debounce must hold before ACC_OFF_DEBOUNCE_MS"
        );
        let _ = eng.tick(4_000 + ACC_OFF_DEBOUNCE_MS - 1);
        assert!(!eng.power.quiescing);
        let out_acc = eng.tick(4_000 + ACC_OFF_DEBOUNCE_MS);
        assert!(eng.power.quiescing);
        assert!(out_acc
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));
    }

    #[test]
    fn replay_sanitized_mazda3_gen1_golden_silicon_trace() {
        use crate::lvds_uart::{encode_brightness_cmd, LVDS_COLD_WAKE_FRAMES};
        use mzd_protocol::{
            HalCommand, HalEvent, IgnitionState, InterlockBlock, VolumeEventOrigin,
            GUEST_CAP_REVERSE_RENDER,
        };
        use mzdd_core::engine::{DrmFailoverMode, EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn decode_hex_frame(hex: &str) -> [u8; VIP_FRAME_LEN] {
            assert_eq!(hex.len(), VIP_FRAME_LEN * 2);
            let mut out = [0u8; VIP_FRAME_LEN];
            for (i, slot) in out.iter_mut().enumerate() {
                *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
            }
            out
        }
        fn parse_vip_hex(hex: &str) -> VipMessage {
            match VipFrame::decode(&decode_hex_frame(hex)) {
                VipFrame::Data(m) => m,
                other => panic!("expected VipFrame::Data for {hex}, got {other:?}"),
            }
        }
        fn encode_hex(bytes: &[u8]) -> String {
            let mut s = String::with_capacity(bytes.len() * 2);
            for &b in bytes {
                use std::fmt::Write as _;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        }

        let mut link = VipLinkState::new();
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                stock_backup_verified: true,
                ..EngineConfig::default()
            },
            rev,
        );

        // 1. Cold-boot 6-frame VIP TX handshake matches exact golden wire hex
        link.enqueue_startup_handshake();
        let expected_tx = [
            "3000000000000000000000000000000000000030",
            "4300013100000000000000000000000000000075",
            "5000013100000000000000000000000000000082",
            "5100013000000000000000000000000000000082",
            "0200000000000000000000000000000000000002",
            "6001000000000000000000000000000000000061",
        ];
        for exp in expected_tx {
            let msg = link.next_tx_frame().expect("handshake frame");
            assert_eq!(encode_hex(&msg.encode()), exp);
        }

        // 2. Real bench VIP RX burst: 0x0002, 0x00c0, 0x00e2=[0x00] (ACC-only!), 0x0175
        let _ = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("0200000000000000000000000000000000000002"),
                930,
            ),
            930,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("c0000801000100010001000000000000000000cc"),
                940,
            ),
            940,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("e2000100000000000000000000000000000000e3"),
                945,
            ),
            945,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("750104020fffff00000000000000000000000089"),
                1_010,
            ),
            1_010,
        );
        assert!(eng.snapshot(1_010).is_acc_on());
        assert_eq!(eng.power.ignition, IgnitionState::Off);
        assert!(!eng.power.quiescing);

        // 3. Pre-DRM dark invariant (t=1250ms) -> CmdGuestReady (t=1605ms) -> exact 4-frame LVDS wake + PWM
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert!(!eng.is_display_modeset_ready());
        let _ = eng.on_guest_count_changed(1, 1_600);
        let (_, ready_out) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(1001),
            1,
            1_605,
        );
        assert!(eng.is_guest_ready());
        assert!(eng.is_display_modeset_ready());
        assert_eq!(ready_out.healthy_file_state, Some(true));
        assert!(ready_out.lvds_wake_requested);
        assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[0]), "7980950100");
        assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[1]), "7990950100");
        assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[2]), "799006014f");
        assert_eq!(
            encode_hex(LVDS_COLD_WAKE_FRAMES[3]),
            "7904000601010102000088"
        );
        assert_eq!(
            encode_hex(&encode_brightness_cmd(5000)),
            "7904000601010200881322"
        );

        // 4. Drive #8 Bose 0x019b boot double-burst (t=1728, 1776ms) -> BOTH suppressed
        let b1 = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("9b0104821000090000000000000000000000003b"),
                1_728,
            ),
            1_728,
        );
        let ui1 = b1
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!ui1.user_initiated);
        assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
        assert_eq!(ui1.level, 9);
        assert!(!ui1.music_muted);

        let b2 = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("9b0104821001090000000000000000000000003c"),
                1_776,
            ),
            1_776,
        );
        let ui2 = b2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!ui2.user_initiated);
        assert_eq!(ui2.event_origin, VolumeEventOrigin::HardwareSync);
        assert_eq!(ui2.level, 9);
        assert!(ui2.music_muted);

        // 5. Real ATOD 12V battery request & response (raw=643 -> 11,996 mV exact, clears StaleVip)
        let atod_req = VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]);
        assert_eq!(
            encode_hex(&atod_req.encode()),
            "8000010300000000000000000000000000000084"
        );
        let atod_out = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("8100028302000000000000000000000000000008"),
                2_015,
            ),
            2_015,
        );
        assert_eq!(eng.snapshot(2_015).battery_mv, 11_996);
        assert!(atod_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                interlock_block: InterlockBlock::None,
                ..
            }
        )));

        // Still awake in ACC-only mode past t=10s (after periodic 0x0039 noise)
        let _ = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("39000475e5000000000000000000000000000097"),
                3_530,
            ),
            3_530,
        );
        let t10 = eng.tick(10_000);
        assert!(eng.snapshot(10_000).is_acc_on());
        assert!(!eng.power.quiescing);
        assert!(t10.bus_tx.contains(&HwBusCommand::CameraPower(true)));

        // 6. Real-car Bose 12-bit (`0x0FFF`, `ff 1f`) Nav-latch (`navi_vol_active=1`, vol 22 -> 25)
        //    + prompt-end silent Media (`navi_vol_active=0`, vol=14) + `0x01aa` music mute
        let n1 = eng.on_bus_events(
            &link.handle_rx(
                VipMessage::new(
                    MSG_AMP_STATUS_2,
                    &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 22],
                ),
                11_000,
            ),
            11_000,
        );
        let n1_ui = n1
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!n1_ui.user_initiated);
        assert_eq!(n1_ui.latched_stream, AudioStream::Nav);

        let n2 = eng.on_bus_events(
            &link.handle_rx(
                VipMessage::new(
                    MSG_AMP_STATUS_2,
                    &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 25],
                ),
                11_060,
            ),
            11_060,
        );
        let n2_ui = n2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(n2_ui.user_initiated);
        assert_eq!(n2_ui.display_stream, AudioStream::Nav);
        assert_eq!(n2_ui.latched_stream, AudioStream::Nav);
        assert_eq!(n2_ui.level, 25);

        let pe = eng.on_bus_events(
            &link.handle_rx(
                VipMessage::new(
                    MSG_AMP_STATUS_2,
                    &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 14],
                ),
                12_240,
            ),
            12_240,
        );
        let pe_ui = pe
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!pe_ui.user_initiated);
        assert_eq!(
            pe_ui.display_stream,
            AudioStream::Nav,
            "prompt-end silent Media must not mutate still-open Nav slider"
        );
        assert_eq!(pe_ui.latched_stream, AudioStream::Nav);
        assert_eq!(eng.audio.media_volume(), 14);

        let mu = eng.on_bus_events(
            &link.handle_rx(
                parse_vip_hex("aa010102000000000000000000000000000000ae"),
                12_400,
            ),
            12_400,
        );
        let mu_ui = mu
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(mu_ui.music_muted);
        assert_eq!(mu_ui.latched_stream, AudioStream::Nav);
        assert_eq!(mu_ui.display_stream, AudioStream::Media);

        // 7. FMVSS 111 GPIO43 Reverse -> CAP_REVERSE_RENDER=1 true zero-interference across Guest crash -> Respawn -> Clear
        let rev_in = eng.on_gpio43_edge(true, 15_000);
        assert!(eng.snapshot(15_000).is_reverse());
        assert!(rev_in.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Reverse {
                engaged: true,
                source: mzd_protocol::ReverseSource::Gpio
            }
        )));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        let crash_out = eng.on_peer_disconnected(1, true, false, 0, 16_000);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert_eq!(crash_out.healthy_file_state, Some(false));

        let _ = eng.on_guest_count_changed(1, 17_490);
        let _ = eng.tick(17_755);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        let (_, respawn_out) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(1002),
            2,
            17_760,
        );
        assert_eq!(respawn_out.healthy_file_state, Some(true));
        assert!(eng.snapshot(17_760).is_reverse());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        let _ = eng.on_gpio43_edge(false, 19_000);
        assert!(!eng.snapshot(19_000).is_reverse());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // 8. Public/Private CAN status (`0x0044`/`0x0041`) NEVER drop ACC; genuine hardware
        //    `GPIO106` (`DI_ACC_SENSE`) ACC-OFF -> 6 s crank-sag debounce -> quiesce -> ACC-ON return!
        assert!(link
            .handle_rx(
                parse_vip_hex("4400020200000000000000000000000000000048"),
                19_980,
            )
            .is_empty());
        assert!(link
            .handle_rx(
                parse_vip_hex("4100020200000000000000000000000000000045"),
                19_990,
            )
            .is_empty());
        assert!(eng.snapshot(19_990).is_acc_on());

        let _ = eng.on_gpio106_acc(false, 20_000);
        assert!(!eng.snapshot(20_020).is_acc_on());
        let q_out = eng.tick(26_000);
        assert!(eng.power.quiescing);
        assert!(q_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));

        let _ = eng.on_gpio106_acc(true, 26_100);
        assert!(eng.snapshot(26_100).is_acc_on());
        assert!(!eng.power.quiescing);
    }

    #[test]
    fn replay_real_car_vip_post_drive_battery_reverse_and_bose_mute_unmute_trace() {
        use mzd_protocol::{
            AckStatus, HalCommand, HalEvent, ShutdownReason, VolumeEventOrigin,
            GUEST_CAP_REVERSE_RENDER,
        };
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::power::PowerPhase;
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn decode_wire(msg: VipMessage) -> VipMessage {
            let raw = msg.encode();
            match VipFrame::decode(&raw) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                stock_backup_verified: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_guest_count_changed(1, 50);
        let (ack_r, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(2001),
            1,
            100,
        );
        assert_eq!(ack_r.status, AckStatus::Ok);

        // 1. VBS Ready + LastMode (FM=0x03) -> routes Bose CMUMEDIA spaced 60 ms apart via 0x0187 -> 0x01b4 -> 0x0187 + 0x0240
        let _ = eng.on_bus_events(
            &link.handle_rx(decode_wire(VipMessage::empty(MSG_VBS_READY)), 200),
            200,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(
                    MSG_LAST_MODE_STATUS,
                    &[0x01, 0x03, 0x03, 0x03, 0x03],
                )),
                220,
            ),
            220,
        );
        let mut tx_ids = Vec::new();
        for t in [250u64, 310, 370] {
            let route_out = eng.tick(t);
            tx_ids.extend(
                route_out
                    .bus_tx
                    .iter()
                    .map(|c| encode_hw_command(*c).msg_id),
            );
        }
        assert!(tx_ids.contains(&MSG_AM_SOURCE_SELECT));
        assert!(tx_ids.contains(&MSG_AM_SET_LAST_MODE));
        assert!(eng.audio.tau_gate.routed);

        // 2. Bose 0x019b Media vol=18, then Guest Nav focus + HUD hold + SwcMute + HUD release:
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_AMP_STATUS_2, &[0x82, 0x10, 0x00, 18])),
                300,
            ),
            300,
        );
        let _ = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: true,
            },
            1_000,
        );
        let _ = eng.handle_command(HalCommand::SetVolumeHudHold { active: true }, 1_020);
        let _ = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: false,
            },
            1_050,
        );
        // Hardware SWC Mute (0x0090) during Nav hold mutes Media only & keeps Nav latched
        let mute_out = eng.on_bus_events(
            &link.handle_rx(decode_wire(VipMessage::new(0x0090, &[1])), 1_100),
            1_100,
        );
        let mute_ui = mute_out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("SwcMute VolumeUi");
        assert_eq!(mute_ui.event_origin, VolumeEventOrigin::UserMute);
        assert_eq!(mute_ui.display_stream, AudioStream::Media);
        assert_eq!(mute_ui.latched_stream, AudioStream::Nav);
        assert!(mute_ui.music_muted);

        // Releasing SetVolumeHudHold(false) MUST emit exact Bose 0x0187 [0xa0, 0x4d, 0x01, 0x01]!
        let (_, hold_rel) =
            eng.handle_command(HalCommand::SetVolumeHudHold { active: false }, 1_200);
        let nav_off_frames: Vec<VipMessage> = hold_rel
            .bus_tx
            .iter()
            .map(|c| encode_hw_command(*c))
            .collect();
        assert!(nav_off_frames.contains(&VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x4d, 0x01, 0x01],
        )));

        // After sticky latch expires (1_100 + 2_500 = 3_600), Media knob CW auto-unmutes Bose!
        let cw_out = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_VOLUME_ROTARY_CW, &[1])),
                4_000,
            ),
            4_000,
        );
        let cw_frames: Vec<VipMessage> = cw_out
            .bus_tx
            .iter()
            .map(|c| encode_hw_command(*c))
            .collect();
        assert!(cw_frames.contains(&VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x24, 0x01, 0x01],
        )));
        assert!(cw_frames.contains(&VipMessage::new(
            MSG_AM_VOLUME_MUTE,
            &[VBS_CMD_PREFIX, 0x25, 19],
        )));
        assert!(!eng.audio.is_music_muted());

        // 3. Post-drive PowerHold + real calibrated ATOD 0x0081 frames (18.367 mV/LSB + 186 mV):
        //    Arm hold while driving at t=5_000; still Running at t=80_000 (> 50 s)!
        let (ack_h, _) = eng.handle_command(HalCommand::PowerHold { hold: true }, 5_000);
        assert_eq!(ack_h.status, AckStatus::Ok);
        // ATOD raw=680 -> 12,676 mV healthy driving voltage
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_ATOD_RESPONSE_1, &680u16.to_le_bytes())),
                6_000,
            ),
            6_000,
        );
        assert!(eng.tick(80_000).hal_events.is_empty());
        assert_eq!(eng.power.power_phase(), PowerPhase::Running);
        assert_eq!(eng.snapshot(80_000).power_phase, PowerPhase::Running as u8);

        // ACC OFF via real hardware `GPIO106` (`DI_ACC_SENSE`) at t=85_000 -> PowerHold phase
        let _ = eng.on_gpio106_acc(false, 85_000);
        assert_eq!(eng.power.power_phase(), PowerPhase::PowerHold);
        assert_eq!(
            eng.snapshot(85_000).power_phase,
            PowerPhase::PowerHold as u8
        );

        // ATOD raw=634 (11,831 mV < 11.9 V) -> streak 1
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_ATOD_RESPONSE_1, &634u16.to_le_bytes())),
                86_000,
            ),
            86_000,
        );
        assert_eq!(eng.power.power_phase(), PowerPhase::PowerHold);
        assert!(eng.snapshot(86_000).is_battery_fresh());

        // ATOD raw=0xFFFF (CAN SNA) + raw=643 (11,996 mV < 12,050 mV hysteresis) MUST NOT clear streak!
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(
                    MSG_ATOD_RESPONSE_1,
                    &0xffffu16.to_le_bytes(),
                )),
                87_000,
            ),
            87_000,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_ATOD_RESPONSE_1, &643u16.to_le_bytes())),
                88_000,
            ),
            88_000,
        );
        assert_eq!(eng.power.low_voltage_streak(), 1);

        // Engage VIP 0x00c0 Reverse (byte[3]=1, 180 ms debounce) BEFORE second low-V dip & SafeShutdown!
        let _ = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 1])),
                88_500,
            ),
            88_500,
        );
        let _ = eng.tick(88_680);
        assert!(eng.snapshot(88_680).is_reverse());

        // VIP 0x00e1 SafeShutdown during Reverse -> DEFERRED (zero shutdown, PowerHold(false) rejected!)
        let ss_out = eng.on_bus_events(
            &link.handle_rx(decode_wire(VipMessage::empty(MSG_SAFE_SHUTDOWN)), 88_800),
            88_800,
        );
        assert!(ss_out
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::ShutdownRequested { .. })));
        let (ack_deny, _) = eng.handle_command(HalCommand::PowerHold { hold: false }, 88_850);
        assert_eq!(ack_deny.status, AckStatus::InhibitedByReverse);

        // Exit VIP 0x00c0 Reverse (byte[3]=0) -> deferred LowVoltage shutdown fires immediately!
        let rev_exit = eng.on_bus_events(
            &link.handle_rx(
                decode_wire(VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 0])),
                89_000,
            ),
            89_000,
        );
        assert!(rev_exit.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::ShutdownRequested {
                reason: ShutdownReason::LowVoltage,
                ..
            }
        )));
        assert_eq!(eng.power.power_phase(), PowerPhase::Quiescing);
        assert_eq!(
            eng.snapshot(89_000).power_phase,
            PowerPhase::Quiescing as u8
        );

        // Guest sends PowerdownReady -> exact VIP TX frames 0x0051 "1" + 0x0043 "0"!
        let (ack_pd, pd_out) = eng.handle_command(HalCommand::PowerdownReady, 89_050);
        assert_eq!(ack_pd.status, AckStatus::Ok);
        let pd_frames: Vec<VipMessage> = pd_out
            .bus_tx
            .iter()
            .map(|c| encode_hw_command(*c))
            .collect();
        assert!(pd_frames.contains(&VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true)));
        assert!(pd_frames.contains(&VipMessage::ascii_bool(MSG_POWER_HOLD, false)));
        assert_eq!(eng.power.power_phase(), PowerPhase::PoweringDown);
        assert_eq!(
            eng.snapshot(89_050).power_phase,
            PowerPhase::PoweringDown as u8
        );
        assert!(!eng.snapshot(89_050).is_power_hold_active());
    }

    #[test]
    fn vip_0x0100_wheel_speed_decodes_real_car_standstill_moving_and_rejects_sna() {
        use mzd_protocol::{AckStatus, HalCommand, HalEvent, InterlockBlock};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                stock_backup_verified: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        // Feed healthy battery + VBS ready so lifecycle interlock depends purely on speed.
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 100),
            100,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_ATOD_RESPONSE_1, &700u16.to_le_bytes()),
                120,
            ),
            120,
        );

        // 1. Real-car standstill wire frame: `0f 10 27 10 27 10 27 10 27` (all 4 wheels = 0x2710 = 10000).
        //    Previously decoded as `0x100f = 4111` (411.1 km/h), breaking interlocks & escape hatch!
        let standstill = [0x0f, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27];
        let ws0 = WheelSpeedFrame::decode(&standstill).expect("standstill 0x0100");
        assert_eq!(ws0.front_left_kph_x100, Some(0));
        assert_eq!(ws0.front_right_kph_x100, Some(0));
        assert_eq!(ws0.rear_left_kph_x100, Some(0));
        assert_eq!(ws0.rear_right_kph_x100, Some(0));
        assert_eq!(ws0.speed_kph_x10(), 0);

        let ev0 = link.handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &standstill), 200);
        assert_eq!(
            ev0,
            vec![HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: VehicleGear::Unknown,
            }]
        );
        let _ = eng.on_bus_events(&ev0, 200);
        assert_eq!(eng.snapshot(200).speed_kph_x10, 0);
        let (ack_parked, _) = eng.handle_command(HalCommand::RebootStock, 200);
        assert_eq!(ack_parked.status, AckStatus::Ok);

        // 2. Real-car low-speed frame (`0f c3 29 b6 29 c6 29 b4 29` -> 6.91/6.78/6.94/6.76 km/h -> 6.9 km/h).
        let slow = [0x0f, 0xc3, 0x29, 0xb6, 0x29, 0xc6, 0x29, 0xb4, 0x29];
        let ws_slow = WheelSpeedFrame::decode(&slow).expect("slow 0x0100");
        assert_eq!(ws_slow.front_left_kph_x100, Some(691));
        assert_eq!(ws_slow.front_right_kph_x100, Some(678));
        assert_eq!(ws_slow.rear_left_kph_x100, Some(694));
        assert_eq!(ws_slow.rear_right_kph_x100, Some(676));
        assert_eq!(ws_slow.speed_kph_x10(), 69);

        // 3. Real-car peak captured frame (`0f ab 32 aa 32 8a 32 9b 32` -> 29.71/29.70/29.38/29.55 -> 29.6 km/h).
        let fast = [0x0f, 0xab, 0x32, 0xaa, 0x32, 0x8a, 0x32, 0x9b, 0x32];
        let ws_fast = WheelSpeedFrame::decode(&fast).expect("fast 0x0100");
        assert_eq!(ws_fast.front_left_kph_x100, Some(2_971));
        assert_eq!(ws_fast.speed_kph_x10(), 296);
        let out_fast = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &fast), 300),
            300,
        );
        assert_eq!(eng.snapshot(300).speed_kph_x10, 296);
        assert!(out_fast.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                can_reboot_stock: false,
                interlock_block: InterlockBlock::NotParked,
                ..
            }
        )));
        let (ack_moving, _) = eng.handle_command(HalCommand::RebootStock, 300);
        assert_eq!(ack_moving.status, AckStatus::BlockedByInterlock);

        // 4. SNA (`0xFFFF`), sub-bias (`< 10_000`), and truncated frames fail closed without mutating speed.
        let all_sna = [0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(WheelSpeedFrame::decode(&all_sna), None);
        assert!(link
            .handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &all_sna), 400)
            .is_empty());

        let under_bias = [0x01, 0x0f, 0x27]; // 9999 < 10000
        assert_eq!(WheelSpeedFrame::decode(&under_bias), None);

        let truncated = [0x0f, 0x10, 0x27];
        assert_eq!(WheelSpeedFrame::decode(&truncated), None);

        // Partial mask (`0x03`, FL + FR only) with one SNA wheel still averages the valid wheel.
        let partial = [0x03, 0xff, 0xff, 0x64, 0x2b]; // FR = 11108 -> 11.08 km/h -> 11.1 km/h
        let ws_part = WheelSpeedFrame::decode(&partial).expect("partial 0x0100");
        assert_eq!(ws_part.front_left_kph_x100, None);
        assert_eq!(ws_part.front_right_kph_x100, Some(1_108));
        assert_eq!(ws_part.speed_kph_x10(), 111);
    }

    #[test]
    fn vip_0x0118_hec_illumination_never_emits_reverse_and_decodes_parking_brake_and_dimmer() {
        use mzd_protocol::{HalEvent, MzdFlags};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Real-car 0x0118 while driving (parking brake released, dimmer=84%, raw rev_lamp=1
        //    transient sweep): MUST NOT emit ReverseRaw or arm Reverse!
        let hec_sweep = [
            0x1f, 0x01, 0x00, 0x01, 0x54, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
        ];
        let parsed = HecIlluminationStatus::decode(&hec_sweep).expect("valid 0x0118");
        assert!(parsed.reverse_lamp);
        assert!(!parsed.parking_brake);
        assert!(parsed.headlights_active);
        assert_eq!(parsed.dimmer_pct, 84);
        assert!(!parsed.dimmer_cancel);
        assert!(parsed.scbs_enabled);
        assert!(!parsed.oil_dtr_flag);
        assert_eq!(parsed.ignition_ctrl_raw, 5);
        assert!(!parsed.cs_denied_by_monitor);

        let evs = link.handle_rx(
            roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_sweep),
            1_000,
        );
        assert!(
            evs.iter().all(|e| !matches!(e, HwBusEvent::ReverseRaw(_))),
            "0x0118 MUST NEVER emit HwBusEvent::ReverseRaw"
        );
        assert!(evs.contains(&HwBusEvent::ParkingBrake(false)));
        assert!(evs.contains(&HwBusEvent::DimmerLevel(84)));
        assert!(evs.contains(&HwBusEvent::Illumination {
            night_mode: true,
            dimmer_level: 84,
        }));

        let out = eng.on_bus_events(&evs, 1_000);
        let _ = eng.tick(1_500);
        assert!(!eng.snapshot(1_500).is_reverse());
        assert!(!eng.snapshot(1_500).has_flag(MzdFlags::PARKING_BRAKE));
        assert!(
            eng.snapshot(1_500).has_flag(MzdFlags::NIGHT_MODE),
            "0x0118 headlights_active=1 && dimmer_cancel=0 must immediately set night_mode=true"
        );
        assert!(out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Vehicle {
                parking_brake: false,
                dimmer_level: 84,
                night_mode: true,
                ..
            }
        )));

        // 2. Subsequent 1-byte `0x00E0`: `0x01` = Day (`BrightMode_Day`, night_mode=false),
        //    `0x00` = Night (`BrightMode_Night`, night_mode=true), preserving `0x0118` dimmer=84!
        let e0_day_evs = link.handle_rx(roundtrip_wire(MSG_CAN_DAY_MODE, &[0x01]), 1_600);
        assert_eq!(
            e0_day_evs,
            vec![HwBusEvent::Illumination {
                night_mode: false,
                dimmer_level: 84,
            }]
        );
        let _ = eng.on_bus_events(&e0_day_evs, 1_600);
        assert!(!eng.backlight.effective_night_mode());
        assert_eq!(eng.backlight.dimmer_level(), 84);

        let e0_night_evs = link.handle_rx(roundtrip_wire(MSG_CAN_DAY_MODE, &[0x00]), 1_700);
        assert_eq!(
            e0_night_evs,
            vec![HwBusEvent::Illumination {
                night_mode: true,
                dimmer_level: 84,
            }]
        );
        let _ = eng.on_bus_events(&e0_night_evs, 1_700);
        assert!(eng.backlight.effective_night_mode());
        assert_eq!(eng.backlight.dimmer_level(), 84);

        // 3. Real Reverse via debounced `0x00C0[3] = 1` stays latched even when `0x0118` sends
        //    `payload[1] = 0` (430 ms lead before `0x00C0[3]` clears) and applies parking brake!
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_GPIO_STATUS, &[1, 1, 1, 1, 1, 1, 1, 0]),
                2_000,
            ),
            2_000,
        );
        let _ = eng.tick(2_200);
        assert!(eng.snapshot(2_200).is_reverse());

        let hec_parked = [
            0x1f, 0x00, 0x01, 0x01, 0x64, 0x01, 0x01, 0x00, 0x00, 0x04, 0x00,
        ];
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_parked),
                2_300,
            ),
            2_300,
        );
        assert!(
            eng.snapshot(2_300).is_reverse(),
            "0x0118 payload[1]=0 MUST NOT drop latched 0x00C0[3] Reverse"
        );
        assert!(eng.snapshot(2_300).has_flag(MzdFlags::PARKING_BRAKE));
        assert_eq!(eng.backlight.dimmer_level(), 100);
        assert!(
            !eng.backlight.effective_night_mode(),
            "0x0118 headlights_active=1 && dimmer_cancel=1 must set Daylight override (night_mode=false)"
        );

        // Truncated `0x0118` payload fails closed (never falls back to reading mask byte 0!).
        assert_eq!(HecIlluminationStatus::decode(&[0x1f]), None);
        assert!(link
            .handle_rx(roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &[0x1f]), 2_400)
            .is_empty());
    }

    #[test]
    fn vip_0x011a_trans_gear_decodes_at_lever_and_combined_pid_mask() {
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // Real-car Park, Reverse, Neutral, Drive (1st/2nd/3rd) frames (`mask=0x02`, `len=9`):
        let samples: [(&[u8], VehicleGear, u8); 6] = [
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01],
                VehicleGear::Park,
                0x00,
            ),
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x0e, 0x00, 0x01, 0x02],
                VehicleGear::Reverse,
                0x0e,
            ),
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x03],
                VehicleGear::Neutral,
                0x00,
            ),
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x04],
                VehicleGear::Drive,
                0x01,
            ),
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x01, 0x04],
                VehicleGear::Drive,
                0x02,
            ),
            (
                &[0x02, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x02, 0x04],
                VehicleGear::Drive,
                0x03,
            ),
        ];
        for (i, (raw, exp_gear, exp_trg)) in samples.iter().enumerate() {
            let parsed = TransGearFrame::decode(raw).expect("valid 0x011a");
            assert_eq!(parsed.lever_gear, *exp_gear);
            assert_eq!(parsed.gear_pos_trg, Some(*exp_trg));
            let ts = 1_000 + (i as u64) * 100;
            let evs = link.handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, raw), ts);
            assert_eq!(evs, vec![HwBusEvent::GearChanged(*exp_gear)]);
            let _ = eng.on_bus_events(&evs, ts);
            assert_eq!(eng.snapshot(ts).gear, *exp_gear as u8);
        }

        // Between-detent transition (`lever=0`, `trg=0x0f`) decodes `Unknown` and preserves Drive.
        let trans = [0x02, 0x00, 0x00, 0x01, 0x00, 0x0f, 0x00, 0x00, 0x00];
        assert_eq!(
            TransGearFrame::decode(&trans).unwrap().lever_gear,
            VehicleGear::Unknown
        );
        assert!(link
            .handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &trans), 2_000)
            .is_empty());
        assert_eq!(eng.snapshot(2_000).gear, VehicleGear::Drive as u8);

        // Engine-load-only frame (`mask=0x01`, `len=5`) parses bit 0 cleanly without emitting gear.
        let eng_only = [0x01, 0x2a, 0x00, 0x01, 0x00];
        let parsed_eng = TransGearFrame::decode(&eng_only).expect("mask=0x01");
        assert_eq!(parsed_eng.engine_load, Some(0x2a));
        assert_eq!(parsed_eng.neutral_switch, Some(true));
        assert_eq!(parsed_eng.clutch_switch, Some(false));
        assert_eq!(parsed_eng.lever_gear, VehicleGear::Unknown);
        assert!(link
            .handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &eng_only), 2_100)
            .is_empty());

        // Combined `mask=0x03` (`len=13`): 4 B engine load + 8 B transmission block (Low = 5).
        let combined = [
            0x03, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x02, 0x00, 0x02, 0x05,
        ];
        let parsed_both = TransGearFrame::decode(&combined).expect("mask=0x03");
        assert_eq!(parsed_both.engine_load, Some(0x10));
        assert_eq!(parsed_both.gear_pos_trg, Some(2));
        assert_eq!(parsed_both.lever_gear, VehicleGear::Low);
        let ev_low = link.handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &combined), 2_200);
        assert_eq!(ev_low, vec![HwBusEvent::GearChanged(VehicleGear::Low)]);
        let _ = eng.on_bus_events(&ev_low, 2_200);
        assert_eq!(eng.snapshot(2_200).gear, VehicleGear::Low as u8);

        // Truncated frames fail closed.
        assert_eq!(
            TransGearFrame::decode(&[0x03, 0x01, 0x02, 0x03, 0x04]),
            None
        );
        assert_eq!(TransGearFrame::decode(&[0x00]), None);
    }

    #[test]
    fn decode_real_car_tier1_powertrain_telemetry_frames() {
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(msg) => msg,
                other => panic!("expected VipFrame::Data for 0x{msg_id:04x}, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // No powertrain telemetry seen yet -> initial_events omits EvtPowertrain (9 baseline events).
        assert!(!eng
            .initial_events(100)
            .iter()
            .any(|e| matches!(e, mzd_protocol::HalEvent::Powertrain(_))));

        // 1. 0x015B (EngineVehicleThrottle): real-car idle (0.00 km/h, 1020 RPM) & driving (25.06 km/h, 1478 RPM, pedal=145).
        let raw_15b_idle = [
            0x2f, 0x00, 0x00, 0xfe, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03,
        ];
        let f_idle = EngineVehicleThrottleFrame::decode(&raw_15b_idle).expect("valid 0x015b idle");
        assert_eq!(f_idle.pcm_speed_kph_x100, Some(0));
        assert_eq!(f_idle.rpm, Some(1_020));
        assert_eq!(f_idle.accel_pedal_raw, Some(0));
        assert_eq!(f_idle.accel_pedal_qf, 3);
        assert_eq!(f_idle.speed_qf, 3);

        let raw_15b_drive = [
            0x2f, 0xca, 0x09, 0xe3, 0x02, 0x91, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03,
        ];
        let evs = link.handle_rx(
            roundtrip_wire(MSG_ENGINE_VEHICLE_THROTTLE, &raw_15b_drive),
            1_000,
        );
        let step = eng.on_bus_events(&evs, 1_000);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt)
                if pt.engine_rpm == Some(1_478)
                    && pt.pcm_speed_kph_x100 == Some(2_506)
                    && pt.accel_pedal_raw == Some(145)
        )));

        // SNA 0xFFFF in all fields + truncated frames fail closed.
        assert_eq!(
            EngineVehicleThrottleFrame::decode(&[
                0x2f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00
            ]),
            None
        );
        assert_eq!(
            EngineVehicleThrottleFrame::decode(&[0x2f, 0x00, 0x00, 0x00]),
            None
        );

        // 2. 0x0107 (PowerTrainData): real-car coolant 85 C (0x7d - 40) + baro 98 kPa (0x31 * 2).
        let raw_107 = [0x0f, 0x7d, 0x29, 0xb4, 0x31];
        let f_107 = PowerTrainDataFrame::decode(&raw_107).expect("valid 0x0107");
        assert_eq!(f_107.coolant_temp_c, Some(85));
        assert_eq!(f_107.odo_roll_count, 0x29);
        assert_eq!(f_107.fuel_pulse, 0xb4);
        assert_eq!(f_107.baro_kpa, Some(98));
        let evs = link.handle_rx(roundtrip_wire(MSG_POWERTRAIN_DATA, &raw_107), 1_100);
        let step = eng.on_bus_events(&evs, 1_100);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt)
                if pt.coolant_temp_c == Some(85)
                    && pt.baro_kpa == Some(98)
                    && pt.engine_rpm == Some(1_478)
        )));
        // SNA coolant 0xFF and baro 0x00/0xFF emit zero Powertrain delta (valid 0x00 pulses still
        // emit EcoPulses), while all-0xFF SNA emits an empty event vector cleanly.
        let raw_107_sna = [0x0f, 0xff, 0x00, 0x00, 0xff];
        assert!(link
            .handle_rx(roundtrip_wire(MSG_POWERTRAIN_DATA, &raw_107_sna), 1_150)
            .iter()
            .all(|e| !matches!(e, HwBusEvent::Powertrain(_))));
        let raw_107_all_sna = [0x0f, 0xff, 0xff, 0xff, 0xff];
        assert!(link
            .handle_rx(roundtrip_wire(MSG_POWERTRAIN_DATA, &raw_107_all_sna), 1_160)
            .is_empty());

        // 3. 0x0123 (GccTelemetry, u16 LE sub-opcodes):
        //    - 0xC000 ([0x00, 0xC0]): runtime + power_mode + 14,500 mV (0x3a * 250 mV)
        //    - 0xC001 ([0x01, 0xC0]): synthetic odometer 123,456 km (0x0001e240) + ambient +1 C (0x29 - 40)
        let raw_123_c000 = [0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x07, 0x3a];
        assert_eq!(
            GccTelemetryFrame::decode(&raw_123_c000),
            Some(GccTelemetryFrame::RuntimeVoltage {
                global_real_time_ds: Some(0xc060_bc3b),
                power_mode_raw: 0x07,
                supply_voltage_mv: Some(14_500),
            })
        );
        let evs = link.handle_rx(roundtrip_wire(MSG_GCC_TELEMETRY, &raw_123_c000), 1_200);
        assert!(evs.contains(&HwBusEvent::GlobalRealTimeDs(0xc060_bc3b)));
        let step = eng.on_bus_events(&evs, 1_200);
        assert_eq!(eng.last_global_real_time_ds(), Some((0xc060_bc3b, 1_200)));
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt) if pt.can_battery_mv == Some(14_500)
        )));
        // Coarse 250 mV CAN supply rail MUST NOT overwrite calibrated 18 mV ATOD battery_mv in state.shm.
        assert_eq!(eng.snapshot(1_200).battery_mv, 0);

        let raw_123_c001 = [0x01, 0xc0, 0x40, 0xe2, 0x01, 0x00, 0x29];
        assert_eq!(
            GccTelemetryFrame::decode(&raw_123_c001),
            Some(GccTelemetryFrame::OdometerAmbient {
                odometer_km: Some(123_456),
                ambient_temp_c: Some(1),
            })
        );
        let evs = link.handle_rx(roundtrip_wire(MSG_GCC_TELEMETRY, &raw_123_c001), 1_250);
        let step = eng.on_bus_events(&evs, 1_250);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt)
                if pt.odometer_km == Some(123_456) && pt.ambient_temp_c == Some(1)
        )));
        // Big-endian swapped [0xC0, 0x01] or unimplemented sub-opcodes (0xC002) fail closed;
        // 0xBF00 decodes ig_OnTimer (`0x0075` = 117 s) and rejects 0xFFFF SNA.
        assert_eq!(
            GccTelemetryFrame::decode(&[0xc0, 0x01, 0x40, 0xe2, 0x01, 0x00, 0x29]),
            None
        );
        assert_eq!(
            GccTelemetryFrame::decode(&[0x00, 0xbf, 0x04, 0x3d, 0x75, 0x00, 0x85]),
            Some(GccTelemetryFrame::DiagIgTimer {
                ig_on_timer_s: 0x0075
            })
        );
        assert_eq!(
            GccTelemetryFrame::decode(&[0x00, 0xbf, 0x04, 0x3d, 0xff, 0xff, 0x85]),
            None
        );
        assert_eq!(
            GccTelemetryFrame::decode(&[0x02, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00]),
            None
        );

        // 4. 0x011B (HecMultiSwitchFuel): mask=0x04 fuel level = 60 (0x3c); mask=0x01 ignored!
        let raw_11b_fuel = [0x04, 0x3c];
        let evs = link.handle_rx(
            roundtrip_wire(MSG_HEC_MULTI_SWITCH_FUEL, &raw_11b_fuel),
            1_300,
        );
        let step = eng.on_bus_events(&evs, 1_300);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt) if pt.fuel_level_raw == Some(60)
        )));
        assert_eq!(FuelLevelFrame::decode(&[0x01, 0x82, 0x35, 0x09]), None);
        assert_eq!(FuelLevelFrame::decode(&[0x04, 0xff]), None);

        // 5. 0x0119 (EpasControl):
        //    5a. Real-car `mask=0x7E` frame during right turn (`b1=10` assist power, `b2=0x5e` = -34 torque,
        //        trailing `98 00 03` = stale `0x0116[7..10]` bleed MUST NOT synthesize steering_deg_x10!).
        let raw_119_car = [0x7e, 0x0a, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x03];
        let epas_car = EpasControlFrame::decode(&raw_119_car).expect("valid 0x0119 car frame");
        assert_eq!(epas_car.steering_deg_x10, None);
        assert_eq!(epas_car.epas_assist_power, Some(10));
        assert_eq!(epas_car.steering_torque, Some(-34));
        assert_eq!(epas_car.epas_angle_status, Some(0));
        assert_eq!(epas_car.epas_cont_status, Some(0));
        let evs = link.handle_rx(roundtrip_wire(MSG_EPAS_CONTROL, &raw_119_car), 1_400);
        assert!(!evs
            .iter()
            .any(|e| matches!(e, HwBusEvent::SteeringAngle(_))));
        let step = eng.on_bus_events(&evs, 1_400);
        assert_eq!(eng.snapshot(1_400).steering_deg_x10, 0);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Powertrain(pt)
                if pt.steering_torque == Some(-34) && pt.epas_assist_power == Some(10)
        )));

        //    5b. `bit 0` (PID `0xD904`, `SteWhlComp_An_Est`): `raw = 16000 - 245 = 15755` (`0x3d8b`) -> `-24.5 deg`!
        let raw_119_with_angle = [0x07, 0x8b, 0x3d, 0x06, 0xa0]; // bit0=15755 (-24.5°), bit1=6, bit2=160 (+32)
        let epas_ang = EpasControlFrame::decode(&raw_119_with_angle).expect("valid 0x0119 bit0");
        assert_eq!(epas_ang.steering_deg_x10, Some(-245));
        assert_eq!(epas_ang.epas_assist_power, Some(6));
        assert_eq!(epas_ang.steering_torque, Some(32));
        let evs = link.handle_rx(roundtrip_wire(MSG_EPAS_CONTROL, &raw_119_with_angle), 1_450);
        assert!(evs.contains(&HwBusEvent::SteeringAngle(-245)));
        let step = eng.on_bus_events(&evs, 1_450);
        assert_eq!(eng.snapshot(1_450).steering_deg_x10, -245);
        assert!(step.hal_events.iter().any(|e| matches!(
            e,
            mzd_protocol::HalEvent::Vehicle {
                steering_deg_x10: -245,
                ..
            }
        )));

        //    5c. Missing-CAN fault sentinel `0x7FFE` and out-of-range `0x7FFF` MUST fail closed.
        let raw_119_fault = [0x01, 0xfe, 0x7f];
        assert_eq!(
            EpasControlFrame::decode(&raw_119_fault)
                .unwrap()
                .steering_deg_x10,
            None
        );
        let raw_119_oob = [0x01, 0x00, 0x00]; // -1600.0 deg exceeds physical ±780.0 deg bound
        assert_eq!(
            EpasControlFrame::decode(&raw_119_oob)
                .unwrap()
                .steering_deg_x10,
            None
        );

        // 6. Newly connecting client receives full merged EvtPowertrain replay in initial_events().
        let init = eng.initial_events(1_500);
        let replayed = init.iter().find_map(|e| match e {
            mzd_protocol::HalEvent::Powertrain(pt) => Some(*pt),
            _ => None,
        });
        assert_eq!(
            replayed,
            Some(PowertrainTelemetry {
                engine_rpm: Some(1_478),
                pcm_speed_kph_x100: Some(2_506),
                accel_pedal_raw: Some(145),
                coolant_temp_c: Some(85),
                baro_kpa: Some(98),
                odometer_km: Some(123_456),
                ambient_temp_c: Some(1),
                can_battery_mv: Some(14_500),
                fuel_level_raw: Some(60),
                steering_torque: Some(32),
                epas_assist_power: Some(6),
            })
        );
    }

    #[test]
    fn stock_proven_favorites_0x00a9_vol_knob_mute_0x0094_and_unmapped_switch_tracking() {
        use mzd_protocol::{HalEvent, InputKind, InputPhase, VolumeEventOrigin};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected VipFrame::Data for 0x{msg_id:04x}, got {other:?}"),
            }
        }

        // Direct const-map assertions for Stock 74.00.324A proven MsgIDs + compat aliases.
        assert_eq!(map_vip_switch_msgid(0x00a9), Some(CarKey::Favorites));
        assert_eq!(map_vip_switch_msgid(0x00b6), Some(CarKey::Favorites));
        assert_eq!(map_vip_switch_msgid(0x0094), Some(CarKey::SwcMute));
        assert_eq!(map_vip_switch_msgid(0x0090), Some(CarKey::SwcMute));
        assert_eq!(map_vip_switch_msgid(0x00a5), None);
        assert_eq!(map_vip_switch_msgid(0x0095), None);
        assert!(is_vip_switch_fault_msgid(0x0095));
        assert!(is_vip_switch_fault_msgid(0x00a2));
        assert!(is_vip_switch_fault_msgid(0x00af));
        assert!(!is_vip_switch_fault_msgid(0x00a5));
        assert!(!is_vip_switch_fault_msgid(0x00a9));

        let mut link = VipLinkState::new();
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // 1. Physical center-console ★ Favorites (0x00a9) press + 0x008a release -> Down + Up on input.sock
        let fav_down_evs = link.handle_rx(roundtrip_wire(0x00a9, &[1]), 1_000);
        let fav_down_out = eng.on_bus_events(&fav_down_evs, 1_000);
        assert_eq!(fav_down_out.input_events.len(), 1);
        assert_eq!(fav_down_out.input_events[0].kind, InputKind::Button as u8);
        assert_eq!(fav_down_out.input_events[0].code, CarKey::Favorites as u8);
        assert_eq!(fav_down_out.input_events[0].phase, InputPhase::Down as u8);

        let fav_up_evs = link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_060);
        let fav_up_out = eng.on_bus_events(&fav_up_evs, 1_060);
        assert_eq!(fav_up_out.input_events.len(), 1);
        assert_eq!(fav_up_out.input_events[0].code, CarKey::Favorites as u8);
        assert_eq!(fav_up_out.input_events[0].phase, InputPhase::Up as u8);

        // 2. Backwards-compat Favorites alias (0x00b6) continues emitting CarKey::Favorites cleanly.
        let compat_evs = link.handle_rx(roundtrip_wire(0x00b6, &[1]), 1_100);
        let compat_out = eng.on_bus_events(&compat_evs, 1_100);
        assert_eq!(compat_out.input_events.len(), 1);
        assert_eq!(compat_out.input_events[0].code, CarKey::Favorites as u8);
        assert_eq!(compat_out.input_events[0].phase, InputPhase::Down as u8);
        let _ = link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_150);

        // 3. Center-console Volume-Knob Mute Push (0x0094) -> L1-consumed CarKey::SwcMute!
        //    MUST toggle mute + emit EvtVolumeUi(UserMute) and NEVER leak onto input.sock!
        assert!(!eng.audio.is_music_muted());
        let mute_evs = link.handle_rx(roundtrip_wire(0x0094, &[1]), 1_200);
        let mute_out = eng.on_bus_events(&mute_evs, 1_200);
        assert!(
            mute_out.input_events.is_empty(),
            "0x0094 console volume-knob mute MUST be consumed in L1 and never emitted on input.sock"
        );
        assert!(eng.audio.is_music_muted());
        assert!(mute_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VolumeUi(u)
                if u.user_initiated
                    && u.event_origin == VolumeEventOrigin::UserMute
                    && u.music_muted
        )));
        let _ = link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_250);

        // 4. Unrecognized switch MsgIDs in 0x008b..=0x00bb emit 0 Input events (only VipSwitchRaw
        //    for the flight recorder) & set once-per-ID log mask.
        assert_eq!(link.unmapped_switch_seen_mask(), 0);
        let unmapped_evs = link.handle_rx(roundtrip_wire(0x00a5, &[1]), 1_300);
        assert_eq!(
            unmapped_evs,
            vec![HwBusEvent::VipSwitchRaw {
                msg_id: 0x00a5,
                key: None,
                pressed: true,
            }]
        );
        let bit_a5 = 1u64 << (0x00a5 - 0x008b);
        assert_eq!(link.unmapped_switch_seen_mask(), bit_a5);
        // Repeated frame stays idempotent on log mask and emits zero Input events.
        let rep_evs = link.handle_rx(roundtrip_wire(0x00a5, &[1]), 1_320);
        assert!(!rep_evs.iter().any(|e| matches!(e, HwBusEvent::Input(_))));
        assert_eq!(link.unmapped_switch_seen_mask(), bit_a5);

        // Ladder fault MsgID (0x0095) also tracked distinctly without emitting spurious input.
        let fault_evs = link.handle_rx(roundtrip_wire(0x0095, &[1]), 1_340);
        assert_eq!(
            fault_evs,
            vec![HwBusEvent::VipSwitchRaw {
                msg_id: 0x0095,
                key: None,
                pressed: true,
            }]
        );
        let bit_95 = 1u64 << (0x0095 - 0x008b);
        assert_eq!(link.unmapped_switch_seen_mask(), bit_a5 | bit_95);
    }

    #[test]
    fn replay_real_car_day_night_0x00e0_polarity_and_0x0118_fallback_no_spam() {
        use mzd_protocol::{HalCommand, HalEvent, MzdFlags};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_guest_count_changed(1, 50);
        let (ack_r, _) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 1 }, Some(2001), 1, 100);
        assert_eq!(ack_r.status, mzd_protocol::AckStatus::Ok);

        // 1. Real-car Drive #4 warm-boot `0x0118` (headlights ON, dimmer=84%, dimmer_cancel=0)
        //    WITHOUT any prior `0x00E0`: immediately enters Night mode (`PWM < day PWM`).
        let day_pwm = eng.effective_lvds_pwm();
        assert!(day_pwm > 0, "GuestReady must reveal non-zero Day PWM");
        let hec_night = [
            0x1f, 0x00, 0x00, 0x01, 0x54, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
        ];
        let out_n1 = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_night),
                1_000,
            ),
            1_000,
        );
        assert!(eng.backlight.effective_night_mode());
        assert!(eng.snapshot(1_000).has_flag(MzdFlags::NIGHT_MODE));
        let night_pwm = out_n1.desired_pwm.expect("night transition updates PWM");
        assert!(
            night_pwm < day_pwm,
            "night PWM ({night_pwm}) must be strictly dimmer than day PWM ({day_pwm})"
        );

        // 2. Repeating the identical 1 Hz `0x0118` frame produces ZERO PWM writes, ZERO events,
        //    and ZERO extra flight-recorder entries.
        let out_n2 = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_night),
                2_000,
            ),
            2_000,
        );
        assert_eq!(out_n2.desired_pwm, None);
        assert!(out_n2.hal_events.is_empty());

        // 3. Explicit `0x00E0` Day (`[0x01]`) -> Daylight PWM; Night (`[0x00]`) -> Night PWM.
        assert_eq!(encode_can_day_mode(false), 0x01);
        assert_eq!(encode_can_day_mode(true), 0x00);
        assert!(!decode_can_day_mode(encode_can_day_mode(false)));
        assert!(decode_can_day_mode(encode_can_day_mode(true)));
        let out_day = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_CAN_DAY_MODE, &[encode_can_day_mode(false)]),
                3_000,
            ),
            3_000,
        );
        assert!(!eng.backlight.effective_night_mode());
        assert!(!eng.snapshot(3_000).has_flag(MzdFlags::NIGHT_MODE));
        assert_eq!(out_day.desired_pwm, Some(day_pwm));

        let out_night = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_CAN_DAY_MODE, &[encode_can_day_mode(true)]),
                4_000,
            ),
            4_000,
        );
        assert!(eng.backlight.effective_night_mode());
        assert_eq!(out_night.desired_pwm, Some(night_pwm));

        // 4. `0x0118` headlights ON + dimmer_cancel=1 (daylight override) -> Day (`night=false`).
        let hec_cancel = [
            0x1f, 0x00, 0x01, 0x01, 0x64, 0x01, 0x01, 0x00, 0x00, 0x04, 0x00,
        ];
        let out_cancel = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_cancel),
                5_000,
            ),
            5_000,
        );
        assert!(!eng.backlight.effective_night_mode());
        assert_eq!(out_cancel.desired_pwm, Some(day_pwm));

        // 5. Flight recorder captured exact 4 real day/night transitions (0 duplicates from 1 Hz poll).
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 5_100);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let illum_lines: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("illumination night="))
            .collect();
        assert_eq!(
            illum_lines.len(),
            4,
            "expected exactly 4 illumination transitions, got:\n{log}"
        );
    }

    #[test]
    fn replay_real_car_drive8_bose_vbs_tau_handshake_routing_mute_sync_and_flight_log() {
        use mzd_protocol::{HalCommand, HalEvent, MzdFlags};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Exact real-car Drive #8/#9a boot: RX `MSG_SYS_HELLO` (`0x0002`) MUST enqueue all 6
        //    reply/probe frames (`0x0160`, `0x004a "1"`, `0x0144 [01]`, `0x01d5 [95, 01]`,
        //    `0x0241 [ff]`, `0x0244 [ff]`).
        let hello_evs = link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 706);
        assert_eq!(hello_evs, vec![HwBusEvent::BusHello]);
        let mut hello_tx = Vec::new();
        while let Some(m) = link.next_tx_frame() {
            hello_tx.push((m.msg_id, m.payload_slice().to_vec()));
        }
        assert_eq!(
            hello_tx,
            vec![
                (MSG_SPI_COMM_READY, vec![]),
                (MSG_MIC_PWR_EN, b"1".to_vec()),
                (MSG_VBS_READY, vec![0x01]),
                (MSG_GENERIC_VIP_POLL_REQ, vec![0x95, 0x01]),
                (MSG_AM_GET_LAST_MODE, vec![0xff]),
                (MSG_AM_GET_VOL_MGR, vec![0xff]),
            ],
            "RX MSG_SYS_HELLO must enqueue exact Stock 74.00.324A VBS/TAU startup probe"
        );
        let _ = eng.on_bus_events(&hello_evs, 706);

        // 2. VIP responds with exact Drive #8 `RX 0x0144 [01]` + `RX 0x0242 [02, 03, 03, 03, 03, 00, 00, 00]`.
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_VBS_READY, &[0x01]), 830),
            830,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(
                    MSG_LAST_MODE_STATUS,
                    &[0x02, 0x03, 0x03, 0x03, 0x03, 0x00, 0x00, 0x00],
                ),
                832,
            ),
            832,
        );

        // 3. `tick()` fires exact 5-frame Bose CMUMEDIA routing sequence spaced 60 ms apart
        //    (`ent_muted=true` -> includes `TauMute(false, MUTE_TYPE_SOFT)` `[0xa0, 0x24, 0x01, 0x01]`
        //    60 ms after event-unmute so VIP's 10 ms CAN0 loop never drops `EventMute OFF`!).
        let mut encoded_route: Vec<(u64, u16, Vec<u8>)> = Vec::new();
        for t in [833u64, 893, 953, 1_013] {
            let route_out = eng.tick(t);
            for c in &route_out.bus_tx {
                let m = encode_hw_command(*c);
                if m.msg_id != MSG_CAM_PWR_EN {
                    encoded_route.push((t, m.msg_id, m.payload_slice().to_vec()));
                }
            }
        }
        assert_eq!(
            encoded_route,
            vec![
                (833, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x02, 0x02]),
                (893, MSG_AM_SOURCE_SELECT, vec![0xa0, 0x68, 0x10, 0x03]),
                (953, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x01, 0x02]),
                (1_013, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x01, 0x01]),
                (1_013, MSG_AM_SET_LAST_MODE, vec![0x23, 0x03, 0x03]),
            ],
            "TauRouteGate must emit exact spaced Drive #8/#9a CMUMEDIA route + soft-unmute sequence when ent_muted=true"
        );
        assert!(eng.audio.tau_gate.routed);

        // 4. Replay exact Drive #8 Bose `0x019b` + `0x019c` boot burst + `0x01aa` hardware unmute:
        //    TLV320 `hw_target().muted` MUST stay `false` on Bose ACC-ON even when `sw_mute=true`,
        //    while `MzdFlags::MUTED` accurately tracks `music_muted` and `audio_hw` syncs on mute changes.
        let bose_vol_unmuted = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
        ];
        let bose_vol_muted = [
            0xff, 0x1f, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
        ];
        let bose_trim = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];

        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_unmuted), 964),
            964,
        );
        assert_eq!(eng.audio.media_volume(), 9);
        assert!(!eng.audio.is_music_muted());

        // Repeat identical `0x019c` 3x (real car echoes it after every volume click): flight log must dedupe!
        for t in [965u64, 1_015, 74_454] {
            let _ = eng.on_bus_events(
                &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &bose_trim), t),
                t,
            );
        }
        assert!(eng.audio.is_bose());

        // Bose amp reports `sw_mute=true` at t=1012ms: UI/SHM shows MUTED, TLV320 line-out stays HOT!
        let out_m = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_muted), 1_012),
            1_012,
        );
        assert!(eng.audio.is_music_muted());
        assert!(eng.snapshot(1_012).has_flag(MzdFlags::MUTED));
        let hw_m = out_m
            .audio_hw
            .expect("mute transition must emit audio_hw sync");
        assert!(hw_m.bose_amp);
        assert!(
            !hw_m.muted,
            "Bose normal ACC-ON music_muted must NOT mute TLV320 Line Playback Switch"
        );

        // Hardware volume knob unmute (`0x01aa [0x01]` -> `0x019b sw_mute=0 vol=11`):
        let out_ent_unmute = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(MSG_ENTERTAINMENT_MUTE_STATUS, &[0x01]),
                74_419,
            ),
            74_419,
        );
        assert!(!eng.audio.is_music_muted());
        assert!(!eng.snapshot(74_419).has_flag(MzdFlags::MUTED));
        assert_eq!(out_ent_unmute.audio_hw.map(|h| h.muted), Some(false));
        let ent_unmute_ui = out_ent_unmute
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("0x01aa unmute must emit VolumeUi");
        assert!(
            ent_unmute_ui.user_initiated,
            "post-settle 0x01aa mute flip must pop up Guest mute HUD"
        );
        assert_eq!(
            ent_unmute_ui.event_origin,
            mzd_protocol::VolumeEventOrigin::UserMute
        );

        // 5. Nav audio focus switches TAU stream via `0x0187` Navi interrupt & logs `tau_stream`.
        let (_, nav_on) = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: true,
            },
            75_000,
        );
        assert_eq!(nav_on.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);

        // 6. Verify all real-car flight-recorder telemetry entries (and deduplicated `amp_trim`).
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 75_100);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            log.contains("vbs_tau_probe_tx 0x0144+0x01d5+0x0241+0x0244"),
            "{log}"
        );
        assert!(
            log.contains("last_mode ent_muted=true active=0x03"),
            "{log}"
        );
        assert!(
            log.contains("tau_routed cmumedia off_src=0x03 timeout=false"),
            "{log}"
        );
        assert!(log.contains("amp_vol stream=Media vol=9"), "{log}");
        assert!(log.contains("ent_mute muted=false"), "{log}");
        assert!(log.contains("tau_stream nav_int=true"), "{log}");
        assert_eq!(
            log.lines()
                .filter(|l| l.contains("amp_trim bose=true"))
                .count(),
            1,
            "repeated 0x019c frames must be deduplicated in flight recorder:\n{log}"
        );
    }

    #[test]
    fn replay_stealth_prewake_probes_vbs_safely_holds_tau_routing_and_unmutes_tlv_on_acc_on() {
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::power::{PowerConfig, PREWAKE_DEFAULT_HOLD_MS};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        fn roundtrip_wire(msg_id: u16, payload: &[u8]) -> VipMessage {
            let wire = VipMessage::new(msg_id, payload).encode();
            match VipFrame::decode(&wire) {
                VipFrame::Data(m) => m,
                other => panic!("expected valid 20B VIP frame, got {other:?}"),
            }
        }

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                power: PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // During stealth dark, TLV320 IS muted (`stealth_muted == true`) even on Bose.
        assert!(eng.power.stealth_dark);
        assert!(eng.audio.hw_target().muted);

        // RX `MSG_SYS_HELLO` enqueues observe-only VBS/TAU probes (`0x0144`, `0x01d5`, `0x0241`).
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 700),
            700,
        );
        let mut tx_ids = Vec::new();
        while let Some(m) = link.next_tx_frame() {
            tx_ids.push(m.msg_id);
        }
        assert!(tx_ids.contains(&MSG_VBS_READY));
        assert!(tx_ids.contains(&MSG_GENERIC_VIP_POLL_REQ));
        assert!(tx_ids.contains(&MSG_AM_GET_LAST_MODE));
        assert!(tx_ids.contains(&MSG_AM_GET_VOL_MGR));

        // VIP replies with `0x0144`, `0x0242`, and `0x019b` (`sw_mute=true`) during stealth dark:
        // TAU MUST NOT route or unmute while stealth_dark!
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_VBS_READY, &[0x01]), 820),
            820,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_wire(
                    MSG_LAST_MODE_STATUS,
                    &[0x02, 0x03, 0x03, 0x03, 0x03, 0x00, 0x00, 0x00],
                ),
                825,
            ),
            825,
        );
        let bose_vol_muted = [
            0xff, 0x1f, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
        ];
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_muted), 900),
            900,
        );
        let dark_tick = eng.tick(1_500);
        assert!(
            dark_tick.bus_tx.iter().all(|c| !matches!(
                c,
                HwBusCommand::TauSourceSelect { .. }
                    | HwBusCommand::TauMute { .. }
                    | HwBusCommand::TauSetLastMode { .. }
            )),
            "stealth pre-wake must NEVER transmit TAU mute/source commands: {:?}",
            dark_tick.bus_tx
        );
        assert!(!eng.audio.tau_gate.routed);
        assert!(eng.audio.hw_target().muted);

        // ACC turns ON via GPIO106: `SyncStealth` MUST immediately unmute TLV320 (`muted=false`)
        // on Bose even though `music_muted == true` from `0x019b`, while `TauRouteGate` holds
        // `CMUMEDIA` until TAU/Bose finish ACC-ON boot (`0x019c bose=false` deferred at `+225 ms`,
        // `0x019c bose=true` at `+825 ms`, `CMUMEDIA` routed at `+925 ms`)!
        let acc_out = eng.on_gpio106_acc(true, 2_000);
        assert!(!eng.power.stealth_dark);
        let hw_acc = acc_out
            .audio_hw
            .expect("ACC ON SyncStealth must emit audio_hw");
        assert!(hw_acc.bose_amp);
        assert!(
            !hw_acc.muted,
            "ACC ON on Bose must immediately unmute TLV320 line-out even if music_muted=true"
        );

        let early_tick = eng.tick(2_010);
        assert!(
            !eng.audio.tau_gate.routed,
            "must NOT fire CMUMEDIA at T_acc + 10 ms while TAU/Bose are still powered off"
        );
        assert!(early_tick.bus_tx.iter().all(|c| !matches!(
            c,
            HwBusCommand::TauSourceSelect { .. }
                | HwBusCommand::TauMute { .. }
                | HwBusCommand::TauSetLastMode { .. }
        )));

        // Transient `0x019c bose=false` at T_acc + 225 ms is suppressed (no `bose_amp=false` bounce).
        let trim_false = [0xff, 0x01, 0x01, 0x01, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00];
        let trim_true = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];
        let false_out = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &trim_false), 2_225),
            2_225,
        );
        assert!(eng.audio.is_bose());
        assert!(false_out
            .hal_events
            .iter()
            .all(|e| !matches!(e, mzd_protocol::HalEvent::Audio { .. })));

        // Bose amp finishes cold power-on at T_acc + 825 ms -> +100 ms settle routes at 2_925 ms!
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &trim_true), 2_825),
            2_825,
        );
        assert!(!eng.audio.tau_gate.routed);
        assert!(eng.tick(2_924).bus_tx.is_empty());

        let route_tick0 = eng.tick(2_925);
        assert!(route_tick0.bus_tx.contains(&HwBusCommand::TauMute {
            muted: true,
            mute_type: mzdd_core::audio::MUTE_TYPE_EVENT,
        }));
        let route_tick1 = eng.tick(2_985);
        assert!(route_tick1.bus_tx.contains(&HwBusCommand::TauSourceSelect {
            new_src: 0x10,
            old_src: 0x03,
        }));
        let route_tick2 = eng.tick(3_045);
        assert!(route_tick2.bus_tx.contains(&HwBusCommand::TauMute {
            muted: false,
            mute_type: mzdd_core::audio::MUTE_TYPE_EVENT,
        }));
        // `ent_muted=true` -> SoftMute OFF + SetLastMode fire +60 ms later at `3_105 ms`!
        let route_tick3 = eng.tick(3_105);
        assert!(route_tick3.bus_tx.contains(&HwBusCommand::TauMute {
            muted: false,
            mute_type: mzdd_core::audio::MUTE_TYPE_SOFT,
        }));
        assert!(eng.audio.tau_gate.routed);
    }

    #[test]
    fn stock_74_00_324a_vip_parity_navi_duck_eq_radio_can_status_ignition_and_amp2() {
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // 1. `0x0187` `[0xA0, 0x4D, state, 0x01]` TauNaviInterrupt:
        //    `0x02 = InterruptOn` (locks Bose physical knob strictly to `AMP_NAVI_VOL` with
        //    hardware ducking paired with `SetNavSplit` L/R split), `0x01 = InterruptOff`.
        let nav_on = encode_hw_command(HwBusCommand::TauNaviInterrupt(true));
        assert_eq!(nav_on.msg_id, MSG_AM_VOLUME_MUTE);
        assert_eq!(nav_on.payload_slice(), &[0xa0, 0x4d, 0x02, 0x01]);
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::TauNaviInterrupt(true)),
            "0187:a04d0201"
        );
        let nav_off = encode_hw_command(HwBusCommand::TauNaviInterrupt(false));
        assert_eq!(nav_off.msg_id, MSG_AM_VOLUME_MUTE);
        assert_eq!(nav_off.payload_slice(), &[0xa0, 0x4d, 0x01, 0x01]);
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::TauNaviInterrupt(false)),
            "0187:a04d0101"
        );

        // 2. `0x0189` TauEq: signed two's-complement `i8` centered at 0 for Bass/Treble/Fade/Balance,
        //    unsigned `0..=7` for ASL (`0x34`), and `1 = Off` / `2 = On` for Centerpoint & AudioPilot!
        let eq_cases: &[(AudioEqParam, i8, u8, u8)] = &[
            (AudioEqParam::Bass, -6, 0x2c, (-6i8) as u8), // 0xFA
            (AudioEqParam::Bass, -1, 0x2c, (-1i8) as u8), // 0xFF
            (AudioEqParam::Bass, 0, 0x2c, 0x00),          // center = 0
            (AudioEqParam::Bass, 6, 0x2c, 0x06),          // +6
            (AudioEqParam::Bass, 20, 0x2c, 0x06),         // clamped +6
            (AudioEqParam::Treble, -6, 0x2e, 0xfa),       // -6
            (AudioEqParam::Treble, 0, 0x2e, 0x00),        // center = 0
            (AudioEqParam::Treble, 5, 0x2e, 0x05),        // +5
            (AudioEqParam::Fade, -8, 0x30, (-8i8) as u8), // 0xF8
            (AudioEqParam::Fade, -1, 0x30, 0xff),         // live car 0x019C fade=-1
            (AudioEqParam::Fade, 0, 0x30, 0x00),          // center = 0
            (AudioEqParam::Fade, 8, 0x30, 0x08),          // +8
            (AudioEqParam::Balance, -8, 0x32, 0xf8),      // -8
            (AudioEqParam::Balance, 0, 0x32, 0x00),       // center = 0
            (AudioEqParam::Balance, 8, 0x32, 0x08),       // +8
            (AudioEqParam::SpeedVolume, 0, 0x34, 0x00),   // unsigned 0..=7
            (AudioEqParam::SpeedVolume, 7, 0x34, 0x07),   // unsigned 7
            (AudioEqParam::SpeedVolume, 99, 0x34, 0x07),  // clamped 7
            (AudioEqParam::Centerpoint, 0, 0x83, 0x01),   // 1 = Off
            (AudioEqParam::Centerpoint, 1, 0x83, 0x02),   // 2 = On
            (AudioEqParam::Audiopilot, 0, 0x84, 0x01),    // 1 = Off
            (AudioEqParam::Audiopilot, 1, 0x84, 0x02),    // 2 = On
        ];
        for &(param, val, exp_pid, exp_wire) in eq_cases {
            let msg = encode_hw_command(HwBusCommand::TauEq { param, value: val });
            assert_eq!(msg.msg_id, MSG_AM_AUDIO_SETTINGS);
            assert_eq!(
                msg.payload_slice(),
                &[0xa0, exp_pid, exp_wire],
                "TauEq({param:?}, {val}) wire mismatch"
            );
        }

        // 3. `0x01A1` RadioDirectTune: 1-based step AND `sub_band = 0x00` for BOTH US FM & AM.
        let fm_lo = encode_hw_command(HwBusCommand::RadioDirectTune {
            band: RadioBand::Fm,
            freq_khz: 87_700,
        });
        assert_eq!(fm_lo.msg_id, MSG_RADIO_DIRECT_CONTROL);
        assert_eq!(fm_lo.payload_slice(), &[0xa0, 0x09, 1, 0, 0, 0, 0, 0x00]);
        let fm_hi = encode_hw_command(HwBusCommand::RadioDirectTune {
            band: RadioBand::Fm,
            freq_khz: 107_900,
        });
        // (107_900 - 87_700) / 200 + 1 = 102
        assert_eq!(fm_hi.payload_slice(), &[0xa0, 0x09, 102, 0, 0, 0, 0, 0x00]);
        let am_lo = encode_hw_command(HwBusCommand::RadioDirectTune {
            band: RadioBand::Am,
            freq_khz: 530,
        });
        assert_eq!(am_lo.payload_slice(), &[0xa0, 0x09, 1, 0, 0, 0, 0, 0x00]);
        let am_hi = encode_hw_command(HwBusCommand::RadioDirectTune {
            band: RadioBand::Am,
            freq_khz: 1_710,
        });
        // (1_710 - 530) / 10 + 1 = 119
        assert_eq!(am_hi.payload_slice(), &[0xa0, 0x09, 119, 0, 0, 0, 0, 0x00]);

        // 4. `0x0041` (Public CAN Status) & `0x0044` (Private CAN Status) NEVER emit AccChanged!
        let mut link = VipLinkState::new();
        for &id in &[MSG_SYS_POWER_STATE, MSG_POWER_MODE] {
            for &b0 in &[0x00u8, 0x01, 0x02, 0xff] {
                let evs = link.handle_rx(VipMessage::new(id, &[b0]), 1_000);
                assert!(
                    evs.is_empty(),
                    "0x{id:04x} [{b0:02x}] must NEVER emit AccChanged or any event, got {evs:?}"
                );
            }
        }

        // 5. `0x00E2` is a 1-bit boolean (`1` -> `Run`, NEVER `Acc`; `0` -> `Off`), and `0x0118[9]`
        //    (`ignition_ctrl_raw`) maps cleanly (`0=Off, 2=Acc, 4/5=Run, 6=Start`, SNA ignored).
        assert_eq!(decode_can_ignition(0x00), IgnitionState::Off);
        assert_eq!(decode_can_ignition(0x01), IgnitionState::Run);
        assert_eq!(
            link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x01]), 1_100),
            vec![HwBusEvent::IgnitionChanged(IgnitionState::Run)]
        );
        assert_eq!(
            link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x00]), 1_200),
            vec![HwBusEvent::IgnitionChanged(IgnitionState::Off)]
        );
        assert_eq!(decode_hec_ignition_ctrl(0), Some(IgnitionState::Off));
        assert_eq!(decode_hec_ignition_ctrl(2), Some(IgnitionState::Acc));
        assert_eq!(decode_hec_ignition_ctrl(4), Some(IgnitionState::Run));
        assert_eq!(decode_hec_ignition_ctrl(5), Some(IgnitionState::Run));
        assert_eq!(decode_hec_ignition_ctrl(6), Some(IgnitionState::Start));
        assert_eq!(decode_hec_ignition_ctrl(7), None);
        assert_eq!(decode_hec_ignition_ctrl(0xff), None);

        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let hec_start = [
            0x1f, 0x00, 0x01, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, 0x06, 0x00,
        ];
        let evs_start = link.handle_rx(
            VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec_start),
            2_000,
        );
        assert!(evs_start.contains(&HwBusEvent::IgnitionChanged(IgnitionState::Start)));
        let _ = eng.on_bus_events(&evs_start, 2_000);
        assert_eq!(eng.power.ignition, IgnitionState::Start);

        let hec_run = [
            0x1f, 0x00, 0x00, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
        ];
        let evs_run = link.handle_rx(
            VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec_run),
            2_100,
        );
        assert!(evs_run.contains(&HwBusEvent::IgnitionChanged(IgnitionState::Run)));
        let _ = eng.on_bus_events(&evs_run, 2_100);
        assert_eq!(eng.power.ignition, IgnitionState::Run);

        // 6. `0x019B` AmpStatus2 (411/411 real-car Bose frames across Drives 7/8/9a & Wave 18A):
        //    (a) Full 12-bit (`0x0FFF`, `ff 1f`) frames carry boolean active-group flags in bits
        //        5 (`bthf_vol_active`), 6 (`ringtone_vol_active`), and 7 (`navi_vol_active`), plus
        //        the shared `0..=63` volume in bit 11 (`AMP_VOL`).
        let full_bose_nav = [
            0xff, 0x1f, // mask = 0x0FFF (bits 0..=11)
            0x00, // bit 0: event_mute = 0
            0x00, // bit 1: sw_mute = 0
            0x00, // bit 2: sys_mute = 0
            0x00, // bit 3: bthf_att
            0x00, // bit 4: ringtone_att
            0x00, // bit 5: bthf_vol_active = 0
            0x00, // bit 6: ringtone_vol_active = 0
            0x01, // bit 7: navi_vol_active = 1 (Nav active!)
            0x00, // bit 8
            0x00, // bit 9
            0x00, // bit 10
            30,   // bit 11: amp_vol = 30 (Nav volume!)
        ];
        let st_nav = AmpStatus2::decode(&full_bose_nav).expect("valid 12-bit Nav 0x019b");
        assert_eq!(st_nav.sw_mute, Some(false));
        assert_eq!(st_nav.bthf_vol_active, Some(false));
        assert_eq!(st_nav.ringtone_vol_active, Some(false));
        assert_eq!(st_nav.navi_vol_active, Some(true));
        assert_eq!(st_nav.volume, Some(30));
        assert_eq!(st_nav.resolve_stream(), AudioStream::Nav);
        assert_eq!(
            link.handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &full_bose_nav), 3_000),
            vec![HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    event_mute: Some(false),
                    sw_mute: Some(false),
                    system_mute: Some(false),
                    bthf_vol_active: Some(false),
                    ringtone_vol_active: Some(false),
                    navi_vol_active: Some(true),
                    volume: Some(30),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&full_bose_nav)
            )]
        );

        let full_bose_siri = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 16,
        ];
        let st_siri = AmpStatus2::decode(&full_bose_siri).expect("valid 12-bit Siri 0x019b");
        assert_eq!(st_siri.ringtone_vol_active, Some(true));
        assert_eq!(st_siri.resolve_stream(), AudioStream::Voice);
        assert_eq!(st_siri.volume, Some(16));

        let full_bose_call = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 22,
        ];
        let st_call = AmpStatus2::decode(&full_bose_call).expect("valid 12-bit Call 0x019b");
        assert_eq!(st_call.bthf_vol_active, Some(true));
        assert_eq!(st_call.resolve_stream(), AudioStream::Call);
        assert_eq!(st_call.volume, Some(22));

        //    (b) Boolean flags (`sw_mute`, `bthf/ringtone/navi_vol_active`) accept strictly
        //        `0 = false`, `1 = true`; SNA (`0xFF` / `0x02`) -> `None`!
        let sw_mute_sna = [0x82, 0x10, 0xff, 19]; // bit 1 = 0xFF (SNA), bit 11 = 19
        let st_sna = AmpStatus2::decode(&sw_mute_sna).expect("valid sna 0x019b");
        assert_eq!(st_sna.sw_mute, None);
        assert_eq!(st_sna.volume, Some(19));
        let sw_mute_only_sna = [0x02, 0xff]; // bit 1 = 0xFF only -> emits zero events!
        assert!(link
            .handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &sw_mute_only_sna), 3_100)
            .is_empty());

        //    (c) Sparse delta frames pass all decoded fields upward into `AudioController` SSOT!
        assert_eq!(
            link.handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &[0x02, 0x01]), 3_480),
            vec![HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    sw_mute: Some(true),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&[0x02, 0x01])
            )]
        );
        assert_eq!(
            link.handle_rx(
                VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x11, 0x01, 29]),
                3_490
            ),
            vec![HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    navi_vol_active: Some(true),
                    volume: Some(29),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&[0x80, 0x11, 0x01, 29])
            )]
        );

        // 7. P1-1 end-to-end regression: lagging 1 Hz CAN `0x0118[9] = 5 -> 4 -> 2` (and `0x00E2 = 1`)
        //    arriving after hardware `GPIO106` ACC-OFF MUST NEVER cancel 6 s `EvtShutdownRequested`,
        //    and during Door-Open Stealth Pre-Wake (`init_acc_on=false`) MUST NEVER wake `stealth_dark`!
        use mzd_protocol::HalEvent;
        use mzdd_core::power::{
            PowerConfig, PowerPhase, ACC_OFF_DEBOUNCE_MS, PREWAKE_DEFAULT_HOLD_MS,
        };
        let _ = eng.on_gpio106_acc(false, 10_000);
        assert!(!eng.snapshot(10_000).is_acc_on());
        assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);

        for (ts, b9) in [(10_100u64, 5u8), (10_250, 4), (10_400, 2)] {
            let lagging_hec = [
                0x1f, 0x00, 0x00, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, b9, 0x00,
            ];
            let evs = link.handle_rx(
                VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &lagging_hec),
                ts,
            );
            let _ = eng.on_bus_events(&evs, ts);
            assert!(
                !eng.snapshot(ts).is_acc_on(),
                "lagging 0x0118[9]={b9} @ {ts}ms must NEVER re-assert acc_on after GPIO106 ACC OFF"
            );
            assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);
        }
        let lagging_e2 = link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x01]), 10_450);
        let _ = eng.on_bus_events(&lagging_e2, 10_450);
        assert!(!eng.snapshot(10_450).is_acc_on());
        let shut = eng.tick(10_000 + ACC_OFF_DEBOUNCE_MS);
        assert!(eng.power.quiescing);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert!(shut.bus_tx.contains(&HwBusCommand::TauMute {
            muted: true,
            mute_type: mzdd_core::audio::MUTE_TYPE_EVENT,
        }));
        assert!(shut
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));

        // Door-Open Stealth Pre-Wake (`init_acc_on=false`): non-Off `0x0118[9]=4|5|2` must stay dark!
        let mut pw_eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                bose_amp: true,
                power: PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(pw_eng.power.stealth_dark);
        for (ts, b9) in [(500u64, 4u8), (1_000, 5), (1_500, 2)] {
            let hec = [
                0x1f, 0x00, 0x01, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, b9, 0x00,
            ];
            let evs = link.handle_rx(VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec), ts);
            let _ = pw_eng.on_bus_events(&evs, ts);
            assert!(pw_eng.power.stealth_dark);
            assert!(!pw_eng.power.acc_on);
            assert_eq!(pw_eng.effective_lvds_pwm(), 0);
        }
    }

    #[test]
    fn wave17c_stock_swc_0091_0093_and_vip_switch_flight_recorder_logging() {
        use mzd_protocol::{HalCommand, HalEvent};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // Stock vim_app .data default SWC IDs mapped alongside existing 0x008b..0x0090:
        assert_eq!(map_vip_switch_msgid(0x008b), Some(CarKey::SwcVolDown));
        assert_eq!(map_vip_switch_msgid(0x008c), Some(CarKey::SwcVolUp));
        assert_eq!(map_vip_switch_msgid(0x008d), Some(CarKey::SwcTrackNext));
        assert_eq!(map_vip_switch_msgid(0x008e), Some(CarKey::SwcTrackPrev));
        assert_eq!(map_vip_switch_msgid(0x008f), Some(CarKey::Music));
        assert_eq!(map_vip_switch_msgid(0x0090), Some(CarKey::SwcMute));
        assert_eq!(map_vip_switch_msgid(0x0091), Some(CarKey::SwcVolDown));
        assert_eq!(map_vip_switch_msgid(0x0092), Some(CarKey::SwcTrackNext));
        assert_eq!(map_vip_switch_msgid(0x0093), Some(CarKey::SwcTrackPrev));

        let mut link = VipLinkState::new();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        // Mapped switch press + release (`0x0092` SwcTrackNext) AND unmapped switch (`0x009c`)
        // MUST BOTH appear in the flight recorder (`vip_sw 0x.... key=... pressed=...`)!
        for (ts, id, val) in [
            (1_000u64, 0x0092u16, 1u8),
            (1_050, 0x0092, 0),
            (1_100, 0x009c, 1),
            (1_150, 0x009c, 0),
        ] {
            let evs = link.handle_rx(VipMessage::new(id, &[val]), ts);
            let _ = eng.on_bus_events(&evs, ts);
        }
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 1_200);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            log.contains("vip_sw 0x0092 key=Some(SwcTrackNext) pressed=true"),
            "{log}"
        );
        assert!(
            log.contains("vip_sw 0x0092 key=Some(SwcTrackNext) pressed=false"),
            "{log}"
        );
        assert!(log.contains("vip_sw 0x009c key=None pressed=true"), "{log}");
        assert!(
            log.contains("vip_sw 0x009c key=None pressed=false"),
            "{log}"
        );
    }

    #[test]
    fn wave19a_boot002_full_wire_replay_019b_and_0187_no_duck() {
        use mzd_protocol::{HalCommand, HalEvent, VolumeEventOrigin};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // Route CMUMEDIA cleanly via VBS Ready + LastMode
        let _ = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_VBS_READY, &[1]), 877),
            877,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                VipMessage::new(MSG_LAST_MODE_STATUS, &[0x00, 0x23, 0x03, 0x03, 0x00]),
                879,
            ),
            879,
        );
        for t in [879u64, 939, 999] {
            let _ = eng.tick(t);
        }
        assert!(eng.audio.tau_gate.routed);

        let bose_019b = |nav: u8, bthf: u8, ring: u8, sw_mute: u8, vol: u8| {
            VipMessage::new(
                MSG_AMP_STATUS_2,
                &[
                    0xff, 0x1f, 0, sw_mute, 0, 0, 0, bthf, ring, nav, 0, 0, 0, vol,
                ],
            )
        };

        // 1. Boot Media vol=8 -> silent
        let b0 = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 0, 0, 8), 980), 980);
        let b0_ui = b0
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!b0_ui.user_initiated);
        assert_eq!(eng.audio.media_volume(), 8);

        // 2. Media down to 6
        let _ = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 0, 0, 6), 31_073), 31_073);
        assert_eq!(eng.audio.media_volume(), 6);

        // 3. Nav prompt starts -> MUST emit 0x0187 [0xA0, 0x4D, 0x02, 0x01] (InterruptOn)
        let (_, nav_on) = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: true,
            },
            47_546,
        );
        assert_eq!(nav_on.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
        assert_eq!(
            encode_hw_command(nav_on.bus_tx[0]).payload_slice(),
            &[0xa0, 0x4d, 0x02, 0x01]
        );

        // Bose sends full 12-bit 0x019b sync echo (bit 7 = 1, vol = 30) -> Nav(30) silent, Media stays 6!
        let n_sync = eng.on_bus_events(&link.handle_rx(bose_019b(1, 0, 0, 0, 30), 47_715), 47_715);
        let n_sync_ui = n_sync
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!n_sync_ui.user_initiated);
        assert_eq!(n_sync_ui.display_stream, AudioStream::Nav);
        assert_eq!(eng.audio.nav_volume(), 30);
        assert_eq!(eng.audio.media_volume(), 6);

        // User turns Nav knob 30 -> 27 -> 17 -> classified as Nav, Media stays 6!
        let n_knob = eng.on_bus_events(&link.handle_rx(bose_019b(1, 0, 0, 0, 17), 55_930), 55_930);
        let n_knob_ui = n_knob
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(n_knob_ui.user_initiated);
        assert_eq!(n_knob_ui.display_stream, AudioStream::Nav);
        assert_eq!(n_knob_ui.level, 17);
        assert_eq!(eng.audio.nav_volume(), 17);
        assert_eq!(eng.audio.media_volume(), 6);

        // Nav ends -> 0x0187 [0xA0, 0x4D, 0x01, 0x01], Bose returns Media vol=6 silently
        let (_, nav_off) = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: false,
            },
            58_400,
        );
        assert_eq!(
            encode_hw_command(nav_off.bus_tx[0]).payload_slice(),
            &[0xa0, 0x4d, 0x01, 0x01]
        );
        let m_back = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 0, 0, 6), 58_508), 58_508);
        let m_back_ui = m_back
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!m_back_ui.user_initiated);
        assert_eq!(eng.audio.media_volume(), 6);

        // Siri (`Voice`): Bose sends bit 6 = 1, vol = 16 -> Voice(16) silent, then user -> 14!
        let _ = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Voice,
                active: true,
            },
            63_777,
        );
        let s_sync = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 1, 0, 16), 63_889), 63_889);
        let s_sync_ui = s_sync
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(!s_sync_ui.user_initiated);
        assert_eq!(eng.audio.ringtone_volume(), 16);
        assert_eq!(eng.audio.call_volume(), 30);
        assert_eq!(eng.audio.media_volume(), 6);

        let s_knob = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 1, 0, 14), 69_819), 69_819);
        let s_knob_ui = s_knob
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(s_knob_ui.user_initiated);
        assert_eq!(s_knob_ui.display_stream, AudioStream::Voice);
        assert_eq!(s_knob_ui.level, 14);
        assert_eq!(eng.audio.ringtone_volume(), 14);
        assert_eq!(eng.audio.call_volume(), 30);
        assert_eq!(eng.audio.media_volume(), 6);

        // Flight recorder records exact TX wire hex (`tx=0187:a04d0201`, `tx=0187:a04d0101`,
        // `tx=01b4:a0681810`) AND raw 0x019b payload hex (`raw=ff1f...`) + flags!
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 70_000);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            log.contains("tau_stream nav_int=true tx=0187:a04d0201"),
            "{log}"
        );
        assert!(
            log.contains("tau_stream nav_int=false tx=0187:a04d0101"),
            "{log}"
        );
        assert!(
            log.contains("tau_stream src=0x18<-0x10 tx=01b4:a0681810"),
            "{log}"
        );
        assert!(
            log.contains(
                "amp_vol stream=Nav vol=30 sw_mute=Some(false) flags=n1/b0/r0 ui=0 raw=ff1f00000000000000010000001e"
            ),
            "{log}"
        );
        assert!(
            log.contains(
                "amp_vol stream=Nav vol=17 sw_mute=Some(false) flags=n1/b0/r0 ui=1 raw=ff1f000000000000000100000011"
            ),
            "{log}"
        );
        assert!(
            log.contains(
                "amp_vol stream=Voice vol=16 sw_mute=Some(false) flags=n0/b0/r1 ui=0 raw=ff1f000000000000010000000010"
            ),
            "{log}"
        );
        assert!(
            log.contains(
                "amp_vol stream=Voice vol=14 sw_mute=Some(false) flags=n0/b0/r1 ui=1 raw=ff1f00000000000001000000000e"
            ),
            "{log}"
        );

        // Hardware `sw_mute` flip via `0x019b` while Siri is active emits UserMute on Media
        // while keeping `latched_stream == Voice`!
        let s_mute = eng.on_bus_events(&link.handle_rx(bose_019b(0, 0, 1, 1, 14), 70_200), 70_200);
        let s_mute_ui = s_mute
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .unwrap();
        assert!(s_mute_ui.user_initiated);
        assert_eq!(s_mute_ui.event_origin, VolumeEventOrigin::UserMute);
        assert_eq!(s_mute_ui.display_stream, AudioStream::Media);
        assert_eq!(s_mute_ui.latched_stream, AudioStream::Voice);
        assert!(s_mute_ui.music_muted);
    }

    #[test]
    fn wave24a_amp_status1_full_8field_bose_and_standard_decode_and_boot_eq_hydration() {
        use mzd_protocol::HalEvent;
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // 1. Live real-car Bose `0x019C` capture (`ff 01 01 01 01 00 ff 00 00 00`):
        //    AudioPilot=1, Centerpoint=1, Bose=1, Bass=0, Treble=-1 (0xFF), Balance=0, Fade=0, ALC=0.
        let live_bose = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];
        let decoded = AmpStatus1::decode(&live_bose).expect("live Bose 0x019C");
        assert_eq!(decoded.audiopilot, Some(true));
        assert_eq!(decoded.centerpoint, Some(true));
        assert_eq!(decoded.bose_amp, Some(true));
        assert_eq!(decoded.bass, Some(0));
        assert_eq!(decoded.treble, Some(-1));
        assert_eq!(decoded.balance, Some(0));
        assert_eq!(decoded.fade, Some(0));
        assert_eq!(decoded.speed_volume, Some(0));
        assert_eq!(decode_amp_status_1_bose(&live_bose), Some(true));

        // 2. Signed extremes & out-of-range/SNA rejection + truncation rejection.
        let extremes = [
            0xff,
            0x01,
            0x00,         // audiopilot=false
            0x01,         // centerpoint=true
            0x00,         // bose=false
            (-6i8) as u8, // bass=-6 (0xFA)
            6u8,          // treble=+6
            (-8i8) as u8, // balance=-8 (0xF8)
            8u8,          // fade=+8
            7u8,          // speed_volume=7
        ];
        let dec_ext = AmpStatus1::decode(&extremes).expect("extremes");
        assert_eq!(dec_ext.bass, Some(-6));
        assert_eq!(dec_ext.treble, Some(6));
        assert_eq!(dec_ext.balance, Some(-8));
        assert_eq!(dec_ext.fade, Some(8));
        assert_eq!(dec_ext.speed_volume, Some(7));

        let sna = [0xff, 0x01, 0xff, 0x02, 0xff, 0x7f, 0x80, 0x09, 0xf7, 0x08];
        let dec_sna = AmpStatus1::decode(&sna).expect("sna frame parses to empty snapshot");
        assert!(!dec_sna.to_snapshot().has_any_field());
        assert_eq!(AmpStatus1::decode(&[0xff, 0x01, 0x01]), None);

        // 3. End-to-end boot EQ hydration through VipLinkState -> MzdCoreEngine.
        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let evs1 = link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &live_bose), 900);
        let out1 = eng.on_bus_events(&evs1, 900);
        assert!(
            out1.persist_hw_prefs,
            "changed EQ from 0x019C must trigger hw-prefs persist"
        );
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Treble), Some(&-1));
        assert_eq!(
            eng.audio.eq_values().get(&AudioEqParam::Centerpoint),
            Some(&1)
        );
        assert_eq!(
            eng.audio.eq_values().get(&AudioEqParam::Audiopilot),
            Some(&1)
        );
        assert!(
            !eng.audio
                .eq_values()
                .contains_key(&AudioEqParam::SpeedVolume),
            "Bose trim must NOT store non-Bose SpeedVolume"
        );
        assert!(out1.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Audio { bose_amp: true, eq, .. }
                if eq.get(&AudioEqParam::Treble) == Some(&-1)
                    && eq.get(&AudioEqParam::Audiopilot) == Some(&1)
        )));

        // Identical repeat 0x019C boot echo MUST NOT trigger redundant eMMC hw-prefs writes!
        let evs2 = link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &live_bose), 1_200);
        let out2 = eng.on_bus_events(&evs2, 1_200);
        assert!(
            !out2.persist_hw_prefs,
            "identical repeat 0x019C echo must NOT rewrite hw-prefs"
        );

        // Standard (Non-Bose) 0x019C hydrates Bass/Treble/Balance/Fade/SpeedVolume and drops Bose DSP.
        let std_frame = [
            0xff,
            0x01,
            0x00,
            0x00,
            0x00,
            2u8,
            (-2i8) as u8,
            3u8,
            (-3i8) as u8,
            5u8,
        ];
        let evs3 = link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &std_frame), 1_500);
        let out3 = eng.on_bus_events(&evs3, 1_500);
        assert!(!eng.audio.is_bose());
        assert!(out3.persist_hw_prefs);
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&2));
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Treble), Some(&-2));
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Balance), Some(&3));
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Fade), Some(&-3));
        assert_eq!(
            eng.audio.eq_values().get(&AudioEqParam::SpeedVolume),
            Some(&5)
        );
        assert!(!eng
            .audio
            .eq_values()
            .contains_key(&AudioEqParam::Centerpoint));
        assert!(!eng
            .audio
            .eq_values()
            .contains_key(&AudioEqParam::Audiopilot));

        // P1-1: Standard (Non-Bose) trim MUST emit live 0x0189 TX for SpeedVolume (ALC 0x34)!
        let (alc_ack, alc_out) = eng.handle_command(
            mzd_protocol::HalCommand::SetEq {
                param: AudioEqParam::SpeedVolume,
                value: 5,
            },
            1_600,
        );
        assert_eq!(alc_ack.status, mzd_protocol::AckStatus::Ok);
        assert_eq!(
            alc_out.bus_tx,
            vec![HwBusCommand::TauEq {
                param: AudioEqParam::SpeedVolume,
                value: 5,
            }]
        );
        assert_eq!(
            encode_hw_command(alc_out.bus_tx[0]),
            VipMessage::new(MSG_AM_AUDIO_SETTINGS, &[0xa0, 0x34, 0x05])
        );
    }

    #[test]
    fn wave24a_volmgr_0244_0245_0243_end_to_end_tau_source_of_truth() {
        use mzd_protocol::{HalCommand, HalEvent, VolumeEventOrigin};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // Wire encoder/decoder validation for 0x0243/0x0244/0x0245.
        assert_eq!(
            encode_hw_command(HwBusCommand::TauGetPromptVolumes),
            VipMessage::new(MSG_AM_GET_VOL_MGR, &[0xff])
        );
        assert_eq!(
            encode_hw_command(HwBusCommand::TauSetPromptVolumes {
                bthf_vol: 25,
                ringtone_vol: 14,
                navi_vol: 99,
            }),
            VipMessage::new(MSG_AM_SET_VOL_MGR, &[25, 14, 63])
        );
        assert_eq!(decode_vol_mgr_status(&[22, 16]), None);
        assert_eq!(decode_vol_mgr_status(&[64, 16, 17]), None);
        assert_eq!(decode_vol_mgr_status(&[22, 0xff, 17]), None);
        assert_eq!(decode_vol_mgr_status(&[22, 16, 17]), Some((22, 16, 17)));

        let mut link = VipLinkState::new();
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Before 0x0245 hydration, prompt volume changes MUST NOT emit 0x0243 (never clobber NVRAM!).
        assert!(!eng.audio.is_vol_mgr_hydrated());
        let (_, pre_cmd) = eng.handle_command(
            HalCommand::SetVolume {
                level: 21,
                stream: Some(AudioStream::Nav),
            },
            500,
        );
        assert!(
            pre_cmd
                .bus_tx
                .iter()
                .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })),
            "must NOT emit 0x0243 before 0x0245 hydration: {:?}",
            pre_cmd.bus_tx
        );

        // 2. RX `0x0245 [22, 16, 17]` hydrates Call=22, Voice/Ringtone=16, Nav=17 silently (`ui=0`),
        //    emits ZERO `0x0243`, and syncs `HwPrefs` only when changed!
        let rx_245 = link.handle_rx(VipMessage::new(MSG_AM_VOL_MGR_STATUS, &[22, 16, 17]), 800);
        assert_eq!(
            rx_245,
            vec![HwBusEvent::PromptVolumes {
                bthf_vol: 22,
                ringtone_vol: 16,
                navi_vol: 17,
            }]
        );
        let hyd = eng.on_bus_events(&rx_245, 800);
        assert!(eng.audio.is_vol_mgr_hydrated());
        assert_eq!(eng.audio.call_volume(), 22);
        assert_eq!(eng.audio.ringtone_volume(), 16);
        assert_eq!(eng.audio.nav_volume(), 17);
        assert!(hyd.bus_tx.is_empty(), "RX 0x0245 must NOT echo 0x0243");
        assert!(hyd.persist_hw_prefs);
        assert!(hyd.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Audio {
                nav_volume: 17,
                call_volume: 22,
                ..
            }
        )));
        assert!(hyd.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VolumeUi(u)
                if !u.user_initiated && u.event_origin == VolumeEventOrigin::HardwareSync
        )));

        // Identical repeat 0x0245 echo produces ZERO hw-prefs write and ZERO 0x0243 TX!
        let hyd_dup = eng.on_bus_events(&rx_245, 900);
        assert!(!hyd_dup.persist_hw_prefs);
        assert!(hyd_dup.bus_tx.is_empty());

        // P1-2: Initial cold-boot 0x019B settles at t=950ms (`in_boot_burst` for <1_450ms).
        // A booting placeholder `0x019B` (`Nav vol=0`) at t=1_050ms MUST NOT clobber hydrated
        // `nav_vol=17` and MUST NOT transmit `0x0243`!
        let boot_media = VipMessage::new(
            MSG_AMP_STATUS_2,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12],
        );
        let boot_step = eng.on_bus_events(&link.handle_rx(boot_media, 950), 950);
        assert!(boot_step.bus_tx.is_empty());

        let boot_nav_zero = VipMessage::new(
            MSG_AMP_STATUS_2,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0],
        );
        let boot_nav_step = eng.on_bus_events(&link.handle_rx(boot_nav_zero, 1_050), 1_050);
        assert!(
            boot_nav_step.bus_tx.is_empty(),
            "boot-burst 0x019B must NEVER emit 0x0243: {:?}",
            boot_nav_step.bus_tx
        );
        assert_eq!(
            eng.audio.nav_volume(),
            17,
            "boot-burst 0x019B vol=0 placeholder must NOT clobber hydrated 0x0245 nav_vol"
        );

        // 3. Post-settle (`t=2_000ms`) hardware knob via `0x019B` changing Nav `17 -> 19` persists exact `0x0243 [22, 16, 19]`!
        let nav_19 = VipMessage::new(
            MSG_AMP_STATUS_2,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 19],
        );
        let nav_step = eng.on_bus_events(&link.handle_rx(nav_19, 2_000), 2_000);
        assert_eq!(
            nav_step.bus_tx,
            vec![HwBusCommand::TauSetPromptVolumes {
                bthf_vol: 22,
                ringtone_vol: 16,
                navi_vol: 19,
            }]
        );

        // 4. Hardware knob via `0x019B` changing Siri/Voice `16 -> 14` persists `0x0243 [22, 14, 19]`!
        let voice_14 = VipMessage::new(
            MSG_AMP_STATUS_2,
            &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 14],
        );
        let voice_step = eng.on_bus_events(&link.handle_rx(voice_14, 3_000), 3_000);
        assert_eq!(
            voice_step.bus_tx,
            vec![HwBusCommand::TauSetPromptVolumes {
                bthf_vol: 22,
                ringtone_vol: 14,
                navi_vol: 19,
            }]
        );

        // 5. Guest IPC `CmdSetVolume` for Call `22 -> 25` persists `0x0243 [25, 14, 19]`!
        let (_, call_step) = eng.handle_command(
            HalCommand::SetVolume {
                level: 25,
                stream: Some(AudioStream::Call),
            },
            4_000,
        );
        assert!(call_step
            .bus_tx
            .contains(&HwBusCommand::TauSetPromptVolumes {
                bthf_vol: 25,
                ringtone_vol: 14,
                navi_vol: 19,
            }));

        // 6. Media volume change NEVER emits `0x0243`!
        let (_, media_step) = eng.handle_command(
            HalCommand::SetVolume {
                level: 12,
                stream: Some(AudioStream::Media),
            },
            5_000,
        );
        assert!(media_step
            .bus_tx
            .iter()
            .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })));

        // 7. Hardware `0x0245` values below `PROMPT_MIN_VOLUME` (`[2, 3, 1]`) are preserved verbatim!
        let low_245 = link.handle_rx(VipMessage::new(MSG_AM_VOL_MGR_STATUS, &[2, 3, 1]), 6_000);
        let low_out = eng.on_bus_events(&low_245, 6_000);
        assert_eq!(eng.audio.call_volume(), 2);
        assert_eq!(eng.audio.ringtone_volume(), 3);
        assert_eq!(eng.audio.nav_volume(), 1);
        assert!(low_out.bus_tx.is_empty());
    }

    #[test]
    fn wave24a_gcc_c000_global_real_time_ds_deciseconds_and_sna_filter() {
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // Live Mazda3 trace: `3,227,565,115 -> 3,227,565,125` (+10 ticks per 1.0 s = deciseconds!).
        let ds1: u32 = 3_227_565_115;
        let ds2: u32 = 3_227_565_125;
        let mut p1 = [0x00, 0xc0, 0, 0, 0, 0, 0x07, 0x3a];
        p1[2..6].copy_from_slice(&ds1.to_le_bytes());
        let mut p2 = [0x00, 0xc0, 0, 0, 0, 0, 0x07, 0x3a];
        p2[2..6].copy_from_slice(&ds2.to_le_bytes());

        assert_eq!(
            GccTelemetryFrame::decode(&p1),
            Some(GccTelemetryFrame::RuntimeVoltage {
                global_real_time_ds: Some(ds1),
                power_mode_raw: 0x07,
                supply_voltage_mv: Some(14_500),
            })
        );

        let mut link = VipLinkState::new();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        assert_eq!(eng.last_global_real_time_ds(), None);

        let evs1 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &p1), 96_417);
        assert!(evs1.contains(&HwBusEvent::GlobalRealTimeDs(ds1)));
        let _ = eng.on_bus_events(&evs1, 96_417);
        assert_eq!(eng.last_global_real_time_ds(), Some((ds1, 96_417)));

        let evs2 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &p2), 97_422);
        assert!(evs2.contains(&HwBusEvent::GlobalRealTimeDs(ds2)));
        let _ = eng.on_bus_events(&evs2, 97_422);
        assert_eq!(eng.last_global_real_time_ds(), Some((ds2, 97_422)));

        // SNA `0xFFFF_FFFF` (`libjcimod_vwm @ 0x1b554`) decodes to `None` and NEVER overwrites!
        let sna_p = [0x00, 0xc0, 0xff, 0xff, 0xff, 0xff, 0x07, 0x3a];
        assert_eq!(
            GccTelemetryFrame::decode(&sna_p),
            Some(GccTelemetryFrame::RuntimeVoltage {
                global_real_time_ds: None,
                power_mode_raw: 0x07,
                supply_voltage_mv: Some(14_500),
            })
        );
        let evs_sna = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &sna_p), 98_425);
        assert!(evs_sna
            .iter()
            .all(|e| !matches!(e, HwBusEvent::GlobalRealTimeDs(_))));
        let _ = eng.on_bus_events(&evs_sna, 98_425);
        assert_eq!(eng.last_global_real_time_ds(), Some((ds2, 97_422)));
    }

    #[test]
    fn wave25b_tau_status_0195_sound_select_019d_and_query_01d5_wire_codec() {
        use mzdd_core::bus::{
            SoundSelectStatusSnapshot, TauStatusSnapshot, TAU_CONNECT_CONNECTED,
            TAU_CONNECT_DISCONNECTED, TAU_CONNECT_STANDBY,
        };

        // 1. Outbound `TauQueryStatus` encodes exact `0x01D5 [0x95, 0x01]` (`vip.bin @ 0x0f3d70`).
        let q = encode_hw_command(HwBusCommand::TauQueryStatus);
        assert_eq!(q.msg_id, MSG_GENERIC_VIP_POLL_REQ);
        assert_eq!(q.payload_slice(), &[0x95, 0x01]);
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::TauQueryStatus),
            "01d5:9501"
        );

        // 2. Real-car `0x0195` (`7f 00 01 01 01 00 00 00`, 49/49 frames across 25 drives):
        let live_connected = [0x7f, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00];
        let snap = decode_tau_status(&live_connected).expect("live 0x0195");
        assert_eq!(
            snap,
            TauStatusSnapshot {
                tau_type: Some(0x00),
                dest_code: Some(0x01),
                xm_config: Some(0x01),
                connect_standby: Some(TAU_CONNECT_CONNECTED),
                rses_connect: Some(0x00),
                aux_connect: Some(0x00),
                dab_config: Some(0x00),
                raw_len: 8,
                raw_payload: live_connected,
            }
        );
        assert!(snap.is_connected());
        assert!(!snap.is_not_ready());

        // `0x0195` Disconnected (`0x02`, emitted by `0x01D5 [0x95, 0x01]` when TAU timed out) & Standby (`0x00`):
        let disc = decode_tau_status(&[0x7f, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(disc.connect_standby, Some(TAU_CONNECT_DISCONNECTED));
        assert!(disc.is_not_ready());
        let stby = decode_tau_status(&[0x08, TAU_CONNECT_STANDBY]).unwrap();
        assert_eq!(stby.connect_standby, Some(TAU_CONNECT_STANDBY));
        assert_eq!(stby.tau_type, None);
        assert!(stby.is_not_ready());

        // Malformed `0x0195` rejected fail-closed:
        assert_eq!(decode_tau_status(&[]), None);
        assert_eq!(decode_tau_status(&[0x00, 0x01]), None);
        assert_eq!(decode_tau_status(&[0x81, 0x01, 0x01]), None);
        assert_eq!(decode_tau_status(&[0x7f, 0x00, 0x01, 0x01]), None);

        // 3. Real-car `0x019D` (`01 10 00 00` CMUMEDIA, 51/51 frames across 26 drives):
        let cmumedia = decode_sound_select_status(&[0x01, 0x10, 0x00, 0x00]).unwrap();
        assert_eq!(
            cmumedia,
            SoundSelectStatusSnapshot {
                active_src: 0x10,
                interrupt_idx: 0x00,
                ducking_state: 0x00,
                raw_len: 4,
                raw_payload: [0x01, 0x10, 0x00, 0x00],
            }
        );
        let navi_duck = decode_sound_select_status(&[0x01, 0x10, 0x01, 0x03]).unwrap();
        assert_eq!(navi_duck.active_src, 0x10);
        assert_eq!(navi_duck.interrupt_idx, 0x01);
        assert_eq!(navi_duck.ducking_state, 0x03);
        assert_eq!(decode_sound_select_status(&[0x01, 0x10, 0x00]), None);
        assert_eq!(decode_sound_select_status(&[0x00, 0x10, 0x00, 0x00]), None);
        assert_eq!(decode_sound_select_status(&[0x81, 0x10, 0x00, 0x00]), None);

        // 4. VipLinkState roundtrip dispatches both `HwBusEvent::TauStatus` & `HwBusEvent::SoundSelectStatus`.
        let roundtrip =
            |id, data: &[u8]| match VipFrame::decode(&VipMessage::new(id, data).encode()) {
                VipFrame::Data(m) => m,
                other => panic!("unexpected frame: {other:?}"),
            };
        let mut link = VipLinkState::new();
        assert_eq!(
            link.handle_rx(roundtrip(MSG_TAU_STATUS, &live_connected), 100),
            vec![HwBusEvent::TauStatus(snap)]
        );
        assert_eq!(
            link.handle_rx(
                roundtrip(MSG_SOUND_SELECT_STATUS, &[0x01, 0x10, 0x00, 0x00]),
                120
            ),
            vec![HwBusEvent::SoundSelectStatus(cmumedia)]
        );
    }

    #[test]
    fn wave27_hud_0124_0134_rx_and_0132_0145_0156_tx_wire_codecs() {
        // 1. Real-car golden 0x0124 (16 B, HUD-equipped US Mazda3, Miles, Lane Table B)
        let golden_0124: [u8; 16] = [
            0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00,
            0x01, 0x00,
        ];
        let cfg = HecDispConfigFrame::decode(&golden_0124).expect("golden 0x0124");
        assert_eq!(cfg.dist_unit_cfg, Some(2));
        assert_eq!(cfg.hud_equipped, Some(true));
        assert_eq!(cfg.hud_version_status, Some(1));

        // Non-HUD 0x0124 (payload[9] = 0, Metric km payload[3] = 1, Lane Table A payload[14] = 0)
        let mut non_hud_0124 = golden_0124;
        non_hud_0124[3] = 0x01;
        non_hud_0124[9] = 0x00;
        non_hud_0124[14] = 0x00;
        let non_hud = HecDispConfigFrame::decode(&non_hud_0124).expect("non-HUD 0x0124");
        assert_eq!(non_hud.dist_unit_cfg, Some(1));
        assert_eq!(non_hud.hud_equipped, Some(false));
        assert_eq!(non_hud.hud_version_status, Some(0));

        // Sparse 0x0124 carrying ONLY b7 (HUD_Equip_B_Status = 1) -> mask [0x80, 0x01]
        let sparse_0124 = HecDispConfigFrame::decode(&[0x80, 0x01, 0x01]).expect("sparse 0x0124");
        assert_eq!(sparse_0124.hud_equipped, Some(true));
        assert_eq!(sparse_0124.dist_unit_cfg, None);
        assert_eq!(sparse_0124.hud_version_status, None);

        // Truncated / SNA 0x0124 fail closed cleanly
        assert_eq!(HecDispConfigFrame::decode(&[0xff, 0x3f, 0x04, 0x02]), None);
        assert_eq!(HecDispConfigFrame::decode(&[0x80, 0x01, 0xff]), None);

        // 2. Real-car golden 0x0134 (14 B, 2B cont mask ff 1f: b8=HUD_ACTIVE_B=1, b9=HUD_TYPE=0)
        let golden_0134: [u8; 14] = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        ];
        let st = HecDispStatusFrame::decode(&golden_0134).expect("golden 0x0134");
        assert_eq!(st.hud_active, Some(true));
        assert_eq!(st.hud_type, Some(0));

        // Sparse 0x0134 carrying b8 (0x02) + b9 (0x04) -> mask [0x80, 0x06]
        let sparse_0134 =
            HecDispStatusFrame::decode(&[0x80, 0x06, 0x01, 0x02]).expect("sparse 0x0134");
        assert_eq!(sparse_0134.hud_active, Some(true));
        assert_eq!(sparse_0134.hud_type, Some(2));
        // Truncated / non-HUD-bit-only 0x0134 returns None
        assert_eq!(HecDispStatusFrame::decode(&[0x01, 0x00]), None);
        assert_eq!(HecDispStatusFrame::decode(&[0xff, 0x1f, 0x00, 0x00]), None);

        // 3. VipLinkState roundtrip dispatches HwBusEvent::HudEquipment + EcoUpdate for 0x0124 & 0x0134
        let roundtrip =
            |id, data: &[u8]| match VipFrame::decode(&VipMessage::new(id, data).encode()) {
                VipFrame::Data(m) => m,
                other => panic!("unexpected frame: {other:?}"),
            };
        let mut link = VipLinkState::new();
        let rx_124 = link.handle_rx(roundtrip(MSG_HEC_DISP_CONFIG, &golden_0124), 500);
        assert_eq!(
            rx_124[0],
            HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: None,
                hud_type: None,
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            }
        );
        assert!(matches!(
            rx_124[1],
            HwBusEvent::EcoUpdate(d)
                if d.dist_unit_cfg == Some(2)
                    && d.avg_fuel_rst_hec == Some(false)
                    && d.cluster_avg_fuel_raw == Some(0x0319)
        ));
        let rx_134 = link.handle_rx(roundtrip(MSG_HEC_DISP_STATUS, &golden_0134), 510);
        assert_eq!(
            rx_134[0],
            HwBusEvent::HudEquipment {
                equipped: None,
                active: Some(true),
                hud_type: Some(0),
                version_status: None,
                dist_unit_cfg: None,
            }
        );
        assert!(matches!(
            rx_134[1],
            HwBusEvent::EcoUpdate(d) if d.fuel_unit_cfg == Some(0)
        ));

        // 4. Outbound VIP TX encodings for 0x0132, 0x0145 (DE5E & DE5F), and 0x0156 (FE62)
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::HudNaviSignal { state: 0x01 }),
            "0132:dd5801"
        );
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::HudNavPrimary {
                dir_icon: 3,
                dist_x10: 0x0138, // 31.2
                dist_unit: 2,
                speed_limit: 55,
                speed_unit: 1,
                sync_bit: 1,
            }),
            "0145:de5e0338010237000101"
        );
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::HudNavStreetPage {
                page_info: 0x39,
                sync_bit: 1,
                chars: [
                    b'M' as u16,
                    b'a' as u16,
                    b'i' as u16,
                    b'n' as u16,
                    b' ' as u16
                ],
            }),
            "0145:de5f39014d00610069006e002000"
        );
        assert_eq!(
            format_hw_command_wire_hex(HwBusCommand::HudClearLanes),
            "0156:fe620000000000000000"
        );
    }

    #[test]
    fn wave28_real_car_corpus_eco_and_maint_rx_decoders() {
        use mzd_protocol::{
            HalCommand, HalEvent, EEM_VALID_CLUSTER_AVG, EEM_VALID_CYL_DEACT,
            EEM_VALID_EQUIP_FLAGS, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_FLOW,
            EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN, EEM_VALID_ISTOP_READINESS,
            EEM_VALID_ISTOP_STATE, EEM_VALID_OIL_DETERIOR, EEM_VALID_PULSES, EEM_VALID_UNITS,
            ISTOP_FLAG_DENY_AC, ISTOP_FLAG_DENY_BATT, ISTOP_FLAG_LAMP_AMBER, MAINT_VALID_FUEL_TYPE,
            MAINT_VALID_MAINT_WRENCH, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
            MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN,
            MAINT_VALID_OIL_LEVEL_MONITOR, MAINT_VALID_OIL_LEVEL_SENS_WARN,
            MAINT_VALID_OLS_VARIANT,
        };
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        let roundtrip =
            |id, data: &[u8]| match VipFrame::decode(&VipMessage::new(id, data).encode()) {
                VipFrame::Data(m) => m,
                other => panic!("unexpected frame: {other:?}"),
            };

        let mut link = VipLinkState::new();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        // Negative / mask-discrimination unit assertions first:
        // - 0x0108 mask=0x02 (9B EATC HVAC) MUST be ignored; mask=0x01 (8B SISS) decoded.
        assert_eq!(
            SissStatusFrame::decode(&[0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00]),
            None
        );
        // - 0x0112 mask=0x01 (2B VWM_STATE_OF_REGEN_PID) ignored; mask=0x03 shifts b1 by +1 B.
        assert_eq!(RegenControlFrame::decode(&[0x01, 0x02]), None);
        let rc_both = RegenControlFrame::decode(&[0x03, 0x00, 0x02, 0x55, 0x04, 0x00, 0x00])
            .expect("0x0112 mask=0x03");
        assert_eq!(rc_both.regen_ctl_stat, Some(2));
        assert_eq!(rc_both.cap_soc_pct_warn, Some(0x55)); // 85%
                                                          // - 0x011E mask=0x01 (3B EATC slope) ignored; mask=0x03 shifts b1 by +2 B.
        assert_eq!(EngineOilInfoFrame::decode(&[0x01, 0x1c, 0x01]), None);
        let oil_both = EngineOilInfoFrame::decode(&[
            0x03, 0x1c, 0x01, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x09, 0x02, 0x2a, 0x04, 0x01,
        ])
        .expect("0x011E mask=0x03");
        assert_eq!(oil_both.oil_deteriorate_lvl, 9); // 80%
        assert_eq!(oil_both.oil_level_monitor, Some(4));
        assert_eq!(oil_both.oil_level_sens_warn, Some(1));
        // - 0x0175 mask=0x01 (2B) ignored; mask=0x03 shifts b1 by +1 B.
        assert_eq!(IdmCylStateFrame::decode(&[0x01, 0x00]), None);
        let cyl_both =
            IdmCylStateFrame::decode(&[0x03, 0x00, 0x00, 0x02, 0x03]).expect("0x0175 mask=0x03");
        assert_eq!(cyl_both.siss_engine_state, Some(2));
        assert_eq!(cyl_both.cyl_state, Some(3));

        // Feed verbatim real-car corpus frames for all 16 MsgIDs end-to-end!
        // 1. 0x0107 real-car pulses + mod-255 wraparound (250 -> 5 = +10) + 0xFF SNA ignored.
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0x00, 0x0e, 0x30]),
                1_000,
            ),
            1_000,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0xfa, 0x0f, 0x30]),
                1_050,
            ),
            1_050,
        );
        // Within 200 ms continuous throttle -> suppressed until >= 1_200 ms!
        let throttled = eng.on_bus_events(
            &link.handle_rx(
                roundtrip(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0x05, 0x10, 0x30]),
                1_100,
            ),
            1_100,
        );
        assert!(
            !throttled
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::EnergyEconomy(_))),
            "continuous 0x0107 updates within 200 ms must be throttled to <= 5 Hz"
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip(MSG_POWERTRAIN_DATA, &[0x0f, 0x49, 0xff, 0xff, 0x30]),
                1_150,
            ),
            1_150,
        );
        // Tick at 1_200 ms flushes unwrapped odo (0->250=+250, 250->5=+10 => 260) & fuel (14->15->16 => 2)!
        let flushed = eng.tick(1_200);
        let eem_p = flushed
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("throttled 0x0107 pulses flush at +200 ms");
        assert_eq!(eem_p.odo_pulse_total, 260);
        assert_eq!(eem_p.fuel_pulse_total, 2);
        assert_ne!(eem_p.valid_mask & EEM_VALID_PULSES, 0);

        // 2..16. Verbatim real-car corpus frames:
        let corpus_frames: &[(u16, &[u8], u64)] = &[
            // 0x0124: cluster_avg_fuel_raw = 0x0319 (793 = 7.93 L/100km), dist_unit_cfg = 2 (mi)
            (
                MSG_HEC_DISP_CONFIG,
                &[
                    0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03,
                    0x00, 0x01, 0x00,
                ],
                1_500,
            ),
            // 0x0134: b11 fuel_unit_cfg = 0
            (
                MSG_HEC_DISP_STATUS,
                &[
                    0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
                    0x00,
                ],
                1_510,
            ),
            // 0x0147: regen_bar_lvl=6, cap_charge_bar_lvl=2, cap_to_elec_active=0
            (MSG_IELOOP_BARS, &[0x07, 0x06, 0x02, 0x00], 1_520),
            // 0x0149: svd_fuel_rate_raw=0x7ef4 (32500), svd_ieloop=0, regen_pwr=0, elec_load=0x0242 (578 W)
            (
                MSG_IELOOP_TOTALS,
                &[0x0f, 0xf4, 0x7e, 0x00, 0x00, 0x00, 0x00, 0x42, 0x02],
                1_530,
            ),
            // 0x0179: energy_flow_state=0, cap_soc_level=0; followed by keep-prior sentinel 8!
            (MSG_IELOOP_FLOW, &[0x01, 0x00, 0x00], 1_540),
            (MSG_IELOOP_FLOW, &[0x01, 0x03, 0x05], 1_550),
            (MSG_IELOOP_FLOW, &[0x01, 0x03, 0x08], 1_560), // keep-prior sentinel 8 keeps 5!
            // 0x0112: mask=0x02, regen_ctl_stat=1, cap_soc_pct_warn=0x26 (38%)
            (
                MSG_REGEN_CONTROL,
                &[0x02, 0x01, 0x26, 0x00, 0x00, 0x00],
                1_570,
            ),
            // 0x0108: mask=0x01, siss_status=0, lamp_amber=1, siss_engine_state=1
            (
                MSG_EATC_SIS_GROUP,
                &[0x01, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00],
                1_580,
            ),
            // 0x0159: ff 1f, deny_batt=1 (p[4]), deny_ac=1 (p[6]), ready=0 (p[14])
            (
                MSG_SISS_GROUP,
                &[
                    0xff, 0x1f, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00,
                ],
                1_590,
            ),
            // 0x0175: mask=0x02, siss_engine_state=3, cyl_state=0
            (MSG_IDM_CYL_STATE, &[0x02, 0x00, 0x03, 0x00], 1_600),
            // 0x0123 0xC000: GlobalRealTime deciseconds (`0xC060BC3B`) + 14.5 V
            (
                MSG_GCC_TELEMETRY,
                &[0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x07, 0x3a],
                1_610,
            ),
            // 0x0123 0xC103: engine_fuel_cap=2 (fallback)
            (
                MSG_GCC_TELEMETRY,
                &[0x03, 0xc1, 0x01, 0x02, 0x03, 0x02, 0x00, 0x01, 0x01],
                1_620,
            ),
            // 0x0123 0xBF10: verbatim real-car corpus payload (regen_type=2 i-ELOOP, amp_type=2 Bose, bisg_type=0)
            (
                MSG_GCC_TELEMETRY,
                &[
                    0x10, 0xbf, 0x02, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
                    0x00,
                ],
                1_630,
            ),
            // 0x0121: primary fuel_type=1 (overrides 0xC103 fallback 2!), ols_variant=2
            (MSG_ENGINE_CONF, &[0x03, 0x01, 0x02], 1_640),
            // 0x0139: ff 7f, b9 (p[11]) trip_reset_sync_mode = 1
            (
                MSG_HEC_CUSTOMISED_1,
                &[
                    0xff, 0x7f, 0x02, 0x03, 0x01, 0x02, 0x03, 0x03, 0x02, 0x03, 0x00, 0x01, 0x00,
                    0x00, 0x00, 0x00,
                ],
                1_650,
            ),
            // 0x011E: real-car non-flexible SNA oil_deteriorate_lvl=0x0f -> pct=0xFF, valid bit cleared
            (
                MSG_EATC_ENGINE_INFO,
                &[
                    0x02, 0x2e, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x02, 0x2a, 0x00, 0x00,
                ],
                1_660,
            ),
            // 0x0157: real-car PCM Warning Status 2 (all 0 on p[7], p[8], p[11])
            (
                MSG_PCM_WARNING_STATUS_2,
                &[
                    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                    0x00, 0x00, 0x01,
                ],
                1_670,
            ),
            // 0x0143: real-car Cluster Warnings (ff 0f, p[3] = 0x00 maint_wrench_active=0)
            (
                MSG_CLUSTER_WARNINGS,
                &[
                    0xff, 0x0f, 0x00, 0x00, 0x03, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x25, 0x00,
                ],
                1_680,
            ),
        ];

        for &(msg_id, payload, ts) in corpus_frames {
            let evs = link.handle_rx(roundtrip(msg_id, payload), ts);
            let _ = eng.on_bus_events(&evs, ts);
        }

        // Verify full Eco snapshot after all real-car corpus frames!
        let eco = eng.eco.eco_snapshot().expect("eco snapshot populated");
        let all_eem_bits = EEM_VALID_PULSES
            | EEM_VALID_CLUSTER_AVG
            | EEM_VALID_IELOOP_BARS
            | EEM_VALID_IELOOP_TOTALS
            | EEM_VALID_IELOOP_FLOW
            | EEM_VALID_IELOOP_WARN
            | EEM_VALID_ISTOP_STATE
            | EEM_VALID_ISTOP_READINESS
            | EEM_VALID_CYL_DEACT
            | EEM_VALID_UNITS
            | EEM_VALID_EQUIP_FLAGS
            | EEM_VALID_OIL_DETERIOR
            | mzd_protocol::EEM_VALID_REGEN_EQUIP
            | mzd_protocol::EEM_VALID_FUEL_EQUIP;
        assert_eq!(eco.valid_mask, all_eem_bits);
        assert_eq!(eco.cluster_avg_fuel_raw, 793);
        assert_eq!(eco.svd_fuel_rate_raw, 32_500);
        assert_eq!(eco.elec_load_iel_raw, 578);
        assert_eq!(eco.regen_bar_lvl, 6);
        assert_eq!(eco.cap_charge_bar_lvl, 2);
        assert_eq!(eco.energy_flow_state, 3);
        assert_eq!(
            eco.cap_soc_level, 5,
            "0x0179 sentinel 8 must keep prior SOC 5"
        );
        assert_eq!(eco.cap_soc_pct_warn, 38);
        assert_eq!(eco.siss_status, 0);
        assert_eq!(eco.siss_engine_state, 3);
        assert_eq!(eco.cyl_state, 0);
        assert_eq!(
            eco.istop_flags,
            ISTOP_FLAG_DENY_BATT | ISTOP_FLAG_DENY_AC | ISTOP_FLAG_LAMP_AMBER
        );
        assert_eq!(eco.dist_unit_cfg, 2);
        assert_eq!(eco.fuel_unit_cfg, 0);
        assert_eq!(eco.regen_type, 2);
        assert_eq!(eco.ieloop_equipped(), Some(true));
        assert_eq!(eco.istop_equipped(), Some(false));
        assert_eq!(eco.bisg_type, 0);
        assert_eq!(
            eco.fuel_type, 1,
            "0x0121 primary fuel_type overrides 0xC103 fallback"
        );
        assert_eq!(eco.oil_deteriorate_lvl, 0x0f);
        assert_eq!(eco.trip_reset_sync_mode, 1);
        assert_eq!(eng.last_global_real_time_ds(), Some((0xc060_bc3b, 1_610)));

        // Verify Maintenance snapshot with non-flexible SNA 0x0F first (OIL_DTR_PCT cleared, pct=0xFF).
        let maint_sna = eng.eco.maint_snapshot().expect("maint snapshot");
        assert_eq!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_PCT, 0);
        assert_eq!(maint_sna.oil_deterioration_pct, 0xff);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_WARN, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_ACTIVE, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_DTR_RESET_ECHO, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_LEVEL_MONITOR, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OIL_LEVEL_SENS_WARN, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_MAINT_WRENCH, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_FUEL_TYPE, 0);
        assert_ne!(maint_sna.valid_mask & MAINT_VALID_OLS_VARIANT, 0);
        assert_eq!(maint_sna.fuel_type, 1);
        assert_eq!(maint_sna.ols_variant, 2);

        // Now feed valid Flexible Oil Life 0x011E (raw=8 -> 70%, raw=11 -> 100%, raw=1 -> 0%).
        for (raw, expected_pct) in [(1u8, 0u8), (8, 70), (11, 100)] {
            let evs = link.handle_rx(
                roundtrip(
                    MSG_EATC_ENGINE_INFO,
                    &[
                        0x02, 0x2e, 0x00, 0x00, 0x00, 0x00, raw, 0x02, 0x2a, 0x05, 0x00,
                    ],
                ),
                2_000 + u64::from(raw) * 10,
            );
            let _ = eng.on_bus_events(&evs, 2_000 + u64::from(raw) * 10);
            let m = eng.eco.maint_snapshot().unwrap();
            assert_ne!(m.valid_mask & MAINT_VALID_OIL_DTR_PCT, 0);
            assert_eq!(m.oil_deterioration_pct, expected_pct);
        }

        // Verify FlightRecorder captured concise `[eco]` and `[maint]` entries!
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 3_000);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(log.contains("[eco] "), "flight log missing [eco]:\n{log}");
        assert!(
            log.contains("[maint] "),
            "flight log missing [maint]:\n{log}"
        );
    }

    #[test]
    fn wave28_maintenance_action_tx_wire_codecs_and_oil_reset_safety_03() {
        use mzd_protocol::{
            MaintenanceAction, MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_AVG_FUEL,
            MAINT_ACTION_RESET_OIL_CHANGE, MAINT_ACTION_RESET_OIL_DETERIORATION,
            MAINT_ACTION_RESET_SCHEDULED_MAINT, MAINT_ACTION_RESET_TIRE_ROTATION,
            MAINT_ACTION_SET_OIL_MONITOR_MODE, MAINT_ACTION_SET_SCHEDULED_DIST,
            MAINT_ACTION_SET_SCHEDULED_PERIOD,
        };

        // CRITICAL SAFETY INVARIANT: `ResetOilDeterioration` MUST ALWAYS encode `0x0131 [DD 4A 03]`
        // regardless of caller `value_u8` — NEVER `0x01` (which disables Flexible Oil Monitor!).
        for caller_val in [0u8, 1, 2, 3, 0xff] {
            let wire =
                format_hw_command_wire_hex(HwBusCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                    value_u8: caller_val,
                    distance_u32: 0,
                }));
            assert_eq!(
                wire, "0131:dd4a03",
                "ResetOilDeterioration must ALWAYS encode 0131:dd4a03 (never 0x01!) for caller_val={caller_val}"
            );
            assert_ne!(wire, "0131:dd4a01");
        }

        // Exhaustive verification of all 9 MaintenanceAction encodings (0..=8):
        let cases: &[(MaintenanceAction, &str)] = &[
            (
                MaintenanceAction {
                    action: MAINT_ACTION_POLL_ENGINE_CONF,
                    value_u8: 0,
                    distance_u32: 0,
                },
                "01d5:2101",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                    value_u8: 0,
                    distance_u32: 0,
                },
                "0131:dd4a03",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_SET_SCHEDULED_DIST,
                    value_u8: 0,
                    distance_u32: 0x0001_ffff,
                },
                "0145:d930ffff0100",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
                    value_u8: 67,
                    distance_u32: 0,
                },
                "0145:d93143",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
                    value_u8: 1,
                    distance_u32: 0,
                },
                "0131:dd5201",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_RESET_TIRE_ROTATION,
                    value_u8: 1,
                    distance_u32: 0,
                },
                "0131:dd5301",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_CHANGE,
                    value_u8: 1,
                    distance_u32: 0,
                },
                "0131:dd5401",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_RESET_AVG_FUEL,
                    value_u8: 1,
                    distance_u32: 0,
                },
                "0131:dd4f01",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                    value_u8: 1,
                    distance_u32: 0,
                },
                "0131:dd4a01",
            ),
            (
                MaintenanceAction {
                    action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                    value_u8: 2,
                    distance_u32: 0,
                },
                "0131:dd4a02",
            ),
        ];
        for &(act, expected_wire) in cases {
            assert_eq!(
                format_hw_command_wire_hex(HwBusCommand::MaintenanceAction(act)),
                expected_wire,
                "wire mismatch for {act:?}"
            );
        }
    }

    #[test]
    fn wave29_real_car_corpus_vehicle_settings_rx_interlocks_and_tx_wire_parity() {
        use mzd_protocol::{
            AckStatus, HalCommand, HalEvent, IgnitionState, VehicleGear, VehicleSettingKey,
            VehicleSettingValue::{Bool, Int},
        };
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use mzdd_core::settings::DoorLockVariant;
        use mzdd_core::tuner::OemBusTxPolicy;
        use std::sync::Arc;

        // 1. Bench CMU (no ECU frames received yet): verified_bcm_mask == 0, writes -> Unsupported!
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert_eq!(eng.build_hello().verified_bcm_mask, 0);
        assert!(eng.build_hello().vehicle_settings.is_empty());
        let (ack_bench, out_bench) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: String::new(),
                value: Bool(false),
            },
            100,
        );
        assert_eq!(ack_bench.status, AckStatus::Unsupported);
        assert!(out_bench.bus_tx.is_empty());

        // 2. Replay ALL 7 verbatim real-car corpus frames from Alexander's 2016 Mazda3 Grand Touring!
        let mut link = VipLinkState::new();
        let corpus: [(u16, &[u8]); 7] = [
            // 0x013A RBCM (len=15, payload[1..=14]!)
            (
                MSG_RBCM_CUSTOMISED,
                &[
                    0x01, 0x03, 0x01, 0x01, 0x05, 0x02, 0x02, 0x02, 0x00, 0x00, 0x08, 0x00, 0x00,
                    0x00, 0x00,
                ],
            ),
            // 0x013B SSU (len=5)
            (MSG_SSU_CUSTOMISED, &[0x0f, 0x02, 0x02, 0x01, 0x03]),
            // 0x0139 HEC1 (len=16)
            (
                MSG_HEC_CUSTOMISED_1,
                &[
                    0xff, 0x7f, 0x02, 0x03, 0x01, 0x02, 0x03, 0x03, 0x02, 0x03, 0x00, 0x01, 0x00,
                    0x00, 0x00, 0x00,
                ],
            ),
            // 0x016E HEC2 (len=7, BSM_ONOFF p[6]=0x00 -> unsupported on 2016 car)
            (
                MSG_HEC_CUSTOMISED_2,
                &[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
            ),
            // 0x013F FSC2 (len=3, HBC p[1]=0x02 -> true)
            (MSG_FSC2_CUSTOMISED, &[0x03, 0x02, 0x01]),
            // 0x0124 HEC DispConfig (len=16, dist=mi/actl=0, temp=F/actl=0, hud_h=14->0, hud_equip=1, rot=0)
            (
                MSG_HEC_DISP_CONFIG,
                &[
                    0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03,
                    0x00, 0x01, 0x00,
                ],
            ),
            // 0x0134 HEC DispStatus (len=14, hud_active=1, hud_type=0 Mono ADD)
            (
                MSG_HEC_DISP_STATUS,
                &[
                    0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
                    0x00,
                ],
            ),
        ];

        let mut saw_broadcast_hello = false;
        let mut observed = std::collections::BTreeMap::new();
        for (idx, (id, raw)) in corpus.iter().enumerate() {
            let msg = match VipFrame::decode(&VipMessage::new(*id, raw).encode()) {
                VipFrame::Data(m) => m,
                other => panic!("unexpected frame: {other:?}"),
            };
            let evs = link.handle_rx(msg, 500 + idx as u64 * 10);
            let step = eng.on_bus_events(&evs, 500 + idx as u64 * 10);
            saw_broadcast_hello |= step.broadcast_hello;
            for ev in step.hal_events {
                if let HalEvent::VehicleSetting { key_id, value, .. } = ev {
                    observed.insert(key_id, value);
                }
            }
        }
        assert!(
            saw_broadcast_hello,
            "runtime ECU discovery must trigger broadcast_hello"
        );

        // Exact 25 settings discovered on Alexander's car; 6 unequipped keys strictly absent!
        let expected_present = [
            VehicleSettingKey::WalkAwayLock,
            VehicleSettingKey::ThreeBlinkTurnSignal,
            VehicleSettingKey::AutoHeadlightSensitivity,
            VehicleSettingKey::HudHeight,
            VehicleSettingKey::InteriorLightTimeoutSec,
            VehicleSettingKey::AutoRelockTimeSec,
            VehicleSettingKey::RainSensingWipers,
            VehicleSettingKey::DoorLockMode,
            VehicleSettingKey::HudBrightness,
            VehicleSettingKey::InteriorLightDoorOpenMin,
            VehicleSettingKey::HeadlightOffTimerSec,
            VehicleSettingKey::KeylessUnlockMode,
            VehicleSettingKey::KeylessBeepVolume,
            VehicleSettingKey::TurnSignalVolume,
            VehicleSettingKey::HeadlightOnWarningVol,
            VehicleSettingKey::BsmVolume,
            VehicleSettingKey::FuelTripASync,
            VehicleSettingKey::HighBeamControl,
            VehicleSettingKey::LdwsAlertSound,
            VehicleSettingKey::LdwsVolume,
            VehicleSettingKey::HudActive,
            VehicleSettingKey::HudAutoBrightness,
            VehicleSettingKey::HudCalibration,
            VehicleSettingKey::DistanceUnitMiles,
            VehicleSettingKey::TempUnitFahrenheit,
        ];
        let mut expected_mask = 0u32;
        for k in expected_present {
            expected_mask |= k.mask_bit();
        }
        let hello = eng.build_hello();
        assert_eq!(hello.verified_bcm_mask, expected_mask);
        assert_eq!(hello.vehicle_settings.len(), 25);
        assert_eq!(
            eng.oem.settings.door_lock_variant(),
            Some(DoorLockVariant::At5)
        );
        for absent in [
            VehicleSettingKey::BsmEnabled,
            VehicleSettingKey::HudTilt,
            VehicleSettingKey::DrlEnabled,
            VehicleSettingKey::ComingHomeLightSec,
            VehicleSettingKey::LeavingHomeLight,
            VehicleSettingKey::AfsEnabled,
        ] {
            assert_eq!(
                hello.verified_bcm_mask & absent.mask_bit(),
                0,
                "{absent:?} must stay hidden on 2016 Mazda3"
            );
        }

        // Verify ALL 22 RX-observed real-car values!
        let expected_values: [(VehicleSettingKey, mzd_protocol::VehicleSettingValue); 22] = [
            (VehicleSettingKey::DoorLockMode, Int(2)),
            (VehicleSettingKey::InteriorLightTimeoutSec, Int(15)),
            (VehicleSettingKey::InteriorLightDoorOpenMin, Int(30)),
            (VehicleSettingKey::HeadlightOffTimerSec, Int(120)),
            (VehicleSettingKey::ThreeBlinkTurnSignal, Bool(true)),
            (VehicleSettingKey::RainSensingWipers, Bool(true)),
            (VehicleSettingKey::AutoHeadlightSensitivity, Int(2)),
            (VehicleSettingKey::WalkAwayLock, Bool(true)),
            (VehicleSettingKey::AutoRelockTimeSec, Int(60)),
            (VehicleSettingKey::KeylessUnlockMode, Int(0)),
            (VehicleSettingKey::KeylessBeepVolume, Int(2)),
            (VehicleSettingKey::HeadlightOnWarningVol, Int(2)),
            (VehicleSettingKey::LdwsAlertSound, Int(0)),
            (VehicleSettingKey::TurnSignalVolume, Int(1)),
            (VehicleSettingKey::LdwsVolume, Int(1)),
            (VehicleSettingKey::BsmVolume, Int(2)),
            (VehicleSettingKey::FuelTripASync, Bool(false)),
            (VehicleSettingKey::HighBeamControl, Bool(true)),
            (VehicleSettingKey::DistanceUnitMiles, Bool(true)),
            (VehicleSettingKey::TempUnitFahrenheit, Bool(true)),
            (VehicleSettingKey::HudHeight, Int(0)),
            (VehicleSettingKey::HudActive, Bool(true)),
        ];
        for (k, v) in expected_values {
            assert_eq!(observed.get(&k), Some(&v), "real-car RX mismatch for {k:?}");
        }

        // 3. Dedicated 1-byte raw HUD readbacks (0x0115, 0x0161, 0x0177, 0x0178)
        let hud_raws: [(
            u16,
            u8,
            VehicleSettingKey,
            mzd_protocol::VehicleSettingValue,
        ); 4] = [
            (
                MSG_HUD_TILT_STATUS,
                11,
                VehicleSettingKey::HudHeight,
                Int(3),
            ),
            (
                MSG_HUD_BRIGHTNESS_STATUS,
                30,
                VehicleSettingKey::HudBrightness,
                Int(10),
            ),
            (
                MSG_HUD_CALIBRATION_STATUS,
                4,
                VehicleSettingKey::HudCalibration,
                Int(2),
            ),
            (
                MSG_HUD_AUTO_BRIGHT_STATUS,
                1,
                VehicleSettingKey::HudAutoBrightness,
                Bool(false),
            ),
        ];
        for (id, byte, key, expected_val) in hud_raws {
            let evs = link.handle_rx(VipMessage::new(id, &[byte]), 700);
            let _ = eng.on_bus_events(&evs, 700);
            assert_eq!(eng.oem.settings.cached_value(key), Some(expected_val));
        }

        // 4. Verify 0x016E equipped BSM (both mask=0x02 7B and combined mask=0x03 17B)!
        assert_eq!(
            HecCustomised2Frame::decode(&[0x02, 0, 0, 0, 0, 0, 0x02]).map(|f| f.bsm_enabled),
            Some(2)
        );
        let mut combined_16e = [0u8; 17];
        combined_16e[0] = 0x03;
        combined_16e[16] = 0x01;
        assert_eq!(
            HecCustomised2Frame::decode(&combined_16e).map(|f| f.bsm_enabled),
            Some(1)
        );

        // 5. Verify exact TX wire hex across all 6 ECU groups + CmdSetHudBrightness!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 800);
        let tx_cases: [(VehicleSettingKey, mzd_protocol::VehicleSettingValue, &str); 10] = [
            (
                VehicleSettingKey::InteriorLightTimeoutSec,
                Int(7),
                "0129:dd1101dd1302",
            ),
            (
                VehicleSettingKey::InteriorLightDoorOpenMin,
                Int(10),
                "0129:dd1101dd1403",
            ),
            (
                VehicleSettingKey::WalkAwayLock,
                Bool(false),
                "0135:dd8301dd8401",
            ),
            (
                VehicleSettingKey::TurnSignalVolume,
                Int(0),
                "012f:dd7601dd7a01",
            ),
            (
                VehicleSettingKey::HighBeamControl,
                Bool(false),
                "0127:dd0a01dd0b01",
            ),
            (VehicleSettingKey::HudHeight, Int(-4), "0133:dd5c12"),
            (
                VehicleSettingKey::HudAutoBrightness,
                Bool(false),
                "0133:dd5f01",
            ),
            (VehicleSettingKey::HudBrightness, Int(10), "0133:dd601e"),
            (
                VehicleSettingKey::DistanceUnitMiles,
                Bool(false),
                "0131:dd4c01",
            ),
            (
                VehicleSettingKey::TempUnitFahrenheit,
                Bool(false),
                "0131:dd4e01",
            ),
        ];
        for (idx, (key_id, val, want_hex)) in tx_cases.iter().enumerate() {
            let (ack, out) = eng.handle_command(
                HalCommand::SetVehicleSetting {
                    key_id: *key_id,
                    key: String::new(),
                    value: *val,
                },
                900 + idx as u64 * 10,
            );
            assert_eq!(
                ack.status,
                AckStatus::Ok,
                "write failed for {key_id:?}: {:?}",
                ack.detail
            );
            assert_eq!(out.bus_tx.len(), 1);
            assert_eq!(format_hw_command_wire_hex(out.bus_tx[0]), *want_hex);
        }
        // CmdSetHudBrightness 75% -> wire = (75*40+50)/100 = 30 (0x1e) -> step +10
        let (ack_hb, out_hb) =
            eng.handle_command(HalCommand::SetHudBrightness { percent: 75 }, 1_050);
        assert_eq!(ack_hb.status, AckStatus::Ok);
        assert_eq!(format_hw_command_wire_hex(out_hb.bus_tx[0]), "0133:dd601e");
        assert!(out_hb.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                value: Int(10),
                ..
            }
        )));

        // 6. Safety interlocks: Reverse, Ignition Off, Moving/Drive (blocks chassis, allows HUD & Units),
        //    InvalidValue (AT5 max=4 rejects 5, bad discrete LUT), Unsupported (HudTilt), DisabledByPolicy!
        // (a) AT5 rejects DoorLockMode = 5 -> InvalidValue
        let (ack_at5, out_at5) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::DoorLockMode,
                key: String::new(),
                value: Int(5),
            },
            1_100,
        );
        assert_eq!(ack_at5.status, AckStatus::InvalidValue);
        assert!(out_at5.bus_tx.is_empty());

        // (b) Unequipped HudTilt -> Unsupported
        let (ack_tilt, _) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudTilt,
                key: String::new(),
                value: Int(0),
            },
            1_110,
        );
        assert_eq!(ack_tilt.status, AckStatus::Unsupported);

        // (c) Moving (speed > 0 / Drive) blocks RBCM/SSU/HEC/FSC2 but ALLOWS HUD & Units!
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 350,
                gear: VehicleGear::Drive,
            }],
            1_120,
        );
        let (ack_mv_rbcm, out_mv_rbcm) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::ThreeBlinkTurnSignal,
                key: String::new(),
                value: Bool(false),
            },
            1_130,
        );
        assert_eq!(ack_mv_rbcm.status, AckStatus::BlockedByInterlock);
        assert!(out_mv_rbcm.bus_tx.is_empty());

        let (ack_mv_hud, out_mv_hud) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudHeight,
                key: String::new(),
                value: Int(2),
            },
            1_140,
        );
        assert_eq!(ack_mv_hud.status, AckStatus::Ok);
        assert_eq!(
            format_hw_command_wire_hex(out_mv_hud.bus_tx[0]),
            "0133:dd5c0c"
        );

        let (ack_mv_unit, _) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::DistanceUnitMiles,
                key: String::new(),
                value: Bool(true),
            },
            1_150,
        );
        assert_eq!(ack_mv_unit.status, AckStatus::Ok);

        // Back to parked, then Off / Acc (IG1 OFF) / Start (cranking) -> BlockedByInterlock & 0 bus_tx
        // for BOTH SetVehicleSetting and SetHudBrightness!
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: VehicleGear::Park,
            }],
            1_160,
        );
        for (idx, blocked_ign) in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start]
            .iter()
            .enumerate()
        {
            let ts = 1_165 + idx as u64 * 4;
            let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(*blocked_ign)], ts);
            let (ack_vs, out_vs) = eng.handle_command(
                HalCommand::SetVehicleSetting {
                    key_id: VehicleSettingKey::HudHeight,
                    key: String::new(),
                    value: Int(0),
                },
                ts + 1,
            );
            assert_eq!(
                ack_vs.status,
                AckStatus::BlockedByInterlock,
                "SetVehicleSetting must fail closed in {blocked_ign:?}"
            );
            assert!(out_vs.bus_tx.is_empty());
            let (ack_hb_blk, out_hb_blk) =
                eng.handle_command(HalCommand::SetHudBrightness { percent: 50 }, ts + 2);
            assert_eq!(
                ack_hb_blk.status,
                AckStatus::BlockedByInterlock,
                "SetHudBrightness must fail closed in {blocked_ign:?}"
            );
            assert!(out_hb_blk.bus_tx.is_empty());
        }

        // Pre-discovery 0x0134 (hud_active=false) arriving BEFORE 0x0124 (hud_equipped=true)
        // must hydrate & emit HudActive=false when 0x0124 confirms HUD equipment!
        let mut pre_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let pre_134_off: [u8; 14] = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        let pre_134_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_STATUS, &pre_134_off), 1_400);
        let pre_step = pre_eng.on_bus_events(&pre_134_evs, 1_400);
        assert!(!pre_step.broadcast_hello);
        assert!(
            pre_step
                .hal_events
                .iter()
                .all(|e| !matches!(e, HalEvent::VehicleSetting { .. })),
            "pre-discovery 0x0134 must emit zero VehicleSetting events before 0x0124"
        );
        assert_eq!(pre_eng.build_hello().verified_bcm_mask, 0);
        let golden_124: [u8; 16] = [
            0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00,
            0x01, 0x00,
        ];
        let post_124_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &golden_124), 1_450);
        let post_step = pre_eng.on_bus_events(&post_124_evs, 1_450);
        assert!(post_step.broadcast_hello);
        assert!(
            post_step.hal_events.iter().any(|e| matches!(
                e,
                HalEvent::VehicleSetting {
                    key_id: VehicleSettingKey::HudActive,
                    value: Bool(false),
                    ..
                }
            )),
            "0x0134 hud_active=false arriving before 0x0124 must hydrate & emit once 0x0124 proves HUD"
        );
        // Same pre-discovery 0x0134 followed by non-HUD 0x0124 (p[9]=0) must emit ZERO HUD settings!
        let mut no_hud_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = no_hud_eng.on_bus_events(&pre_134_evs, 1_460);
        let mut no_hud_124 = golden_124;
        no_hud_124[9] = 0x00;
        let no_hud_evs = link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &no_hud_124), 1_470);
        let no_hud_step = no_hud_eng.on_bus_events(&no_hud_evs, 1_470);
        assert!(no_hud_step.hal_events.iter().all(|e| !matches!(
            e,
            HalEvent::VehicleSetting { key_id, .. } if key_id.is_hud()
        )));
        assert_eq!(
            no_hud_eng.build_hello().verified_bcm_mask & VehicleSettingKey::HudActive.mask_bit(),
            0
        );

        // Reverse -> InhibitedByReverse!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 1_180);
        let _ = eng.on_gpio43_edge(true, 1_190);
        let (ack_rev, _) = eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: String::new(),
                value: Bool(true),
            },
            1_200,
        );
        assert_eq!(ack_rev.status, AckStatus::InhibitedByReverse);
        let _ = eng.on_gpio43_edge(false, 1_210);

        // MZD_BCM_LIVE_TX=0 kill switch -> DisabledByPolicy even after ECU RX discovery!
        let mut ro_eng = MzdCoreEngine::new(
            EngineConfig {
                oem_policy: OemBusTxPolicy {
                    bcm_live_tx: false,
                    ..OemBusTxPolicy::default()
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let ssu_evs = link.handle_rx(
            VipMessage::new(MSG_SSU_CUSTOMISED, &[0x0f, 0x02, 0x02, 0x01, 0x03]),
            1_300,
        );
        let _ = ro_eng.on_bus_events(&ssu_evs, 1_300);
        assert_ne!(
            ro_eng.build_hello().verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
            0
        );
        let (ack_pol, out_pol) = ro_eng.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: String::new(),
                value: Bool(false),
            },
            1_310,
        );
        assert_eq!(ack_pol.status, AckStatus::DisabledByPolicy);
        assert!(out_pol.bus_tx.is_empty());
    }

    #[test]
    fn wave30_dcdc_0153_real_car_corpus_replay_and_sparse_truncation() {
        use mzd_protocol::{
            HalEvent, DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY, EEM_VALID_DCDC,
            EEM_VALID_IELOOP_WARN, EEM_VALID_REGEN_EQUIP,
        };
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // 1. Verbatim real-car corpus payload #1 (engine off): ff0f000000006b00000800001f
        let p_off: [u8; 13] = [
            0xff, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x6b, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
        ];
        let f_off = DcdcControlFrame::decode(&p_off).expect("decode real-car 0x0153 #1");
        assert_eq!(f_off.forced_termination, Some(false));
        assert_eq!(f_off.dcdc_ctl_start, Some(false));
        assert_eq!(f_off.dir_cnnct_rly, Some(false));
        assert_eq!(f_off.rstrt_swtch_ctl, Some(false));
        assert_eq!(f_off.dcdc_out_u_rq, Some(107));
        assert_eq!(f_off.capa_dchrg_rq, Some(false));
        assert_eq!(f_off.dcdc_soc_chrg_over_u_rq, Some(31));

        // 2. Verbatim real-car corpus payload #2 (cold idle, relay closed): ff0f00010100aa00000800001f
        let p_run1: [u8; 13] = [
            0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xaa, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
        ];
        let f_run1 = DcdcControlFrame::decode(&p_run1).expect("decode real-car 0x0153 #2");
        assert_eq!(f_run1.forced_termination, Some(false));
        assert_eq!(f_run1.dcdc_ctl_start, Some(true));
        assert_eq!(f_run1.dir_cnnct_rly, Some(true));
        assert_eq!(f_run1.rstrt_swtch_ctl, Some(false));
        assert_eq!(f_run1.dcdc_out_u_rq, Some(170));
        assert_eq!(f_run1.capa_dchrg_rq, Some(false));
        assert_eq!(f_run1.dcdc_soc_chrg_over_u_rq, Some(31));

        // 3. Verbatim real-car corpus payload #3 (dcdc_out_u_rq +1): ff0f00010100ab00000800001f
        let p_run2: [u8; 13] = [
            0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xab, 0x00, 0x00, 0x08, 0x00, 0x00, 0x1f,
        ];
        let f_run2 = DcdcControlFrame::decode(&p_run2).expect("decode real-car 0x0153 #3");
        assert_eq!(f_run2.dcdc_ctl_start, Some(true));
        assert_eq!(f_run2.dir_cnnct_rly, Some(true));
        assert_eq!(f_run2.dcdc_out_u_rq, Some(171));
        assert_eq!(f_run2.dcdc_soc_chrg_over_u_rq, Some(31));

        // 4. 12 V battery recovery cap (`DcdcSocChrgOver_U_Rq == 17` = 0x11)
        let p_recov: [u8; 13] = [
            0xff, 0x0f, 0x00, 0x01, 0x00, 0x00, 0xa2, 0x00, 0x00, 0x08, 0x00, 0x00, 0x11,
        ];
        let f_recov = DcdcControlFrame::decode(&p_recov).expect("decode 12V recovery 0x0153");
        assert_eq!(f_recov.dcdc_ctl_start, Some(true));
        assert_eq!(f_recov.dir_cnnct_rly, Some(false));
        assert_eq!(f_recov.dcdc_out_u_rq, Some(162));
        assert_eq!(f_recov.dcdc_soc_chrg_over_u_rq, Some(17));

        // 5. Sparse single-byte & 2-byte continuation sub-masks work accurately!
        // Single-byte mask 0x16 = bits 1, 2, 4 (`ctl_start=1, dir_rly=0, out_u=164`).
        let f_sparse1 =
            DcdcControlFrame::decode(&[0x16, 0x01, 0x00, 0xa4]).expect("sparse 1B mask");
        assert_eq!(f_sparse1.dcdc_ctl_start, Some(true));
        assert_eq!(f_sparse1.dir_cnnct_rly, Some(false));
        assert_eq!(f_sparse1.dcdc_out_u_rq, Some(164));
        assert_eq!(f_sparse1.dcdc_soc_chrg_over_u_rq, None);

        // 2-byte cont mask `[0x80, 0x08]` -> bit 10 (`DcdcSocChrgOver_U_Rq = 17`) only.
        let f_sparse2 = DcdcControlFrame::decode(&[0x80, 0x08, 0x11]).expect("sparse 2B mask");
        assert_eq!(f_sparse2.dcdc_soc_chrg_over_u_rq, Some(17));
        assert_eq!(f_sparse2.dcdc_out_u_rq, None);

        // SNA 0xFF values & out-of-range bools fail closed cleanly.
        assert_eq!(DcdcControlFrame::decode(&[0x10, 0xff]), None);
        assert_eq!(DcdcControlFrame::decode(&[0x02, 0x02]), None);
        // Empty, zero mask, and truncated payloads fail closed.
        assert_eq!(DcdcControlFrame::decode(&[]), None);
        assert_eq!(DcdcControlFrame::decode(&[0x00]), None);
        assert_eq!(DcdcControlFrame::decode(&[0xff]), None);
        assert_eq!(
            DcdcControlFrame::decode(&[0xff, 0x0f, 0x00, 0x01, 0x01, 0x00, 0xaa]),
            None
        );

        // 6. Full VipLinkState -> MzdCoreEngine end-to-end replay:
        let mut link = VipLinkState::new();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        let evs1 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_off), 1_000);
        let out1 = eng.on_bus_events(&evs1, 1_000);
        let e1 = out1
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("first 0x0153 emits immediately");
        assert_ne!(e1.valid_mask & (EEM_VALID_DCDC | EEM_VALID_REGEN_EQUIP), 0);
        assert_eq!(e1.dcdc_out_u_rq, 107);
        assert_eq!(e1.ieloop_equipped(), Some(true));
        assert!(out1.persist_hw_prefs);

        // Discrete flags edge (p_off -> p_run1) 40 ms later emits immediately!
        let evs2 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_run1), 1_040);
        let out2 = eng.on_bus_events(&evs2, 1_040);
        let e2 = out2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("dcdc_flags edge emits immediately");
        assert_eq!(e2.dcdc_flags, DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY);
        assert_eq!(e2.dcdc_out_u_rq, 170);

        // Voltage-only tick (p_run1 -> p_run2, 170 -> 171) 40 ms later MUST throttle (< 200 ms)!
        let evs3 = link.handle_rx(VipMessage::new(MSG_DCDC_CONTROL, &p_run2), 1_080);
        let out3 = eng.on_bus_events(&evs3, 1_080);
        assert!(
            !out3
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::EnergyEconomy(_))),
            "dcdc_out_u_rq-only tick within 200 ms must throttle"
        );
        let flush3 = eng.tick(1_240);
        let e3 = flush3
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("throttled dcdc_out_u_rq flushes at +200 ms");
        assert_eq!(e3.dcdc_out_u_rq, 171);

        // 0x0112 (mask=0x02) promotes regen_ctl_stat onto wire byte 43!
        let evs4 = link.handle_rx(
            VipMessage::new(MSG_REGEN_CONTROL, &[0x02, 0x02, 0x4a, 0x06, 0x00, 0x00]),
            1_300,
        );
        let out4 = eng.on_bus_events(&evs4, 1_300);
        let e4 = out4
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("0x0112 emits immediately");
        assert_ne!(e4.valid_mask & EEM_VALID_IELOOP_WARN, 0);
        assert_eq!(e4.regen_ctl_stat, 2);
        assert_eq!(e4.cap_soc_pct_warn, 0x4a);
    }

    #[test]
    fn real_car_corpus_golden_replay_keyless_body_and_safety_decoders() {
        use mzd_protocol::{HalEvent, GUEST_CAP_EXTENDED_TELEMETRY};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        let mut link = VipLinkState::default();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        // Real-car 0x0105 (14 B): Key_Green_Cntrl (p[4]=1), then ESCL_Display (p[6]=3).
        let f_0105_green: [u8; 14] = [0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let f_0105_escl: [u8; 14] = [0x01, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0];
        let evs = link.handle_rx(
            VipMessage::new(MSG_KEYLESS_CONTROL_STATUS, &f_0105_green),
            100,
        );
        let out = eng.on_bus_events(&evs, 100);
        let k1 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::KeylessAndDriver(v) => Some(*v),
                _ => None,
            })
            .expect("0x0105 green frame emits EvtKeylessAndDriver");
        assert!(k1.is_key_green());
        assert!(!k1.is_key_battery_low());
        assert!(!k1.is_key_not_found());
        assert_eq!(k1.driver_id(), None);
        assert_eq!(k1.engine_start_key, KEYLESS_START_KEY_UNSEEN);

        let evs = link.handle_rx(
            VipMessage::new(MSG_KEYLESS_CONTROL_STATUS, &f_0105_escl),
            110,
        );
        let out = eng.on_bus_events(&evs, 110);
        let k2 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::KeylessAndDriver(v) => Some(*v),
                _ => None,
            })
            .expect("0x0105 ESCL transition emits EvtKeylessAndDriver");
        assert!(!k2.is_key_green());
        assert_eq!(k2.escl_display, 3);

        // Statically decoded 0x0176 (2 B): Driver 3 valid, value > 5 clamped to 0 (Unknown).
        let evs = link.handle_rx(
            VipMessage::new(MSG_SMART_KEYLESS_KEY_ID, &[0x01, 0x03]),
            120,
        );
        let out = eng.on_bus_events(&evs, 120);
        let k3 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::KeylessAndDriver(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(k3.engine_start_key, 3);
        assert_eq!(k3.driver_id(), Some(3));
        assert_eq!(k3.escl_display, 3);

        let evs = link.handle_rx(
            VipMessage::new(MSG_SMART_KEYLESS_KEY_ID, &[0x01, 0x07]),
            130,
        );
        let out = eng.on_bus_events(&evs, 130);
        let k4 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::KeylessAndDriver(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(k4.engine_start_key, 0);
        assert_eq!(k4.driver_id(), None);

        // Real-car 0x0122 (6 B): Front Passenger door ajar (p[3]=1), plus explicit 4-door bit order check.
        let f_0122_psngr: [u8; 6] = [0x01, 0x00, 0x00, 0x01, 0x00, 0x00];
        let evs = link.handle_rx(
            VipMessage::new(MSG_GATEWAY_INFORMATION_1, &f_0122_psngr),
            200,
        );
        let out = eng.on_bus_events(&evs, 200);
        let b1 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(b1.any_door_ajar());
        assert!(b1.passenger_door_ajar());
        assert!(!b1.driver_door_ajar());
        assert!(!b1.rear_left_door_ajar());
        assert!(!b1.rear_right_door_ajar());

        let d_rr = decode_gateway_information_1(&[0x01, 1, 0, 0, 0, 0]).unwrap();
        assert!(d_rr.rear_right_door_ajar() && !d_rr.rear_left_door_ajar());
        let d_rl = decode_gateway_information_1(&[0x01, 0, 1, 0, 0, 0]).unwrap();
        assert!(d_rl.rear_left_door_ajar() && !d_rl.driver_door_ajar());
        let d_drv = decode_gateway_information_1(&[0x01, 0, 0, 0, 1, 1]).unwrap();
        assert!(d_drv.driver_door_ajar());
        assert_ne!(d_drv.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);

        // Real-car 0x0101 (15 B, mask=0x0F): left turn + headlight=3 + park=1 + front fog=1 + rls=3.
        let f_0101_live: [u8; 15] = [
            0x0f, 0x00, 0x01, 0x00, 0x00, 0x03, 0x01, 0x00, 0x01, 0x01, 0x03, 0x00, 0x01, 0x00,
            0x00,
        ];
        let evs = link.handle_rx(
            VipMessage::new(MSG_WIPER_LIGHTS_TURN_STATUS, &f_0101_live),
            210,
        );
        let out = eng.on_bus_events(&evs, 210);
        let b2 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(b2.passenger_door_ajar());
        assert_ne!(b2.turn_hazard_mask & TURN_HAZARD_LEFT, 0);
        assert_eq!(b2.turn_hazard_mask & TURN_HAZARD_RIGHT, 0);
        assert_eq!(b2.headlight_mode, 3);
        assert_eq!(b2.rls_headlight_req, 3);
        assert_ne!(b2.exterior_lamp_mask & EXT_LAMP_PARK, 0);
        assert_ne!(b2.exterior_lamp_mask & EXT_LAMP_FRONT_FOG, 0);
        assert!(b2.is_front_wiper_active());

        // Real-car 0x0120 (7 B): stop lamp ON (p[6]=1) + indirect TPMS idle, then indirect TPMS warning.
        let f_0120_stop: [u8; 7] = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];
        let evs = link.handle_rx(VipMessage::new(MSG_TPMS_LAMP_CONTROL, &f_0120_stop), 220);
        assert_eq!(evs.len(), 2, "0x0120 must emit both Body and Safety deltas");
        let out = eng.on_bus_events(&evs, 220);
        let b3 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(b3.is_brake_lamp_on());
        assert!(!b3.is_hazard_active());
        let s1 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(!s1.is_tpms_warning());

        let (_, tpms_warn) =
            decode_tpms_lamp_control(&[0x01, 0x01, 0x02, 0x01, 0x00, 0x01, 0x00]).unwrap();
        assert!(tpms_warn.is_tpms_warning());
        assert_eq!(tpms_warn.tpms_buzzer, 1);
        assert_eq!(tpms_warn.tpms_display, 2);
        assert_eq!(tpms_warn.tpms_lamp, 1);

        // Real-car 0x0162 (9 B): healthy idle + rear wiper/oil/headlight fault check.
        let f_0162_idle: [u8; 9] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0];
        let evs = link.handle_rx(VipMessage::new(MSG_FBCM_INFO_GROUP, &f_0162_idle), 230);
        let out = eng.on_bus_events(&evs, 230);
        let b4 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_ne!(b4.valid_mask & BODY_VALID_FBCM, 0);
        assert_eq!(b4.rear_wiper_active, 0);
        assert_eq!(b4.oil_pressure_warn, 0);

        let fbcm_fault = decode_fbcm_info_group(&[0x01, 1, 0, 0, 0, 0, 0, 2, 1]).unwrap();
        assert_eq!(fbcm_fault.rear_wiper_active, 1);
        assert_eq!(fbcm_fault.oil_pressure_warn, 2);
        assert_ne!(fbcm_fault.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);

        // Real-car 0x010D (11 B): unbuckled -> buckled (p[9]=1, p[7]=4, p[8]=2), plus 0x0A crash trigger!
        let f_010d_unbuckled: [u8; 11] = [0x01, 0x06, 0x01, 0, 0, 0, 0, 0x02, 0x01, 0x00, 0x00];
        let f_010d_buckled: [u8; 11] = [0x01, 0x06, 0x01, 0, 0, 0, 0, 0x04, 0x02, 0x01, 0x00];
        let evs = link.handle_rx(
            VipMessage::new(MSG_RCM_AIRBAG_SEATBELT_STATUS, &f_010d_unbuckled),
            300,
        );
        let out = eng.on_bus_events(&evs, 300);
        let s_rcm0 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(s_rcm0.driver_seatbelt_buckled(), Some(false));
        assert_eq!(s_rcm0.passenger_seatbelt_buckled(), Some(false));
        assert_eq!(s_rcm0.pad_ind, 2);
        assert_eq!(s_rcm0.ocs_status, 1);
        assert_eq!(s_rcm0.occupant_flags & OCCUPANT_CRASH_FUEL_CUTOFF, 0);
        assert!(!s_rcm0.is_airbag_warning());

        let evs = link.handle_rx(
            VipMessage::new(MSG_RCM_AIRBAG_SEATBELT_STATUS, &f_010d_buckled),
            310,
        );
        let out = eng.on_bus_events(&evs, 310);
        let s_rcm1 = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(s_rcm1.driver_seatbelt_buckled(), Some(true));
        assert_eq!(s_rcm1.pad_ind, 4);
        assert_eq!(s_rcm1.ocs_status, 2);

        let crash = decode_rcm_airbag_seatbelt_status(&[
            0x01, 0x0a, 0x00, 0x01, 0x00, 0x01, 0x01, 0x02, 0x01, 0x01, 0x01,
        ])
        .unwrap();
        assert_ne!(crash.occupant_flags & OCCUPANT_CRASH_FUEL_CUTOFF, 0);
        assert_ne!(crash.occupant_flags & OCCUPANT_DEPLOY_FRONT, 0);
        assert!(crash.is_airbag_warning());
        assert_eq!(crash.passenger_seatbelt_buckled(), Some(true));

        // Real-car 0x0110 (14 B): left BSM alert (p[4]=1, bsm_status=2, rcta_status=1).
        let f_0110_bsm_l: [u8; 14] = [0x01, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 1, 0];
        let evs = link.handle_rx(
            VipMessage::new(MSG_BSM_BLIND_SPOT_STATUS, &f_0110_bsm_l),
            320,
        );
        let out = eng.on_bus_events(&evs, 320);
        let s_bsm = out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(s_bsm.is_bsm_left_alert());
        assert!(!s_bsm.is_bsm_right_alert());
        assert_eq!(s_bsm.bsm_status, 2);
        assert_eq!(s_bsm.rcta_status, 1);

        // Real-car 0x0104 (14 B), 0x010C (12 B), 0x010E (15 B), 0x0151 (9 B, mask=0x7F).
        let f_0104_idle: [u8; 14] = [0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let f_010c_overtemp: [u8; 12] = [0x01, 0, 0, 0, 0, 1, 0x7f, 3, 0, 0, 1, 1];
        let f_010e_hbc: [u8; 15] = [0x01, 0, 0, 1, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
        let f_0151_idle: [u8; 9] = [0x7f, 0, 0, 0, 0, 0, 0, 0, 0];
        for (id, bytes) in [
            (MSG_DSC_CONTROL_STATUS, &f_0104_idle[..]),
            (MSG_SCBS_CONTROL_STATUS, &f_010c_overtemp[..]),
            (MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_hbc[..]),
            (MSG_CCM_INFORMATION, &f_0151_idle[..]),
        ] {
            let evs = link.handle_rx(VipMessage::new(id, bytes), 330);
            let _ = eng.on_bus_events(&evs, 330);
        }
        let (_, ready_out) = eng.handle_command(
            mzd_protocol::HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            340,
        );
        let final_safety = ready_out
            .unicast_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            final_safety.valid_mask,
            SAFETY_VALID_RCM
                | SAFETY_VALID_BSM
                | SAFETY_VALID_TPMS
                | SAFETY_VALID_DSC
                | SAFETY_VALID_SCBS
                | SAFETY_VALID_SMARTBRAKE
                | SAFETY_VALID_CCM
        );
        assert_eq!(final_safety.scbs_status, 1);
        // Uncorroborated real-car 0x010C p[10]=1 (with HBC=1, LDW=0, no Gen-2 ICA_Types 4|5)
        // MUST NOT set ADAS_FAULT_CAM_OVERTEMP!
        assert_eq!(
            final_safety.adas_fault_flags & mzd_protocol::ADAS_FAULT_CAM_OVERTEMP,
            0
        );
        assert_eq!(final_safety.adas_lamps_acc_ldw_hbc, [0, 0, 1]);

        // Corroborating with 0x010E HBC_Status_Lamp == 3 sets ADAS_FAULT_CAM_OVERTEMP cleanly
        // once ignition has settled past the 5 s allowable gate (`0x0167`).
        let evs_5s = link.handle_rx(
            VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]),
            345,
        );
        let _ = eng.on_bus_events(&evs_5s, 345);
        let f_010e_hbc_overtemp: [u8; 15] = [0x01, 0, 0, 3, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
        let evs_corr = link.handle_rx(
            VipMessage::new(MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_hbc_overtemp),
            350,
        );
        let _ = eng.on_bus_events(&evs_corr, 350);
        let out_corr = eng.tick(350 + mzdd_core::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
        let corr_safety = out_corr
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .expect("corroborated HBC==3 + 0x010C p[10]=1 must emit ADAS_FAULT_CAM_OVERTEMP after 1 s debounce");
        assert_ne!(
            corr_safety.adas_fault_flags & mzd_protocol::ADAS_FAULT_CAM_OVERTEMP,
            0
        );

        let ccm_fault = decode_ccm_information(&[0x7f, 0, 1, 0, 0, 1, 0, 0, 0]).unwrap();
        assert_eq!(
            ccm_fault.adas_fault_flags,
            ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
        );

        // Truncated & malformed-mask frames MUST fail closed (None / 0 events)!
        assert!(decode_keyless_control_status(&[0x01; 13]).is_none());
        assert!(decode_keyless_control_status(&[0x02; 14]).is_none());
        assert!(decode_smart_keyless_key_id(&[0x01]).is_none());
        assert!(decode_smart_keyless_key_id(&[0x00, 0x01]).is_none());
        assert!(decode_gateway_information_1(&[0x01; 5]).is_none());
        assert!(decode_gateway_information_1(&[0x81; 6]).is_none());
        assert!(decode_wiper_lights_turn_status(&[0x0f; 14]).is_none());
        assert!(decode_wiper_lights_turn_status(&[0x00; 15]).is_none());
        assert!(decode_wiper_lights_turn_status(&[0x8f; 15]).is_none());
        assert!(decode_tpms_lamp_control(&[0x01; 6]).is_none());
        assert!(decode_fbcm_info_group(&[0x01; 8]).is_none());
        assert!(decode_rcm_airbag_seatbelt_status(&[0x01; 10]).is_none());
        assert!(decode_bsm_blind_spot_status(&[0x01; 13]).is_none());
        assert!(decode_dsc_control_status(&[0x01; 13]).is_none());
        assert!(decode_scbs_control_status(&[0x01; 11]).is_none());
        assert!(decode_smart_brake_system_status(&[0x01; 14]).is_none());
        assert!(decode_ccm_information(&[0x7f; 8]).is_none());
        assert!(decode_ccm_information(&[0x80; 9]).is_none());
    }

    #[test]
    fn real_car_010c_5hz_chatter_emits_zero_spurious_events_and_0123_clock_end_to_end() {
        use mzd_protocol::{HalEvent, GUEST_CAP_EXTENDED_TELEMETRY};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        let mut link = VipLinkState::default();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        // Real 2016 Mazda3 BM frames: 0x0118 (SCBS_OnOff=1), 0x0123 BF09 (ICA_Types=2),
        // 0x010E (LDW=0, HBC=1), plus 50 frames of 5 Hz toggling 0x010C p[10] (0 <-> 1).
        let f_0118: [u8; 11] = [
            0x1f, 0x00, 0x01, 0x01, 0x64, 0x00, 0x01, 0x00, 0x00, 0x04, 0x00,
        ];
        let f_bf09_bm: [u8; 12] = [
            0x09, 0xbf, 0x03, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        ];
        let f_010e_norm: [u8; 15] = [0x01, 0, 0, 1, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0];
        for (id, bytes, t) in [
            (MSG_HEC_ILLUMINATION_STATUS, &f_0118[..], 100u64),
            (MSG_GCC_TELEMETRY, &f_bf09_bm[..], 110),
            (MSG_SMART_BRAKE_SYSTEM_STATUS, &f_010e_norm[..], 120),
        ] {
            let evs = link.handle_rx(VipMessage::new(id, bytes), t);
            let _ = eng.on_bus_events(&evs, t);
        }

        let mut safety_emits = 0usize;
        for i in 0u64..50 {
            let t = 200 + i * 100;
            let f_010c: [u8; 12] = [0x01, 0, 0, 0, 0, 1, 0x7f, 3, 0, 0, (i & 1) as u8, 1];
            let evs = link.handle_rx(VipMessage::new(MSG_SCBS_CONTROL_STATUS, &f_010c), t);
            let out = eng.on_bus_events(&evs, t);
            for ev in &out.hal_events {
                if let HalEvent::SafetyAndAdas(s) = ev {
                    safety_emits += 1;
                    assert_eq!(
                        s.adas_fault_flags & mzd_protocol::ADAS_FAULT_CAM_OVERTEMP,
                        0
                    );
                }
            }
        }
        assert_eq!(
            safety_emits, 1,
            "50 toggling 0x010C frames on ICA_Types=2 BM must emit strictly 1 initial snapshot"
        );

        // Real 0x0123 0xC000 + 0xBF00 end-to-end VIP -> EvtVehicleClock (0x0025) + rate limit.
        let f_c000_a: [u8; 8] = [0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x06, 0x38];
        let f_bf00_a: [u8; 7] = [0x00, 0xbf, 0x04, 0x3d, 0x14, 0x00, 0x85];
        let out_c0 = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &f_c000_a), 10_000),
            10_000,
        );
        assert!(out_c0.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleClock(vc)
                if vc.observed_mono_ms == 10_000
                    && vc.global_real_time_ds() == Some(0xc060_bc3b)
                    && vc.power_mode_raw() == Some(6)
        )));
        let out_bf = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &f_bf00_a), 10_300),
            10_300,
        );
        assert!(out_bf.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleClock(vc)
                if vc.observed_mono_ms == 10_000
                    && vc.ig_on_timer_s() == Some(20)
        )));

        // Replayed cleanly on CmdGuestReady(GUEST_CAP_EXTENDED_TELEMETRY).
        let (_, ready) = eng.handle_command(
            mzd_protocol::HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            10_400,
        );
        assert!(ready.unicast_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleClock(vc)
                if vc.global_real_time_ds() == Some(0xc060_bc3b)
                    && vc.ig_on_timer_s() == Some(20)
                    && vc.power_mode_raw() == Some(6)
        )));
    }

    #[test]
    fn tier2_0123_capabilities_0134_0101_0114_0102_0116_0169_decoders_and_0119_bleed_isolation() {
        use mzd_protocol::{HalEvent, DYNAMICS_INVALID_I16, GUEST_CAP_EXTENDED_TELEMETRY};
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        let mut link = VipLinkState::default();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

        // 1. Real-car 0x0123 GCC blocks + static BF01/BF03/BF04/BF06/BF11 P1 & P2.
        let gcc_frames: &[&[u8]] = &[
            &[0x01, 0xbf, 0x02, 0x01],                         // BF01: dest=2, drive=1
            &[0x02, 0xbf, 0x02, 0, 0, 0, 0, 0],                // BF02 (real-car)
            &[0x03, 0xbf, 0x01, 0, 0, 0],                      // BF03
            &[0x04, 0xbf, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0],    // BF04: psm_type=3
            &[0x05, 0xbf, 0x07, 0, 0, 0, 0, 0, 0],             // BF05 (real-car): pcs_mrcc_type=7
            &[0x06, 0xbf, 0x02, 0x01, 0, 0, 0, 0, 0x01, 0],    // BF06: fsc=2, lka=1
            &[0x07, 0xbf, 0, 0, 0, 0, 0x02, 0, 0, 0, 0],       // BF07 (real-car): bsm_type=2
            &[0x08, 0xbf, 0x02, 0x01, 0x02, 0, 0],             // BF08 (real-car)
            &[0x09, 0xbf, 0x03, 0, 0, 0, 0, 0x02, 0, 0, 0, 0], // BF09 (real-car)
            &[0x10, 0xbf, 0x02, 0, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0x00], // BF10 (real-car): i-ELOOP + Bose
            &[
                0x11, 0xbf, 0x01, 0, 0, 0x01, 0x02, 0x09, 0, 0, 0, 0, 0x01, 0, 0, 0x01,
            ], // BF11 P1: topView, rearWide, dest1=9 (must NOT overwrite BF01 dest=2!), driverIdUi, carPlay
            &[0x11, 0xbf, 0x11, 0, 0x01, 0, 0, 0, 0, 0, 0, 0], // BF11 P2: androidAuto
            &[0x03, 0xc1, 0x07, 0x36, 0x00, 0x00, 0x13, 0x02, 0x01], // C103 (real-car)
            &[0x04, 0xc1, 0xbd, 0x07],                         // C104 (real-car): 1981 mm
        ];
        for (i, payload) in gcc_frames.iter().enumerate() {
            let t = 100 + (i as u64) * 10;
            let evs = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, payload), t);
            let _ = eng.on_bus_events(&evs, t);
        }

        // 0x0134 partial-SNA & initial-sparse fail-closed behavior:
        // Neither a single-field sparse frame nor a partial-SNA full frame may fabricate
        // has_hud_active() == Some(false) or hud_type == 0; complementary sparse frames converge.
        {
            let mut l_type_first = VipLinkState::new();
            let ev_sna_act = l_type_first.handle_rx(
                VipMessage::new(
                    MSG_HEC_DISP_STATUS,
                    &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 2, 0, 0],
                ),
                240,
            );
            assert!(
                !ev_sna_act
                    .iter()
                    .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
                "0x0134 with p[10]=0xFF SNA must not fabricate has_hud_active() == Some(false)"
            );
            let ev_then_act = l_type_first.handle_rx(
                VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x02, 0x01]),
                245,
            );
            assert!(ev_then_act.iter().any(|e| matches!(
                e,
                HwBusEvent::VehicleCapabilitiesUpdate(c)
                    if c.observed_blocks_mask == VEH_CAP_BLK_HEC_0134
                        && c.has_hud_active() == Some(true)
                        && c.hud_type == 2
            )));

            let mut l_act_first = VipLinkState::new();
            let ev_sna_type = l_act_first.handle_rx(
                VipMessage::new(
                    MSG_HEC_DISP_STATUS,
                    &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0],
                ),
                240,
            );
            assert!(
                !ev_sna_type
                    .iter()
                    .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
                "0x0134 with p[11]=0xFF SNA must not fabricate hud_type == 0"
            );
            let ev_then_type = l_act_first.handle_rx(
                VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x04, 0x02]),
                245,
            );
            assert!(ev_then_type.iter().any(|e| matches!(
                e,
                HwBusEvent::VehicleCapabilitiesUpdate(c)
                    if c.observed_blocks_mask == VEH_CAP_BLK_HEC_0134
                        && c.has_hud_active() == Some(true)
                        && c.hud_type == 2
            )));
        }

        // 0x0134 sparse preservation: fuel-unit-only frame MUST NOT mark HUD observed;
        // hud_active=true followed by hud_type=2 preserves both.
        let evs_0134_fuel_only = link.handle_rx(
            VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x10, 0x01]),
            250,
        );
        assert!(!evs_0134_fuel_only
            .iter()
            .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));
        let evs_0134_act = link.handle_rx(
            VipMessage::new(
                MSG_HEC_DISP_STATUS,
                &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0],
            ),
            260,
        );
        let _ = eng.on_bus_events(&evs_0134_act, 260);
        let evs_0134_type = link.handle_rx(
            VipMessage::new(MSG_HEC_DISP_STATUS, &[0x80, 0x04, 0x02]),
            270,
        );
        let _ = eng.on_bus_events(&evs_0134_type, 270);

        // 0x0101 real-car payload: p[9] = 1 -> AUTO_LIGHT_OFF; p[9] = 0xFF skipped as SNA.
        let evs_0101 = link.handle_rx(
            VipMessage::new(
                MSG_WIPER_LIGHTS_TURN_STATUS,
                &[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0],
            ),
            280,
        );
        let _ = eng.on_bus_events(&evs_0101, 280);
        let evs_0101_sna = link.handle_rx(
            VipMessage::new(
                MSG_WIPER_LIGHTS_TURN_STATUS,
                &[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0],
            ),
            285,
        );
        assert!(!evs_0101_sna
            .iter()
            .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

        let caps = eng.vehicle_capabilities();
        assert_eq!(caps.observed_blocks_mask, 0xFFFF);
        assert_eq!(caps.destination_region, 2); // BF01 precedence over BF11 P1 (9)!
        assert_eq!(caps.drive_type, 1);
        assert_eq!(caps.brand, 0x07);
        assert_eq!(caps.vehicle_type, 0x0036);
        assert_eq!(caps.body_style, 0x13);
        assert_eq!(caps.gearbox_type, 0x02);
        assert_eq!(caps.amp_type, 2);
        assert_eq!(caps.bsm_type, 2);
        assert_eq!(caps.regen_type, 2);
        assert_eq!(caps.pcs_mrcc_type, 7);
        assert_eq!(caps.psm_type, 3);
        assert_eq!(caps.hud_type, 2);
        assert_eq!(caps.tire_circumference_mm(), Some(1981));
        assert_eq!(caps.has_bose_amp(), Some(true));
        assert_eq!(caps.has_bsm(), Some(true));
        assert_eq!(caps.has_ieloop(), Some(true));
        assert_eq!(caps.has_hud_active(), Some(true));
        assert_eq!(caps.has_psm(), Some(true));
        assert_eq!(caps.is_lhd(), Some(true));
        assert!(caps.has_feature(VEH_CAP_FEAT_MRCC_PCS));
        assert!(caps.has_feature(VEH_CAP_FEAT_FSC_LKA));
        assert!(caps.has_feature(VEH_CAP_FEAT_AUTO_LIGHT_OFF));
        assert!(caps.has_feature(VEH_CAP_FEAT_DRIVER_ID_UI));
        assert!(caps.has_feature(VEH_CAP_FEAT_CARPLAY_OEM));
        assert!(caps.has_feature(VEH_CAP_FEAT_AA_OEM));
        assert!(caps.has_feature(VEH_CAP_FEAT_TOP_VIEW));
        assert!(caps.has_feature(VEH_CAP_FEAT_REAR_WIDE_VIEW));
        assert!(!caps.has_feature(VEH_CAP_FEAT_BISG));

        // Invalid / SNA GCC sub-blocks fail closed.
        assert!(GccTelemetryFrame::decode(&[0x04, 0xc1, 0x00, 0x00]).is_none());
        assert!(GccTelemetryFrame::decode(&[0x04, 0xc1, 0xff, 0xff]).is_none());
        assert!(
            GccTelemetryFrame::decode(&[0x11, 0xbf, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none()
        );
        assert!(GccTelemetryFrame::decode(&[0x11, 0xbf, 0x01, 0, 0]).is_none());
        assert!(GccTelemetryFrame::decode(&[0x07, 0xbf, 0, 0, 0, 0, 0xff, 0, 0, 0, 0]).is_none());

        // Partial-SNA 0x0123 blocks MUST NOT fabricate Some(false)/0 or clobber latched caps,
        // while still delivering valid EcoBusDelta fields (BF10 bisg_type / C103 engine_fuel_cap).
        let partial_bf10 = [0x10, 0xbf, 0xff, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0, 0x00];
        let evs_partial_bf10 =
            link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_bf10), 290);
        assert!(
            evs_partial_bf10
                .iter()
                .any(|e| matches!(e, HwBusEvent::EcoUpdate(d) if d.bisg_type == Some(0))),
            "partial-SNA BF10 must still deliver valid EcoBusDelta bisg_type"
        );
        assert!(
            !evs_partial_bf10
                .iter()
                .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
            "partial-SNA BF10 must not emit EvtVehicleCapabilities or clobber Bose/i-ELOOP"
        );

        let partial_c103 = [0x03, 0xc1, 0xff, 0xff, 0xff, 0x0a, 0xff, 0xff, 0xff];
        let evs_partial_c103 =
            link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_c103), 291);
        assert!(
            evs_partial_c103.iter().any(
                |e| matches!(e, HwBusEvent::EcoUpdate(d) if d.fuel_type_fallback == Some(0x0a))
            ),
            "partial-SNA C103 must still deliver valid EcoBusDelta fuel_type_fallback"
        );
        assert!(
            !evs_partial_c103
                .iter()
                .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))),
            "partial-SNA C103 must not emit EvtVehicleCapabilities or clobber LHD/vehicle_spec"
        );

        let partial_bf01 = [0x01, 0xbf, 0xff, 0x01];
        let evs_partial_bf01 =
            link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &partial_bf01), 292);
        assert!(!evs_partial_bf01
            .iter()
            .any(|e| matches!(e, HwBusEvent::VehicleCapabilitiesUpdate(_))));

        // BF06 partial-SNA: fsc=0 + lka=0xFF must fail closed; fsc=2 + lka=0xFF still proves FSC_LKA=true.
        assert!(
            GccTelemetryFrame::decode(&[0x06, 0xbf, 0x00, 0, 0, 0, 0, 0, 0xff, 0])
                .and_then(|f| f.to_capabilities_delta())
                .is_none()
        );
        let bf06_proven = GccTelemetryFrame::decode(&[0x06, 0xbf, 0x02, 0, 0, 0, 0, 0, 0xff, 0])
            .and_then(|f| f.to_capabilities_delta())
            .expect("BF06 with proven fsc_type=2 should still assert FSC_LKA");
        assert!(bf06_proven.has_feature(VEH_CAP_FEAT_FSC_LKA));

        // BF11 P1 with all extracted fields 0xFF (non-0xFF noise in unrelated byte p[3]) must fail closed,
        // and partial-SNA BF11 P1 (one extracted byte 0xFF) must also return None.
        assert!(GccTelemetryFrame::decode(&[
            0x11, 0xbf, 0x01, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ])
        .is_none());
        assert!(GccTelemetryFrame::decode(&[
            0x11, 0xbf, 0x01, 0, 0, 0x01, 0x02, 0xff, 0, 0, 0, 0, 0x01, 0, 0, 0x01,
        ])
        .and_then(|f| f.to_capabilities_delta())
        .is_none());

        // Cold vehicle with BF11 P1 destination=9 followed by partial-SNA BF01 (dest=0xFF) + partial BF10/C103:
        // destination_region=9 preserved, has_bose_amp/has_ieloop/is_lhd all remain None (never fabricated Some(false)).
        let mut cold_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let bf11_only = [
            0x11, 0xbf, 0x01, 0, 0, 0x00, 0x00, 0x09, 0, 0, 0, 0, 0x00, 0, 0, 0x00,
        ];
        let _ = cold_eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &bf11_only), 293),
            293,
        );
        let _ = cold_eng.on_bus_events(&evs_partial_bf01, 294);
        let _ = cold_eng.on_bus_events(&evs_partial_bf10, 295);
        let _ = cold_eng.on_bus_events(&evs_partial_c103, 296);
        let cold_caps = cold_eng.vehicle_capabilities();
        assert_eq!(cold_caps.observed_blocks_mask, VEH_CAP_BLK_BF11_P1);
        assert_eq!(cold_caps.destination_region, 9);
        assert_eq!(cold_caps.has_bose_amp(), None);
        assert_eq!(cold_caps.has_ieloop(), None);
        assert_eq!(cold_caps.is_lhd(), None);

        // Latched full vehicle capabilities remain completely untouched after partial-SNA frames.
        let _ = eng.on_bus_events(&evs_partial_bf01, 294);
        let _ = eng.on_bus_events(&evs_partial_bf10, 295);
        let _ = eng.on_bus_events(&evs_partial_c103, 296);
        assert_eq!(eng.vehicle_capabilities(), caps);

        // 2. 0x0114 sonar zone reordering ([FL=p5, FC=p3, FR=p4, RL=p8, RC=p6, RR=p7]) + 0x0102 view.
        let p_0114 = [0x01, 1, 0, 2, 3, 1, 5, 6, 4, 0x02, 1];
        let p_0102 = [0x01, 0, 0, 0, 0, 0, 0, 0x04, 0, 0x05];
        let _ = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_PARKING_SENSOR_INFO, &p_0114), 300),
            300,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_PARKING_ASSISTANCE, &p_0102), 310),
            310,
        );
        let park = eng.parking_sensors();
        assert_eq!(
            park.valid_mask,
            PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102
        );
        assert!(park.is_active() && !park.is_error() && park.is_display_requested());
        assert_eq!(park.sys_variation, 2);
        assert_eq!(park.zones, [1, 2, 3, 4, 5, 6]);
        assert_eq!(park.view_system_status, 4);
        assert_eq!(park.camera_view_status, 5);
        assert!(decode_parking_sensor_info(&[0x01; 10]).is_none());
        assert!(decode_parking_sensor_info(&[0x02; 11]).is_none());
        assert!(decode_parking_assistance(&[0x01; 9]).is_none());
        assert!(decode_parking_assistance(&[0x02; 10]).is_none());

        // 3. 0x0116 & 0x0169 real-car IMU/brake golden bytes + sparse masks + SNA rejection.
        let real_0116 = [0x07, 0xa8, 0x27, 0x05, 0x03, 0x73, 0x0f, 0x98, 0x00, 0x03];
        let real_0169 = [0x02, 0x03, 0x4e, 0x0f];
        let _ = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_YAW_RATE_BRAKE_CONTROL, &real_0116), 400),
            400,
        );
        let _ = eng.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_PT_BMS_INFO, &real_0169), 410),
            410,
        );
        let dyn_ev = eng.vehicle_dynamics();
        assert_eq!(
            dyn_ev.valid_mask,
            DYNAMICS_VALID_YAW
                | DYNAMICS_VALID_LONG_ACCEL
                | DYNAMICS_VALID_BRAKE_PRESSURE
                | DYNAMICS_VALID_LAT_ACCEL
        );
        assert_eq!(dyn_ev.yaw_rate_deg_s_x10(), Some(-6));
        assert_eq!(dyn_ev.long_accel_cm_s2(), Some(-45));
        assert_eq!(dyn_ev.brake_pressure_kpa(), Some(-19));
        assert_eq!(dyn_ev.lat_accel_cm_s2(), Some(-82));

        // Sparse 0x0116 (mask=0x01 yaw-only) updates yaw without disturbing long/brake/lat!
        let (sparse_yaw, sparse_src) =
            decode_yaw_brake_dynamics(&[0x01, 0x20, 0x20, 0x04]).expect("sparse 0x0116 yaw-only");
        assert_eq!(sparse_src, DYNAMICS_VALID_YAW);
        assert_eq!(sparse_yaw.valid_mask, DYNAMICS_VALID_YAW);
        assert_eq!(sparse_yaw.long_accel_cm_s2, DYNAMICS_INVALID_I16);

        // 0x0169 strictly rejects mask != 0x02 (BMS-only 0x01 / hybrid 0x03 / cont 0x82 / short).
        assert!(decode_lateral_accel_dynamics(&[0x01, 0x03, 0x4e, 0x0f]).is_none());
        assert!(decode_lateral_accel_dynamics(&[0x03, 0x03, 0x4e, 0x0f]).is_none());
        assert!(decode_lateral_accel_dynamics(&[0x82, 0x03, 0x4e, 0x0f]).is_none());
        assert!(decode_lateral_accel_dynamics(&[0x02, 0x03, 0x4e]).is_none());
        assert!(decode_yaw_brake_dynamics(&[0x07; 9]).is_none());
        assert!(decode_yaw_brake_dynamics(&[0x87; 10]).is_none());
        assert!(decode_yaw_brake_dynamics(&[0x00; 10]).is_none());

        // 4. 0x0119 (mask=0x7E with trailing 0x0116 bleed bytes) MUST NOT touch dynamics or steering!
        let raw_119_bleed = [0x7e, 0x0a, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x03];
        let evs_119 = link.handle_rx(VipMessage::new(MSG_EPAS_CONTROL, &raw_119_bleed), 420);
        assert!(!evs_119.iter().any(|e| matches!(
            e,
            HwBusEvent::VehicleDynamicsUpdate { .. } | HwBusEvent::SteeringAngle(_)
        )));

        // 5. Latched unicast replay on CmdGuestReady(GUEST_CAP_EXTENDED_TELEMETRY).
        let (_, ready) = eng.handle_command(
            mzd_protocol::HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            500,
        );
        assert!(ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleCapabilities(c) if c == &caps)));
        assert!(ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::ParkingSensors(p) if p == &park)));
        assert!(ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleDynamics(d) if d == &dyn_ev)));
    }

    #[test]
    fn hud_status_tsr_and_vehicle_warnings_decoders_and_engine_e2e() {
        use mzd_protocol::{
            HalEvent, GUEST_CAP_EXTENDED_TELEMETRY, HUD_OWNER_NONE, HUD_TYPE_MONO_COMBINER,
            HUD_TYPE_NONE, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER, HUD_VALID_TSR,
            HUD_VALID_TYPE, WARN_ACTIVE_BONNET, WARN_AFTER_RUN_COOL, WARN_AWD_4X4,
            WARN_BATTERY_CHARGING, WARN_BMS, WARN_BRAKE_SW_FAIL, WARN_COOLANT_TEMP_HIGH, WARN_DPF,
            WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC, WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE,
            WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG, WARN_GLOWPLUG, WARN_LOW_FUEL,
            WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL, WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE,
            WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL, WARN_RUNFLAT, WARN_SEDIMENT,
            WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
        };
        use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
        use mzdd_core::reverse::DualSourceReverse;
        use std::sync::Arc;

        // 1. 0x0157: all 12 bits + platform-specific p[15] suppression + partial SNA fail-closed.
        let mut p_0157_healthy = [0u8; 16];
        p_0157_healthy[0] = 0x01;
        p_0157_healthy[15] = 0x01; // healthy vehicles toggle p[15] continuously — MUST NOT trigger!
        let w_0157_h = decode_pcm_warning_status_2_warnings(&p_0157_healthy).unwrap();
        assert_eq!(w_0157_h.valid_mask, WARN_SRC_0157);
        assert_eq!(w_0157_h.warning_bits_lo, 0);

        let p_0157_all = [0x01, 2, 1, 1, 1, 1, 1, 1, 0, 1, 1, 0, 2, 2, 1, 1];
        let w_0157_all = decode_pcm_warning_status_2_warnings(&p_0157_all).unwrap();
        assert_eq!(
            w_0157_all.warning_bits_lo,
            WARN_MIL
                | WARN_GLOWPLUG
                | WARN_BATTERY_CHARGING
                | WARN_FUEL_CAP_OFF
                | WARN_OIL_PRESSURE
                | WARN_FUEL_FILTER
                | WARN_OIL_DETERIORATE
                | WARN_DPF
                | WARN_SEDIMENT
                | WARN_OIL_LEVEL
                | WARN_ETC
                | WARN_AFTER_RUN_COOL
        );
        // Any SNA in the 12 decoded bytes fails closed; SNA in unused p[8]/p[11]/p[15] does not.
        for &idx in &[1usize, 2, 3, 4, 5, 6, 7, 9, 10, 12, 13, 14] {
            let mut bad = p_0157_healthy;
            bad[idx] = 0xff;
            assert!(
                decode_pcm_warning_status_2_warnings(&bad).is_none(),
                "0x0157 p[{idx}]=0xFF must fail closed"
            );
        }
        assert!(decode_pcm_warning_status_2_warnings(&[0x01; 15]).is_none());
        assert!(decode_pcm_warning_status_2_warnings(&[0x02; 16]).is_none());

        // 2. 0x0106: 5 warning bytes + non-warning bytes (p[1], p[7], p[12]) ignored + SNA fail-closed.
        let p_0106_healthy = [0x01, 0x05, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0, 0x09, 0];
        let w_0106_h = decode_pcm_warning_status_1_warnings(&p_0106_healthy).unwrap();
        assert_eq!(w_0106_h.valid_mask, WARN_SRC_0106);
        assert_eq!(w_0106_h.warning_bits_lo, 0);

        let p_0106_all = [0x01, 0x05, 0, 0, 1, 1, 0, 0x03, 1, 0, 1, 1, 0x09, 0];
        let w_0106_all = decode_pcm_warning_status_1_warnings(&p_0106_all).unwrap();
        assert_eq!(
            w_0106_all.warning_bits_lo,
            WARN_GLOBAL_CONFIG
                | WARN_OIL_PSOL
                | WARN_BRAKE_SW_FAIL
                | WARN_BMS
                | WARN_REGEN_BRK_FAIL
        );
        for &idx in &[4usize, 5, 8, 10, 11] {
            let mut bad = p_0106_healthy;
            bad[idx] = 0xff;
            assert!(decode_pcm_warning_status_1_warnings(&bad).is_none());
        }
        assert!(decode_pcm_warning_status_1_warnings(&[0x01; 13]).is_none());

        // 3. 0x0143: cold-start blue (p[4]=3) MUST NOT assert WARN_COOLANT_TEMP_HIGH!
        let p_0143_cold = [0xff, 0x0f, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0];
        let w_0143_cold = decode_cluster_warnings_telltales(&p_0143_cold).unwrap();
        assert_eq!(w_0143_cold.valid_mask, WARN_SRC_0143);
        assert_eq!(w_0143_cold.warning_bits_lo, 0);
        assert!(w_0143_cold.is_coolant_cold());
        assert!(!w_0143_cold.is_coolant_overheat());

        let p_0143_all = [0xff, 0x0f, 0, 1, 2, 1, 1, 0, 4, 0, 1, 0, 0];
        let w_0143_all = decode_cluster_warnings_telltales(&p_0143_all).unwrap();
        assert_eq!(
            w_0143_all.warning_bits_lo,
            WARN_COOLANT_TEMP_HIGH | WARN_FREEZE_ICE | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4
        );
        assert!(w_0143_all.is_coolant_overheat());
        assert_eq!(w_0143_all.tpms_state_raw, 4);
        // 0x0001 contiguous 12 B variant also decodes identically.
        let p_0143_bulk = [0x01, 0, 1, 1, 1, 1, 0, 2, 0, 1, 0, 0];
        let w_0143_bulk = decode_cluster_warnings_telltales(&p_0143_bulk).unwrap();
        assert_eq!(w_0143_bulk.warning_bits_lo, w_0143_all.warning_bits_lo);
        assert_eq!(w_0143_bulk.coolant_warn_raw, 1);
        // Sparse mask missing required bits or partial SNA fails closed.
        assert!(decode_cluster_warnings_telltales(&[0x04, 1]).is_none());
        let mut p_0143_sna = p_0143_cold;
        p_0143_sna[8] = 0xff;
        assert!(decode_cluster_warnings_telltales(&p_0143_sna).is_none());

        // 4. 0x0102: EPB/bonnet/EVP/run-flat + SNA fail-closed.
        let p_0102_all = [0x01, 2, 1, 3, 0, 1, 1, 0x02, 0x00, 0x01];
        let w_0102_all = decode_parking_assistance_warnings(&p_0102_all).unwrap();
        assert_eq!(w_0102_all.valid_mask, WARN_SRC_0102);
        assert_eq!(
            w_0102_all.warning_bits_lo,
            WARN_EPB_RED
                | WARN_EPB_MALFUNCTION
                | WARN_ACTIVE_BONNET
                | WARN_EVP_MALFUNCTION
                | WARN_RUNFLAT
        );
        assert_eq!(w_0102_all.epb_disp_raw, 1);
        for idx in 1..=6 {
            let mut bad = [0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            bad[idx] = 0xff;
            assert!(decode_parking_assistance_warnings(&bad).is_none());
        }

        // 5. 0x0158: healthy p[4]=0x03 (coolant QF) MUST NOT trigger; p[1]/p[3] decode cleanly.
        let p_0158_healthy = [0x1f, 0, 0, 0, 0x03, 0, 0x10, 0x02];
        let w_0158_h = decode_powertrain_group_warnings(&p_0158_healthy).unwrap();
        assert_eq!(w_0158_h.valid_mask, WARN_SRC_0158);
        assert_eq!(w_0158_h.warning_bits_lo, 0);
        let p_0158_all = [0x1f, 1, 0, 1, 0x03, 0, 0x10, 0x02];
        let w_0158_all = decode_powertrain_group_warnings(&p_0158_all).unwrap();
        assert_eq!(
            w_0158_all.warning_bits_lo,
            WARN_OIL_LEVEL_PT | WARN_OVER_REV
        );
        assert!(decode_powertrain_group_warnings(&[0x1f, 0xff, 0, 0, 3, 0, 0, 0]).is_none());
        assert!(decode_powertrain_group_warnings(&[0x1f, 0, 0, 0xff, 3, 0, 0, 0]).is_none());
        assert!(decode_powertrain_group_warnings(&[0x01, 1, 0, 1, 3, 0, 0, 0]).is_none());

        // 6. 0x014F TSR decode + SNA fail-closed.
        assert_eq!(decode_tsr_control(&[0x01, 2, 1]), Some((2, 1)));
        assert!(decode_tsr_control(&[0x01, 0xff, 1]).is_none());
        assert!(decode_tsr_control(&[0x01, 2, 0xff]).is_none());
        assert!(decode_tsr_control(&[0x02, 2, 1]).is_none());
        assert!(decode_tsr_control(&[0x01, 2]).is_none());

        // 7. End-to-end VipLinkState -> MzdCoreEngine (0x0124 + 0x0134 + 0x014F + 5 warning IDs).
        let mut link = VipLinkState::new();
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let p_0124_eq = [
            0xff, 0x3f, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x0d, 0x01, 0x00, 0x19, 0x03, 0x00,
            0x01, 0x00,
        ];
        let p_0134_mono = [
            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01,
        ];
        for (id, bytes) in [
            (MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05][..]),
            (MSG_HEC_DISP_CONFIG, p_0124_eq.as_slice()),
            (MSG_HEC_DISP_STATUS, p_0134_mono.as_slice()),
            (MSG_TSR_CONTROL, &[0x01, 0x01, 0x02]),
            (MSG_PCM_WARNING_STATUS_2, &p_0157_healthy),
            (MSG_PCM_WARNING_STATUS_1, &p_0106_healthy),
            (MSG_CLUSTER_WARNINGS, &p_0143_cold),
            (MSG_PARKING_ASSISTANCE, &p_0102_all),
            (MSG_POWERTRAIN_WARNINGS, &p_0158_healthy),
        ] {
            let evs = link.handle_rx(VipMessage::new(id, bytes), 100);
            let _ = eng.on_bus_events(&evs, 100);
        }
        // Advance past default 1,000 ms live-CAN warning set debounce (Active Bonnet is 300 ms).
        let _ = eng.tick(100 + mzdd_core::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
        let hs = eng.hud_status();
        assert_eq!(
            hs.valid_mask,
            HUD_VALID_EQUIPPED
                | HUD_VALID_ACTIVE
                | HUD_VALID_TYPE
                | HUD_VALID_TSR
                | HUD_VALID_OWNER
        );
        assert_eq!(hs.is_equipped(), Some(true));
        assert_eq!(hs.is_active(), Some(true));
        assert_eq!(hs.hud_type(), Some(HUD_TYPE_MONO_COMBINER));
        assert_eq!(hs.tsr(), Some((1, 2)));
        assert_eq!(hs.owner, HUD_OWNER_NONE);

        let vw = eng.vehicle_warnings();
        assert_eq!(
            vw.valid_mask,
            WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158
        );
        assert_eq!(vw.active_warning_bits(), w_0102_all.warning_bits_lo);
        assert!(vw.is_coolant_cold());

        // Latched unicast replay on opt-in CmdGuestReady(GUEST_CAP_EXTENDED_TELEMETRY).
        let (_, ready) = eng.handle_command(
            mzd_protocol::HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            200,
        );
        assert!(ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(h) if h == &hs)));
        assert!(ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleWarnings(w) if w == &vw)));

        // Non-HUD car: 0x0124 p[9]=0 + 0x0134 p[10]=0, p[11]=0 -> hud_type == HUD_TYPE_NONE!
        let mut eng_no_hud =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let mut p_0124_no = p_0124_eq;
        p_0124_no[9] = 0x00;
        let mut p_0134_no = p_0134_mono;
        p_0134_no[10] = 0x00;
        p_0134_no[11] = 0x00;
        let _ = eng_no_hud.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_HEC_DISP_CONFIG, &p_0124_no), 300),
            300,
        );
        let _ = eng_no_hud.on_bus_events(
            &link.handle_rx(VipMessage::new(MSG_HEC_DISP_STATUS, &p_0134_no), 310),
            310,
        );
        assert_eq!(eng_no_hud.hud_status().is_equipped(), Some(false));
        assert_eq!(eng_no_hud.hud_status().is_active(), Some(false));
        assert_eq!(eng_no_hud.hud_status().hud_type, HUD_TYPE_NONE);
        assert_eq!(eng_no_hud.hud_status().hud_type(), Some(HUD_TYPE_NONE));
    }

    #[test]
    fn ignition_5sec_0167_washer_equip_0143_and_sna_rejection_decoders() {
        // 1. 0x0167 (`MSG_IGNITION_STATUS_5SEC`): slot 0 (`mask & 0x01`) decodes 0/2/4/5/6 only;
        //    slots 1 (`0x02`, 10 s) and 2 (`0x04`, 6 s), truncated frames, and SNA/invalid values
        //    fail closed.
        for valid in [0u8, 2, 4, 5, 6] {
            assert_eq!(decode_ignition_timer_5sec(&[0x01, valid]), Some(valid));
        }
        assert_eq!(decode_ignition_timer_5sec(&[0x02, 5]), None);
        assert_eq!(decode_ignition_timer_5sec(&[0x04, 5]), None);
        assert_eq!(decode_ignition_timer_5sec(&[0x00, 5]), None);
        assert_eq!(decode_ignition_timer_5sec(&[0x01]), None);
        // 2-byte continuation bit (0x80) means payload[1] is a mask byte, not slot 0: fail closed.
        assert_eq!(decode_ignition_timer_5sec(&[0x81, 5]), None);
        assert_eq!(decode_ignition_timer_5sec(&[0x81, 5, 0]), None);
        for invalid in [1u8, 3, 7, 0xff] {
            assert_eq!(decode_ignition_timer_5sec(&[0x01, invalid]), None);
        }

        // 2. 0x0143 slot 5 washer-fluid level equipment flag (`ff 0f` and bulk `0x0001`).
        let mut p143 = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_cluster_washer_level_equipped(&p143), Some(false));
        p143[7] = 1;
        assert_eq!(decode_cluster_washer_level_equipped(&p143), Some(true));
        p143[7] = 2;
        assert_eq!(decode_cluster_washer_level_equipped(&p143), None);
        p143[7] = 0xff;
        assert_eq!(decode_cluster_washer_level_equipped(&p143), None);

        let mut p143_bulk = [0x01, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0];
        assert_eq!(decode_cluster_washer_level_equipped(&p143_bulk), Some(true));
        p143_bulk[6] = 0;
        assert_eq!(
            decode_cluster_washer_level_equipped(&p143_bulk),
            Some(false)
        );
        p143_bulk[6] = 0xff;
        assert_eq!(decode_cluster_washer_level_equipped(&p143_bulk), None);
        // Sparse mask omitting bit 5 returns None cleanly.
        assert_eq!(decode_cluster_washer_level_equipped(&[0x04, 1]), None);

        // 3. SNA (`0xFF`) and out-of-range guards across 0x010C, 0x010E, 0x0151, 0x0162, 0x0101, 0x0120.
        let scbs_sna =
            decode_scbs_control_frame(&[0x01, 0, 0xff, 0xff, 0, 1, 0, 0, 0, 0, 0xff, 1]).unwrap();
        assert_eq!(scbs_sna.safety.adas_fault_flags, 0);
        assert!(!scbs_sna.cam_overtemp_raw);
        let scbs_oor = decode_scbs_control_frame(&[0x01, 0, 2, 3, 0, 1, 0, 0, 0, 0, 2, 1]).unwrap();
        assert_eq!(scbs_oor.safety.adas_fault_flags, 0);
        assert!(!scbs_oor.cam_overtemp_raw);

        let sb_sna = decode_smart_brake_system_status(&[
            0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff,
        ])
        .unwrap();
        assert_eq!(sb_sna.adas_fault_flags, 0);
        let sb_oor =
            decode_smart_brake_system_status(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2])
                .unwrap();
        assert_eq!(sb_oor.adas_fault_flags, 0);

        let ccm_sna = decode_ccm_information(&[0x7f, 0, 0xff, 0, 0, 0xff, 0, 0, 0]).unwrap();
        assert_eq!(ccm_sna.adas_fault_flags, 0);
        let ccm_oor = decode_ccm_information(&[0x7f, 0, 2, 0, 0, 8, 0, 0, 0]).unwrap();
        assert_eq!(ccm_oor.adas_fault_flags, 0);
        let ccm_max_valid = decode_ccm_information(&[0x7f, 0, 1, 0, 0, 7, 0, 0, 0]).unwrap();
        assert_eq!(
            ccm_max_valid.adas_fault_flags,
            ADAS_FAULT_DRSS_FAIL | ADAS_FAULT_RADAR_BLOCKED
        );

        let fbcm_sna = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, 0xff, 0xff]).unwrap();
        assert_eq!(fbcm_sna.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
        assert_eq!(fbcm_sna.oil_pressure_warn, 0);
        for oor in [3u8, 4, 0xfe] {
            let fbcm_oor = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, oor, oor]).unwrap();
            assert_eq!(fbcm_oor.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
            assert_eq!(fbcm_oor.oil_pressure_warn, 0);
        }
        for ok in [1u8, 2] {
            let fbcm_ok = decode_fbcm_info_group(&[0x01, 0, 0, 0, 0, 0, 0, ok, 1]).unwrap();
            assert_eq!(fbcm_ok.oil_pressure_warn, ok);
            assert_ne!(fbcm_ok.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
        }

        let wiper_sna = decode_wiper_lights_turn_status(&[
            0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0, 0, 0xff,
        ])
        .unwrap();
        assert_eq!(wiper_sna.washer_fluid_level, 0);
        assert_eq!(wiper_sna.brake_fluid_level, 0);
        for oor in [2u8, 3, 4, 0xfe] {
            let wiper_oor = decode_wiper_lights_turn_status(&[
                0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, oor, 0, 0, oor,
            ])
            .unwrap();
            assert_eq!(wiper_oor.washer_fluid_level, 0);
            assert_eq!(wiper_oor.brake_fluid_level, 0);
        }
        let wiper_low =
            decode_wiper_lights_turn_status(&[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1])
                .unwrap();
        assert_eq!(wiper_low.washer_fluid_level, 1);
        assert_eq!(wiper_low.brake_fluid_level, 1);

        let (_, tpms_sna) = decode_tpms_lamp_control(&[0x01, 0xff, 0xff, 0xff, 0, 0, 0]).unwrap();
        assert!(!tpms_sna.is_tpms_warning());
        assert_eq!(tpms_sna.tpms_buzzer, 0);
        assert_eq!(tpms_sna.tpms_display, 0);
        assert_eq!(tpms_sna.tpms_lamp, 0);
        for oor in [3u8, 4, 0xfe] {
            let (_, tpms_oor) = decode_tpms_lamp_control(&[0x01, oor, oor, oor, 0, 0, 0]).unwrap();
            assert!(!tpms_oor.is_tpms_warning());
            assert_eq!(tpms_oor.tpms_buzzer, 0);
            assert_eq!(tpms_oor.tpms_display, 0);
            assert_eq!(tpms_oor.tpms_lamp, 0);
        }
        for ok in [1u8, 2] {
            let (_, tpms_ok) = decode_tpms_lamp_control(&[0x01, 1, ok, ok, 0, 0, 0]).unwrap();
            assert!(tpms_ok.is_tpms_warning());
            assert_eq!(tpms_ok.tpms_buzzer, 1);
            assert_eq!(tpms_ok.tpms_display, ok);
            assert_eq!(tpms_ok.tpms_lamp, ok);
        }

        // 4. VipLinkState::handle_rx emits IgnitionCtrlRaw, IgnitionTimer5SecRaw, WasherLevelEquipped.
        let mut link = VipLinkState::new();
        let evs_118 = link.handle_rx(
            VipMessage::new(
                MSG_HEC_ILLUMINATION_STATUS,
                &[0x01, 0, 0, 0, 0x05, 0, 1, 0, 0, 0x04, 0],
            ),
            100,
        );
        assert!(evs_118
            .iter()
            .any(|e| matches!(e, HwBusEvent::IgnitionCtrlRaw(4))));
        let evs_167 = link.handle_rx(
            VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]),
            200,
        );
        assert!(evs_167
            .iter()
            .any(|e| matches!(e, HwBusEvent::IgnitionTimer5SecRaw(5))));
        let evs_167_6s = link.handle_rx(
            VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x04, 0x05]),
            210,
        );
        assert!(evs_167_6s.is_empty());
        p143[7] = 1;
        let evs_143 = link.handle_rx(VipMessage::new(MSG_CLUSTER_WARNINGS, &p143), 300);
        assert!(evs_143
            .iter()
            .any(|e| matches!(e, HwBusEvent::WasherLevelEquipped(true))));
    }
}
