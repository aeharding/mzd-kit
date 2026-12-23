// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure API-level `/run/mzd/*` mock server for `mzd-vm` (`PROTOCOL_V1`).
//!
//! Implements the normalized `/run/mzd/{state.shm,camera.shm,input.sock,hal.sock,healthy}` contract
//! directly using `mzd-protocol` single-source-of-truth constants and helpers — with ZERO Mazda
//! hardware normalization quirks (no VIP SPI framing, no 180 ms VIP reverse debounce, no 500 ms TAU
//! boot burst filter, no 6 s crank-sag ACC debounce, no LVDS PWM curves).
//!
//! Verified in CI against real trace-driven `mzdd-core` by the `mzd-conformance` test suite.

use crate::cam_shm::{CAM_SHM_SIM_FPS_X10, CAM_SHM_SIM_H, CAM_SHM_SIM_W, CameraShmPublisher};
use crate::render::cached_camera_shm_rgb565;
use mzd_protocol::{
    AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD, AckStatus, AudioEqParam, AudioStream,
    BATTERY_FRESH_TTL_MS, BODY_VALID_DOORS, BODY_VALID_FBCM, BODY_VALID_LIGHTS_WIPERS,
    BODY_VALID_STOP_HAZARD, BOOT_PROMPT_YIELD_TIMEOUT_MS, BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN,
    BluetoothDevice, BodyLightingWipersEvent, CAM_SHM_FILE, CAM_SHM_SIGNAL_LOCKED,
    CAM_SHM_SIGNAL_UNKNOWN, CameraSignalState, CapabilitySupport, DCDC_FLAG_CTL_START,
    DRM_YIELD_TIMEOUT_MS, DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL,
    DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, DrmYieldReason, EEM_VALID_CLUSTER_AVG,
    EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_BARS,
    EEM_VALID_IELOOP_FLOW, EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN, EEM_VALID_REGEN_EQUIP,
    EEM_VALID_UNITS, EnergyEconomyEvent, GUEST_CAP_BOOT_UI, GUEST_CAP_EXTENDED_TELEMETRY,
    GUEST_CAP_REVERSE_RENDER, GUEST_QUIESCE_BUDGET_MS, GnssFixObservation, GuestStorageBacking,
    GuestStorageInfo, HAL_SOCK_FILE, HEALTHY_FILE, HUD_OWNER_NONE, HUD_TYPE_J78_WINDSHIELD,
    HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER,
    HUD_VALID_TYPE, HalAck, HalCommand, HalConn, HalEvent, HalFrame, HalHello, HalServer,
    HudGuidanceSource, HudStatusEvent, INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM,
    INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED, INPUT_SOCK_FILE, ISTOP_FLAG_HEC_AVG_RESET,
    IgnitionState, InputKind, InputPhase, InputServer, InterlockBlock, KEYLESS_START_KEY_UNSEEN,
    KEYLESS_VALID_STATUS, KeylessDriverEvent, MAINT_VALID_FUEL_TYPE, MAINT_VALID_MAINT_WRENCH,
    MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT, MAINT_VALID_OIL_DTR_RESET_ECHO,
    MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OLS_VARIANT, MAX_PLAUSIBLE_BATTERY_MV,
    MIN_SAFE_BATTERY_MV, MaintenanceActionKind, MaintenanceEvent, MzdFlags, MzdInputEvent,
    NightModePolicy, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, PROMPT_MIN_VOLUME,
    ParkingSensorsEvent, PowerPhase, PowertrainTelemetry, ProtocolError, RadioBand, ReverseSource,
    SAFETY_VALID_BSM, SAFETY_VALID_CCM, SAFETY_VALID_DSC, SAFETY_VALID_RCM, SAFETY_VALID_SCBS,
    SAFETY_VALID_SMARTBRAKE, SAFETY_VALID_TPMS, STATE_SHM_FILE, STICKY_LATCH_MS, SafetyAdasEvent,
    ShutdownReason, SimInject, StateShmWriter, StateSnapshot, TimeObservation, TimeSource,
    UsbBundleInfo, UsbUpdateMode, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF10,
    VEH_CAP_BLK_C103, VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101,
    VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_HUD_ACTIVE,
    VEH_CAP_FEAT_IELOOP, VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleGear, VehicleRegion, VehicleSettingDescriptor,
    VehicleSettingKey, VehicleSettingValue, VehicleWarningsEvent, VideoStandard, VolumeEventOrigin,
    VolumeUiEvent, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158,
    brightness_step_to_percent, endpoint_path,
};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const MAX_HAL_CLIENTS: usize = 16;
/// Simulated NTSC Backup Camera publish cadence (`33 ms` ≈ `30 fps`) into `/run/mzd/camera.shm`.
const CAM_SHM_FRAME_INTERVAL_MS: u64 = 33;
/// Post-Reverse warm camera coast window (`500 ms`): mirrors real `mzd-cam` warm camera power so
/// `camera.shm` keeps publishing smoothly across a Guest's ~250 ms Reverse -> Home exit crossfade
/// instead of flashing black (`active = 0`) on the exact millisecond Reverse toggles off.
pub const CAM_SHM_POST_REVERSE_COAST_MS: u64 = 500;

/// Startup configuration for [`SimServerHandle::start_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimServerOptions {
    /// Initial amplifier trim advertised in `HalHello` / `EvtAudio` (`true` = Bose, `false` = Standard).
    pub bose_amp: bool,
}

impl Default for SimServerOptions {
    fn default() -> Self {
        Self { bose_amp: true }
    }
}

/// Handle to a running virtual CMU `PROTOCOL_V1` API-level mock thread.
/// Automatically signals clean stop and joins on `Drop`.
pub struct SimServerHandle {
    run_dir: PathBuf,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SimServerHandle {
    /// Start the virtual CMU mock bound to `run_dir` (`state.shm`, `hal.sock`, `input.sock`).
    pub fn start(run_dir: &Path) -> io::Result<Self> {
        Self::start_with_options(
            run_dir,
            Arc::new(AtomicU64::new(0)),
            SimServerOptions::default(),
        )
    }

    /// Start the virtual CMU mock with an injectable monotonic clock offset (for deterministic
    /// conformance testing of watchdog and sticky-latch deadlines without wall-clock sleeps).
    pub fn start_with_clock(run_dir: &Path, clock_offset_ms: Arc<AtomicU64>) -> io::Result<Self> {
        Self::start_with_options(run_dir, clock_offset_ms, SimServerOptions::default())
    }

    /// Start the virtual CMU mock with explicit clock offset and [`SimServerOptions`].
    pub fn start_with_options(
        run_dir: &Path,
        clock_offset_ms: Arc<AtomicU64>,
        opts: SimServerOptions,
    ) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        let _ = fs::set_permissions(run_dir, fs::Permissions::from_mode(0o750));

        let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
        let cam_shm_path = endpoint_path(run_dir, CAM_SHM_FILE);
        let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
        let input_path = endpoint_path(run_dir, INPUT_SOCK_FILE);

        let st = ApiMockState::new_with_options(run_dir.to_path_buf(), opts);
        let initial = st.snapshot(0);
        let shm_writer = StateShmWriter::create(&shm_path, &initial)?;
        let cam_shm = CameraShmPublisher::create(&cam_shm_path)?;
        let hal_server = HalServer::bind(&hal_path)?;
        let input_server = InputServer::bind(&input_path)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("mzd-vm-sim".to_string())
            .spawn(move || {
                run_sim_loop(
                    st,
                    shm_writer,
                    cam_shm,
                    hal_server,
                    input_server,
                    stop_bg,
                    clock_offset_ms,
                );
            })?;

        Ok(Self {
            run_dir: run_dir.to_path_buf(),
            stop,
            join: Some(join),
        })
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for SimServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ClientSlot {
    id: u64,
    conn: HalConn,
    peer_pid: Option<libc::pid_t>,
    extended_telemetry_opt_in: bool,
}

struct StepEvents {
    broadcast_hello: bool,
    broadcast: Vec<HalEvent>,
    unicast: Vec<HalEvent>,
    input: Vec<MzdInputEvent>,
    healthy_state: Option<bool>,
}

impl StepEvents {
    fn new() -> Self {
        Self {
            broadcast_hello: false,
            broadcast: Vec::new(),
            unicast: Vec::new(),
            input: Vec::new(),
            healthy_state: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimDrmMode {
    Off,
    Reverse,
    BootPrompt,
}

/// Pure API-level state implementing the normalized `/run/mzd/*` contract.
struct ApiMockState {
    run_dir: PathBuf,
    region: VehicleRegion,

    // Power & battery
    acc_on: bool,
    ignition: IgnitionState,
    battery_mv: Option<u16>,
    battery_ts_ms: Option<u64>,
    prewake_active: bool,
    stealth_dark: bool,
    quiescing: bool,
    power_hold_active: bool,
    power_phase: PowerPhase,

    // Reverse & camera
    reverse_gpio: bool,
    reverse_vip: bool,
    reverse_sim: bool,
    reverse_source: ReverseSource,
    gear: VehicleGear,
    prev_non_reverse_gear: VehicleGear,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    parking_brake: bool,
    cam_signal: CameraSignalState,
    cam_standard: VideoStandard,
    cam_power_good: bool,

    // Display
    day_pct: u8,
    night_pct: u8,
    backlight_scale_pct: u8,
    backlight_scale_owner_id: Option<u64>,
    night_policy: NightModePolicy,
    can_night_mode: bool,
    dimmer_level: u8,
    screen_off: bool,
    scrim_alpha: u8,
    auto_off_timeout_s: u16,
    wake_for_nav: bool,
    last_wake: Option<String>,

    // Audio
    bose_amp: bool,
    media_vol: u8,
    nav_vol: u8,
    call_vol: u8,
    music_muted: bool,
    nav_active: bool,
    voice_active: bool,
    call_active: bool,
    chime_active: bool,
    volume_hud_hold: bool,
    sticky_stream: Option<(AudioStream, u64)>,
    eq: BTreeMap<AudioEqParam, i8>,

    // Tuner
    tuner_band: RadioBand,
    tuner_freq_khz: u32,
    tuner_station: Option<String>,
    tuner_radio_text: Option<String>,
    tuner_signal: u8,
    tuner_stereo: bool,

    // Bluetooth & coex
    bt_adapter_name: String,
    bt_discoverable: bool,
    bt_pairable: bool,
    bt_remaining_s: u16,
    bt_pairing_deadline_ms: Option<u64>,
    bt_devices: Vec<BluetoothDevice>,
    requested_wifi_priority: bool,
    effective_wifi_priority: bool,

    // Guest lifecycle & Reverse/BootPrompt DRM handover state machine
    boot_phase: u8,
    primary_guest_id: Option<u64>,
    primary_guest_pid: Option<libc::pid_t>,
    guest_ready: bool,
    reverse_render_opt_out: bool,
    boot_ui_opt_out: bool,
    guest_drm_yielded: bool,
    guest_last_heartbeat_ms: Option<u64>,
    drm_yield_deadline_ms: Option<u64>,
    boot_prompt_yield_deadline_ms: Option<u64>,
    drm_mode: SimDrmMode,
    usb_bundle: Option<UsbBundleInfo>,
    dismissed_bundle_key: Option<String>,

    // Flight log, normalized time observations, powertrain telemetry, vehicle settings & HUD
    flight_entries: Vec<String>,
    time_observations: BTreeMap<TimeSource, TimeObservation>,
    powertrain: PowertrainTelemetry,
    gnss_fix: Option<GnssFixObservation>,
    energy_economy: EnergyEconomyEvent,
    maintenance: MaintenanceEvent,
    keyless_driver: KeylessDriverEvent,
    body_lighting_wipers: BodyLightingWipersEvent,
    safety_adas: SafetyAdasEvent,
    vehicle_capabilities: VehicleCapabilitiesEvent,
    parking_sensors: ParkingSensorsEvent,
    vehicle_dynamics: VehicleDynamicsEvent,
    hud_status: HudStatusEvent,
    vehicle_warnings: VehicleWarningsEvent,
    vehicle_clock: VehicleClockEvent,
    has_hud: bool,
    hud_owner: Option<HudGuidanceSource>,
    hud_nav_owner_client_id: Option<u64>,
    vehicle_settings: BTreeMap<VehicleSettingKey, VehicleSettingValue>,
    input_seq: u32,
}

fn default_sim_vehicle_clock() -> VehicleClockEvent {
    // Realistic parked US 2016 Mazda3 baseline matching live 0x0123 0xC000 / 0xBF00 captures.
    VehicleClockEvent {
        observed_mono_ms: 0,
        global_real_time_ds: 0xc060_bc3b,
        ig_on_timer_s: 20,
        flags: VEHICLE_CLOCK_FLAG_HAS_GRT
            | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
            | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
        power_mode_raw: 6,
    }
}

fn default_sim_vehicle_capabilities(bose_amp: bool) -> VehicleCapabilitiesEvent {
    let mut feat = VEH_CAP_FEAT_BSM
        | VEH_CAP_FEAT_IELOOP
        | VEH_CAP_FEAT_HUD_ACTIVE
        | VEH_CAP_FEAT_MRCC_PCS
        | VEH_CAP_FEAT_AUTO_LIGHT_OFF
        | VEH_CAP_FEAT_LHD;
    if bose_amp {
        feat |= VEH_CAP_FEAT_BOSE;
    }
    VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF05
            | VEH_CAP_BLK_BF07
            | VEH_CAP_BLK_BF10
            | VEH_CAP_BLK_C103
            | VEH_CAP_BLK_C104
            | VEH_CAP_BLK_HEC_0134
            | VEH_CAP_BLK_WIPER_0101,
        feature_flags: feat,
        vehicle_type: 0x0036,
        tire_circumference_mm: 1981,
        brand: 0x07,
        body_style: 0x13,
        fuel_capability: 0,
        gearbox_type: 0x02,
        amp_type: if bose_amp { 2 } else { 0 },
        bsm_type: 2,
        regen_type: 2,
        pcs_mrcc_type: 7,
        psm_type: 0,
        hud_type: 0,
        destination_region: 0,
        drive_type: 0,
    }
}

fn default_sim_parking_sensors() -> ParkingSensorsEvent {
    ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
        ..ParkingSensorsEvent::default()
    }
}

fn default_sim_vehicle_dynamics() -> VehicleDynamicsEvent {
    VehicleDynamicsEvent {
        valid_mask: DYNAMICS_VALID_YAW
            | DYNAMICS_VALID_LONG_ACCEL
            | DYNAMICS_VALID_BRAKE_PRESSURE
            | DYNAMICS_VALID_LAT_ACCEL,
        yaw_rate_sum_raw: 10_235,
        long_accel_raw: 4000,
        brake_pressure_raw: 152,
        lat_accel_raw: 4000,
        yaw_rate_deg_s_x10: 0,
        lat_accel_cm_s2: 0,
        long_accel_cm_s2: 0,
        brake_pressure_kpa: -19,
        yaw_sample_count: 5,
        long_accel_qf: 3,
        brake_pressure_qf: 3,
        lat_accel_qf: 3,
    }
}

fn default_sim_hud_status() -> HudStatusEvent {
    HudStatusEvent {
        valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_ACTIVE | HUD_VALID_TYPE | HUD_VALID_OWNER,
        equipped: 1,
        active: 1,
        hud_type: HUD_TYPE_MONO_COMBINER,
        owner: HUD_OWNER_NONE,
        tsr_status: 0,
        tsr_mode: 0,
    }
}

fn default_sim_vehicle_warnings() -> VehicleWarningsEvent {
    VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158,
        ..VehicleWarningsEvent::default()
    }
}

fn default_sim_energy_economy() -> EnergyEconomyEvent {
    // Realistic US 2016 Mazda3 Grand Touring: i-ELOOP equipped (`regen_type = 2`), no i-stop
    // (`fuel_type = 1`), `0x0153` DC-DC active (`ctl_start = true`, `dir_rly = false` EDLC active,
    // `dcdc_out_u_rq = 160`, `dcdc_soc_chrg_over_u_rq = 31` full 25 V regen unlocked).
    EnergyEconomyEvent {
        valid_mask: EEM_VALID_CLUSTER_AVG
            | EEM_VALID_UNITS
            | EEM_VALID_IELOOP_BARS
            | EEM_VALID_IELOOP_TOTALS
            | EEM_VALID_IELOOP_FLOW
            | EEM_VALID_IELOOP_WARN
            | EEM_VALID_EQUIP_FLAGS
            | EEM_VALID_DCDC
            | EEM_VALID_REGEN_EQUIP
            | EEM_VALID_FUEL_EQUIP,
        cluster_avg_fuel_raw: 793,
        elec_load_iel_raw: 420,
        cap_charge_bar_lvl: 4,
        cap_to_elec_active: 1,
        energy_flow_state: 1,
        cap_soc_level: 5,
        cap_soc_pct_warn: 72,
        dist_unit_cfg: 2,
        fuel_unit_cfg: 1,
        regen_type: 2,
        fuel_type: 1,
        dcdc_flags: DCDC_FLAG_CTL_START,
        dcdc_out_u_rq: 160,
        dcdc_soc_chrg_over_u_rq: 31,
        regen_ctl_stat: 1,
        ..EnergyEconomyEvent::default()
    }
}

fn default_sim_maintenance() -> MaintenanceEvent {
    MaintenanceEvent {
        valid_mask: MAINT_VALID_OIL_DTR_PCT | MAINT_VALID_FUEL_TYPE | MAINT_VALID_OLS_VARIANT,
        oil_deterioration_pct: 80,
        fuel_type: 1,
        ols_variant: 1,
        ..MaintenanceEvent::default()
    }
}

fn default_sim_keyless_driver() -> KeylessDriverEvent {
    // Realistic parked Mazda3 GT: 0x0105 SmartKey status observed, 0x0176 Eng_StartKey unseen.
    KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_STATUS,
        engine_start_key: KEYLESS_START_KEY_UNSEEN,
        ..KeylessDriverEvent::default()
    }
}

fn default_sim_body_lighting_wipers() -> BodyLightingWipersEvent {
    // All 4 cabin doors closed, exterior lamps/wipers idle, zero fluid/oil warnings.
    BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS
            | BODY_VALID_LIGHTS_WIPERS
            | BODY_VALID_STOP_HAZARD
            | BODY_VALID_FBCM,
        ..BodyLightingWipersEvent::default()
    }
}

fn default_sim_safety_adas() -> SafetyAdasEvent {
    // Healthy parked Mazda3 GT: PAD=2, OCS=1, BSM=1, RCTA=1, SCBS=1, belts unbuckled, 0 faults.
    SafetyAdasEvent {
        valid_mask: SAFETY_VALID_RCM
            | SAFETY_VALID_BSM
            | SAFETY_VALID_TPMS
            | SAFETY_VALID_DSC
            | SAFETY_VALID_SCBS
            | SAFETY_VALID_SMARTBRAKE
            | SAFETY_VALID_CCM,
        ocs_status: 1,
        pad_ind: 2,
        bsm_status: 1,
        rcta_status: 1,
        scbs_status: 1,
        ..SafetyAdasEvent::default()
    }
}

const SIM_HUD_BASE_SETTINGS: [(VehicleSettingKey, VehicleSettingValue); 5] = [
    (VehicleSettingKey::HudHeight, VehicleSettingValue::Int(0)),
    (
        VehicleSettingKey::HudBrightness,
        VehicleSettingValue::Int(0),
    ),
    (
        VehicleSettingKey::HudActive,
        VehicleSettingValue::Bool(true),
    ),
    (
        VehicleSettingKey::HudAutoBrightness,
        VehicleSettingValue::Bool(true),
    ),
    (
        VehicleSettingKey::HudCalibration,
        VehicleSettingValue::Int(0),
    ),
];

