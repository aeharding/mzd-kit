// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-protocol` — Zero-dependency binary C-ABI + TLV `/run/mzd/*` protocol crate for `mzd-kit`
//! (`docs/PROTOCOL_V1.md` + `sdk/include/mzd.h`).
//!
//! Zero JSON, zero `serde`, zero external crates beyond `libc`:
//! - [`shm`]: `/run/mzd/state.shm` — 64-byte `MZDS` atomic seqlock snapshot (`< 50 ns`).
//! - [`input`]: `/run/mzd/input.sock` — 16-byte binary 100 Hz touch / rotary / button stream (`< 5 us`).
//! - [`hal`]: `/run/mzd/hal.sock` — 16-byte header + fixed `#[repr(C)]` payloads + 4-byte-aligned TLVs.
//! - [`dmabuf`]: `/run/mzd/camera.sock` & `/run/mzd/video.sock` — zero-copy `SCM_RIGHTS` DMABUF C-ABI.
//! - [`tlv`]: Netlink-style 4-byte-aligned binary TLV helpers (`#![forbid(unsafe_code)]`).

pub mod catalog;
pub mod display_shm;
pub mod dmabuf;
pub mod hal;
pub mod input;
pub mod layer1_ext;
pub mod shm;
pub mod time_helper;
pub mod tlv;

use std::path::{Path, PathBuf};

/// Protocol major version (`v1`).
pub const PROTOCOL_VERSION: u16 = 1;

/// Default runtime directory owned by Layer 1 (`mzd-kit`).
pub const DEFAULT_RUN_DIR: &str = "/run/mzd";
/// Environment variable overriding [`DEFAULT_RUN_DIR`] (used by `mzd-vm`).
pub const ENV_RUN_DIR: &str = "MZD_RUN_DIR";
/// Environment variable specifying the discovered `imx-drm` KMS node.
pub const ENV_DRM_DEVICE: &str = "MZD_DRM_DEVICE";
/// Environment variable specifying the active Guest identifier.
pub const ENV_GUEST_ID: &str = "MZD_GUEST_ID";
/// Environment variable specifying the Guest's crash-safe persistent directory.
pub const ENV_GUEST_DIR: &str = "MZD_GUEST_DIR";
/// Simulator-only display framebuffer SHM path exported exclusively by `mzd-vm`
/// (NEVER set on real car hardware).
pub const ENV_SIM_DISPLAY_SHM: &str = "MZD_SIM_DISPLAY_SHM";

pub const STATE_SHM_FILE: &str = "state.shm";
pub const CAM_SHM_FILE: &str = "camera.shm";
pub const DISPLAY_SHM_FILE: &str = "display.shm";
pub const INPUT_SOCK_FILE: &str = "input.sock";
pub const HAL_SOCK_FILE: &str = "hal.sock";
pub const CAMERA_SOCK_FILE: &str = "camera.sock";
pub const VIDEO_SOCK_FILE: &str = "video.sock";
pub const VPU_STREAM_SOCK_FILE: &str = "vpu-stream.sock";
pub const HEALTHY_FILE: &str = "healthy";

/// Hard upper bound on a single `hal.sock` frame payload (`16 KiB`).
pub const MAX_HAL_PAYLOAD_BYTES: usize = 16 * 1024;
/// Hard upper bound on a single H.264 Annex-B frame on `vpu-stream.sock` (`4 MiB`).
pub const MAX_VPU_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Lower & upper bounds of plausible 12 V automotive rail readings (`5.0 V ..= 20.0 V`).
pub const MIN_PLAUSIBLE_BATTERY_MV: u16 = 5_000;
pub const MAX_PLAUSIBLE_BATTERY_MV: u16 = 20_000;
/// Battery protection thresholds & freshness TTL (mV / ms).
/// Minimum safe battery voltage (`11.0 V`) required before any flash-writing lifecycle operation.
pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;
pub const CRITICAL_BATTERY_MV: u16 = 11_500;
pub const LOW_BATTERY_CUTOFF_MV: u16 = 11_900;
pub const LOW_BATTERY_HYSTERESIS_MV: u16 = 150;
pub const UNCALIBRATED_POWER_HOLD_MS: u32 = 45_000;
pub const BATTERY_FRESH_TTL_MS: u32 = 15_000;

