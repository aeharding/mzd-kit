// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Connect Gen-1 Renesas VIP SPI hardware pins, 20-byte framing constants,
//! VIP MsgIDs, and `0x0123` Global Car Configuration (GCC) sub-opcodes.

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
/// 1-2 B (`u8` / `u16 LE`) VIP self-imposed reset / watchdog diagnostic reason (read-only telemetry).
pub const MSG_VIP_SELF_RESET: u16 = 0x0037;
/// Stock `74.00.324A` Public CAN bus status notification (NOT ACC power state; retained name
/// for API compatibility — never decode as `AccChanged`).
pub const MSG_SYS_POWER_STATE: u16 = 0x0041;
pub const MSG_POWER_HOLD: u16 = 0x0043;
/// Stock `74.00.324A` Private CAN bus status notification (NOT ACC power state; retained name
/// for API compatibility — never decode as `AccChanged`).
pub const MSG_POWER_MODE: u16 = 0x0044;
/// 1 B VIP power-manager state acknowledgement / wake notify (read-only telemetry).
pub const MSG_POWER_HOLD_ACK: u16 = 0x0047;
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
pub const MSG_FSC1_CUSTOMIZE_TX: u16 = 0x0125;
pub const MSG_FSC2_CUSTOMIZE_TX: u16 = 0x0127;
pub const MSG_RBCM_CUSTOMIZE_TX: u16 = 0x0129;
pub const MSG_CCM_CUSTOMIZE_TX: u16 = 0x012d;
pub const MSG_HEC_CUSTOMIZE_TX: u16 = 0x012f;
pub const MSG_CMU_CONTROL: u16 = 0x0131;
pub const MSG_NAVI_COMPASS_SIGNAL: u16 = 0x0132;
pub const MSG_HUD_SETTINGS_TX: u16 = 0x0133;
pub const MSG_HEC_DISP_STATUS: u16 = 0x0134;
pub const MSG_SSU_CUSTOMIZE_TX: u16 = 0x0135;
pub const MSG_HEC_CUSTOMISED_1: u16 = 0x0139;
pub const MSG_RBCM_CUSTOMISED: u16 = 0x013a;
pub const MSG_SSU_CUSTOMISED: u16 = 0x013b;
pub const MSG_FSC1_CUSTOMISED: u16 = 0x013e;
pub const MSG_FSC2_CUSTOMISED: u16 = 0x013f;
pub const MSG_CCM_CUSTOMISED: u16 = 0x0142;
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
pub const MSG_BATTERY_SOC: u16 = 0x015e;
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