const SIM_HUD_ALL_KEYS: [VehicleSettingKey; 6] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
    VehicleSettingKey::HudTilt,
];

fn default_sim_vehicle_settings() -> BTreeMap<VehicleSettingKey, VehicleSettingValue> {
    let mut m = BTreeMap::new();
    // Mirrors a real 2016 Mazda3 Grand Touring (AT6 + Mono ADD HUD; BsmEnabled/HudTilt/DRL/AFS absent).
    m.insert(
        VehicleSettingKey::WalkAwayLock,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::ThreeBlinkTurnSignal,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::AutoHeadlightSensitivity,
        VehicleSettingValue::Int(2),
    );
    m.insert(VehicleSettingKey::HudHeight, VehicleSettingValue::Int(0));
    m.insert(
        VehicleSettingKey::InteriorLightTimeoutSec,
        VehicleSettingValue::Int(15),
    );
    m.insert(
        VehicleSettingKey::AutoRelockTimeSec,
        VehicleSettingValue::Int(60),
    );
    m.insert(
        VehicleSettingKey::RainSensingWipers,
        VehicleSettingValue::Bool(true),
    );
    m.insert(VehicleSettingKey::DoorLockMode, VehicleSettingValue::Int(2));
    m.insert(
        VehicleSettingKey::HudBrightness,
        VehicleSettingValue::Int(0),
    );
    m.insert(
        VehicleSettingKey::InteriorLightDoorOpenMin,
        VehicleSettingValue::Int(30),
    );
    m.insert(
        VehicleSettingKey::HeadlightOffTimerSec,
        VehicleSettingValue::Int(120),
    );
    m.insert(
        VehicleSettingKey::KeylessUnlockMode,
        VehicleSettingValue::Int(0),
    );
    m.insert(
        VehicleSettingKey::KeylessBeepVolume,
        VehicleSettingValue::Int(2),
    );
    m.insert(
        VehicleSettingKey::TurnSignalVolume,
        VehicleSettingValue::Int(1),
    );
    m.insert(
        VehicleSettingKey::HeadlightOnWarningVol,
        VehicleSettingValue::Int(2),
    );
    m.insert(VehicleSettingKey::BsmVolume, VehicleSettingValue::Int(2));
    m.insert(
        VehicleSettingKey::FuelTripASync,
        VehicleSettingValue::Bool(false),
    );
    m.insert(
        VehicleSettingKey::HighBeamControl,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::LdwsAlertSound,
        VehicleSettingValue::Int(0),
    );
    m.insert(VehicleSettingKey::LdwsVolume, VehicleSettingValue::Int(1));
    m.insert(
        VehicleSettingKey::HudActive,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::HudAutoBrightness,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::HudCalibration,
        VehicleSettingValue::Int(0),
    );
    m.insert(
        VehicleSettingKey::DistanceUnitMiles,
        VehicleSettingValue::Bool(true),
    );
    m.insert(
        VehicleSettingKey::TempUnitFahrenheit,
        VehicleSettingValue::Bool(true),
    );
    m
}

impl ApiMockState {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(run_dir: PathBuf) -> Self {
        Self::new_with_options(run_dir, SimServerOptions::default())
    }

    fn new_with_options(run_dir: PathBuf, opts: SimServerOptions) -> Self {
        let mut eq = BTreeMap::new();
        for p in AudioEqParam::ALL {
            if p.is_supported_on(opts.bose_amp) {
                eq.insert(p, p.default_value());
            }
        }
        Self {
            run_dir,
            region: VehicleRegion::NorthAmerica,
            acc_on: true,
            ignition: IgnitionState::Run,
            battery_mv: Some(12_600),
            battery_ts_ms: Some(0),
            prewake_active: false,
            stealth_dark: false,
            quiescing: false,
            power_hold_active: true,
            power_phase: PowerPhase::Running,
            reverse_gpio: false,
            reverse_vip: false,
            reverse_sim: false,
            reverse_source: ReverseSource::Sim,
            gear: VehicleGear::Park,
            prev_non_reverse_gear: VehicleGear::Park,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            parking_brake: true,
            cam_signal: CameraSignalState::Unknown,
            cam_standard: VideoStandard::Ntsc,
            cam_power_good: true,
            day_pct: 50,
            night_pct: 50,
            backlight_scale_pct: 100,
            backlight_scale_owner_id: None,
            night_policy: NightModePolicy::Auto,
            can_night_mode: false,
            dimmer_level: 7,
            screen_off: false,
            scrim_alpha: 0,
            auto_off_timeout_s: 0,
            wake_for_nav: true,
            last_wake: None,
            bose_amp: opts.bose_amp,
            media_vol: 24,
            nav_vol: 28,
            call_vol: 30,
            music_muted: false,
            nav_active: false,
            voice_active: false,
            call_active: false,
            chime_active: false,
            volume_hud_hold: false,
            sticky_stream: None,
            eq,
            tuner_band: RadioBand::Fm,
            tuner_freq_khz: 89_900,
            tuner_station: Some("MZD-FM".to_string()),
            tuner_radio_text: None,
            tuner_signal: 85,
            tuner_stereo: true,
            bt_adapter_name: "Mazda mzd-vm".to_string(),
            bt_discoverable: false,
            bt_pairable: false,
            bt_remaining_s: 0,
            bt_pairing_deadline_ms: None,
            bt_devices: Vec::new(),
            requested_wifi_priority: false,
            effective_wifi_priority: false,
            boot_phase: 1,
            primary_guest_id: None,
            primary_guest_pid: None,
            guest_ready: false,
            reverse_render_opt_out: false,
            boot_ui_opt_out: false,
            guest_drm_yielded: false,
            guest_last_heartbeat_ms: None,
            drm_yield_deadline_ms: None,
            boot_prompt_yield_deadline_ms: None,
            drm_mode: SimDrmMode::Off,
            usb_bundle: None,
            dismissed_bundle_key: None,
            flight_entries: vec!["[       0ms] [boot] mzd-vm API mock ready".to_string()],
            time_observations: BTreeMap::new(),
            powertrain: PowertrainTelemetry::default(),
            gnss_fix: None,
            energy_economy: default_sim_energy_economy(),
            maintenance: default_sim_maintenance(),
            keyless_driver: default_sim_keyless_driver(),
            body_lighting_wipers: default_sim_body_lighting_wipers(),
            safety_adas: default_sim_safety_adas(),
            vehicle_capabilities: default_sim_vehicle_capabilities(opts.bose_amp),
            parking_sensors: default_sim_parking_sensors(),
            vehicle_dynamics: default_sim_vehicle_dynamics(),
            hud_status: default_sim_hud_status(),
            vehicle_warnings: default_sim_vehicle_warnings(),
            vehicle_clock: default_sim_vehicle_clock(),
            has_hud: true,
            hud_owner: None,
            hud_nav_owner_client_id: None,
            vehicle_settings: default_sim_vehicle_settings(),
            input_seq: 0,
        }
    }

    fn log(&mut self, now_ms: u64, cat: &str, msg: &str) {
        if self.flight_entries.len() >= 256 {
            self.flight_entries.remove(0);
        }
        self.flight_entries
            .push(format!("[{now_ms:>8}ms] [{cat}] {msg}"));
    }

    fn is_reverse(&self) -> bool {
        self.reverse_gpio || self.reverse_vip || self.reverse_sim
    }

    fn is_drm_failover(&self) -> bool {
        self.drm_mode != SimDrmMode::Off
    }

    fn bundle_fingerprint(info: &UsbBundleInfo) -> String {
        if !info.sha256.is_empty() {
            info.sha256.clone()
        } else {
            format!("{}::{}", info.name, info.bundle_dir)
        }
    }

    fn current_bundle_key(&self) -> Option<String> {
        self.usb_bundle.as_ref().map(Self::bundle_fingerprint)
    }

    fn is_boot_prompt_eligible(&self) -> bool {
        if self.boot_ui_opt_out
            || self.is_reverse()
            || !self.acc_on
            || self.quiescing
            || self.stealth_dark
            || self.speed_kph_x10 > 0
        {
            return false;
        }
        let Some(ref info) = self.usb_bundle else {
            return false;
        };
        if !info.present {
            return false;
        }
        let fp = Self::bundle_fingerprint(info);
        self.dismissed_bundle_key.as_deref() != Some(fp.as_str())
    }

    fn effective_night_mode(&self) -> bool {
        match self.night_policy {
            NightModePolicy::Auto => self.can_night_mode,
            NightModePolicy::Day => false,
            NightModePolicy::Night => true,
        }
    }

    fn effective_screen_off(&self) -> bool {
        (self.screen_off || self.stealth_dark) && !self.is_reverse()
    }

    fn effective_backlight_pct(&self) -> u8 {
        if self.effective_screen_off() {
            return 0;
        }
        let base = if self.effective_night_mode() {
            self.night_pct
        } else {
            self.day_pct
        };
        if self.is_reverse() {
            base.max(25)
        } else {
            base
        }
    }

    fn max_volume(&self) -> u8 {
        if self.bose_amp {
            AMP_MAX_VOLUME_BOSE
        } else {
            AMP_MAX_VOLUME_STANDARD
        }
    }

    fn active_stream(&self) -> AudioStream {
        if self.call_active {
            AudioStream::Call
        } else if self.voice_active {
            AudioStream::Voice
        } else if self.nav_active {
            AudioStream::Nav
        } else if self.chime_active {
            AudioStream::Chime
        } else {
            AudioStream::Media
        }
    }

    fn latched_stream(&self, now_ms: u64) -> AudioStream {
        let active = self.active_stream();
        if active != AudioStream::Media {
            return active;
        }
        if let Some((s, until)) = self.sticky_stream
            && (now_ms < until || self.volume_hud_hold)
        {
            return s;
        }
        AudioStream::Media
    }

    fn stream_volume(&self, stream: AudioStream) -> u8 {
        match stream {
            AudioStream::Media => self.media_vol,
            AudioStream::Nav | AudioStream::Chime => self.nav_vol,
            AudioStream::Voice | AudioStream::Call => self.call_vol,
        }
    }

    fn set_stream_volume_clamped(&mut self, stream: AudioStream, level: u8) -> u8 {
        let max = self.max_volume();
        let min = if stream == AudioStream::Media {
            0
        } else {
            PROMPT_MIN_VOLUME
        };
        let clamped = level.clamp(min, max);
        match stream {
            AudioStream::Media => self.media_vol = clamped,
            AudioStream::Nav | AudioStream::Chime => self.nav_vol = clamped,
            AudioStream::Voice | AudioStream::Call => self.call_vol = clamped,
        }
        clamped
    }

    fn is_muted_for_state(&self) -> bool {
        self.stealth_dark || (self.music_muted && self.active_stream() == AudioStream::Media)
    }

    fn is_ducked(&self) -> bool {
        self.active_stream() != AudioStream::Media
    }

    fn is_battery_fresh(&self, now_ms: u64) -> bool {
        match (self.battery_mv, self.battery_ts_ms) {
            (Some(_), Some(ts)) => now_ms.saturating_sub(ts) <= u64::from(BATTERY_FRESH_TTL_MS),
            _ => false,
        }
    }

    fn volume_ui_event(
        &self,
        display_stream: AudioStream,
        now_ms: u64,
        user_initiated: bool,
        event_origin: VolumeEventOrigin,
    ) -> VolumeUiEvent {
        VolumeUiEvent {
            display_stream,
            latched_stream: self.latched_stream(now_ms),
            level: self.stream_volume(display_stream),
            max_level: self.max_volume(),
            music_muted: self.music_muted,
            user_initiated,
            event_origin,
        }
    }

    fn interlock_block(&self, require_battery: bool) -> InterlockBlock {
        if self.is_reverse() {
            InterlockBlock::Reverse
        } else if !self.acc_on {
            InterlockBlock::AccOff
        } else if self.speed_kph_x10 > 0 {
            InterlockBlock::NotParked
        } else if require_battery && self.battery_mv.is_none_or(|mv| mv < MIN_SAFE_BATTERY_MV) {
            InterlockBlock::LowBattery
        } else {
            InterlockBlock::None
        }
    }

    fn snapshot(&self, now_ms: u64) -> StateSnapshot {
        let mut flags = MzdFlags::HAL_READY;
        if self.reverse_gpio {
            flags |= MzdFlags::REVERSE_GPIO;
        }
        if self.reverse_vip {
            flags |= MzdFlags::REVERSE_VIP;
        }
        if self.is_reverse() {
            flags |= MzdFlags::REVERSE_ACTIVE;
        }
        if self.acc_on {
            flags |= MzdFlags::ACC_ON;
        }
        if self.stealth_dark {
            flags |= MzdFlags::STEALTH_DARK;
        }
        if self.effective_night_mode() {
            flags |= MzdFlags::NIGHT_MODE;
        }
        if self.effective_screen_off() {
            flags |= MzdFlags::SCREEN_OFF;
        }
        if self.is_muted_for_state() {
            flags |= MzdFlags::MUTED;
        }
        if self.bose_amp {
            flags |= MzdFlags::BOSE_AMP;
        }
        if self.is_drm_failover() {
            flags |= MzdFlags::DRM_FAILOVER;
        }
        if self.prewake_active {
            flags |= MzdFlags::PREWAKE_ACTIVE;
        }
        if self.quiescing {
            flags |= MzdFlags::QUIESCING;
        }
        if self.parking_brake {
            flags |= MzdFlags::PARKING_BRAKE;
        }
        if self.is_ducked() {
            flags |= MzdFlags::DUCKED;
        }
        if self.cam_signal == CameraSignalState::Locked {
            flags |= MzdFlags::CAMERA_LOCKED;
        }
        if self.guest_ready {
            flags |= MzdFlags::GUEST_READY;
        }
        if self.bt_discoverable || self.bt_pairable {
            flags |= MzdFlags::BT_PAIRING_ACTIVE;
        }
        if self.power_hold_active {
            flags |= MzdFlags::POWER_HOLD_ACTIVE;
        }
        if self.is_battery_fresh(now_ms) {
            flags |= MzdFlags::BATTERY_FRESH;
        }

        let latched = self.latched_stream(now_ms);
        StateSnapshot {
            flags,
            mono_ms: now_ms,
            battery_mv: self.battery_mv.unwrap_or(0),
            speed_kph_x10: self.speed_kph_x10,
            steering_deg_x10: self.steering_deg_x10,
            backlight_pct: self.effective_backlight_pct(),
            scrim_alpha: if self.effective_screen_off() {
                255
            } else {
                self.scrim_alpha
            },
            volume: self.stream_volume(latched),
            max_volume: self.max_volume(),
            active_stream: self.active_stream() as u8,
            gear: self.gear as u8,
            ignition: self.ignition as u8,
            camera_sig_state: self.cam_signal as u8,
            boot_phase: self.boot_phase,
            power_phase: self.power_phase as u8,
            ..StateSnapshot::default()
        }
    }