/// Hardware timing ceilings encapsulated by `mzd-kit` (milliseconds).
pub const ACC_OFF_POWER_CUT_MS: u32 = 410;
pub const GUEST_QUIESCE_BUDGET_MS: u32 = 250;
pub const MAX_POWER_HOLD_MS: u32 = 50_000;
pub const VIP_POWER_CUT_CEILING_MS: u32 = 53_000;
pub const WDI_PERIOD_MS: u32 = 400;
pub const NAV_SILENCE_HOLD_MS: u32 = 180;
/// Retired legacy constant (`Back + Nav` 5 s hold replaced by `Hold Back while booting`); kept in v1 ABI.
pub const ESCAPE_HATCH_HOLD_MS: u32 = 5_000;

/// Reverse / DRM master handover & recovery budgets (milliseconds).
pub const DRM_YIELD_TIMEOUT_MS: u32 = 150;
/// Non-lethal cooperative DRM yield budget for Layer-1 hosted USB OS prompt (milliseconds).
pub const BOOT_PROMPT_YIELD_TIMEOUT_MS: u32 = 500;
/// Consecutive crashes before `CmdGuestReady` that arm the Layer-1 recovery banner.
pub const CRASH_LOOP_BANNER_THRESHOLD: u8 = 3;

/// Canonical Layer-1 audio stream ceilings and latch timing.
/// Mazda Gen-1 TAU hardware enforces `0..=63` unconditionally on both Bose and Standard trims
/// (verified in Stock `libjcimod_am @ 0x9798`).
pub const AMP_MAX_VOLUME_BOSE: u8 = 63;
pub const AMP_MAX_VOLUME_STANDARD: u8 = 63;
pub const PROMPT_MIN_VOLUME: u8 = 4;
pub const STICKY_LATCH_MS: u32 = 2_500;

/// Canonical Mazda Stock `74.00.324A` 11-step brightness/night-trim range (`-5..=+5`).
pub const BRIGHTNESS_STEP_MIN: i8 = -5;
pub const BRIGHTNESS_STEP_MAX: i8 = 5;

/// Convert a signed Stock `-5..=+5` display trim step to a normalized `0..=100` percentage
/// (`-5 -> 0`, `0 -> 50`, `+5 -> 100`).
#[inline]
pub const fn brightness_step_to_percent(step: i8) -> u8 {
    let clamped = if step < BRIGHTNESS_STEP_MIN {
        BRIGHTNESS_STEP_MIN
    } else if step > BRIGHTNESS_STEP_MAX {
        BRIGHTNESS_STEP_MAX
    } else {
        step
    };
    ((clamped + 5) * 10) as u8
}

/// Canonical regional FM/AM radio frequency grids (kHz).
pub const FM_NA_MIN_KHZ: u32 = 87_700;
pub const FM_NA_MAX_KHZ: u32 = 107_900;
pub const FM_NA_STEP_KHZ: u32 = 200;
pub const AM_NA_MIN_KHZ: u32 = 530;
pub const AM_NA_MAX_KHZ: u32 = 1_710;
pub const AM_NA_STEP_KHZ: u32 = 10;

pub const FM_EU_MIN_KHZ: u32 = 87_500;
pub const FM_EU_MAX_KHZ: u32 = 108_000;
pub const FM_EU_STEP_KHZ: u32 = 100;
pub const AM_EU_MIN_KHZ: u32 = 531;
pub const AM_EU_MAX_KHZ: u32 = 1_602;
pub const AM_EU_STEP_KHZ: u32 = 9;