    fn build_hello(&self) -> HalHello {
        let mut verified_bcm_mask = 0u32;
        let mut vehicle_settings: Vec<VehicleSettingDescriptor> =
            Vec::with_capacity(self.vehicle_settings.len());
        for &key in self.vehicle_settings.keys() {
            verified_bcm_mask |= key.mask_bit();
            vehicle_settings.push(key.verified_descriptor(true));
        }
        HalHello {
            board_id: "mzd-vm-api-mock".to_string(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: true,
            has_tuner: true,
            has_hud: self.has_hud,
            hud_support: if self.has_hud {
                CapabilitySupport::Verified
            } else {
                CapabilitySupport::Unsupported
            },
            hud_live_tx_enabled: self.has_hud,
            bose_amp: self.bose_amp,
            max_volume: self.max_volume(),
            region: self.region,
            boot1_bytes: 0,
            verified_eq_mask: AudioEqParam::verified_mask(self.bose_amp),
            verified_bcm_mask,
            audio_eq: AudioEqParam::canonical_descriptors(self.bose_amp, true),
            vehicle_settings,
            guest_storage: GuestStorageInfo {
                path: "/var/lib/mzd/guest/demo-guest".to_string(),
                backing: GuestStorageBacking::Memory,
                quota_bytes: 64 * 1024 * 1024,
            },
        }
    }

    fn initial_events(&self, now_ms: u64) -> Vec<HalEvent> {
        let mut events = vec![
            self.power_event(now_ms),
            self.display_event(),
            self.audio_event(now_ms),
            self.reverse_event(),
            self.camera_event(),
            self.vehicle_event(),
            self.tuner_event(),
            self.bluetooth_event(),
            self.lifecycle_event(),
        ];
        events.extend(
            self.time_observations
                .values()
                .copied()
                .map(HalEvent::TimeObservation),
        );
        if let Some(ref bundle) = self.usb_bundle {
            events.push(HalEvent::UsbBundleReady(bundle.clone()));
        }
        if !self.powertrain.is_empty() {
            events.push(HalEvent::Powertrain(self.powertrain));
        }
        if let Some(ref fix) = self.gnss_fix {
            events.push(HalEvent::GnssFix(fix.clone()));
        }
        for (&key_id, &value) in &self.vehicle_settings {
            events.push(HalEvent::VehicleSetting {
                key_id,
                key: key_id.as_str().to_owned(),
                value,
            });
        }
        events
    }

    fn power_event(&self, now_ms: u64) -> HalEvent {
        HalEvent::Power {
            acc_on: self.acc_on,
            ignition: self.ignition,
            battery_mv: self.battery_mv,
            prewake_active: self.prewake_active,
            stealth_dark: self.stealth_dark,
            quiescing: self.quiescing,
            power_hold_active: self.power_hold_active,
            battery_fresh: self.is_battery_fresh(now_ms),
            power_phase: self.power_phase,
        }
    }

    fn display_event(&self) -> HalEvent {
        HalEvent::Display {
            backlight_pct: self.effective_backlight_pct(),
            scrim_alpha: if self.effective_screen_off() {
                255
            } else {
                self.scrim_alpha
            },
            night_mode: self.effective_night_mode(),
            screen_off: self.effective_screen_off(),
            drm_failover: self.is_drm_failover(),
            reverse_override: self.is_reverse(),
            last_wake: self.last_wake.clone(),
        }
    }

    fn audio_event(&self, now_ms: u64) -> HalEvent {
        let active = self.active_stream();
        let latched = self.latched_stream(now_ms);
        HalEvent::Audio {
            active_stream: active,
            latched_stream: latched,
            volume: self.stream_volume(latched),
            media_volume: self.media_vol,
            nav_volume: self.nav_vol,
            call_volume: self.call_vol,
            max_volume: self.max_volume(),
            muted: self.music_muted,
            ducked: self.is_ducked(),
            mic_enabled: self.call_active || self.voice_active,
            bose_amp: self.bose_amp,
            eq: self.eq.clone(),
        }
    }

    fn reverse_event(&self) -> HalEvent {
        HalEvent::Reverse {
            engaged: self.is_reverse(),
            source: self.reverse_source,
        }
    }

    fn camera_event(&self) -> HalEvent {
        HalEvent::Camera {
            signal: self.cam_signal,
            standard: self.cam_standard,
            power_good: self.cam_power_good,
        }
    }

    fn vehicle_event(&self) -> HalEvent {
        HalEvent::Vehicle {
            speed_kph_x10: self.speed_kph_x10,
            gear: self.gear,
            parking_brake: self.parking_brake,
            steering_deg_x10: self.steering_deg_x10,
            night_mode: self.effective_night_mode(),
            dimmer_level: self.dimmer_level,
        }
    }

    fn tuner_event(&self) -> HalEvent {
        HalEvent::Tuner {
            band: self.tuner_band,
            freq_khz: self.tuner_freq_khz,
            station: self.tuner_station.clone(),
            radio_text: self.tuner_radio_text.clone(),
            pty: None,
            stereo: self.tuner_stereo,
            signal: self.tuner_signal,
            hd_subchannel: None,
        }
    }

    fn bluetooth_event(&self) -> HalEvent {
        HalEvent::Bluetooth {
            adapter_name: self.bt_adapter_name.clone(),
            discoverable: self.bt_discoverable,
            remaining_s: self.bt_remaining_s,
            pairable: self.bt_pairable,
            bt_ready: true,
            devices: self.bt_devices.clone(),
            fault: None,
        }
    }

    fn lifecycle_event(&self) -> HalEvent {
        let reboot_block = self.interlock_block(false);
        let flash_block = self.interlock_block(true);
        let block = if reboot_block != InterlockBlock::None {
            reboot_block
        } else {
            flash_block
        };
        HalEvent::Lifecycle {
            storage: GuestStorageBacking::Memory,
            can_reboot_stock: reboot_block == InterlockBlock::None,
            can_uninstall: flash_block == InterlockBlock::None,
            usb_update_ready: self.usb_bundle.is_some(),
            first_boot_notice: false,
            interlock_block: block,
        }
    }

    fn is_authorized_primary_guest(&self, cid: u64, peer_pid: Option<libc::pid_t>) -> bool {
        if let Some(primary_id) = self.primary_guest_id
            && cid != primary_id
        {
            return false;
        }
        if let (Some(primary_pid), Some(caller_pid)) = (self.primary_guest_pid, peer_pid)
            && caller_pid != primary_pid
        {
            return false;
        }
        true
    }

    fn evict_primary_guest(&mut self, reason: &str, now_ms: u64, out: &mut StepEvents) {
        self.log(
            now_ms,
            "watchdog",
            &format!("evict primary guest: {reason}"),
        );
        if self.guest_ready {
            self.guest_ready = false;
            out.healthy_state = Some(false);
        }
        self.primary_guest_id = None;
        self.primary_guest_pid = None;
        self.backlight_scale_pct = 100;
        self.backlight_scale_owner_id = None;
        self.guest_drm_yielded = false;
        self.guest_last_heartbeat_ms = None;
        self.drm_yield_deadline_ms = None;
        self.boot_prompt_yield_deadline_ms = None;
        self.release_hud_owner_for_safety(out);
    }

    fn release_hud_owner_for_safety(&mut self, out: &mut StepEvents) {
        self.hud_owner = None;
        self.hud_nav_owner_client_id = None;
        if !self.hud_status.is_empty() {
            let prev = self.hud_status;
            self.hud_status.valid_mask |= HUD_VALID_OWNER;
            self.hud_status.owner = HUD_OWNER_NONE;
            if self.hud_status != prev {
                out.broadcast.push(HalEvent::HudStatus(self.hud_status));
            }
        }
    }

    /// Synchronize `vehicle_settings` HUD descriptors (`Hud*` base keys + `HudTilt` iff J78 WHUD)
    /// to match `mzdd-core::settings::VehicleSettingsController::sync_hud_equipment`.
    fn sync_sim_hud_settings(
        &mut self,
        hud_equipped: bool,
        allow_tilt: bool,
    ) -> (bool, Vec<HalEvent>) {
        let mut changed = false;
        let mut added_events = Vec::new();
        if hud_equipped {
            for (key, default_val) in SIM_HUD_BASE_SETTINGS {
                if let std::collections::btree_map::Entry::Vacant(e) =
                    self.vehicle_settings.entry(key)
                {
                    e.insert(default_val);
                    changed = true;
                    added_events.push(HalEvent::VehicleSetting {
                        key_id: key,
                        key: key.as_str().to_owned(),
                        value: default_val,
                    });
                }
            }
            if allow_tilt {
                if let std::collections::btree_map::Entry::Vacant(e) =
                    self.vehicle_settings.entry(VehicleSettingKey::HudTilt)
                {
                    let val = VehicleSettingValue::Int(0);
                    e.insert(val);
                    changed = true;
                    added_events.push(HalEvent::VehicleSetting {
                        key_id: VehicleSettingKey::HudTilt,
                        key: VehicleSettingKey::HudTilt.as_str().to_owned(),
                        value: val,
                    });
                }
            } else if self
                .vehicle_settings
                .remove(&VehicleSettingKey::HudTilt)
                .is_some()
            {
                changed = true;
            }
        } else {
            for key in SIM_HUD_ALL_KEYS {
                if self.vehicle_settings.remove(&key).is_some() {
                    changed = true;
                }
            }
        }
        (changed, added_events)
    }

    fn set_drm_mode(&mut self, mode: SimDrmMode, now_ms: u64, out: &mut StepEvents) {
        if self.drm_mode != mode {
            self.drm_mode = mode;
            if self.is_drm_failover() {
                self.backlight_scale_pct = 100;
                self.backlight_scale_owner_id = None;
            }
            self.log(
                now_ms,
                "drm",
                &format!("drm_mode={mode:?} drm_failover={}", self.is_drm_failover()),
            );
            out.broadcast.push(self.display_event());
        }
    }

    fn evaluate_drm_failover(&mut self, now_ms: u64, out: &mut StepEvents) {
        if !self.is_reverse() {
            self.drm_yield_deadline_ms = None;
            if self.drm_mode == SimDrmMode::Reverse {
                self.guest_drm_yielded = false;
                self.set_drm_mode(SimDrmMode::Off, now_ms, out);
            }

            if !self.is_boot_prompt_eligible() {
                let was_prompting = self.drm_mode == SimDrmMode::BootPrompt
                    || self.boot_prompt_yield_deadline_ms.is_some();
                self.boot_prompt_yield_deadline_ms = None;
                if was_prompting && self.usb_bundle.is_some() && !self.boot_ui_opt_out {
                    self.dismissed_bundle_key = self.current_bundle_key();
                }
                if self.drm_mode == SimDrmMode::BootPrompt {
                    self.guest_drm_yielded = false;
                    self.set_drm_mode(SimDrmMode::Off, now_ms, out);
                }
                return;
            }

            if self.drm_mode == SimDrmMode::BootPrompt {
                return;
            }

            if self.primary_guest_id.is_none() {
                self.boot_prompt_yield_deadline_ms = None;
                self.set_drm_mode(SimDrmMode::BootPrompt, now_ms, out);
                return;
            }

            // Safe-by-default (`GUEST_CAP_BOOT_UI = 0`): non-lethal cooperative 500 ms yield.
            if self.guest_ready {
                if self.guest_drm_yielded {
                    self.boot_prompt_yield_deadline_ms = None;
                    self.set_drm_mode(SimDrmMode::BootPrompt, now_ms, out);
                    return;
                }
                match self.boot_prompt_yield_deadline_ms {
                    None => {
                        self.boot_prompt_yield_deadline_ms =
                            Some(now_ms.saturating_add(u64::from(BOOT_PROMPT_YIELD_TIMEOUT_MS)));
                        out.broadcast.push(HalEvent::YieldDrmMaster {
                            reason: DrmYieldReason::BootPrompt,
                            deadline_ms: BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
                        });
                    }
                    Some(dl) if now_ms >= dl => {
                        self.boot_prompt_yield_deadline_ms = None;
                        self.dismissed_bundle_key = self.current_bundle_key();
                        self.log(
                            now_ms,
                            "drm",
                            "boot_prompt yield timeout (500ms) - non-lethal, keeping guest alive",
                        );
                    }
                    Some(_) => {}
                }
            }
            return;
        }

        // FMVSS 111 Reverse always preempts any pending/active BootPrompt immediately.
        let preempted_boot_prompt =
            self.drm_mode == SimDrmMode::BootPrompt || self.boot_prompt_yield_deadline_ms.is_some();
        self.boot_prompt_yield_deadline_ms = None;
        if preempted_boot_prompt && self.usb_bundle.is_some() {
            self.dismissed_bundle_key = self.current_bundle_key();
        }

        // Explicit opt-out (`CAP_REVERSE_RENDER = 1`): true zero DRM interference even across
        // Guest crash/disconnect or Reverse toggles while disconnected. Only an explicit
        // `CmdGuestReady { caps }` with bit 0 clear re-enables automatic `mzdd` Reverse failover.
        if self.reverse_render_opt_out {
            self.drm_yield_deadline_ms = None;
            if self.drm_mode != SimDrmMode::Off {
                self.guest_drm_yielded = false;
                self.set_drm_mode(SimDrmMode::Off, now_ms, out);
            }
            return;
        }

        if self.primary_guest_id.is_none() {
            // No active primary Guest (0 Guests, utility/injector clients only, or primary
            // Guest just crashed/disconnected) -> Layer 1 owns DRM Reverse camera immediately.
            self.drm_yield_deadline_ms = None;
            self.set_drm_mode(SimDrmMode::Reverse, now_ms, out);
            return;
        }

        if !self.guest_ready {
            // Primary Guest has claimed DRM master and is mid-init before CmdGuestReady:
            // preserve current failover state without preempting its DRM claim; upgrade an
            // already-active BootPrompt to Reverse immediately.
            if self.drm_mode != SimDrmMode::Off {
                self.set_drm_mode(SimDrmMode::Reverse, now_ms, out);
            }
            return;
        }

        // Safe-by-default (`CAP_REVERSE_RENDER = 0`): cooperative 150 ms DRM yield.
        if self.drm_mode == SimDrmMode::Reverse {
            return;
        }
        if self.drm_mode == SimDrmMode::BootPrompt || self.guest_drm_yielded {
            self.drm_yield_deadline_ms = None;
            self.guest_drm_yielded = true;
            self.set_drm_mode(SimDrmMode::Reverse, now_ms, out);
            return;
        }
        match self.drm_yield_deadline_ms {
            None => {
                self.drm_yield_deadline_ms =
                    Some(now_ms.saturating_add(u64::from(DRM_YIELD_TIMEOUT_MS)));
                out.broadcast.push(HalEvent::YieldDrmMaster {
                    reason: DrmYieldReason::Reverse,
                    deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
                });
            }
            Some(dl) if now_ms >= dl => {
                self.evict_primary_guest("drm_yield_timeout_150ms", now_ms, out);
                self.set_drm_mode(SimDrmMode::Reverse, now_ms, out);
            }
            Some(_) => {}
        }
    }

    fn sync_radio_coex(&mut self) {
        let pairing = self.bt_discoverable || self.bt_pairable;
        self.effective_wifi_priority = if pairing {
            false
        } else {
            self.requested_wifi_priority
        };
    }

    fn on_peer_disconnected(&mut self, cid: u64, now_ms: u64) -> StepEvents {
        let mut out = StepEvents::new();
        if self.backlight_scale_owner_id == Some(cid) {
            self.backlight_scale_pct = 100;
            self.backlight_scale_owner_id = None;
        }
        if self.hud_nav_owner_client_id == Some(cid) {
            self.release_hud_owner_for_safety(&mut out);
        }
        if self.primary_guest_id == Some(cid) {
            self.evict_primary_guest("primary_guest_disconnected", now_ms, &mut out);
            self.evaluate_drm_failover(now_ms, &mut out);
        }
        out
    }

    fn tick(&mut self, now_ms: u64) -> StepEvents {
        let mut out = StepEvents::new();
        if let Some(dl) = self.bt_pairing_deadline_ms {
            if now_ms >= dl {
                self.bt_pairing_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.sync_radio_coex();
                out.broadcast.push(self.bluetooth_event());
            } else {
                let rem = (dl.saturating_sub(now_ms) / 1_000) as u16;
                if rem != self.bt_remaining_s {
                    self.bt_remaining_s = rem;
                    out.broadcast.push(self.bluetooth_event());
                }
            }
        }
        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    fn process_input(&mut self, mut ev: MzdInputEvent, now_ms: u64, out: &mut StepEvents) {
        self.input_seq = self.input_seq.wrapping_add(1).max(1);
        ev.seq = self.input_seq;
        if ev.ts_ms == 0 {
            ev.ts_ms = now_ms as u32;
        }
        ev.flags |= INPUT_FLAG_SIM;
        if self.is_reverse() {
            ev.flags |= INPUT_FLAG_REVERSE_ACTIVE;
        }
        if self.stealth_dark && !self.is_reverse() {
            ev.flags |= INPUT_FLAG_STEALTH_DARK;
        }

        // Layer 1 consumes hardware volume/mute controls completely below the API;
        // NEVER forward them raw on `/run/mzd/input.sock`.
        if ev.is_l1_volume_control() {
            match InputKind::try_from(ev.kind) {
                Ok(InputKind::Rotary) => {
                    let target = self.latched_stream(now_ms);
                    let cur = i32::from(self.stream_volume(target));
                    let next = (cur + i32::from(ev.x)).clamp(0, i32::from(self.max_volume())) as u8;
                    self.set_stream_volume_clamped(target, next);
                    if target != AudioStream::Media && self.sticky_stream.is_some() {
                        self.sticky_stream =
                            Some((target, now_ms.saturating_add(u64::from(STICKY_LATCH_MS))));
                    }
                    out.broadcast.push(self.audio_event(now_ms));
                    out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                        target,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserKnob,
                    )));
                }
                Ok(InputKind::Button) if ev.phase == InputPhase::Down as u8 => {
                    if let Ok(key) = mzd_protocol::CarKey::try_from(ev.code) {
                        match key {
                            mzd_protocol::CarKey::SwcMute => {
                                self.music_muted = !self.music_muted;
                                out.broadcast.push(self.audio_event(now_ms));
                                out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                                    AudioStream::Media,
                                    now_ms,
                                    true,
                                    VolumeEventOrigin::UserMute,
                                )));
                            }
                            mzd_protocol::CarKey::SwcVolUp | mzd_protocol::CarKey::SwcVolDown => {
                                let delta = if key == mzd_protocol::CarKey::SwcVolUp {
                                    1
                                } else {
                                    -1
                                };
                                let target = self.latched_stream(now_ms);
                                let cur = i32::from(self.stream_volume(target));
                                let next =
                                    (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
                                self.set_stream_volume_clamped(target, next);
                                if target != AudioStream::Media && self.sticky_stream.is_some() {
                                    self.sticky_stream = Some((
                                        target,
                                        now_ms.saturating_add(u64::from(STICKY_LATCH_MS)),
                                    ));
                                }
                                out.broadcast.push(self.audio_event(now_ms));
                                out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                                    target,
                                    now_ms,
                                    true,
                                    VolumeEventOrigin::UserSwc,
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        // Factual wake observation: wake sleeping display outside Reverse/stealth.
        let triggers_wake = match InputKind::try_from(ev.kind) {
            Ok(InputKind::Rotary) => true,
            Ok(InputKind::Button | InputKind::Touch) => ev.phase == InputPhase::Down as u8,
            Err(_) => false,
        };
        if triggers_wake && self.screen_off && !self.stealth_dark && !self.is_reverse() {
            self.screen_off = false;
            self.scrim_alpha = 0;
            self.last_wake = Some(match InputKind::try_from(ev.kind) {
                Ok(InputKind::Rotary) => "commander".to_string(),
                Ok(InputKind::Touch) => "touch".to_string(),
                _ => "key".to_string(),
            });
            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
            out.broadcast.push(self.display_event());
        }

        if self.drm_mode == SimDrmMode::BootPrompt {
            if InputKind::try_from(ev.kind) == Ok(InputKind::Button)
                && ev.phase == InputPhase::Down as u8
                && mzd_protocol::CarKey::try_from(ev.code) == Ok(mzd_protocol::CarKey::Back)
            {
                self.dismissed_bundle_key = self.current_bundle_key();
                self.boot_prompt_yield_deadline_ms = None;
                self.guest_drm_yielded = false;
                self.set_drm_mode(SimDrmMode::Off, now_ms, out);
            }
            // Consume non-volume input while hosted BootPrompt owns the display.
            return;
        }

        out.input.push(ev);
    }

    fn handle_command(
        &mut self,
        cmd: HalCommand,
        cid: u64,
        peer_pid: Option<libc::pid_t>,
        now_ms: u64,
    ) -> (HalAck, StepEvents) {
        let mut out = StepEvents::new();
        let rev = self.is_reverse();

        let ack = match cmd {
            HalCommand::SetVolume { level, stream } => {
                let target = stream.unwrap_or_else(|| self.latched_stream(now_ms));
                if target != AudioStream::Media && self.sticky_stream.is_some() {
                    self.sticky_stream =
                        Some((target, now_ms.saturating_add(u64::from(STICKY_LATCH_MS))));
                }
                self.set_stream_volume_clamped(target, level);
                out.broadcast.push(self.audio_event(now_ms));
                out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                    target,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserKnob,
                )));
                ok_ack("volume updated", true)
            }
            HalCommand::AdjustVolume { delta } => {
                let target = self.latched_stream(now_ms);
                let cur = i32::from(self.stream_volume(target));
                let next = (cur + delta).clamp(0, i32::from(self.max_volume())) as u8;
                if target != AudioStream::Media && self.sticky_stream.is_some() {
                    self.sticky_stream =
                        Some((target, now_ms.saturating_add(u64::from(STICKY_LATCH_MS))));
                }
                self.set_stream_volume_clamped(target, next);
                out.broadcast.push(self.audio_event(now_ms));
                out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                    target,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserKnob,
                )));
                ok_ack("volume adjusted", true)
            }
            HalCommand::SetMute { muted } => {
                self.music_muted = muted;
                out.broadcast.push(self.audio_event(now_ms));
                out.broadcast.push(HalEvent::VolumeUi(self.volume_ui_event(
                    AudioStream::Media,
                    now_ms,
                    true,
                    VolumeEventOrigin::UserMute,
                )));
                ok_ack("mute updated", true)
            }
            HalCommand::SetAudioFocus { stream, active } => {
                let prev = self.active_stream();
                match stream {
                    AudioStream::Call => self.call_active = active,
                    AudioStream::Voice => self.voice_active = active,
                    AudioStream::Nav => self.nav_active = active,
                    AudioStream::Chime => self.chime_active = active,
                    AudioStream::Media => {}
                }
                let next = self.active_stream();
                if prev != AudioStream::Media && next == AudioStream::Media {
                    self.sticky_stream =
                        Some((prev, now_ms.saturating_add(u64::from(STICKY_LATCH_MS))));
                }
                out.broadcast.push(self.audio_event(now_ms));
                ok_ack("focus updated", false)
            }
            HalCommand::SetVolumeHudHold { active } => {
                self.volume_hud_hold = active;
                ok_ack("volume hud hold updated", false)
            }
            HalCommand::SetEq { param, value } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "eq inhibited in reverse")
                } else if !param.is_supported_on(self.bose_amp) {
                    let msg = if param.is_bose_only() {
                        "bose-only eq parameter"
                    } else {
                        "standard-only eq parameter"
                    };
                    err_ack(AckStatus::Unsupported, msg)
                } else if !param.is_valid(value) {
                    err_ack(AckStatus::InvalidValue, "eq value out of range")
                } else {
                    self.eq.insert(param, value);
                    out.broadcast.push(self.audio_event(now_ms));
                    ok_ack("eq updated", true)
                }
            }
            HalCommand::SetBrightness { percent } => {
                if percent > 100 {
                    err_ack(AckStatus::InvalidValue, "percent must be 0..=100")
                } else {
                    if self.effective_night_mode() {
                        self.night_pct = percent;
                    } else {
                        self.day_pct = percent;
                    }
                    out.broadcast.push(self.display_event());
                    ok_ack("brightness updated", true)
                }
            }
            HalCommand::SetBrightnessStep { step } => {
                if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "step must be -5..=5")
                } else {
                    let pct = brightness_step_to_percent(step);
                    if self.effective_night_mode() {
                        self.night_pct = pct;
                    } else {
                        self.day_pct = pct;
                    }
                    out.broadcast.push(self.display_event());
                    ok_ack("brightness step updated", true)
                }
            }
            HalCommand::SetNightTrimStep { step } => {
                if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "night trim step must be -5..=5")
                } else {
                    self.night_pct = brightness_step_to_percent(step);
                    out.broadcast.push(self.display_event());
                    ok_ack("night trim step updated", true)
                }
            }
            HalCommand::SetBacklightScale { scale_pct, ramp_ms } => {
                let clamped_pct = scale_pct.min(100);
                let clamped_ramp = ramp_ms.min(mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS);
                self.backlight_scale_pct = clamped_pct;
                if self.primary_guest_id.is_none() || self.primary_guest_id == Some(cid) {
                    if clamped_pct < 100 || clamped_ramp > 0 {
                        self.backlight_scale_owner_id = Some(cid);
                    } else if self.backlight_scale_owner_id == Some(cid) {
                        self.backlight_scale_owner_id = None;
                    }
                }
                self.log(
                    now_ms,
                    "display",
                    &format!("scale={clamped_pct}% ramp={clamped_ramp}ms"),
                );
                ok_ack("backlight scale updated", false)
            }
            HalCommand::SetNightMode { mode } => {
                let was_night = self.effective_night_mode();
                self.night_policy = mode;
                if was_night
                    && !self.effective_night_mode()
                    && self.screen_off
                    && !self.stealth_dark
                {
                    self.screen_off = false;
                    self.scrim_alpha = 0;
                    self.last_wake = Some("daylight".to_string());
                }
                out.broadcast.push(self.display_event());
                ok_ack("night mode updated", true)
            }
            HalCommand::SetScreenOff { off } => {
                self.screen_off = off;
                if !off && !self.stealth_dark {
                    self.scrim_alpha = 0;
                    self.last_wake = Some("manual".to_string());
                }
                out.broadcast.push(self.display_event());
                ok_ack("screen_off updated", false)
            }
            HalCommand::SetScreenOffTimeout {
                seconds,
                wake_for_nav,
            } => {
                self.auto_off_timeout_s = seconds;
                if let Some(w) = wake_for_nav {
                    self.wake_for_nav = w;
                }
                ok_ack("auto screen-off updated", true)
            }
            HalCommand::ClaimDrmMaster => {
                self.primary_guest_id = Some(cid);
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                self.guest_drm_yielded = false;
                self.drm_yield_deadline_ms = None;
                self.boot_prompt_yield_deadline_ms = None;
                if self.drm_mode == SimDrmMode::BootPrompt {
                    self.dismissed_bundle_key = self.current_bundle_key();
                }
                self.set_drm_mode(SimDrmMode::Off, now_ms, &mut out);
                self.log(now_ms, "drm", "guest claimed DRM master");
                ok_ack("drm master yielded to guest", false)
            }
            HalCommand::DrmYielded => {
                if !self.is_authorized_primary_guest(cid, peer_pid) {
                    err_ack(AckStatus::BadRequest, "drm yield requires primary guest")
                } else {
                    if self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(cid);
                    }
                    if self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_drm_yielded = true;
                    self.drm_yield_deadline_ms = None;
                    self.boot_prompt_yield_deadline_ms = None;
                    self.evaluate_drm_failover(now_ms, &mut out);
                    ok_ack("drm yield acknowledged", false)
                }
            }
            HalCommand::TuneRadio { band, freq_khz } => {
                if !band.is_valid_frequency(self.region, freq_khz) {
                    err_ack(AckStatus::InvalidValue, "invalid radio frequency")
                } else {
                    self.tuner_band = band;
                    self.tuner_freq_khz = freq_khz;
                    self.tuner_station = None;
                    self.tuner_radio_text = None;
                    self.tuner_stereo = band == RadioBand::Fm;
                    out.broadcast.push(self.tuner_event());
                    ok_ack("tuned", true)
                }
            }
            HalCommand::SeekRadio { up } => {
                self.tuner_freq_khz =
                    self.tuner_band
                        .step_frequency(self.region, self.tuner_freq_khz, up);
                self.tuner_station = None;
                self.tuner_radio_text = None;
                out.broadcast.push(self.tuner_event());
                ok_ack("seek issued", false)
            }
            HalCommand::SetHudNav { source, .. } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "hud inhibited in reverse")
                } else if !self.has_hud {
                    err_ack(AckStatus::Unsupported, "hud unsupported on this vehicle")
                } else if let Some(owner) = self.hud_owner
                    && owner != source
                {
                    err_ack(
                        AckStatus::InhibitedByTbtOwner,
                        "hud owned by another tbt source",
                    )
                } else {
                    self.hud_owner = Some(source);
                    if cid != 0 {
                        self.hud_nav_owner_client_id = Some(cid);
                    }
                    let prev = self.hud_status;
                    self.hud_status.valid_mask |= HUD_VALID_OWNER;
                    self.hud_status.owner = source as u8;
                    if self.hud_status != prev {
                        out.broadcast.push(HalEvent::HudStatus(self.hud_status));
                    }
                    ok_ack("hud guidance updated", false)
                }
            }
            HalCommand::SetHudBrightness { percent } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "hud inhibited in reverse")
                } else if !self.has_hud {
                    err_ack(AckStatus::Unsupported, "hud unsupported on this vehicle")
                } else if self.ignition != IgnitionState::Run
                    || !self.acc_on
                    || self.stealth_dark
                    || self.quiescing
                {
                    err_ack(
                        AckStatus::BlockedByInterlock,
                        "hud brightness requires ignition on",
                    )
                } else if percent > 100 {
                    err_ack(
                        AckStatus::InvalidValue,
                        "hud brightness out of range 0..=100",
                    )
                } else {
                    let wire = ((u16::from(percent) * 40 + 50) / 100) as i32;
                    let val = VehicleSettingValue::Int(wire - 20);
                    self.vehicle_settings
                        .insert(VehicleSettingKey::HudBrightness, val);
                    out.broadcast.push(HalEvent::VehicleSetting {
                        key_id: VehicleSettingKey::HudBrightness,
                        key: VehicleSettingKey::HudBrightness.as_str().to_owned(),
                        value: val,
                    });
                    ok_ack("hud brightness updated", true)
                }
            }
            HalCommand::ClearHud { source } => {
                if !self.has_hud {
                    err_ack(AckStatus::Unsupported, "hud unsupported on this vehicle")
                } else {
                    if self.hud_owner == Some(source) {
                        self.hud_owner = None;
                        self.hud_nav_owner_client_id = None;
                        let prev = self.hud_status;
                        self.hud_status.valid_mask |= HUD_VALID_OWNER;
                        self.hud_status.owner = HUD_OWNER_NONE;
                        if self.hud_status != prev {
                            out.broadcast.push(HalEvent::HudStatus(self.hud_status));
                        }
                    }
                    ok_ack("hud cleared", false)
                }
            }
            HalCommand::SetVehicleSetting { key_id, key, value } => {
                if rev {
                    err_ack(
                        AckStatus::InhibitedByReverse,
                        "vehicle setting inhibited in reverse",
                    )
                } else if key_id != VehicleSettingKey::Custom
                    && !key.is_empty()
                    && VehicleSettingKey::from_key_str(&key) != key_id
                {
                    err_ack(
                        AckStatus::BadRequest,
                        "vehicle setting key_id and key string mismatch",
                    )
                } else {
                    let resolved_id = if key_id != VehicleSettingKey::Custom {
                        key_id
                    } else {
                        VehicleSettingKey::from_key_str(&key)
                    };
                    let ignition_active = self.ignition == IgnitionState::Run
                        && self.acc_on
                        && !self.stealth_dark
                        && !self.quiescing;
                    let is_parked = self.speed_kph_x10 == 0
                        && !matches!(
                            self.gear,
                            VehicleGear::Drive | VehicleGear::Low | VehicleGear::Reverse
                        );
                    if resolved_id == VehicleSettingKey::Custom
                        || !self.vehicle_settings.contains_key(&resolved_id)
                    {
                        err_ack(
                            AckStatus::Unsupported,
                            "vehicle setting unsupported on this vehicle",
                        )
                    } else if !ignition_active {
                        err_ack(
                            AckStatus::BlockedByInterlock,
                            "vehicle setting requires ignition on",
                        )
                    } else if resolved_id.requires_parked() && !is_parked {
                        err_ack(
                            AckStatus::BlockedByInterlock,
                            "vehicle setting requires parked vehicle",
                        )
                    } else if let Err(reason) = resolved_id.validate_value(value, Some(5)) {
                        err_ack(AckStatus::InvalidValue, reason)
                    } else {
                        self.vehicle_settings.insert(resolved_id, value);
                        let key_str = resolved_id.as_str().to_owned();
                        self.log(
                            now_ms,
                            "veh_setting",
                            &format!("veh_setting_tx key={key_str} val={value:?}"),
                        );
                        out.broadcast.push(HalEvent::VehicleSetting {
                            key_id: resolved_id,
                            key: key_str,
                            value,
                        });
                        if resolved_id == VehicleSettingKey::DistanceUnitMiles
                            && let VehicleSettingValue::Bool(miles) = value
                        {
                            self.energy_economy.dist_unit_cfg = if miles { 2 } else { 1 };
                            self.energy_economy.valid_mask |= EEM_VALID_UNITS;
                            out.broadcast
                                .push(HalEvent::EnergyEconomy(self.energy_economy));
                        }
                        ok_ack("vehicle setting updated", true)
                    }
                }
            }
            HalCommand::MaintenanceAction(act) => match act.kind() {
                Err(_) => err_ack(AckStatus::InvalidValue, "unknown maintenance action"),
                Ok(kind) => {
                    let is_write = kind != MaintenanceActionKind::PollEngineConf;
                    if is_write && rev {
                        err_ack(
                            AckStatus::InhibitedByReverse,
                            "maintenance write inhibited in reverse",
                        )
                    } else if is_write
                        && (self.speed_kph_x10 > 0
                            || self.ignition != IgnitionState::Run
                            || !self.acc_on
                            || self.stealth_dark
                            || self.quiescing)
                    {
                        err_ack(
                            AckStatus::BlockedByInterlock,
                            "maintenance write requires parked IG-ON active state",
                        )
                    } else if let Err(reason) = act.validate() {
                        err_ack(AckStatus::InvalidValue, reason)
                    } else {
                        self.log(
                            now_ms,
                            "maint",
                            &format!(
                                "maint_tx action={kind:?} val={} dist={}",
                                act.value_u8, act.distance_u32
                            ),
                        );
                        match kind {
                            MaintenanceActionKind::PollEngineConf => {
                                if !self.maintenance.is_empty() {
                                    out.broadcast.push(HalEvent::Maintenance(self.maintenance));
                                }
                            }
                            MaintenanceActionKind::ResetOilDeterioration => {
                                self.maintenance.oil_deterioration_pct = 100;
                                self.maintenance.oil_deterioration_warn = 0;
                                self.maintenance.oil_deterioration_reset_echo = 1;
                                self.maintenance.valid_mask |= MAINT_VALID_OIL_DTR_PCT
                                    | MAINT_VALID_OIL_DTR_WARN
                                    | MAINT_VALID_OIL_DTR_RESET_ECHO;
                                out.broadcast.push(HalEvent::Maintenance(self.maintenance));
                            }
                            MaintenanceActionKind::ResetScheduledMaint
                            | MaintenanceActionKind::ResetTireRotation
                            | MaintenanceActionKind::ResetOilChange => {
                                self.maintenance.maint_wrench_active = act.value_u8;
                                self.maintenance.valid_mask |= MAINT_VALID_MAINT_WRENCH;
                                out.broadcast.push(HalEvent::Maintenance(self.maintenance));
                            }
                            MaintenanceActionKind::ResetAvgFuel => {
                                if act.value_u8 == 1 {
                                    self.energy_economy.cluster_avg_fuel_raw = 0xFFFF;
                                    self.energy_economy.istop_flags |= ISTOP_FLAG_HEC_AVG_RESET;
                                    self.energy_economy.valid_mask |= EEM_VALID_CLUSTER_AVG;
                                    out.broadcast
                                        .push(HalEvent::EnergyEconomy(self.energy_economy));
                                }
                            }
                            MaintenanceActionKind::SetOilMonitorMode => {
                                self.maintenance.oil_deterioration_active =
                                    u8::from(act.value_u8 == 2);
                                self.maintenance.valid_mask |= MAINT_VALID_OIL_DTR_ACTIVE;
                                out.broadcast.push(HalEvent::Maintenance(self.maintenance));
                            }
                            MaintenanceActionKind::SetScheduledDist
                            | MaintenanceActionKind::SetScheduledPeriod => {}
                        }
                        ok_ack("maintenance action queued", false)
                    }
                }
            },
            HalCommand::BtStartPairing => {
                self.bt_discoverable = true;
                self.bt_pairable = true;
                self.bt_remaining_s = 120;
                self.bt_pairing_deadline_ms = Some(now_ms.saturating_add(120_000));
                self.sync_radio_coex();
                out.broadcast.push(self.bluetooth_event());
                ok_ack("bluetooth pairing started", false)
            }
            HalCommand::BtCancelPairing => {
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.sync_radio_coex();
                out.broadcast.push(self.bluetooth_event());
                ok_ack("bluetooth pairing cancelled", false)
            }
            HalCommand::BtRespondSsp { .. } => {
                out.broadcast.push(HalEvent::BtSspCleared);
                out.broadcast.push(self.bluetooth_event());
                ok_ack("ssp response handled", false)
            }
            HalCommand::BtConnect { address } => {
                for d in &mut self.bt_devices {
                    d.connected = d.address == address;
                    d.connecting = false;
                }
                out.broadcast.push(self.bluetooth_event());
                ok_ack("bt connect requested", false)
            }
            HalCommand::BtDisconnect { address } => {
                for d in &mut self.bt_devices {
                    if d.address == address {
                        d.connected = false;
                        d.connecting = false;
                    }
                }
                out.broadcast.push(self.bluetooth_event());
                ok_ack("bt disconnect requested", false)
            }
            HalCommand::BtForget { address } => {
                self.bt_devices.retain(|d| d.address != address);
                out.broadcast.push(self.bluetooth_event());
                ok_ack("bt device forgotten", true)
            }
            HalCommand::BtClearAll => {
                self.bt_devices.clear();
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.sync_radio_coex();
                out.broadcast.push(self.bluetooth_event());
                ok_ack("all bt pairings cleared", true)
            }
            HalCommand::SetRadioCoex { wifi_priority } => {
                self.requested_wifi_priority = wifi_priority;
                self.sync_radio_coex();
                if wifi_priority && !self.effective_wifi_priority {
                    ok_ack("radio coex deferred while bt pairing active", false)
                } else {
                    ok_ack("radio coex updated", false)
                }
            }
            HalCommand::PowerHold { hold } => {
                if !hold && rev {
                    err_ack(
                        AckStatus::InhibitedByReverse,
                        "cannot release power hold in reverse",
                    )
                } else {
                    self.power_hold_active = hold || self.acc_on || self.prewake_active;
                    if !self.acc_on && !self.quiescing {
                        self.power_phase = if hold {
                            PowerPhase::PowerHold
                        } else {
                            PowerPhase::AccOffDebounce
                        };
                    }
                    out.broadcast.push(self.power_event(now_ms));
                    ok_ack("power hold updated", false)
                }
            }
            HalCommand::GuestReady { caps } => {
                self.primary_guest_id = Some(cid);
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                self.boot_phase = 2;
                self.guest_ready = true;
                self.reverse_render_opt_out = (caps & GUEST_CAP_REVERSE_RENDER) != 0;
                self.boot_ui_opt_out = (caps & GUEST_CAP_BOOT_UI) != 0;
                self.guest_drm_yielded = false;
                self.boot_prompt_yield_deadline_ms = None;
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                out.healthy_state = Some(true);
                self.log(now_ms, "guest", &format!("CmdGuestReady caps=0x{caps:08X}"));
                if (caps & GUEST_CAP_EXTENDED_TELEMETRY) != 0 {
                    if !self.energy_economy.is_empty() {
                        out.unicast
                            .push(HalEvent::EnergyEconomy(self.energy_economy));
                    }
                    if !self.maintenance.is_empty() {
                        out.unicast.push(HalEvent::Maintenance(self.maintenance));
                    }
                    if !self.vehicle_capabilities.is_empty() {
                        out.unicast
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                    if !self.keyless_driver.is_empty() {
                        out.unicast
                            .push(HalEvent::KeylessAndDriver(self.keyless_driver));
                    }
                    if !self.body_lighting_wipers.is_empty() {
                        out.unicast
                            .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
                    }
                    if !self.safety_adas.is_empty() {
                        out.unicast.push(HalEvent::SafetyAndAdas(self.safety_adas));
                    }
                    if !self.parking_sensors.is_empty() {
                        out.unicast
                            .push(HalEvent::ParkingSensors(self.parking_sensors));
                    }
                    if !self.vehicle_dynamics.is_empty() {
                        out.unicast
                            .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
                    }
                    if !self.hud_status.is_empty() {
                        out.unicast.push(HalEvent::HudStatus(self.hud_status));
                    }
                    if !self.vehicle_warnings.is_empty() {
                        out.unicast
                            .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
                    }
                    if !self.vehicle_clock.is_empty() {
                        out.unicast.push(HalEvent::VehicleClock(self.vehicle_clock));
                    }
                }
                self.evaluate_drm_failover(now_ms, &mut out);
                ok_ack("normal mode signaled", false)
            }
            HalCommand::PowerdownReady => {
                if rev {
                    err_ack(
                        AckStatus::InhibitedByReverse,
                        "powerdown inhibited in reverse",
                    )
                } else {
                    self.prewake_active = false;
                    self.power_hold_active = false;
                    self.power_phase = PowerPhase::PoweringDown;
                    out.broadcast.push(self.power_event(now_ms));
                    self.log(now_ms, "power", "guest PowerdownReady");
                    ok_ack("powerdown ready recorded", false)
                }
            }
            HalCommand::GuestHeartbeat { .. } => {
                if !self.is_authorized_primary_guest(cid, peer_pid) {
                    err_ack(
                        AckStatus::BadRequest,
                        "guest heartbeat requires primary guest",
                    )
                } else {
                    if self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(cid);
                    }
                    if self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_last_heartbeat_ms = Some(now_ms);
                    ok_ack("heartbeat ok", false)
                }
            }
            HalCommand::SyncGuestStorage => ok_ack("guest storage sync queued", true),
            HalCommand::RebootStock => {
                if self.interlock_block(false) == InterlockBlock::None {
                    ok_ack("rebooting to stock", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "reboot_stock blocked")
                }
            }
            HalCommand::EnterBootMenu => {
                if self.interlock_block(false) == InterlockBlock::None {
                    ok_ack("entering boot menu", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "enter_boot_menu blocked")
                }
            }
            HalCommand::Uninstall => {
                if self.interlock_block(true) == InterlockBlock::None {
                    ok_ack("uninstall scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "uninstall blocked")
                }
            }
            HalCommand::UsbUpdate { mode } => {
                if self.usb_bundle.is_none() {
                    err_ack(AckStatus::BadRequest, "no verified usb bundle present")
                } else if self.interlock_block(mode == UsbUpdateMode::Install)
                    == InterlockBlock::None
                {
                    ok_ack("usb_update scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "usb_update blocked")
                }
            }
            HalCommand::DumpFlightRecorder => {
                let text = self.flight_entries.join("\n") + "\n";
                out.unicast.push(HalEvent::FlightRecorder {
                    chunk_index: 0,
                    total_chunks: 1,
                    total_entries: self.flight_entries.len() as u32,
                    dropped_entries: 0,
                    text,
                });
                ok_ack("flight recorder dumped", false)
            }
            HalCommand::CameraTestPattern { .. } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "blocked in reverse")
                } else if self.speed_kph_x10 > 0 {
                    err_ack(AckStatus::BlockedByInterlock, "blocked while moving")
                } else {
                    ok_ack("test pattern toggled", false)
                }
            }
            HalCommand::SimInject(inj) => self.handle_sim_inject(inj, now_ms, &mut out),
        };

        (ack, out)
    }

    fn handle_sim_inject(&mut self, inj: SimInject, now_ms: u64, out: &mut StepEvents) -> HalAck {
        match inj {
            SimInject::Reverse { engaged, source } => {
                let prev_rev = self.is_reverse();
                self.reverse_source = source;
                if engaged {
                    match source {
                        ReverseSource::Gpio => self.reverse_gpio = true,
                        ReverseSource::Vip => self.reverse_vip = true,
                        ReverseSource::Sim => self.reverse_sim = true,
                    }
                } else {
                    match source {
                        ReverseSource::Gpio => self.reverse_gpio = false,
                        ReverseSource::Vip => self.reverse_vip = false,
                        ReverseSource::Sim => {
                            self.reverse_gpio = false;
                            self.reverse_vip = false;
                            self.reverse_sim = false;
                        }
                    }
                }
                let now_rev = self.is_reverse();
                if now_rev {
                    if self.gear != VehicleGear::Reverse {
                        self.prev_non_reverse_gear = self.gear;
                    }
                    self.gear = VehicleGear::Reverse;
                    self.quiescing = false;
                    self.power_hold_active = true;
                } else if self.gear == VehicleGear::Reverse {
                    self.gear = self.prev_non_reverse_gear;
                }
                if now_rev != prev_rev {
                    if now_rev {
                        self.release_hud_owner_for_safety(out);
                    }
                    self.log(
                        now_ms,
                        "reverse",
                        &format!("engaged={now_rev} source={source:?}"),
                    );
                    out.broadcast.push(self.reverse_event());
                    out.broadcast.push(self.display_event());
                    out.broadcast.push(self.lifecycle_event());
                    if !now_rev {
                        self.guest_drm_yielded = false;
                    }
                    self.evaluate_drm_failover(now_ms, out);
                }
                ok_ack("sim injected", false)
            }
            SimInject::Acc { on, ignition } => {
                self.acc_on = on;
                self.ignition = ignition;
                if on {
                    let was_blank = self.screen_off || self.stealth_dark;
                    self.quiescing = false;
                    self.prewake_active = false;
                    self.stealth_dark = false;
                    self.screen_off = false;
                    self.scrim_alpha = 0;
                    if was_blank {
                        self.last_wake = Some("acc_on".to_string());
                    }
                    self.power_hold_active = true;
                    self.power_phase = PowerPhase::Running;
                    out.broadcast.push(self.power_event(now_ms));
                    out.broadcast.push(self.display_event());
                    out.broadcast.push(self.lifecycle_event());
                } else if self.is_reverse() {
                    // FMVSS 111: hold power while Reverse is active.
                    self.release_hud_owner_for_safety(out);
                    self.quiescing = false;
                    self.power_hold_active = true;
                    self.power_phase = PowerPhase::PowerHold;
                    out.broadcast.push(self.power_event(now_ms));
                    out.broadcast.push(self.lifecycle_event());
                } else {
                    // Pure API-level mock: immediate normalized quiesce (no 6 s Mazda crank-sag delay).
                    self.release_hud_owner_for_safety(out);
                    self.quiescing = true;
                    self.prewake_active = false;
                    self.power_phase = PowerPhase::Quiescing;
                    out.broadcast.push(self.power_event(now_ms));
                    out.broadcast.push(HalEvent::ShutdownRequested {
                        reason: ShutdownReason::AccOff,
                        deadline_ms: GUEST_QUIESCE_BUDGET_MS,
                    });
                    out.broadcast.push(self.lifecycle_event());
                }
                self.evaluate_drm_failover(now_ms, out);
                ok_ack("sim injected", false)
            }
            SimInject::DoorUnlockWake => {
                if !self.acc_on {
                    self.prewake_active = true;
                    self.stealth_dark = true;
                    self.quiescing = false;
                    self.power_hold_active = true;
                    self.power_phase = PowerPhase::PreWake;
                    out.broadcast.push(self.display_event());
                }
                out.broadcast.push(HalEvent::DoorUnlockWake);
                out.broadcast.push(self.power_event(now_ms));
                ok_ack("sim injected", false)
            }
            SimInject::BatteryMv { mv } => {
                if mv > MAX_PLAUSIBLE_BATTERY_MV {
                    return err_ack(AckStatus::InvalidValue, "battery_mv exceeds 20000 mV");
                }
                self.battery_mv = (mv > 0).then_some(mv);
                self.battery_ts_ms = (mv > 0).then_some(now_ms);
                out.broadcast.push(self.power_event(now_ms));
                out.broadcast.push(self.lifecycle_event());
                ok_ack("sim injected", false)
            }
            SimInject::Vehicle {
                speed_kph_x10,
                steering_deg_x10,
                gear,
                parking_brake,
            } => {
                self.speed_kph_x10 = speed_kph_x10;
                self.steering_deg_x10 = steering_deg_x10;
                self.gear = gear;
                if gear != VehicleGear::Reverse {
                    self.prev_non_reverse_gear = gear;
                }
                self.parking_brake = parking_brake;
                out.broadcast.push(self.vehicle_event());
                out.broadcast.push(self.lifecycle_event());
                self.evaluate_drm_failover(now_ms, out);
                ok_ack("sim injected", false)
            }
            SimInject::Illumination {
                night_mode,
                dimmer_level,
            } => {
                let was_night = self.effective_night_mode();
                self.can_night_mode = night_mode;
                self.dimmer_level = dimmer_level;
                if was_night
                    && !self.effective_night_mode()
                    && self.screen_off
                    && !self.stealth_dark
                {
                    self.screen_off = false;
                    self.scrim_alpha = 0;
                    self.last_wake = Some("daylight".to_string());
                }
                out.broadcast.push(self.display_event());
                out.broadcast.push(self.vehicle_event());
                ok_ack("sim injected", false)
            }
            SimInject::Input(ev) => {
                self.process_input(ev, now_ms, out);
                ok_ack("sim injected", false)
            }
            SimInject::Tuner {
                band,
                freq_khz,
                signal,
                stereo,
                station,
                radio_text,
            } => {
                self.tuner_band = band;
                self.tuner_freq_khz = freq_khz;
                self.tuner_signal = signal;
                self.tuner_stereo = stereo;
                self.tuner_station = station;
                self.tuner_radio_text = radio_text;
                out.broadcast.push(self.tuner_event());
                ok_ack("sim injected", false)
            }
            SimInject::AmpProfile { bose_amp } => {
                self.bose_amp = bose_amp;
                let max = self.max_volume();
                self.media_vol = self.media_vol.min(max);
                self.nav_vol = self.nav_vol.min(max);
                self.call_vol = self.call_vol.min(max);
                if bose_amp {
                    self.eq.remove(&AudioEqParam::SpeedVolume);
                    self.eq.entry(AudioEqParam::Centerpoint).or_insert(0);
                    self.eq.entry(AudioEqParam::Audiopilot).or_insert(0);
                } else {
                    self.eq.remove(&AudioEqParam::Centerpoint);
                    self.eq.remove(&AudioEqParam::Audiopilot);
                    self.eq.entry(AudioEqParam::SpeedVolume).or_insert(0);
                }
                out.broadcast_hello = true;
                out.broadcast.push(self.audio_event(now_ms));
                if self.vehicle_capabilities.has_block(VEH_CAP_BLK_BF10) {
                    let prev = self.vehicle_capabilities;
                    self.vehicle_capabilities.amp_type = if bose_amp { 2 } else { 0 };
                    if bose_amp {
                        self.vehicle_capabilities.feature_flags |= VEH_CAP_FEAT_BOSE;
                    } else {
                        self.vehicle_capabilities.feature_flags &= !VEH_CAP_FEAT_BOSE;
                    }
                    if self.vehicle_capabilities != prev {
                        out.broadcast
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::CameraSignal {
                signal,
                standard,
                power_good,
            } => {
                self.cam_signal = signal;
                self.cam_standard = standard;
                self.cam_power_good = power_good;
                out.broadcast.push(self.camera_event());
                ok_ack("sim injected", false)
            }
            SimInject::TimeObservation(mut obs) => {
                if obs.observed_mono_ms == 0 {
                    obs.observed_mono_ms = now_ms;
                }
                self.time_observations.insert(obs.source, obs);
                out.broadcast.push(HalEvent::TimeObservation(obs));
                ok_ack("sim injected", false)
            }
            SimInject::UsbBundle(info) => {
                let next = info.present.then_some(info);
                if next != self.usb_bundle {
                    self.usb_bundle = next;
                    match self.usb_bundle.clone() {
                        Some(bundle) => {
                            let fp = Self::bundle_fingerprint(&bundle);
                            if self.dismissed_bundle_key.as_deref() != Some(fp.as_str()) {
                                self.dismissed_bundle_key = None;
                            }
                            self.log(
                                now_ms,
                                "usb",
                                &format!(
                                    "bundle ready name='{}' dir='{}' can_install={}",
                                    bundle.name, bundle.bundle_dir, bundle.can_install
                                ),
                            );
                            out.broadcast.push(HalEvent::UsbBundleReady(bundle));
                        }
                        None => {
                            self.dismissed_bundle_key = None;
                            self.boot_prompt_yield_deadline_ms = None;
                            self.log(now_ms, "usb", "bundle removed");
                            out.broadcast
                                .push(HalEvent::UsbBundleReady(UsbBundleInfo::absent()));
                            if self.drm_mode == SimDrmMode::BootPrompt {
                                self.guest_drm_yielded = false;
                                self.set_drm_mode(SimDrmMode::Off, now_ms, out);
                            }
                        }
                    }
                    out.broadcast.push(self.lifecycle_event());
                    self.evaluate_drm_failover(now_ms, out);
                }
                ok_ack("sim injected", false)
            }
            SimInject::Powertrain(delta) => {
                if delta.is_empty() {
                    self.powertrain = PowertrainTelemetry::default();
                } else {
                    self.powertrain.merge_from(&delta);
                }
                out.broadcast.push(HalEvent::Powertrain(self.powertrain));
                ok_ack("sim injected", false)
            }
            SimInject::GnssFix(mut fix) => {
                if fix.observed_mono_ms == 0 {
                    fix.observed_mono_ms = now_ms;
                }
                self.gnss_fix = Some(fix.clone());
                out.broadcast.push(HalEvent::GnssFix(fix));
                ok_ack("sim injected", false)
            }
            SimInject::EnergyEconomy(ev) => {
                if ev.is_empty() {
                    self.energy_economy = EnergyEconomyEvent::default();
                } else {
                    self.energy_economy.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::EnergyEconomy(self.energy_economy));
                    if (ev.valid_mask & EEM_VALID_UNITS) != 0 && matches!(ev.dist_unit_cfg, 1 | 2) {
                        let val = VehicleSettingValue::Bool(ev.dist_unit_cfg == 2);
                        self.vehicle_settings
                            .insert(VehicleSettingKey::DistanceUnitMiles, val);
                        out.broadcast.push(HalEvent::VehicleSetting {
                            key_id: VehicleSettingKey::DistanceUnitMiles,
                            key: VehicleSettingKey::DistanceUnitMiles.as_str().to_owned(),
                            value: val,
                        });
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::Maintenance(ev) => {
                if ev.is_empty() {
                    self.maintenance = MaintenanceEvent {
                        oil_deterioration_pct: 0xFF,
                        ..MaintenanceEvent::default()
                    };
                } else {
                    self.maintenance.merge_from(&ev);
                    out.broadcast.push(HalEvent::Maintenance(self.maintenance));
                }
                ok_ack("sim injected", false)
            }
            SimInject::KeylessAndDriver(ev) => {
                if ev.is_empty() {
                    self.keyless_driver = KeylessDriverEvent::default();
                } else {
                    self.keyless_driver.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::KeylessAndDriver(self.keyless_driver));
                }
                ok_ack("sim injected", false)
            }
            SimInject::BodyLightingWipers(ev) => {
                if ev.is_empty() {
                    self.body_lighting_wipers = BodyLightingWipersEvent::default();
                } else {
                    self.body_lighting_wipers.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
                }
                ok_ack("sim injected", false)
            }
            SimInject::SafetyAndAdas(ev) => {
                if ev.is_empty() {
                    self.safety_adas = SafetyAdasEvent::default();
                } else {
                    self.safety_adas.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::SafetyAndAdas(self.safety_adas));
                }
                ok_ack("sim injected", false)
            }
            SimInject::VehicleClock(mut ev) => {
                if ev.is_empty() {
                    self.vehicle_clock = VehicleClockEvent::default();
                } else {
                    let has_valid_delta = ev.global_real_time_ds().is_some()
                        || ev.ig_on_timer_s().is_some()
                        || ev.power_mode_raw().is_some();
                    if has_valid_delta {
                        if ev.observed_mono_ms == 0 {
                            ev.observed_mono_ms = now_ms;
                        }
                        self.vehicle_clock.merge_from(&ev);
                        out.broadcast
                            .push(HalEvent::VehicleClock(self.vehicle_clock));
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::VehicleCapabilities(ev) => {
                if ev.observed_blocks_mask == 0 {
                    self.vehicle_capabilities = VehicleCapabilitiesEvent::default();
                } else {
                    let mut probe = VehicleCapabilitiesEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.vehicle_capabilities.merge_from(&ev);
                        out.broadcast
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::ParkingSensors(ev) => {
                if ev.valid_mask == 0 {
                    self.parking_sensors = ParkingSensorsEvent::default();
                } else if !ev.is_empty() {
                    self.parking_sensors.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::ParkingSensors(self.parking_sensors));
                }
                ok_ack("sim injected", false)
            }
            SimInject::VehicleDynamics(ev) => {
                if ev.valid_mask == 0 {
                    self.vehicle_dynamics = VehicleDynamicsEvent::default();
                } else if ev.has_any_valid_sensor() {
                    self.vehicle_dynamics.merge_from(&ev);
                    out.broadcast
                        .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
                }
                ok_ack("sim injected", false)
            }
            SimInject::HudStatus(ev) => {
                let prev_has_hud = self.has_hud;
                if ev.valid_mask == 0 {
                    self.hud_status = HudStatusEvent::default();
                    self.hud_owner = None;
                    self.hud_nav_owner_client_id = None;
                    self.has_hud = true;
                    let (settings_changed, added_events) = self.sync_sim_hud_settings(true, false);
                    if self.has_hud != prev_has_hud || settings_changed {
                        out.broadcast_hello = true;
                    }
                    out.broadcast.extend(added_events);
                } else {
                    let mut probe = HudStatusEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.hud_status.merge_from(&ev);
                        if (probe.valid_mask & HUD_VALID_EQUIPPED) != 0 {
                            let eq = probe.equipped != 0;
                            self.has_hud = eq;
                            if eq {
                                if (probe.valid_mask & HUD_VALID_TYPE) == 0
                                    && self.hud_status.hud_type() == Some(HUD_TYPE_NONE)
                                {
                                    self.hud_status.valid_mask &= !HUD_VALID_TYPE;
                                }
                            } else {
                                if (probe.valid_mask & HUD_VALID_TYPE) == 0 {
                                    self.hud_status.valid_mask |= HUD_VALID_TYPE;
                                    self.hud_status.hud_type = HUD_TYPE_NONE;
                                }
                                if (probe.valid_mask & HUD_VALID_ACTIVE) == 0
                                    && (self.hud_status.valid_mask & HUD_VALID_ACTIVE) != 0
                                {
                                    self.hud_status.active = 0;
                                }
                                if (probe.valid_mask & HUD_VALID_OWNER) == 0 {
                                    self.hud_owner = None;
                                    self.hud_nav_owner_client_id = None;
                                    if (self.hud_status.valid_mask & HUD_VALID_OWNER) != 0 {
                                        self.hud_status.owner = HUD_OWNER_NONE;
                                    }
                                }
                            }
                        }
                        if (probe.valid_mask & HUD_VALID_OWNER) != 0 {
                            self.hud_owner = self.hud_status.guidance_owner();
                            self.hud_nav_owner_client_id = None;
                        }
                        if (probe.valid_mask & (HUD_VALID_EQUIPPED | HUD_VALID_TYPE)) != 0 {
                            let allow_tilt =
                                self.hud_status.hud_type() == Some(HUD_TYPE_J78_WINDSHIELD);
                            let (settings_changed, added_events) =
                                self.sync_sim_hud_settings(self.has_hud, allow_tilt);
                            if self.has_hud != prev_has_hud || settings_changed {
                                out.broadcast_hello = true;
                            }
                            out.broadcast.extend(added_events);
                        }
                        out.broadcast.push(HalEvent::HudStatus(self.hud_status));
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::VehicleWarnings(ev) => {
                if ev.valid_mask == 0 {
                    self.vehicle_warnings = VehicleWarningsEvent::default();
                } else {
                    let mut probe = VehicleWarningsEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.vehicle_warnings.merge_from(&ev);
                        out.broadcast
                            .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
                    }
                }
                ok_ack("sim injected", false)
            }
            SimInject::BtSsp {
                address,
                name,
                passkey,
                clear,
            } => {
                if clear {
                    out.broadcast.push(HalEvent::BtSspCleared);
                } else {
                    out.broadcast.push(HalEvent::BtSspRequest {
                        address,
                        name,
                        passkey,
                    });
                }
                ok_ack("sim injected", false)
            }
            SimInject::BtDevices(devices) => {
                self.bt_devices = devices;
                out.broadcast.push(self.bluetooth_event());
                ok_ack("sim injected", false)
            }
        }
    }
}

fn sync_healthy_file(run_dir: &Path, healthy: bool) {
    let target = endpoint_path(run_dir, HEALTHY_FILE);
    if healthy {
        let tmp = run_dir.join(format!(".{HEALTHY_FILE}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        if let Ok(mut f) = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
        {
            let _ = f.write_all(b"ready\n");
            let _ = f.sync_all();
            let _ = fs::rename(&tmp, &target);
        }
    } else if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_file()
    {
        let _ = fs::remove_file(&target);
    }
}

fn send_initial_burst(
    client: &HalConn,
    st: &ApiMockState,
    now_ms: u64,
) -> Result<(), ProtocolError> {
    client.send_hello(st.build_hello())?;
    for ev in st.initial_events(now_ms) {
        client.send_event(ev)?;
    }
    Ok(())
}

fn dispatch_step(
    st: &mut ApiMockState,
    shm: &mut StateShmWriter,
    input_server: &mut InputServer,
    clients: &mut Vec<ClientSlot>,
    step: StepEvents,
    now_ms: u64,
) {
    if let Some(h) = step.healthy_state {
        sync_healthy_file(&st.run_dir, h);
    }
    shm.publish(&st.snapshot(now_ms));
    for ev in &step.input {
        let _ = input_server.accept_ready();
        input_server.broadcast(ev);
    }
    if step.broadcast_hello || !step.broadcast.is_empty() {
        let mut dead_cids = Vec::new();
        if step.broadcast_hello {
            let hello_frame = HalFrame::Hello(Box::new(st.build_hello()));
            let mut idx = 0;
            while idx < clients.len() {
                if clients[idx].conn.send_frame(&hello_frame).is_err() {
                    let removed = clients.remove(idx);
                    dead_cids.push(removed.id);
                } else {
                    idx += 1;
                }
            }
        }
        for ev in step.broadcast {
            let needs_ext = ev.requires_extended_telemetry();
            let frame = HalFrame::Event(ev);
            let mut idx = 0;
            while idx < clients.len() {
                if needs_ext && !clients[idx].extended_telemetry_opt_in {
                    idx += 1;
                    continue;
                }
                if clients[idx].conn.send_frame(&frame).is_err() {
                    let removed = clients.remove(idx);
                    dead_cids.push(removed.id);
                } else {
                    idx += 1;
                }
            }
        }
        if !dead_cids.is_empty() {
            for cid in dead_cids {
                let dstep = st.on_peer_disconnected(cid, now_ms);
                if let Some(h) = dstep.healthy_state {
                    sync_healthy_file(&st.run_dir, h);
                }
                shm.publish(&st.snapshot(now_ms));
                for ev in dstep.broadcast {
                    let needs_ext = ev.requires_extended_telemetry();
                    let frame = HalFrame::Event(ev);
                    clients.retain(|c| {
                        (needs_ext && !c.extended_telemetry_opt_in)
                            || c.conn.send_frame(&frame).is_ok()
                    });
                }
            }
        }
    }
}

struct CamShmDriverState {
    prev_reverse: bool,
    prev_signal: CameraSignalState,
    publishing: bool,
    last_publish_ms: Option<u64>,
    coast_until_ms: Option<u64>,
}

impl CamShmDriverState {
    fn new(st: &ApiMockState) -> Self {
        Self {
            prev_reverse: st.is_reverse(),
            prev_signal: st.cam_signal,
            publishing: false,
            last_publish_ms: None,
            coast_until_ms: None,
        }
    }

    fn sync(&mut self, st: &ApiMockState, cam_shm: &mut CameraShmPublisher, now_ms: u64) {
        let rev = st.is_reverse();
        if rev != self.prev_reverse {
            cam_shm.set_demand(rev);
            self.prev_reverse = rev;
            if rev {
                self.coast_until_ms = None;
            } else if self.publishing && st.cam_signal != CameraSignalState::NoSignal {
                self.coast_until_ms = Some(now_ms.saturating_add(CAM_SHM_POST_REVERSE_COAST_MS));
            } else {
                self.coast_until_ms = None;
            }
        }

        let coasting = match self.coast_until_ms {
            Some(until) if now_ms < until => true,
            Some(_) => {
                self.coast_until_ms = None;
                false
            }
            None => false,
        };

        let want_publish = rev || coasting || cam_shm.demand() != 0;
        if st.cam_signal == CameraSignalState::NoSignal {
            self.coast_until_ms = None;
            if self.publishing || self.prev_signal != CameraSignalState::NoSignal {
                cam_shm.set_no_signal();
                self.publishing = false;
                self.last_publish_ms = None;
            }
        } else if want_publish {
            let due = !self.publishing
                || self
                    .last_publish_ms
                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= CAM_SHM_FRAME_INTERVAL_MS);
            if due {
                cam_shm.publish_rgb565_frame(
                    cached_camera_shm_rgb565(),
                    CAM_SHM_SIM_W,
                    CAM_SHM_SIM_H,
                    CAM_SHM_SIM_FPS_X10,
                    CAM_SHM_SIGNAL_LOCKED,
                );
                self.publishing = true;
                self.last_publish_ms = Some(now_ms);
            }
        } else if self.publishing || self.prev_signal == CameraSignalState::NoSignal {
            cam_shm.set_idle(CAM_SHM_SIGNAL_UNKNOWN);
            self.publishing = false;
            self.last_publish_ms = None;
        }
        self.prev_signal = st.cam_signal;
    }
}

fn run_sim_loop(
    mut st: ApiMockState,
    mut shm: StateShmWriter,
    mut cam_shm: CameraShmPublisher,
    hal_server: HalServer,
    mut input_server: InputServer,
    stop: Arc<AtomicBool>,
    clock_offset_ms: Arc<AtomicU64>,
) {
    let start = Instant::now();
    let monotonic_ms = || {
        (start.elapsed().as_millis() as u64).saturating_add(clock_offset_ms.load(Ordering::Relaxed))
    };

    let mut clients: Vec<ClientSlot> = Vec::new();
    let mut next_cid: u64 = 1;
    let mut cam_driver = CamShmDriverState::new(&st);

    while !stop.load(Ordering::Acquire) {
        let _ = input_server.accept_ready();

        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(1 + clients.len());
        fds.push(libc::pollfd {
            fd: hal_server.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for c in &clients {
            fds.push(libc::pollfd {
                fd: c.conn.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 5) };
        let _ = input_server.accept_ready();
        let now_ms = monotonic_ms();

        if rc > 0 {
            // 1. Accept waiting hal.sock clients
            if (fds[0].revents & libc::POLLIN) != 0 {
                while let Ok(Some(conn)) = hal_server.accept_nonblocking() {
                    if clients.len() >= MAX_HAL_CLIENTS {
                        break;
                    }
                    let peer_pid = conn.peer_pid();
                    if send_initial_burst(&conn, &st, now_ms).is_ok() {
                        let cid = next_cid;
                        next_cid = next_cid.wrapping_add(1).max(1);
                        clients.push(ClientSlot {
                            id: cid,
                            conn,
                            peer_pid,
                            extended_telemetry_opt_in: false,
                        });
                    }
                }
            }

            // 2. Service ready hal.sock clients
            let mut ready_cmds: Vec<(u64, Option<libc::pid_t>, u32, bool, HalCommand)> = Vec::new();
            let mut unknown_ops: Vec<(u64, u16)> = Vec::new();
            let mut dead_cids: Vec<u64> = Vec::new();
            let hal_count = clients.len().min(fds.len().saturating_sub(1));

            for i in 0..hal_count {
                let rev = fds[1 + i].revents;
                let cid = clients[i].id;
                let peer_pid = clients[i].peer_pid;
                if (rev & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    && (rev & libc::POLLIN) == 0
                {
                    dead_cids.push(cid);
                    continue;
                }
                if (rev & libc::POLLIN) != 0 {
                    loop {
                        match clients[i].conn.try_recv() {
                            Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                                ready_cmds.push((cid, peer_pid, id, want_ack, cmd));
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(ProtocolError::UnknownOpcode(op)) => {
                                unknown_ops.push((cid, op));
                                break;
                            }
                            Err(_) => {
                                dead_cids.push(cid);
                                break;
                            }
                        }
                    }
                }
            }

            for (cid, op) in unknown_ops {
                let ack = HalAck {
                    status: AckStatus::UnknownOpcode,
                    detail: format!("unknown opcode 0x{op:04x}"),
                    persisted: false,
                };
                if let Some(slot) = clients.iter().find(|c| c.id == cid)
                    && slot.conn.send_ack(0, ack).is_err()
                {
                    dead_cids.push(cid);
                }
            }

            for (cid, peer_pid, id, want_ack, cmd) in ready_cmds {
                let now_cmd = monotonic_ms();
                let guest_ready_ext = match cmd {
                    HalCommand::GuestReady { caps } => {
                        Some((caps & GUEST_CAP_EXTENDED_TELEMETRY) != 0)
                    }
                    _ => None,
                };
                let (ack, mut step) = st.handle_command(cmd, cid, peer_pid, now_cmd);

                // Linearizable contract order: sync `healthy` + `state.shm` + `camera.shm` strictly
                // BEFORE sending unicast events or `Ack`, then broadcast events.
                if let Some(h) = step.healthy_state.take() {
                    sync_healthy_file(&st.run_dir, h);
                }
                shm.publish(&st.snapshot(now_cmd));
                cam_driver.sync(&st, &mut cam_shm, now_cmd);

                let mut send_failed = false;
                if let Some(slot) = clients.iter_mut().find(|c| c.id == cid) {
                    if let Some(ext) = guest_ready_ext
                        && ack.status == AckStatus::Ok
                    {
                        slot.extended_telemetry_opt_in = ext;
                    }
                    for ev in step.unicast.drain(..) {
                        if slot.conn.send_event(ev).is_err() {
                            send_failed = true;
                            break;
                        }
                    }
                    if !send_failed && want_ack && slot.conn.send_ack(id, ack).is_err() {
                        send_failed = true;
                    }
                }
                if send_failed {
                    dead_cids.push(cid);
                }
                dispatch_step(
                    &mut st,
                    &mut shm,
                    &mut input_server,
                    &mut clients,
                    step,
                    now_cmd,
                );
            }

            if !dead_cids.is_empty() {
                dead_cids.sort_unstable();
                dead_cids.dedup();
                for cid in dead_cids {
                    if let Some(pos) = clients.iter().position(|c| c.id == cid) {
                        clients.remove(pos);
                    }
                    let dstep = st.on_peer_disconnected(cid, now_ms);
                    dispatch_step(
                        &mut st,
                        &mut shm,
                        &mut input_server,
                        &mut clients,
                        dstep,
                        now_ms,
                    );
                }
            }
        }

        // 3. Advance watchdog / pairing timers and 30 fps simulated `camera.shm` cadence
        let tick_now = monotonic_ms();
        let tstep = st.tick(tick_now);
        if tstep.healthy_state.is_some()
            || tstep.broadcast_hello
            || !tstep.broadcast.is_empty()
            || !tstep.input.is_empty()
        {
            dispatch_step(
                &mut st,
                &mut shm,
                &mut input_server,
                &mut clients,
                tstep,
                tick_now,
            );
        }
        cam_driver.sync(&st, &mut cam_shm, tick_now);
    }
}

fn ok_ack(detail: &str, persisted: bool) -> HalAck {
    HalAck {
        status: AckStatus::Ok,
        detail: detail.to_string(),
        persisted,
    }
}

fn err_ack(status: AckStatus, detail: &str) -> HalAck {
    HalAck {
        status,
        detail: detail.to_string(),
        persisted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::CAM_SHM_SIGNAL_WARMING;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_cam_fixture(
        tag: &str,
    ) -> (PathBuf, ApiMockState, CameraShmPublisher, CamShmDriverState) {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/mzd-sim-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir test dir");
        let st = ApiMockState::new(dir.clone());
        let cam_shm = CameraShmPublisher::create(&endpoint_path(&dir, CAM_SHM_FILE))
            .expect("create camera.shm");
        let driver = CamShmDriverState::new(&st);
        (dir, st, cam_shm, driver)
    }

    fn set_reverse(st: &mut ApiMockState, engaged: bool, now_ms: u64) {
        let (ack, _) = st.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged,
                source: ReverseSource::Sim,
            }),
            1,
            None,
            now_ms,
        );
        assert_eq!(ack.status, AckStatus::Ok);
    }

    fn set_cam_signal(st: &mut ApiMockState, signal: CameraSignalState, now_ms: u64) {
        let (ack, _) = st.handle_command(
            HalCommand::SimInject(SimInject::CameraSignal {
                signal,
                standard: VideoStandard::Ntsc,
                power_good: signal != CameraSignalState::NoSignal,
            }),
            1,
            None,
            now_ms,
        );
        assert_eq!(ack.status, AckStatus::Ok);
    }

    #[test]
    fn acc_on_clears_screen_off_and_scrim_set_during_sleep_animation() {
        let mut st = ApiMockState::new(PathBuf::from("/tmp/mzd-sim-acc-wake-test"));

        // Simulate Guest blanking screen during ACC-Off sleep animation (sets screen_off + scrim=255).
        let (ack_off, _) = st.handle_command(HalCommand::SetScreenOff { off: true }, 1, None, 100);
        assert_eq!(ack_off.status, AckStatus::Ok);
        let _ = st.handle_command(
            HalCommand::SimInject(SimInject::Acc {
                on: false,
                ignition: IgnitionState::Off,
            }),
            2,
            None,
            120,
        );
        let snap_off = st.snapshot(120);
        assert!(!snap_off.is_acc_on());
        assert!(snap_off.has_flag(MzdFlags::SCREEN_OFF));
        assert_eq!(snap_off.scrim_alpha, 255);

        // Turning ACC back On must clear both screen_off and scrim_alpha immediately.
        let (_, step_on) = st.handle_command(
            HalCommand::SimInject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            }),
            2,
            None,
            200,
        );
        let snap_on = st.snapshot(200);
        assert!(snap_on.is_acc_on());
        assert!(
            !snap_on.has_flag(MzdFlags::SCREEN_OFF),
            "ACC On must clear SCREEN_OFF left set during sleep animation"
        );
        assert_eq!(snap_on.scrim_alpha, 0, "ACC On must clear scrim_alpha");
        assert!(
            step_on.broadcast.iter().any(|ev| matches!(
                ev,
                HalEvent::Display {
                    screen_off: false,
                    scrim_alpha: 0,
                    ..
                }
            )),
            "ACC On must broadcast woke Display event"
        );
    }

    #[test]
    fn cam_shm_post_reverse_coast_stays_warm_for_500ms_then_idles() {
        let (dir, mut st, mut cam_shm, mut driver) = test_cam_fixture("coast-expire");

        // Boot parked -> idle.
        driver.sync(&st, &mut cam_shm, 0);
        let h0 = cam_shm.read_header();
        assert_eq!(h0.active, 0);
        assert_eq!(h0.demand, 0);
        assert_eq!(h0.frame_seq, 0);

        // Engage Reverse -> active=1, demand=1, locked frame published.
        set_reverse(&mut st, true, 100);
        driver.sync(&st, &mut cam_shm, 100);
        let h_rev = cam_shm.read_header();
        assert_eq!(h_rev.active, 1);
        assert_eq!(h_rev.demand, 1);
        assert_eq!(h_rev.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);
        assert_eq!(h_rev.frame_seq, 1);

        // Disengage Reverse at t=200 -> demand clears immediately, but camera.shm stays warm.
        set_reverse(&mut st, false, 200);
        driver.sync(&st, &mut cam_shm, 200);
        let h_exit = cam_shm.read_header();
        assert_eq!(h_exit.demand, 0);
        assert_eq!(
            h_exit.active, 1,
            "camera.shm must stay active during post-Reverse exit crossfade"
        );
        assert_eq!(h_exit.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);

        // Mid-coast (t=450, +250 ms) -> still active and publishing fresh frames.
        driver.sync(&st, &mut cam_shm, 450);
        let h_mid = cam_shm.read_header();
        assert_eq!(h_mid.active, 1);
        assert_eq!(h_mid.demand, 0);
        assert_eq!(h_mid.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);
        assert!(h_mid.frame_seq > h_exit.frame_seq);

        // Last millisecond inside coast window (< 500 ms -> t=699) -> still warm.
        driver.sync(&st, &mut cam_shm, 200 + CAM_SHM_POST_REVERSE_COAST_MS - 1);
        let h_edge = cam_shm.read_header();
        assert_eq!(h_edge.active, 1, "t=exit+499ms must still stay warm");
        assert_eq!(h_edge.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);
        assert!(h_edge.frame_seq > h_mid.frame_seq);

        // At exact coast expiry (>= 500 ms -> t=700) -> drops cleanly to idle with frozen seq.
        driver.sync(&st, &mut cam_shm, 200 + CAM_SHM_POST_REVERSE_COAST_MS);
        let h_idle = cam_shm.read_header();
        assert_eq!(h_idle.active, 0, "t=exit+500ms must transition to idle");
        assert_eq!(h_idle.demand, 0);
        assert_eq!(h_idle.camera_signal_state, CAM_SHM_SIGNAL_UNKNOWN);
        assert_eq!(h_idle.frame_seq, h_edge.frame_seq);

        // Subsequent ticks remain idle.
        driver.sync(&st, &mut cam_shm, 200 + CAM_SHM_POST_REVERSE_COAST_MS + 100);
        let h_after = cam_shm.read_header();
        assert_eq!(h_after.active, 0);
        assert_eq!(h_after.frame_seq, h_edge.frame_seq);

        drop(cam_shm);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cam_shm_post_reverse_coast_aborts_immediately_on_no_signal() {
        let (dir, mut st, mut cam_shm, mut driver) = test_cam_fixture("coast-nosig");

        set_reverse(&mut st, true, 100);
        driver.sync(&st, &mut cam_shm, 100);
        set_reverse(&mut st, false, 200);
        driver.sync(&st, &mut cam_shm, 200);
        assert_eq!(cam_shm.read_header().active, 1);

        // NoSignal during coast must immediately drop active=0 and set_no_signal().
        set_cam_signal(&mut st, CameraSignalState::NoSignal, 300);
        driver.sync(&st, &mut cam_shm, 300);
        let h_ns = cam_shm.read_header();
        assert_eq!(h_ns.active, 0, "NoSignal must abort coast immediately");
        assert_eq!(h_ns.camera_signal_state, CAM_SHM_SIGNAL_WARMING);

        // Recovering to Locked while still parked (even inside the original 500 ms window)
        // must remain idle instead of spuriously resuming coast publishing.
        set_cam_signal(&mut st, CameraSignalState::Locked, 400);
        driver.sync(&st, &mut cam_shm, 400);
        let h_rec = cam_shm.read_header();
        assert_eq!(h_rec.active, 0);
        assert_eq!(h_rec.camera_signal_state, CAM_SHM_SIGNAL_UNKNOWN);
        assert_eq!(h_rec.frame_seq, h_ns.frame_seq);

        drop(cam_shm);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cam_shm_reverse_reentry_during_coast_cancels_coast_cleanly() {
        let (dir, mut st, mut cam_shm, mut driver) = test_cam_fixture("coast-reenter");

        // Reverse ON -> OFF (starts coast until t=700).
        set_reverse(&mut st, true, 100);
        driver.sync(&st, &mut cam_shm, 100);
        set_reverse(&mut st, false, 200);
        driver.sync(&st, &mut cam_shm, 200);
        assert_eq!(cam_shm.read_header().active, 1);
        assert_eq!(cam_shm.read_header().demand, 0);

        // Re-enter Reverse mid-coast at t=400 -> cancels coast without dropping active=0.
        set_reverse(&mut st, true, 400);
        driver.sync(&st, &mut cam_shm, 400);
        let h_re = cam_shm.read_header();
        assert_eq!(h_re.active, 1);
        assert_eq!(h_re.demand, 1);
        assert_eq!(h_re.camera_signal_state, CAM_SHM_SIGNAL_LOCKED);

        // Advance well past the original t=700 coast deadline -> remains live in Reverse.
        driver.sync(&st, &mut cam_shm, 750);
        let h_past = cam_shm.read_header();
        assert_eq!(h_past.active, 1);
        assert_eq!(h_past.demand, 1);
        assert!(h_past.frame_seq > h_re.frame_seq);

        // Second Reverse exit at t=1000 starts a fresh 500 ms coast (warm at 1499, idle at 1500).
        set_reverse(&mut st, false, 1000);
        driver.sync(&st, &mut cam_shm, 1000);
        driver.sync(&st, &mut cam_shm, 1000 + CAM_SHM_POST_REVERSE_COAST_MS - 1);
        assert_eq!(cam_shm.read_header().active, 1);
        driver.sync(&st, &mut cam_shm, 1000 + CAM_SHM_POST_REVERSE_COAST_MS);
        assert_eq!(cam_shm.read_header().active, 0);
        assert_eq!(
            cam_shm.read_header().camera_signal_state,
            CAM_SHM_SIGNAL_UNKNOWN
        );

        drop(cam_shm);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cam_shm_exiting_reverse_while_no_signal_does_not_start_coast() {
        let (dir, mut st, mut cam_shm, mut driver) = test_cam_fixture("coast-rev-nosig");

        set_reverse(&mut st, true, 100);
        driver.sync(&st, &mut cam_shm, 100);
        set_cam_signal(&mut st, CameraSignalState::NoSignal, 150);
        driver.sync(&st, &mut cam_shm, 150);
        assert_eq!(cam_shm.read_header().active, 0);

        set_reverse(&mut st, false, 200);
        driver.sync(&st, &mut cam_shm, 200);
        assert_eq!(cam_shm.read_header().active, 0);
        assert_eq!(cam_shm.read_header().demand, 0);

        set_cam_signal(&mut st, CameraSignalState::Locked, 300);
        driver.sync(&st, &mut cam_shm, 300);
        assert_eq!(cam_shm.read_header().active, 0);
        assert_eq!(
            cam_shm.read_header().camera_signal_state,
            CAM_SHM_SIGNAL_UNKNOWN
        );

        drop(cam_shm);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave29_sim_server_vehicle_settings_hud_and_interlocks() {
        let mut st = ApiMockState::new(PathBuf::from("/tmp/mzd-sim-w29-veh-settings"));
        let hello = st.build_hello();
        assert!(hello.has_hud);
        assert_eq!(hello.hud_support, CapabilitySupport::Verified);
        assert_eq!(hello.vehicle_settings.len(), 25);
        assert_ne!(
            hello.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
            0
        );
        assert_eq!(
            hello.verified_bcm_mask & VehicleSettingKey::HudTilt.mask_bit(),
            0
        );
        assert!(st.initial_events(0).iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::InteriorLightTimeoutSec,
                value: VehicleSettingValue::Int(15),
                ..
            }
        )));

        // Valid parked write broadcasts EvtVehicleSetting
        let (ack_ok, step_ok) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::InteriorLightTimeoutSec,
                key: String::new(),
                value: VehicleSettingValue::Int(7),
            },
            1,
            None,
            100,
        );
        assert_eq!(ack_ok.status, AckStatus::Ok);
        assert!(step_ok.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::InteriorLightTimeoutSec,
                value: VehicleSettingValue::Int(7),
                ..
            }
        )));

        // Invalid discrete LUT value (12 s) -> InvalidValue; AT6 DoorLockMode 5 succeeds while 6 -> InvalidValue
        let (ack_bad_lut, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::InteriorLightTimeoutSec,
                key: String::new(),
                value: VehicleSettingValue::Int(12),
            },
            1,
            None,
            110,
        );
        assert_eq!(ack_bad_lut.status, AckStatus::InvalidValue);
        let (ack_ok_dl5, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::DoorLockMode,
                key: String::new(),
                value: VehicleSettingValue::Int(5),
            },
            1,
            None,
            118,
        );
        assert_eq!(ack_ok_dl5.status, AckStatus::Ok);
        let (ack_bad_dl, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::DoorLockMode,
                key: String::new(),
                value: VehicleSettingValue::Int(6),
            },
            1,
            None,
            120,
        );
        assert_eq!(ack_bad_dl.status, AckStatus::InvalidValue);

        // Moving blocks chassis settings while allowing HUD & Units
        st.speed_kph_x10 = 400;
        let (ack_mv, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                key: String::new(),
                value: VehicleSettingValue::Bool(false),
            },
            1,
            None,
            130,
        );
        assert_eq!(ack_mv.status, AckStatus::BlockedByInterlock);
        let (ack_hud_mv, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudHeight,
                key: String::new(),
                value: VehicleSettingValue::Int(4),
            },
            1,
            None,
            140,
        );
        assert_eq!(ack_hud_mv.status, AckStatus::Ok);

        // CmdSetHudBrightness syncs HudBrightness (-20..=+20)
        let (ack_hb, step_hb) =
            st.handle_command(HalCommand::SetHudBrightness { percent: 100 }, 1, None, 150);
        assert_eq!(ack_hb.status, AckStatus::Ok);
        assert!(step_hb.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::HudBrightness,
                value: VehicleSettingValue::Int(20),
                ..
            }
        )));

        // Unequipped key -> Unsupported; Reverse -> InhibitedByReverse; key mismatch -> BadRequest
        let (ack_un, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudTilt,
                key: String::new(),
                value: VehicleSettingValue::Int(0),
            },
            1,
            None,
            160,
        );
        assert_eq!(ack_un.status, AckStatus::Unsupported);
        let (ack_mm, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudHeight,
                key: "walk_away_lock".to_string(),
                value: VehicleSettingValue::Int(0),
            },
            1,
            None,
            170,
        );
        assert_eq!(ack_mm.status, AckStatus::BadRequest);
        // IgnitionState::Acc (IG1 OFF) and IgnitionState::Start (cranking) must both fail closed!
        st.speed_kph_x10 = 0;
        for blocked_ign in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start] {
            st.ignition = blocked_ign;
            let (ack_vs, step_vs) = st.handle_command(
                HalCommand::SetVehicleSetting {
                    key_id: VehicleSettingKey::HudHeight,
                    key: String::new(),
                    value: VehicleSettingValue::Int(0),
                },
                1,
                None,
                172,
            );
            assert_eq!(
                ack_vs.status,
                AckStatus::BlockedByInterlock,
                "SetVehicleSetting must block in {blocked_ign:?}"
            );
            assert!(step_vs.broadcast.is_empty());
            let (ack_hb_blk, step_hb_blk) =
                st.handle_command(HalCommand::SetHudBrightness { percent: 50 }, 1, None, 174);
            assert_eq!(
                ack_hb_blk.status,
                AckStatus::BlockedByInterlock,
                "SetHudBrightness must block in {blocked_ign:?}"
            );
            assert!(step_hb_blk.broadcast.is_empty());
        }
        st.ignition = IgnitionState::Run;

        set_reverse(&mut st, true, 180);
        let (ack_rev, _) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::HudHeight,
                key: String::new(),
                value: VehicleSettingValue::Int(0),
            },
            1,
            None,
            190,
        );
        assert_eq!(ack_rev.status, AckStatus::InhibitedByReverse);
    }

    #[test]
    fn wave30_sim_server_energy_economy_defaults_inject_and_maint_ig_on_interlock() {
        use mzd_protocol::{
            DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY, EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS,
            EEM_VALID_FUEL_EQUIP, EEM_VALID_REGEN_EQUIP, GUEST_CAP_EXTENDED_TELEMETRY,
            MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_OIL_DETERIORATION, MaintenanceAction,
        };

        let dir = std::env::temp_dir().join(format!("mzd-vm-w30-sim-test-{}", std::process::id()));
        let mut st = ApiMockState::new(dir);

        // 1. CmdGuestReady WITHOUT GUEST_CAP_EXTENDED_TELEMETRY emits zero Eco/Maintenance events.
        let (ack_legacy, step_legacy) =
            st.handle_command(HalCommand::GuestReady { caps: 0x0003 }, 1, None, 100);
        assert_eq!(ack_legacy.status, AckStatus::Ok);
        assert!(
            !step_legacy
                .unicast
                .iter()
                .any(|e| matches!(e, HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))),
            "legacy guest must not receive extended telemetry"
        );

        // 2. CmdGuestReady WITH GUEST_CAP_EXTENDED_TELEMETRY unicasts realistic US Mazda3 default!
        let (ack_ext, step_ext) = st.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            2,
            None,
            110,
        );
        assert_eq!(ack_ext.status, AckStatus::Ok);
        let eem = step_ext
            .unicast
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("opt-in guest must receive default US Mazda3 EvtEnergyEconomy");
        assert_eq!(eem.ieloop_equipped(), Some(true));
        assert_eq!(eem.istop_equipped(), Some(false));
        assert!(eem.dcdc_valid());
        assert_eq!(eem.dcdc_ctl_start(), Some(true));
        assert_eq!(eem.dcdc_direct_connect_relay(), Some(false));
        assert!(!eem.dcdc_charging_12v_recovery());
        assert!(
            step_ext
                .unicast
                .iter()
                .any(|e| matches!(e, HalEvent::Maintenance(_))),
            "opt-in guest must receive default EvtMaintenance"
        );

        // 3. SimInject::EnergyEconomy merges into cached snapshot without wiping existing defaults.
        let injected = EnergyEconomyEvent {
            valid_mask: EEM_VALID_DCDC
                | EEM_VALID_REGEN_EQUIP
                | EEM_VALID_FUEL_EQUIP
                | EEM_VALID_EQUIP_FLAGS,
            regen_type: 2,
            fuel_type: 1,
            dcdc_flags: DCDC_FLAG_CTL_START | DCDC_FLAG_DIR_CNNCT_RLY,
            dcdc_out_u_rq: 171,
            dcdc_soc_chrg_over_u_rq: 17,
            ..EnergyEconomyEvent::default()
        };
        let (ack_inj, step_inj) = st.handle_command(
            HalCommand::SimInject(SimInject::EnergyEconomy(injected)),
            2,
            None,
            120,
        );
        assert_eq!(ack_inj.status, AckStatus::Ok);
        let merged = step_inj
            .broadcast
            .iter()
            .find_map(|e| match e {
                HalEvent::EnergyEconomy(v) => Some(*v),
                _ => None,
            })
            .expect("SimInject::EnergyEconomy must broadcast merged EvtEnergyEconomy");
        assert_eq!(merged.cluster_avg_fuel_raw, 793);
        assert_eq!(merged.cap_charge_bar_lvl, 4);
        assert!(merged.dcdc_charging_12v_recovery());
        assert_eq!(merged.dcdc_direct_connect_relay(), Some(true));
        assert!(st.energy_economy.dcdc_charging_12v_recovery());
        assert_eq!(st.energy_economy.dcdc_direct_connect_relay(), Some(true));

        // 4. CmdMaintenanceAction writes require IgnitionState::Run; PollEngineConf stays allowed!
        for blocked_ign in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start] {
            st.ignition = blocked_ign;
            let (ack_w, _) = st.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                2,
                None,
                130,
            );
            assert_eq!(
                ack_w.status,
                AckStatus::BlockedByInterlock,
                "SimServer maintenance write must fail closed in {blocked_ign:?}"
            );
            let (ack_p, _) = st.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_POLL_ENGINE_CONF,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                2,
                None,
                135,
            );
            assert_eq!(
                ack_p.status,
                AckStatus::Ok,
                "SimServer PollEngineConf must stay allowed in {blocked_ign:?}"
            );
        }

        // Parked IG-ON succeeds and mutates oil_deterioration_pct -> 100 + reset_echo -> 1 + broadcasts EvtMaintenance!
        st.ignition = IgnitionState::Run;
        st.maintenance.oil_deterioration_pct = 20;
        st.maintenance.oil_deterioration_warn = 1;
        let (ack_ok, step_reset) = st.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            }),
            2,
            None,
            140,
        );
        assert_eq!(ack_ok.status, AckStatus::Ok);
        let reset_m = step_reset
            .broadcast
            .iter()
            .find_map(|e| match e {
                HalEvent::Maintenance(m) => Some(*m),
                _ => None,
            })
            .expect("ResetOilDeterioration must emit EvtMaintenance");
        assert_eq!(reset_m.oil_life_pct(), Some(100));
        assert!(!reset_m.is_oil_warning_active());
        assert_eq!(reset_m.oil_deterioration_reset_echo, 1);

        // ResetScheduledMaint updates maint_wrench_active & emits EvtMaintenance.
        let (ack_due, step_due) = st.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction::set_scheduled_maint_due()),
            2,
            None,
            145,
        );
        assert_eq!(ack_due.status, AckStatus::Ok);
        assert!(step_due.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::Maintenance(m) if m.is_wrench_active()
        )));

        // ResetAvgFuel clears cluster_avg_fuel_raw to SNA and broadcasts EvtEnergyEconomy.
        let (ack_avg, step_avg) = st.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction::reset_avg_fuel()),
            2,
            None,
            150,
        );
        assert_eq!(ack_avg.status, AckStatus::Ok);
        assert!(step_avg.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::EnergyEconomy(e) if e.cluster_avg_fuel_l_per_100km_x100().is_none()
        )));

        // DistanceUnitMiles toggle syncs energy_economy.dist_unit_cfg (1 km / 2 miles) and emits EvtEnergyEconomy.
        let (ack_km, step_km) = st.handle_command(
            HalCommand::SetVehicleSetting {
                key_id: VehicleSettingKey::DistanceUnitMiles,
                key: String::new(),
                value: VehicleSettingValue::Bool(false),
            },
            2,
            None,
            155,
        );
        assert_eq!(ack_km.status, AckStatus::Ok);
        assert!(step_km.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::EnergyEconomy(e) if e.dist_unit_cfg == 1
        )));

        // SimInject::AmpProfile flips Bose -> Standard and flags broadcast_hello BEFORE EvtAudio.
        let (ack_bose, step_bose) = st.handle_command(
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
            2,
            None,
            160,
        );
        assert_eq!(ack_bose.status, AckStatus::Ok);
        assert!(step_bose.broadcast_hello);
        let updated_hello = st.build_hello();
        assert!(!updated_hello.bose_amp);
        assert!(updated_hello.is_eq_live(AudioEqParam::SpeedVolume));
        assert!(!updated_hello.is_eq_live(AudioEqParam::Centerpoint));

        // SimInject::Maintenance, BtSsp, BtDevices all work cleanly.
        let (ack_m, step_m) = st.handle_command(
            HalCommand::SimInject(SimInject::Maintenance(MaintenanceEvent {
                valid_mask: MAINT_VALID_OIL_DTR_PCT,
                oil_deterioration_pct: 50,
                ..MaintenanceEvent::default()
            })),
            2,
            None,
            165,
        );
        assert_eq!(ack_m.status, AckStatus::Ok);
        assert!(step_m.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::Maintenance(m) if m.oil_life_pct() == Some(50)
        )));

        let (ack_ssp, step_ssp) = st.handle_command(
            HalCommand::SimInject(SimInject::BtSsp {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Test Phone".to_string(),
                passkey: 123_456,
                clear: false,
            }),
            2,
            None,
            170,
        );
        assert_eq!(ack_ssp.status, AckStatus::Ok);
        assert!(step_ssp.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::BtSspRequest {
                passkey: 123_456,
                ..
            }
        )));

        let (ack_dev, step_dev) = st.handle_command(
            HalCommand::SimInject(SimInject::BtDevices(vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Test Phone".to_string(),
                connected: true,
                connecting: false,
            }])),
            2,
            None,
            175,
        );
        assert_eq!(ack_dev.status, AckStatus::Ok);
        assert!(step_dev.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth { devices, .. } if devices.len() == 1 && devices[0].connected
        )));
    }

    #[test]
    fn sim_server_options_bose_off_and_dynamic_bose_rebroadcasts_hello() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/mzd-sim-bose-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _srv = SimServerHandle::start_with_options(
            &dir,
            Arc::new(AtomicU64::new(0)),
            SimServerOptions { bose_amp: false },
        )
        .expect("start standard-amp sim server");

        let mut cli =
            mzd_protocol::HalClient::connect(&endpoint_path(&dir, HAL_SOCK_FILE)).unwrap();
        // Initial Hello reflects --bose off (Standard trim).
        let first = cli.recv().unwrap();
        match first {
            HalFrame::Hello(h) => {
                assert!(!h.bose_amp);
                assert!(h.is_eq_live(AudioEqParam::SpeedVolume));
                assert!(!h.is_eq_live(AudioEqParam::Centerpoint));
            }
            other => panic!("expected initial Hello, got {other:?}"),
        }

        // Inject `bose on` -> client MUST receive fresh HalFrame::Hello BEFORE EvtAudio!
        cli.send_cmd(
            77,
            true,
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: true }),
        )
        .unwrap();
        let mut saw_hello = false;
        let mut saw_audio_after_hello = false;
        for _ in 0..64 {
            match cli.recv().unwrap() {
                HalFrame::Hello(h) if h.bose_amp => {
                    assert!(h.is_eq_live(AudioEqParam::Centerpoint));
                    assert!(!h.is_eq_live(AudioEqParam::SpeedVolume));
                    saw_hello = true;
                }
                HalFrame::Event(HalEvent::Audio { bose_amp: true, .. }) if saw_hello => {
                    saw_audio_after_hello = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_hello, "bose on must re-broadcast HalFrame::Hello");
        assert!(
            saw_audio_after_hello,
            "EvtAudio must follow updated HalFrame::Hello"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sparse_eco_over_u_preserves_dcdc_ctl_start_until_explicitly_cleared() {
        let mut st = ApiMockState::new(PathBuf::from("/tmp/mzd-sim-eco-dcdc-test"));
        assert_eq!(st.energy_economy.dcdc_flags, DCDC_FLAG_CTL_START);
        assert_eq!(st.energy_economy.dcdc_out_u_rq, 160);
        assert_eq!(st.energy_economy.dcdc_soc_chrg_over_u_rq, 31);

        // `eco --over-u 17` must preserve DCDC_FLAG_CTL_START & dcdc_out_u_rq=160!
        let over_u = match crate::inject::parse_command(&["eco", "--over-u", "17"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected action: {other:?}"),
        };
        let (ack1, _) = st.handle_command(HalCommand::SimInject(over_u), 2, None, 100);
        assert_eq!(ack1.status, AckStatus::Ok);
        assert_eq!(st.energy_economy.dcdc_flags, DCDC_FLAG_CTL_START);
        assert_eq!(st.energy_economy.dcdc_out_u_rq, 160);
        assert_eq!(st.energy_economy.dcdc_soc_chrg_over_u_rq, 17);

        // Explicit `eco --ctl-start off` clears DCDC_FLAG_CTL_START while keeping voltages intact.
        let ctl_off = match crate::inject::parse_command(&["eco", "--ctl-start", "off"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected action: {other:?}"),
        };
        let (ack2, _) = st.handle_command(HalCommand::SimInject(ctl_off), 2, None, 110);
        assert_eq!(ack2.status, AckStatus::Ok);
        assert_eq!(st.energy_economy.dcdc_flags, 0);
        assert_eq!(st.energy_economy.dcdc_out_u_rq, 160);
        assert_eq!(st.energy_economy.dcdc_soc_chrg_over_u_rq, 17);
    }

    #[test]
    fn eco_dist_unit_syncs_distance_unit_miles_setting_and_emits_event() {
        let mut st = ApiMockState::new(PathBuf::from("/tmp/mzd-sim-eco-dist-unit"));
        assert_eq!(
            st.vehicle_settings
                .get(&VehicleSettingKey::DistanceUnitMiles),
            Some(&VehicleSettingValue::Bool(true))
        );

        // `eco --dist-unit km` updates both energy_economy.dist_unit_cfg=1 AND DistanceUnitMiles=false.
        let eco_km = match crate::inject::parse_command(&["eco", "--dist-unit", "km"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected action: {other:?}"),
        };
        let (ack_km, step_km) = st.handle_command(HalCommand::SimInject(eco_km), 2, None, 100);
        assert_eq!(ack_km.status, AckStatus::Ok);
        assert_eq!(st.energy_economy.dist_unit_cfg, 1);
        assert_eq!(
            st.vehicle_settings
                .get(&VehicleSettingKey::DistanceUnitMiles),
            Some(&VehicleSettingValue::Bool(false))
        );
        assert!(step_km.broadcast.iter().any(|ev| matches!(
            ev,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::DistanceUnitMiles,
                value: VehicleSettingValue::Bool(false),
                ..
            }
        )));

        // `eco --fuel-unit kml` alone does NOT clobber DistanceUnitMiles.
        let eco_kml = match crate::inject::parse_command(&["eco", "--fuel-unit", "kml"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected action: {other:?}"),
        };
        let (ack_kml, step_kml) = st.handle_command(HalCommand::SimInject(eco_kml), 2, None, 110);
        assert_eq!(ack_kml.status, AckStatus::Ok);
        assert_eq!(st.energy_economy.fuel_unit_cfg, 2);
        assert_eq!(
            st.vehicle_settings
                .get(&VehicleSettingKey::DistanceUnitMiles),
            Some(&VehicleSettingValue::Bool(false))
        );
        assert!(!step_kml.broadcast.iter().any(|ev| matches!(
            ev,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::DistanceUnitMiles,
                ..
            }
        )));

        // `eco --dist-unit mi` flips DistanceUnitMiles back to true and broadcasts VehicleSetting.
        let eco_mi = match crate::inject::parse_command(&["eco", "--dist-unit", "mi"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected action: {other:?}"),
        };
        let (ack_mi, step_mi) = st.handle_command(HalCommand::SimInject(eco_mi), 2, None, 120);
        assert_eq!(ack_mi.status, AckStatus::Ok);
        assert_eq!(st.energy_economy.dist_unit_cfg, 2);
        assert_eq!(
            st.vehicle_settings
                .get(&VehicleSettingKey::DistanceUnitMiles),
            Some(&VehicleSettingValue::Bool(true))
        );
        assert!(step_mi.broadcast.iter().any(|ev| matches!(
            ev,
            HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::DistanceUnitMiles,
                value: VehicleSettingValue::Bool(true),
                ..
            }
        )));
    }

    #[test]
    fn sim_server_keyless_body_safety_gating_merge_and_reset() {
        let dir = std::env::temp_dir().join(format!("mzd-vm-kbs-sim-test-{}", std::process::id()));
        let mut st = ApiMockState::new(dir);

        // 1. Legacy guest (caps=0x0003) receives ZERO 0x0019/0x001A/0x001B/0x0025 on CmdGuestReady.
        let (ack_leg, step_leg) =
            st.handle_command(HalCommand::GuestReady { caps: 0x0003 }, 1, None, 10);
        assert_eq!(ack_leg.status, AckStatus::Ok);
        assert!(!step_leg.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(_)
                | HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
                | HalEvent::ParkingSensors(_)
                | HalEvent::VehicleDynamics(_)
                | HalEvent::HudStatus(_)
                | HalEvent::VehicleWarnings(_)
                | HalEvent::VehicleClock(_)
        )));

        // 2. Opted-in guest receives default parked snapshots for all 9 extended groups.
        let (ack_opt, step_opt) = st.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            2,
            None,
            20,
        );
        assert_eq!(ack_opt.status, AckStatus::Ok);
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c)
                if c.has_bose_amp() == Some(true) && c.tire_circumference_mm() == Some(1981)
        )));
        assert!(
            step_opt.unicast.iter().any(
                |e| matches!(e, HalEvent::ParkingSensors(p) if p.has_sonar() && !p.is_active())
            )
        );
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleDynamics(d)
                if d.yaw_rate_deg_s_x10() == Some(0) && d.brake_pressure_kpa() == Some(-19)
        )));
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.is_equipped() == Some(true)
                    && h.hud_type() == Some(HUD_TYPE_MONO_COMBINER)
                    && h.owner == HUD_OWNER_NONE
        )));
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleWarnings(w) if !w.is_empty() && !w.any_warning_active()
        )));
        assert!(
            step_opt
                .unicast
                .iter()
                .any(|e| matches!(e, HalEvent::KeylessAndDriver(k) if k.driver_id().is_none()))
        );
        assert!(
            step_opt
                .unicast
                .iter()
                .any(|e| matches!(e, HalEvent::BodyLightingWipers(b) if !b.any_door_ajar()))
        );
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::SafetyAndAdas(s) if s.driver_seatbelt_buckled() == Some(false) && s.bsm_status == 1
        )));
        assert!(step_opt.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleClock(vc)
                if vc.global_real_time_ds() == Some(0xc060_bc3b)
                    && vc.ig_on_timer_s() == Some(20)
                    && vc.power_mode_raw() == Some(6)
        )));

        // 3. Inject keyless --driver 3 then --key-green on -> both merge cleanly!
        let k_drv = match crate::inject::parse_command(&["keyless", "--driver", "3"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let k_grn = match crate::inject::parse_command(&["keyless", "--key-green", "on"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let (_, _) = st.handle_command(HalCommand::SimInject(k_drv), 2, None, 30);
        let (_, step_k) = st.handle_command(HalCommand::SimInject(k_grn), 2, None, 40);
        assert!(step_k.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::KeylessAndDriver(k) if k.driver_id() == Some(3) && k.is_key_green()
        )));

        // 4. Inject body --door-drv on then --high-beam on -> both merge across disjoint valid bits!
        let b_drv = match crate::inject::parse_command(&["body", "--door-drv", "on"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let b_hb = match crate::inject::parse_command(&["body", "--high-beam", "on"]).unwrap() {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let (_, _) = st.handle_command(HalCommand::SimInject(b_drv), 2, None, 50);
        let (_, step_b) = st.handle_command(HalCommand::SimInject(b_hb), 2, None, 60);
        assert!(step_b.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::BodyLightingWipers(b) if b.driver_door_ajar() && b.is_high_beam()
        )));

        // 5. Inject safety --belt-drv on then --bsm-left 1 then --tpms-lamp 1 -> all 3 merge!
        for argv in [
            &["safety", "--belt-drv", "on"][..],
            &["safety", "--bsm-left", "1"][..],
            &["safety", "--tpms-lamp", "1"][..],
        ] {
            let inj = match crate::inject::parse_command(argv).unwrap() {
                crate::inject::SimAction::Inject(inj) => inj,
                other => panic!("unexpected: {other:?}"),
            };
            let _ = st.handle_command(HalCommand::SimInject(inj), 2, None, 70);
        }
        assert_eq!(st.safety_adas.driver_seatbelt_buckled(), Some(true));
        assert_eq!(st.safety_adas.ocs_status, 1);
        assert_eq!(st.safety_adas.pad_ind, 2);
        assert!(st.safety_adas.is_bsm_left_alert());
        assert_eq!(st.safety_adas.bsm_status, 1);
        assert_eq!(st.safety_adas.rcta_status, 1);
        assert!(st.safety_adas.is_tpms_warning());

        // 5b. Inject vehicle-clock updates and verify merge + mono anchoring.
        let vc_cmd = match crate::inject::parse_command(&[
            "vehicle-clock",
            "--grt-ds",
            "3227565200",
            "--power-mode",
            "7",
        ])
        .unwrap()
        {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let (_, step_vc) = st.handle_command(HalCommand::SimInject(vc_cmd), 2, None, 75);
        assert!(step_vc.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleClock(vc)
                if vc.observed_mono_ms == 75
                    && vc.global_real_time_ds() == Some(3_227_565_200)
                    && vc.ig_on_timer_s() == Some(20)
                    && vc.power_mode_raw() == Some(7)
        )));

        // 5c. SNA-only SimInject::VehicleClock must emit zero spurious broadcasts and leave
        //     latched state unchanged.
        let before_sna = st.vehicle_clock;
        let (ack_sna, step_sna) = st.handle_command(
            HalCommand::SimInject(SimInject::VehicleClock(VehicleClockEvent {
                observed_mono_ms: 0,
                global_real_time_ds: mzd_protocol::VEHICLE_CLOCK_GRT_SNA,
                ig_on_timer_s: mzd_protocol::VEHICLE_CLOCK_IG_TIMER_SNA,
                flags: mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_GRT
                    | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                    | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: mzd_protocol::VEHICLE_CLOCK_POWER_MODE_SNA,
            })),
            2,
            None,
            78,
        );
        assert_eq!(ack_sna.status, AckStatus::Ok);
        assert!(
            step_sna.broadcast.is_empty(),
            "SNA-only SimInject::VehicleClock must not emit a spurious broadcast"
        );
        assert_eq!(st.vehicle_clock, before_sna);

        // 5d. Inject capabilities, parking, and dynamics via DSL + verify SNA/unknown no-op.
        for argv in [
            &["capabilities", "--psm", "on", "--tire-mm", "2050"][..],
            &["parking", "--active", "on", "--zones", "1,2,3,4,5,6"][..],
            &["dynamics", "--yaw", "-1.2", "--brake-kpa", "2400"][..],
        ] {
            let inj = match crate::inject::parse_command(argv).unwrap() {
                crate::inject::SimAction::Inject(inj) => inj,
                other => panic!("unexpected: {other:?}"),
            };
            let (ack, step) = st.handle_command(HalCommand::SimInject(inj), 2, None, 79);
            assert_eq!(ack.status, AckStatus::Ok);
            assert_eq!(step.broadcast.len(), 1);
        }
        assert_eq!(st.vehicle_capabilities.has_psm(), Some(true));
        assert_eq!(st.vehicle_capabilities.tire_circumference_mm(), Some(2050));
        assert_eq!(st.parking_sensors.zones, [1, 2, 3, 4, 5, 6]);
        assert_eq!(st.vehicle_dynamics.yaw_rate_deg_s_x10(), Some(-12));
        assert_eq!(st.vehicle_dynamics.brake_pressure_kpa(), Some(2400));

        let (_, cap_noop) = st.handle_command(
            HalCommand::SimInject(SimInject::VehicleCapabilities(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_C104,
                tire_circumference_mm: u16::MAX,
                ..VehicleCapabilitiesEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(cap_noop.broadcast.is_empty());
        let (_, park_noop) = st.handle_command(
            HalCommand::SimInject(SimInject::ParkingSensors(ParkingSensorsEvent {
                valid_mask: 0x80,
                ..ParkingSensorsEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(park_noop.broadcast.is_empty());
        let (_, dyn_noop) = st.handle_command(
            HalCommand::SimInject(SimInject::VehicleDynamics(VehicleDynamicsEvent {
                valid_mask: DYNAMICS_VALID_YAW,
                yaw_rate_deg_s_x10: mzd_protocol::DYNAMICS_INVALID_I16,
                ..VehicleDynamicsEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(dyn_noop.broadcast.is_empty());

        // 5e. Dynamic SimInject::AmpProfile syncs EvtVehicleCapabilities (live + reconnect replay).
        let (ack_bose_off, step_bose_off) = st.handle_command(
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
            2,
            None,
            79,
        );
        assert_eq!(ack_bose_off.status, AckStatus::Ok);
        assert!(step_bose_off.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c) if c.amp_type == 0 && c.has_bose_amp() == Some(false)
        )));
        let (_, replay_off) = st.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            4,
            None,
            79,
        );
        assert!(replay_off.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c) if c.amp_type == 0 && c.has_bose_amp() == Some(false)
        )));
        let (ack_bose_on, step_bose_on) = st.handle_command(
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: true }),
            2,
            None,
            79,
        );
        assert_eq!(ack_bose_on.status, AckStatus::Ok);
        assert!(step_bose_on.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c) if c.amp_type == 2 && c.has_bose_amp() == Some(true)
        )));
        assert_eq!(st.vehicle_capabilities.amp_type, 2);
        assert_eq!(st.vehicle_capabilities.has_bose_amp(), Some(true));

        // 5f. hud-status and warnings injection, invalid no-ops, and owner sync.
        let hud_inj = match crate::inject::parse_command(&[
            "hud-status",
            "--type",
            "color",
            "--tsr-mode",
            "2",
            "--tsr-status",
            "1",
        ])
        .unwrap()
        {
            crate::inject::SimAction::Inject(inj) => inj,
            other => panic!("unexpected: {other:?}"),
        };
        let (_, step_hud) = st.handle_command(HalCommand::SimInject(hud_inj), 2, None, 79);
        assert!(step_hud.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.hud_type() == Some(mzd_protocol::HUD_TYPE_COLOR_COMBINER)
                    && h.tsr() == Some((2, 1))
        )));
        let warn_inj =
            match crate::inject::parse_command(&["warnings", "--mil", "on", "--coolant-raw", "3"])
                .unwrap()
            {
                crate::inject::SimAction::Inject(inj) => inj,
                other => panic!("unexpected: {other:?}"),
            };
        let (_, step_warn) = st.handle_command(HalCommand::SimInject(warn_inj), 2, None, 79);
        assert!(step_warn.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleWarnings(w)
                if w.has_warning(mzd_protocol::WARN_MIL) && w.is_coolant_cold() && !w.is_coolant_overheat()
        )));

        // 5g. Safety clears (Reverse, ACC-off, and HUD owner disconnect) release hud_owner and
        //     broadcast EvtHudStatus.owner = HUD_OWNER_NONE (matching mzdd-core contract).
        let set_nav = |source: HudGuidanceSource| HalCommand::SetHudNav {
            source,
            maneuver: "Left".into(),
            distance_m: 100,
            road: None,
            speed_limit_kph: None,
        };
        // Reverse entry clears owner
        let (ack_nav1, _) = st.handle_command(set_nav(HudGuidanceSource::Carplay), 10, None, 79);
        assert_eq!(ack_nav1.status, AckStatus::Ok);
        assert_eq!(st.hud_owner, Some(HudGuidanceSource::Carplay));
        let (_, rev_on) = st.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
            2,
            None,
            79,
        );
        assert_eq!(st.hud_owner, None);
        assert!(rev_on.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE && h.guidance_owner().is_none()
        )));
        let _ = st.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: false,
                source: ReverseSource::Sim,
            }),
            2,
            None,
            79,
        );
        // ACC-off clears owner
        let (ack_nav2, _) = st.handle_command(set_nav(HudGuidanceSource::Guest), 10, None, 79);
        assert_eq!(ack_nav2.status, AckStatus::Ok);
        let (_, acc_off) = st.handle_command(
            HalCommand::SimInject(SimInject::Acc {
                on: false,
                ignition: IgnitionState::Off,
            }),
            2,
            None,
            79,
        );
        assert_eq!(st.hud_owner, None);
        assert!(acc_off.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE
        )));
        let _ = st.handle_command(
            HalCommand::SimInject(SimInject::Acc {
                on: true,
                ignition: IgnitionState::Run,
            }),
            2,
            None,
            79,
        );
        // Owner client disconnect releases owner so a new source is never wedged with InhibitedByTbtOwner
        let (ack_nav3, _) = st.handle_command(set_nav(HudGuidanceSource::Carplay), 42, None, 79);
        assert_eq!(ack_nav3.status, AckStatus::Ok);
        let disc = st.on_peer_disconnected(42, 79);
        assert_eq!(st.hud_owner, None);
        assert!(disc.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE
        )));
        let (ack_nav4, _) = st.handle_command(set_nav(HudGuidanceSource::Guest), 43, None, 79);
        assert_eq!(ack_nav4.status, AckStatus::Ok);
        let _ = st.handle_command(
            HalCommand::ClearHud {
                source: HudGuidanceSource::Guest,
            },
            43,
            None,
            79,
        );

        // 5h. Dual-backend parity for hud-status --equipped off / --equipped on / --type j78 / --reset:
        //     Hello caps, Hud* settings (incl. HudTilt), fail-closed HUD commands, and owner release.
        let (ack_take, _) = st.handle_command(set_nav(HudGuidanceSource::Carplay), 44, None, 79);
        assert_eq!(ack_take.status, AckStatus::Ok);
        let (_, hud_off_step) = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 0,
                ..HudStatusEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(hud_off_step.broadcast_hello);
        let hello_off = st.build_hello();
        assert!(!hello_off.has_hud);
        assert_eq!(hello_off.hud_support, CapabilitySupport::Unsupported);
        assert!(!hello_off.hud_live_tx_enabled);
        for key in SIM_HUD_ALL_KEYS {
            assert!(
                !st.vehicle_settings.contains_key(&key),
                "unequipped sim must remove {key:?}"
            );
        }
        assert_eq!(st.hud_owner, None);
        assert!(hud_off_step.broadcast.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.is_equipped() == Some(false)
                    && h.is_active() == Some(false)
                    && h.hud_type() == Some(HUD_TYPE_NONE)
                    && h.owner == HUD_OWNER_NONE
        )));
        // All 3 HUD commands fail closed with Unsupported when unequipped (matching mzdd-core).
        assert_eq!(
            st.handle_command(set_nav(HudGuidanceSource::Guest), 45, None, 79)
                .0
                .status,
            AckStatus::Unsupported
        );
        assert_eq!(
            st.handle_command(HalCommand::SetHudBrightness { percent: 50 }, 45, None, 79)
                .0
                .status,
            AckStatus::Unsupported
        );
        assert_eq!(
            st.handle_command(
                HalCommand::ClearHud {
                    source: HudGuidanceSource::Guest,
                },
                45,
                None,
                79,
            )
            .0
            .status,
            AckStatus::Unsupported
        );
        assert!(
            !st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudBrightness)
        );

        // Re-enable equipped=on (without --type) clears normalized NONE & restores 5 base Hud* keys (no HudTilt).
        let (_, hud_on_step) = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 1,
                ..HudStatusEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(hud_on_step.broadcast_hello);
        assert!(st.build_hello().has_hud);
        assert_eq!(st.hud_status.hud_type(), None);
        assert!(
            st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudBrightness)
        );
        assert!(
            !st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudTilt)
        );

        // --type j78 promotes HudTilt and broadcasts Hello; --reset restores default 5 base Hud* (removes HudTilt) with zero broadcast!
        let (_, hud_j78_step) = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_TYPE,
                hud_type: HUD_TYPE_J78_WINDSHIELD,
                ..HudStatusEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(hud_j78_step.broadcast_hello);
        assert!(
            st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudTilt)
        );
        let (_, hud_j78_rst) = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
            2,
            None,
            79,
        );
        assert!(hud_j78_rst.broadcast.is_empty());
        assert!(hud_j78_rst.broadcast_hello);
        assert!(st.build_hello().has_hud);
        assert!(
            !st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudTilt)
        );
        assert!(
            st.vehicle_settings
                .contains_key(&VehicleSettingKey::HudHeight)
        );
        // --equipped off -> --reset restores has_hud=true, broadcasts Hello, and emits all 5
        // re-inserted Hud* HalEvent::VehicleSetting hydration events (parity with mzdd-core)
        // while never emitting EvtHudStatus!
        let _ = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 0,
                ..HudStatusEvent::default()
            })),
            2,
            None,
            79,
        );
        assert!(!st.build_hello().has_hud);
        let (_, hud_off_rst) = st.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
            2,
            None,
            79,
        );
        assert!(hud_off_rst.broadcast_hello && st.build_hello().has_hud);
        assert!(
            !hud_off_rst
                .broadcast
                .iter()
                .any(|e| matches!(e, HalEvent::HudStatus(_)))
        );
        for (key, _) in SIM_HUD_BASE_SETTINGS {
            assert!(
                hud_off_rst.broadcast.iter().any(|e| matches!(
                    e,
                    HalEvent::VehicleSetting { key_id, .. } if *key_id == key
                )),
                "--equipped off -> --reset must hydrate {key:?} via HalEvent::VehicleSetting"
            );
        }

        // 6. --reset clears cached snapshots so subsequent opt-in CmdGuestReady omits them.
        for argv in [
            &["capabilities", "--reset"][..],
            &["keyless", "--reset"][..],
            &["body", "--reset"][..],
            &["safety", "--reset"][..],
            &["parking", "--reset"][..],
            &["dynamics", "--reset"][..],
            &["hud-status", "--reset"][..],
            &["warnings", "--reset"][..],
            &["vehicle-clock", "--reset"][..],
        ] {
            let inj = match crate::inject::parse_command(argv).unwrap() {
                crate::inject::SimAction::Inject(inj) => inj,
                other => panic!("unexpected: {other:?}"),
            };
            let (ack, step) = st.handle_command(HalCommand::SimInject(inj), 2, None, 80);
            assert_eq!(ack.status, AckStatus::Ok);
            assert!(step.broadcast.is_empty());
        }
        let (_, after_rst) = st.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            3,
            None,
            90,
        );
        assert!(!after_rst.unicast.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(_)
                | HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
                | HalEvent::ParkingSensors(_)
                | HalEvent::VehicleDynamics(_)
                | HalEvent::HudStatus(_)
                | HalEvent::VehicleWarnings(_)
                | HalEvent::VehicleClock(_)
        )));
    }
}