pub const FM_JP_MIN_KHZ: u32 = 76_000;
pub const FM_JP_MAX_KHZ: u32 = 95_000;
pub const FM_JP_STEP_KHZ: u32 = 100;
pub const AM_JP_MIN_KHZ: u32 = 522;
pub const AM_JP_MAX_KHZ: u32 = 1_629;
pub const AM_JP_STEP_KHZ: u32 = 9;

/// Resolve the active `/run/mzd` runtime directory (`$MZD_RUN_DIR` or `/run/mzd`).
pub fn runtime_dir() -> PathBuf {
    std::env::var_os(ENV_RUN_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_RUN_DIR))
}

pub fn endpoint_path(base: &Path, name: &str) -> PathBuf {
    base.join(name)
}

pub fn default_state_shm_path() -> PathBuf {
    runtime_dir().join(STATE_SHM_FILE)
}

pub fn default_camera_shm_path() -> PathBuf {
    runtime_dir().join(CAM_SHM_FILE)
}

pub fn default_input_sock_path() -> PathBuf {
    runtime_dir().join(INPUT_SOCK_FILE)
}

pub fn default_hal_sock_path() -> PathBuf {
    runtime_dir().join(HAL_SOCK_FILE)
}

pub fn default_camera_sock_path() -> PathBuf {
    runtime_dir().join(CAMERA_SOCK_FILE)
}

pub fn default_video_sock_path() -> PathBuf {
    runtime_dir().join(VIDEO_SOCK_FILE)
}

pub fn default_vpu_stream_sock_path() -> PathBuf {
    runtime_dir().join(VPU_STREAM_SOCK_FILE)
}

pub use catalog::{
    audio_eq_param_meta, capability_entry, car_key_capability, hal_command_opcode,
    hal_event_opcode, hal_opcode_meta, input_kind_capability, rotary_id_capability,
    state_shm_field_meta, state_shm_flag_meta, vehicle_setting_key_meta, AudioEqParamMeta,
    CapabilityDirection, CapabilityDomain, CapabilityEntry, CapabilityId, HalOpcodeMeta,
    StateShmField, StateShmFieldMeta, StateShmFlag, StateShmFlagMeta, VehicleSettingKeyMeta,
    VerificationEvidence, VerificationStatus, WireRef, ALL_AUDIO_EQ_PARAMS, ALL_CAPABILITIES,
    ALL_HAL_OPCODES, ALL_STATE_SHM_FIELDS, ALL_STATE_SHM_FLAGS, ALL_VEHICLE_SETTING_KEYS,
};
pub use display_shm::{
    DisplayShmGuest, DisplayShmHeader, DisplayShmHost, DISPLAY_PIXFMT_RGBA8888,
    DISPLAY_PIXFMT_XRGB8888, DISPLAY_SHM_HEADER_SIZE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_MAGIC,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_SLOT0_OFFSET, DISPLAY_SHM_SLOT_STRIDE_BYTES,
    DISPLAY_SHM_STRIDE_BYTES, DISPLAY_SHM_TOTAL_BYTES, DISPLAY_SHM_VERSION, DISPLAY_SHM_WIDTH,
};
pub use dmabuf::{
    CamShmHeader, CameraSignalState, DmabufEvent, DmabufPresent, DmabufRegV1, DmabufRegV2,
    DmabufRelease, DmabufStop, CAM_PIXFMT_RGB565_PINGPONG, CAM_SHM_HEADER_SIZE, CAM_SHM_MAGIC,
    CAM_SHM_PROVIDER_MZD_CAM, CAM_SHM_SIGNAL_LOCKED, CAM_SHM_SIGNAL_UNKNOWN,
    CAM_SHM_SIGNAL_WARMING, CAM_SHM_SLOT0_OFFSET, CAM_SHM_SLOT_STRIDE_BYTES, CAM_SHM_TOTAL_BYTES,
    FOURCC_NV12, FOURCC_RG16, FOURCC_YU12, MAX_DMABUF_FDS, PRESENT_FLAG_CAM_SIGNAL,
    PRESENT_FLAG_RIGHT_EDGE_LUMA,
};
pub use hal::{
    calibrate_accel_cm_s2, calibrate_brake_pressure_kpa, calibrate_yaw_rate_deg_s_x10,
    is_valid_gnss_nmea_sentence, tlv_tags, AckStatus, AudioEqDescriptor, AudioEqParam, AudioStream,
    BluetoothDevice, BodyLightingWipersEvent, CapabilitySupport, DrmYieldReason,
    EnergyEconomyEvent, FuelEconomyUnit, GnssFixObservation, GnssFixQuality, GuestStorageBacking,
    GuestStorageInfo, HalAck, HalClient, HalCommand, HalConn, HalEvent, HalFlags, HalFrame,
    HalHello, HalOpcode, HalServer, HudGuidanceSource, HudStatusEvent, IgnitionState,
    InterlockBlock, KeylessDriverEvent, MaintenanceAction, MaintenanceActionKind, MaintenanceEvent,
    MzdHalHdr, NightModePolicy, ParkingSensorsEvent, PowerPhase, PowertrainTelemetry,
    ProtocolError, RadioBand, ReverseSource, SafetyAdasEvent, ShutdownReason, SimInject,
    TimeObservation, TimeSource, UsbBundleInfo, UsbUpdateMode, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleGear, VehicleRegion, VehicleSettingDescriptor,
    VehicleSettingKey, VehicleSettingValue, VehicleWarningsEvent, VideoStandard, VolumeEventOrigin,
    VolumeUiEvent, ADAS_FAULT_ACC_FAIL, ADAS_FAULT_CAM_OVERTEMP, ADAS_FAULT_DRSS_FAIL,
    ADAS_FAULT_PCS_FAIL, ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_SCBS_BLOCKED,
    ADAS_FAULT_SCBS_UNAVAIL, BACKLIGHT_SCALE_MAX_RAMP_MS, BODY_VALID_DOORS, BODY_VALID_FBCM,
    BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD, BSM_RCTA_BSM_BUZZER, BSM_RCTA_BSM_OFF,
    BSM_RCTA_BUZZER, BSM_RCTA_LEFT, BSM_RCTA_OFF, BSM_RCTA_RIGHT, BT_FLAG_DISCOVERABLE,
    BT_FLAG_PAIRABLE, BT_FLAG_READY, DCDC_FLAG_CAPA_DCHRG, DCDC_FLAG_CTL_START,
    DCDC_FLAG_DIR_CNNCT_RLY, DCDC_FLAG_FORCED_TERM, DCDC_FLAG_RSTRT_SWTCH, DOOR_AJAR_DRIVER,
    DOOR_AJAR_PASSENGER, DOOR_AJAR_REAR_LEFT, DOOR_AJAR_REAR_RIGHT, DSC_ACTIVE_ABS,
    DSC_ACTIVE_BRAKE_ASSIST, DSC_ACTIVE_BRAKE_LAMP_REQ, DSC_ACTIVE_DSC, DSC_ACTIVE_TCS,
    DYNAMICS_INVALID_I16, DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL,
    DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, EEM_VALID_BATT_SOC, EEM_VALID_CLUSTER_AVG,
    EEM_VALID_CYL_DEACT, EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP,
    EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_FLOW, EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN,
    EEM_VALID_ISTOP_READINESS, EEM_VALID_ISTOP_STATE, EEM_VALID_OIL_DETERIOR, EEM_VALID_PULSES,
    EEM_VALID_REGEN_EQUIP, EEM_VALID_UNITS, EXT_LAMP_FRONT_FOG, EXT_LAMP_HEADLIGHT_FAULT,
    EXT_LAMP_HIGH_BEAM, EXT_LAMP_PARK, EXT_LAMP_REAR_FOG, EXT_LAMP_STOP, GNSS_VALID_ALT,
    GNSS_VALID_GEOID, GNSS_VALID_HDOP, GNSS_VALID_HEADING, GNSS_VALID_POS, GNSS_VALID_SPEED,
    GNSS_VALID_UTC, GUEST_CAP_BOOT_UI, GUEST_CAP_BT_PAIRING_EVENTS, GUEST_CAP_EXTENDED_TELEMETRY,
    GUEST_CAP_REVERSE_RENDER, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, HUD_TYPE_J78_WINDSHIELD,
    HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER,
    HUD_VALID_TSR, HUD_VALID_TYPE, ISTOP_FLAG_DENY_AC, ISTOP_FLAG_DENY_BATT, ISTOP_FLAG_DENY_BRAKE,
    ISTOP_FLAG_DENY_DPF, ISTOP_FLAG_DENY_KEY_CABIN, ISTOP_FLAG_DENY_NRANGE, ISTOP_FLAG_DENY_STEER,
    ISTOP_FLAG_HEC_AVG_RESET, ISTOP_FLAG_LAMP_AMBER, ISTOP_FLAG_LAMP_GREEN, ISTOP_FLAG_PT_READY,
    ISTOP_FLAG_READY, KEYLESS_START_KEY_UNSEEN, KEYLESS_VALID_DSM_MEMORY, KEYLESS_VALID_START_KEY,
    KEYLESS_VALID_STATUS, KEY_FLAG_BATTERY_LOW, KEY_FLAG_BUZZER, KEY_FLAG_GREEN,
    KEY_FLAG_NOT_FOUND, KEY_FLAG_POWER_NOT_OFF, KEY_FLAG_SYSTEM_CHECK,
    MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_AVG_FUEL, MAINT_ACTION_RESET_OIL_CHANGE,
    MAINT_ACTION_RESET_OIL_DETERIORATION, MAINT_ACTION_RESET_SCHEDULED_MAINT,
    MAINT_ACTION_RESET_TIRE_ROTATION, MAINT_ACTION_SET_OIL_MONITOR_MODE,
    MAINT_ACTION_SET_SCHEDULED_DIST, MAINT_ACTION_SET_SCHEDULED_PERIOD, MAINT_SCHED_DIST_MAX,
    MAINT_SCHED_PERIOD_INACTIVE, MAINT_VALID_FIXED_SCHED_INHIBIT, MAINT_VALID_FUEL_TYPE,
    MAINT_VALID_MAINT_WRENCH, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
    MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OIL_LEVEL_MONITOR,
    MAINT_VALID_OIL_LEVEL_SENS_WARN, MAINT_VALID_OLS_VARIANT, MAX_GNSS_NMEA_SENTENCES,
    MAX_GNSS_NMEA_SENTENCE_BYTES, MZD_HAL_HDR_SIZE, MZD_HAL_MAGIC_VER, OCCUPANT_AIRBAG_WARN,
    OCCUPANT_BUCKLE_DRIVER, OCCUPANT_BUCKLE_PASSENGER, OCCUPANT_CRASH_FUEL_CUTOFF,
    OCCUPANT_DEPLOY_FRONT, OCCUPANT_DEPLOY_REAR, PARKING_STATUS_ACTIVE, PARKING_STATUS_DISP_REQ,
    PARKING_STATUS_ERROR, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, PT_VALID_ACCEL_PEDAL,
    PT_VALID_AMBIENT_TEMP, PT_VALID_BARO_KPA, PT_VALID_CAN_BATTERY_MV, PT_VALID_COOLANT_TEMP,
    PT_VALID_EPAS_POWER, PT_VALID_FUEL_LEVEL, PT_VALID_ODOMETER_KM, PT_VALID_PCM_SPEED,
    PT_VALID_RPM, PT_VALID_STEERING_TORQUE, SAFETY_VALID_BSM, SAFETY_VALID_CCM, SAFETY_VALID_DSC,
    SAFETY_VALID_RCM, SAFETY_VALID_SCBS, SAFETY_VALID_SMARTBRAKE, SAFETY_VALID_TPMS,
    TIME_FLAG_HAS_DST_OFFSET, TIME_FLAG_HAS_UNCERTAINTY, TIME_FLAG_HAS_UTC_OFFSET, TIME_FLAG_VALID,
    TURN_HAZARD_ESS, TURN_HAZARD_HAZARD, TURN_HAZARD_LEFT, TURN_HAZARD_RIGHT,
    USB_BUNDLE_FLAG_CAN_INSTALL, USB_BUNDLE_FLAG_HAS_INITRAMFS, USB_BUNDLE_FLAG_PRESENT,
    VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
    VEHICLE_CLOCK_GRT_SNA, VEHICLE_CLOCK_IG_TIMER_SNA, VEHICLE_CLOCK_POWER_MODE_SNA,
    VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF02, VEH_CAP_BLK_BF03, VEH_CAP_BLK_BF04, VEH_CAP_BLK_BF05,
    VEH_CAP_BLK_BF06, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF08, VEH_CAP_BLK_BF09, VEH_CAP_BLK_BF10,
    VEH_CAP_BLK_BF11_P1, VEH_CAP_BLK_BF11_P2, VEH_CAP_BLK_C103, VEH_CAP_BLK_C104,
    VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AA_OEM, VEH_CAP_FEAT_AUTO_LIGHT_OFF,
    VEH_CAP_FEAT_BISG, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_CARPLAY_OEM,
    VEH_CAP_FEAT_DRIVER_ID_UI, VEH_CAP_FEAT_FSC_LKA, VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP,
    VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS, VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW,
    VEH_CAP_FEAT_TOP_VIEW, WARN_ACTIVE_BONNET, WARN_AFTER_RUN_COOL, WARN_AWD_4X4,
    WARN_BATTERY_CHARGING, WARN_BITS_MASK_0102, WARN_BITS_MASK_0106, WARN_BITS_MASK_0143,
    WARN_BITS_MASK_0157, WARN_BITS_MASK_0158, WARN_BMS, WARN_BRAKE_SW_FAIL, WARN_COOLANT_TEMP_HIGH,
    WARN_DPF, WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC, WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE,
    WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG, WARN_GLOWPLUG, WARN_LOW_FUEL,
    WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL, WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE,
    WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL, WARN_RUNFLAT, WARN_SEDIMENT, WARN_SRC_0102,
    WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
pub use hal::{TunerState, GUEST_CAP_TUNER_STATE};
pub use input::{
    CarKey, InputClient, InputKind, InputPhase, InputServer, MzdInputEvent, RotaryId,
    INPUT_FLAG_REPEAT, INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK,
    INPUT_FLAG_WAKE_CONSUMED,
};
pub use layer1_ext::{
    hud_brightness_pct_to_step, hud_brightness_pct_to_step_checked, hud_brightness_step_to_pct,
    hud_brightness_step_to_wire, hud_brightness_wire_to_step, BtPairingEndReason, DisplayPowerMode,
    AUDIO_FLAG_HAS_OUTPUT_READY, AUDIO_FLAG_OUTPUT_READY, BT_BOND_FLAG_CONNECTED,
    BT_BOND_FLAG_REPAIRED, HUD_BRIGHTNESS_STEP_MAX, HUD_BRIGHTNESS_STEP_MIN,
    HUD_BRIGHTNESS_WIRE_MAX, POWER_FLAG_HAS_DISPLAY_MODE, VEH_SETTING_DESC_FLAG_HAS_BOUNDS,
};
pub use shm::{
    MzdFlags, MzdStateShm, StateShmReader, StateShmWriter, StateSnapshot, MZD_STATE_MAGIC,
    MZD_STATE_SIZE, MZD_STATE_VERSION,
};
pub use tlv::{align4, push_tlv, push_tlv_str, TlvError, TlvIter, TLV_HDR_LEN};
