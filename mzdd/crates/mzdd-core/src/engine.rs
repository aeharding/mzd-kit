// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified board-agnostic `MzdCoreEngine` shared 1:1 by `mzdd` (hardware) and `mzdd-sim` (simulator).

mod radio;

use crate::audio::{
    AmpTrimDecision, AudioController, AudioHwTarget, CachedLastMode, TauRouteReason,
};
use crate::backlight::BacklightController;
use crate::bus::{AmpStatus1Snapshot, HwBusCommand, HwBusEvent};
use crate::eco::{EcoMaintenanceState, EcoStepOutput};
use crate::flight::{FlightRecorder, FLIGHT_RECORDER_CHUNK_BYTES};
use crate::hud::HudTxController;
use crate::power::{
    evaluate_lifecycle_interlock, evaluate_usb_try_interlock, CameraPowerPolicy,
    EarlyBootBackTrigger, InterlockInputs, PowerAction, PowerConfig, PowerSupervisor,
    ACC_OFF_DEBOUNCE_MS, VIP_ALIVE_MAX_AGE_MS,
};
use crate::prefs::HwPrefs;
use crate::reverse::{DualSourceReverse, VipReverseDebouncer};
use crate::time::TimeSourceRegistry;
use crate::tuner::{OemBusTxPolicy, OemControls, TunerController};
use mzd_protocol::{
    AckStatus, AudioStream, BluetoothDevice, BodyLightingWipersEvent, CameraSignalState,
    CapabilitySupport, CarKey, DrmYieldReason, GnssFixObservation, GuestStorageBacking,
    GuestStorageInfo, HalAck, HalCommand, HalEvent, HalHello, HudStatusEvent, IgnitionState,
    InputKind, InputPhase, InterlockBlock, KeylessDriverEvent, MaintenanceActionKind, MzdFlags,
    MzdInputEvent, ParkingSensorsEvent, PowertrainTelemetry, ReverseSource, RotaryId,
    SafetyAdasEvent, SimInject, StateSnapshot, TimeObservation, TimeSource, UsbBundleInfo,
    UsbUpdateMode, VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent, VehicleGear,
    VehicleRegion, VehicleWarningsEvent, VideoStandard, VolumeEventOrigin, ADAS_FAULT_ACC_FAIL,
    ADAS_FAULT_CAM_OVERTEMP, ADAS_FAULT_DRSS_FAIL, ADAS_FAULT_PCS_FAIL, ADAS_FAULT_RADAR_BLOCKED,
    ADAS_FAULT_SCBS_BLOCKED, ADAS_FAULT_SCBS_UNAVAIL, BODY_VALID_DOORS, BODY_VALID_FBCM,
    BODY_VALID_LIGHTS_WIPERS, BOOT_PROMPT_YIELD_TIMEOUT_MS as PROTO_BOOT_PROMPT_YIELD_MS,
    BRIGHTNESS_STEP_MAX, BRIGHTNESS_STEP_MIN, CRASH_LOOP_BANNER_THRESHOLD as PROTO_CRASH_THRESH,
    DRM_YIELD_TIMEOUT_MS as PROTO_DRM_YIELD_MS, EXT_LAMP_HEADLIGHT_FAULT, EXT_LAMP_REAR_FOG,
    GUEST_CAP_BOOT_UI, GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER, HUD_OWNER_NONE,
    HUD_TYPE_COLOR_COMBINER, HUD_TYPE_J78_WINDSHIELD, HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE,
    HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
    SAFETY_VALID_CCM, SAFETY_VALID_SCBS, SAFETY_VALID_SMARTBRAKE, SAFETY_VALID_TPMS,
    VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
    VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF10, VEH_CAP_BLK_C103, VEH_CAP_FEAT_BOSE,
    WARN_ACTIVE_BONNET, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_BITS_MASK_0102,
    WARN_BITS_MASK_0106, WARN_BITS_MASK_0143, WARN_BITS_MASK_0157, WARN_BITS_MASK_0158,
    WARN_COOLANT_TEMP_HIGH, WARN_DPF, WARN_EPB_MALFUNCTION, WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER,
    WARN_GLOWPLUG, WARN_MIL, WARN_OIL_LEVEL, WARN_OIL_PRESSURE, WARN_REGEN_BRK_FAIL, WARN_SEDIMENT,
    WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Cooperative `EvtYieldDrmMaster` -> `CmdDrmYielded` deadline (`150 ms`) before `SIGKILL` eviction
/// for default `CAP_REVERSE_RENDER = 0` Guests.
pub const DRM_YIELD_TIMEOUT_MS: u64 = PROTO_DRM_YIELD_MS as u64;
/// Non-lethal cooperative `EvtYieldDrmMaster(BootPrompt)` budget (`500 ms`); NEVER evicts Guest.
pub const BOOT_PROMPT_YIELD_TIMEOUT_MS: u64 = PROTO_BOOT_PROMPT_YIELD_MS as u64;
/// Consecutive crashes without `CmdGuestReady` (outside Reverse) before showing recovery banner.
pub const CRASH_LOOP_BANNER_THRESHOLD: u8 = PROTO_CRASH_THRESH;
/// Steady monotonic emission cadence (`10 s`) for `EvtVehicleClock` (`0x0025`).
///
/// First observation, newly-valid flags, `power_mode_raw` transitions, and non-monotonic /
/// discontinuous jumps bypass this throttle and emit immediately.
pub const VEHICLE_CLOCK_STEADY_CADENCE_MS: u64 = 10_000;
/// Maximum `GlobalRealTime` vs `CLOCK_MONOTONIC` drift (`2.0 s`) treated as steady monotonic ticking.
pub const VEHICLE_CLOCK_GRT_JUMP_MS: u64 = 2_000;
/// Maximum `ig_OnTimer` vs `CLOCK_MONOTONIC` drift (`3.0 s`) treated as steady monotonic ticking.
pub const VEHICLE_CLOCK_IG_JUMP_MS: u64 = 3_000;
/// Minimum interval (`50 ms` = `<= 20 Hz`) between consecutive `EvtVehicleDynamics` (`0x001D`)
/// IPC broadcasts during continuous IMU/brake streaming.
///
/// First valid observation and first-time newly-valid sensor bits bypass this throttle and emit
/// immediately; subsequent changes within the `50 ms` window are coalesced and flushed by `tick()`.
pub const VEHICLE_DYNAMICS_MIN_CADENCE_MS: u64 = 50;
/// Maximum wait (`3.0 s`) for BlueZ to confirm `Powered && Pairable && Discoverable` after
/// `CmdBtStartPairing` before failing loud with an explicit Bluetooth fault instead of faking a
/// 120 s countdown.
pub const BT_PAIRING_CONFIRM_TIMEOUT_MS: u64 = 3_000;
/// Settled ignition dwell duration (`5.0 s`) matching the VIP MCU `0x0167` (`mask & 0x01`)
/// 5-second warning-allowable timer, used as a monotonic fallback on mid-drive reboots where the
/// one-shot `0x0167` pulse fired before `mzdd` booted.
pub const WARNING_IGNITION_SETTLE_MS: u64 = 5_000;
/// Default live-CAN warning assertion debounce (`1.0 s`) matching factory warning management
/// (absorbs single-frame bus glitches and post-crank transition spikes).
pub const WARNING_SET_DEBOUNCE_DEFAULT_MS: u64 = 1_000;
/// Live-CAN charging-system (`WARN_BATTERY_CHARGING`) assertion debounce (`5.0 s`), absorbing
/// transient alternator/belt/start-stop voltage dips even after engine-running ignition settles.
pub const WARNING_SET_DEBOUNCE_CHARGING_MS: u64 = 5_000;
/// Live-CAN active bonnet (`WARN_ACTIVE_BONNET`) assertion debounce (`300 ms`).
pub const WARNING_SET_DEBOUNCE_ACTIVE_BONNET_MS: u64 = 300;
/// Default live-CAN warning clear debounce (`1.0 s`) while ignition/trim preconditions remain
/// allowable; ignition or trim loss always clears immediately (`0 ms`).
pub const WARNING_RESET_DEBOUNCE_DEFAULT_MS: u64 = 1_000;
/// Live-CAN active bonnet (`WARN_ACTIVE_BONNET`) clear debounce (`6.0 s`) while ignition remains
/// allowable; ignition loss still clears immediately (`0 ms`).
pub const WARNING_RESET_DEBOUNCE_ACTIVE_BONNET_MS: u64 = 6_000;

const WARN_ENGINE_RUN_NON_HEV_MASK: u64 =
    WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE;
const WARN_DIESEL_ONLY_MASK: u64 = WARN_GLOWPLUG | WARN_FUEL_FILTER | WARN_DPF | WARN_SEDIMENT;
const WARN_ALL_KNOWN_BITS: u64 = WARN_BITS_MASK_0157
    | WARN_BITS_MASK_0106
    | WARN_BITS_MASK_0143
    | WARN_BITS_MASK_0102
    | WARN_BITS_MASK_0158;
const SAFETY_SCBS_FAULT_BITS: u8 =
    ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED | ADAS_FAULT_CAM_OVERTEMP;
const SAFETY_SMARTBRAKE_FAULT_BITS: u8 = ADAS_FAULT_ACC_FAIL | ADAS_FAULT_PCS_FAIL;
const SAFETY_CCM_FAULT_BITS: u8 = ADAS_FAULT_RADAR_BLOCKED | ADAS_FAULT_DRSS_FAIL;

const _: () = assert!((WARN_ALL_KNOWN_BITS >> 29) == 0);
const _: () = assert!(
    (SAFETY_SCBS_FAULT_BITS | SAFETY_SMARTBRAKE_FAULT_BITS | SAFETY_CCM_FAULT_BITS) == 0x7f
);

/// Factory-parity ignition-settle and vehicle-trim allowable state machine for live CAN warnings
/// across `EvtVehicleWarnings` (`0x0022`), `EvtSafetyAndAdas` (`0x001B`), and
/// `EvtBodyLightingWipers` (`0x001A`).
///
/// Starts strictly fail-closed at boot (`allowable_ig_on_5s = false`,
/// `allowable_engine_run_5s = false`) so pre-5 s bulb-check frames and KOEO (`0x0118[9] == 4`)
/// engine-off telltales (`MIL`, charging, oil pressure, fuel cap) never trigger false alerts.
/// Trim/equipment gates (`fuel_type`, `regen_type`, `drive_type`, `pcs_mrcc_type`,
/// `washer_lvl_equipped`) fail open while unobserved (`None`) and enforce exact factory trim
/// preconditions once observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WarningAllowableState {
    acc_on: bool,
    acc_off_since_ms: Option<u64>,
    ig_raw: Option<u8>,
    allowable_ig_on_5s: bool,
    allowable_engine_run_5s: bool,
    sustained_ig_on_since_ms: Option<u64>,
    sustained_eng_run_since_ms: Option<u64>,
    fuel_type_primary: Option<u8>,
    fuel_type_fallback: Option<u8>,
    regen_type: Option<u8>,
    drive_type: Option<u8>,
    pcs_mrcc_type: Option<u8>,
    washer_lvl_equipped: Option<bool>,
}

impl WarningAllowableState {
    fn new(acc_on: bool) -> Self {
        Self {
            acc_on,
            acc_off_since_ms: None,
            ig_raw: None,
            allowable_ig_on_5s: false,
            allowable_engine_run_5s: false,
            sustained_ig_on_since_ms: None,
            sustained_eng_run_since_ms: None,
            fuel_type_primary: None,
            fuel_type_fallback: None,
            regen_type: None,
            drive_type: None,
            pcs_mrcc_type: None,
            washer_lvl_equipped: None,
        }
    }

    #[inline]
    fn is_valid_ig_raw(raw: u8) -> bool {
        matches!(raw, 0 | 2 | 4 | 5 | 6)
    }

    #[inline]
    fn fuel_type(&self) -> Option<u8> {
        self.fuel_type_primary.or(self.fuel_type_fallback)
    }

    fn expire_stale_ig_if_acc_off(&mut self, now_ms: u64) {
        if !self.acc_on {
            if let Some(since) = self.acc_off_since_ms {
                if now_ms.saturating_sub(since) >= ACC_OFF_DEBOUNCE_MS {
                    self.ig_raw = None;
                    self.acc_off_since_ms = None;
                }
            }
        }
    }

    fn on_shutdown_requested(&mut self) {
        self.ig_raw = None;
        self.acc_off_since_ms = None;
        self.allowable_ig_on_5s = false;
        self.allowable_engine_run_5s = false;
        self.sustained_ig_on_since_ms = None;
        self.sustained_eng_run_since_ms = None;
    }

    fn on_acc_changed(&mut self, acc_on: bool, now_ms: u64) -> bool {
        let was_acc = self.acc_on;
        self.acc_on = acc_on;
        if !acc_on {
            if was_acc {
                self.acc_off_since_ms = Some(now_ms);
            }
            let cleared = self.allowable_ig_on_5s
                || self.allowable_engine_run_5s
                || self.sustained_ig_on_since_ms.is_some()
                || self.sustained_eng_run_since_ms.is_some();
            self.allowable_ig_on_5s = false;
            self.allowable_engine_run_5s = false;
            self.sustained_ig_on_since_ms = None;
            self.sustained_eng_run_since_ms = None;
            // Preserve `self.ig_raw` strictly across brief `< ACC_OFF_DEBOUNCE_MS` crank sags /
            // ACC dips so recovery re-arms the 5 s fallback and accepts `0x0167` without waiting
            // for a change-driven `0x0118` frame; expire stale `ig_raw` once sustained ACC-OFF
            // reaches `ACC_OFF_DEBOUNCE_MS`.
            self.expire_stale_ig_if_acc_off(now_ms);
            return was_acc || cleared;
        }
        if !was_acc {
            if let Some(since) = self.acc_off_since_ms.take() {
                if now_ms.saturating_sub(since) >= ACC_OFF_DEBOUNCE_MS {
                    self.ig_raw = None;
                }
            }
            if !self.allowable_ig_on_5s
                && matches!(self.ig_raw, Some(4 | 5))
                && self.sustained_ig_on_since_ms.is_none()
            {
                self.sustained_ig_on_since_ms = Some(now_ms);
            }
            if !self.allowable_engine_run_5s
                && self.ig_raw == Some(5)
                && self.sustained_eng_run_since_ms.is_none()
            {
                self.sustained_eng_run_since_ms = Some(now_ms);
            }
            return true;
        }
        self.acc_off_since_ms = None;
        false
    }

    fn on_ignition_state(&mut self, ign: IgnitionState) {
        match ign {
            IgnitionState::Off => {
                self.ig_raw = Some(0);
                self.acc_off_since_ms = None;
                self.allowable_ig_on_5s = false;
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms = None;
                self.sustained_eng_run_since_ms = None;
            }
            IgnitionState::Acc => {
                self.ig_raw = Some(2);
                self.acc_off_since_ms = None;
                self.allowable_ig_on_5s = false;
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms = None;
                self.sustained_eng_run_since_ms = None;
            }
            IgnitionState::Start => {
                self.ig_raw = Some(6);
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms = None;
                self.sustained_eng_run_since_ms = None;
            }
            IgnitionState::Run => {
                // 1-bit `0x00E2` maps both KOEO (`4`) and Engine Running (`5`) to `Run`;
                // leave multi-state ignition discrimination strictly to `0x0118[9]` & `0x0167`.
            }
        }
    }

    fn on_ignition_ctrl_raw(&mut self, raw: u8, now_ms: u64) {
        if !Self::is_valid_ig_raw(raw) {
            return;
        }
        self.ig_raw = Some(raw);
        if !self.acc_on {
            // While ACC is off, keep `4 | 5 | 6` only for the brief `< ACC_OFF_DEBOUNCE_MS`
            // VIP-SPI vs `GPIO106` race window so a stray frame during `CmdPowerHold` or
            // Stealth Pre-Wake cannot persist indefinitely.
            self.acc_off_since_ms = if matches!(raw, 4..=6) {
                Some(now_ms)
            } else {
                None
            };
            self.allowable_ig_on_5s = false;
            self.allowable_engine_run_5s = false;
            self.sustained_ig_on_since_ms = None;
            self.sustained_eng_run_since_ms = None;
            return;
        }
        self.acc_off_since_ms = None;
        match raw {
            0 | 2 => {
                self.allowable_ig_on_5s = false;
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms = None;
                self.sustained_eng_run_since_ms = None;
            }
            4 => {
                self.allowable_engine_run_5s = false;
                self.sustained_eng_run_since_ms = None;
                if !self.allowable_ig_on_5s && self.sustained_ig_on_since_ms.is_none() {
                    self.sustained_ig_on_since_ms = Some(now_ms);
                }
            }
            5 => {
                if !self.allowable_ig_on_5s && self.sustained_ig_on_since_ms.is_none() {
                    self.sustained_ig_on_since_ms = Some(now_ms);
                }
                if !self.allowable_engine_run_5s && self.sustained_eng_run_since_ms.is_none() {
                    self.sustained_eng_run_since_ms = Some(now_ms);
                }
            }
            6 => {
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms = None;
                self.sustained_eng_run_since_ms = None;
            }
            _ => {}
        }
        let _ = self.poll_timers(now_ms);
    }

    fn on_ignition_timer_5sec(&mut self, raw: u8, now_ms: u64) {
        if !Self::is_valid_ig_raw(raw) {
            return;
        }
        if !self.acc_on || matches!(self.ig_raw, Some(0 | 2)) {
            // ACC is off or current ignition is already Off/Acc; ignore stale `0x0167` pulse.
            return;
        }
        match raw {
            0 | 2 => {
                self.allowable_ig_on_5s = false;
                self.allowable_engine_run_5s = false;
                self.sustained_ig_on_since_ms =
                    matches!(self.ig_raw, Some(4 | 5)).then_some(now_ms);
                self.sustained_eng_run_since_ms = (self.ig_raw == Some(5)).then_some(now_ms);
            }
            4 | 6 => {
                self.allowable_ig_on_5s = true;
                self.sustained_ig_on_since_ms = None;
                if self.ig_raw != Some(5) {
                    self.allowable_engine_run_5s = false;
                    self.sustained_eng_run_since_ms = None;
                }
                // If `ig_raw` already advanced to `5` (KOEO -> crank -> running), preserve
                // `sustained_eng_run_since_ms` so the 5 s running fallback still unlocks cleanly.
            }
            5 => {
                self.allowable_ig_on_5s = true;
                self.sustained_ig_on_since_ms = None;
                if matches!(self.ig_raw, None | Some(5)) {
                    self.allowable_engine_run_5s = true;
                    self.sustained_eng_run_since_ms = None;
                } else {
                    self.allowable_engine_run_5s = false;
                    self.sustained_eng_run_since_ms = None;
                }
            }
            _ => {}
        }
    }

    fn poll_timers(&mut self, now_ms: u64) -> bool {
        if !self.acc_on {
            self.expire_stale_ig_if_acc_off(now_ms);
            return false;
        }
        let mut changed = false;
        if !self.allowable_ig_on_5s {
            if let Some(since) = self.sustained_ig_on_since_ms {
                if matches!(self.ig_raw, Some(4 | 5))
                    && now_ms.saturating_sub(since) >= WARNING_IGNITION_SETTLE_MS
                {
                    self.allowable_ig_on_5s = true;
                    self.sustained_ig_on_since_ms = None;
                    changed = true;
                }
            }
        }
        if !self.allowable_engine_run_5s {
            if let Some(since) = self.sustained_eng_run_since_ms {
                if self.ig_raw == Some(5)
                    && now_ms.saturating_sub(since) >= WARNING_IGNITION_SETTLE_MS
                {
                    self.allowable_ig_on_5s = true;
                    self.allowable_engine_run_5s = true;
                    self.sustained_ig_on_since_ms = None;
                    self.sustained_eng_run_since_ms = None;
                    changed = true;
                }
            }
        }
        changed
    }

    fn allowed_vehicle_warning_bits(&self) -> u64 {
        if !self.allowable_ig_on_5s {
            return 0;
        }
        let fuel = self.fuel_type();
        let is_hev = fuel == Some(5);
        let diesel_allowed = fuel.map_or(true, |f| matches!(f, 3 | 4 | 11));
        let ieloop_allowed = self.regen_type.map_or(true, |r| r == 2);
        let awd_allowed = self.drive_type.map_or(true, |d| d == 4);

        let mut allowed = WARN_BITS_MASK_0157
            | WARN_BITS_MASK_0106
            | WARN_BITS_MASK_0143
            | WARN_BITS_MASK_0102
            | WARN_BITS_MASK_0158;

        if !self.allowable_engine_run_5s || is_hev {
            allowed &= !WARN_ENGINE_RUN_NON_HEV_MASK;
        }
        if is_hev {
            allowed &= !WARN_OIL_LEVEL;
        } else if fuel.is_some() {
            // Cluster-mediated `0x0143 p[8]` (`WARN_TPMS`) is strictly HEV (`fuel_type == 5`);
            // non-HEV vehicles emit TPMS alerts on `0x0120 p[2]` (`EvtSafetyAndAdas.tpms_display`).
            allowed &= !WARN_TPMS;
        }
        if !diesel_allowed {
            allowed &= !WARN_DIESEL_ONLY_MASK;
        }
        if !ieloop_allowed {
            allowed &= !WARN_REGEN_BRK_FAIL;
        }
        if !awd_allowed {
            allowed &= !WARN_AWD_4X4;
        }
        allowed
    }

    #[inline]
    fn allows_engine_run_non_hev(&self) -> bool {
        self.allowable_ig_on_5s && self.allowable_engine_run_5s && self.fuel_type() != Some(5)
    }

    #[inline]
    fn allows_tpms_0120(&self) -> bool {
        self.allowable_ig_on_5s && self.fuel_type() != Some(5)
    }

    fn allowed_smartbrake_fault_bits(&self) -> u8 {
        if !self.allowable_ig_on_5s {
            return 0;
        }
        let mut allowed = 0u8;
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 7 | 8 | 9))
        {
            allowed |= ADAS_FAULT_ACC_FAIL;
        }
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 4 | 5 | 7 | 8 | 9 | 11 | 12))
        {
            allowed |= ADAS_FAULT_PCS_FAIL;
        }
        allowed
    }

    fn allowed_ccm_fault_bits(&self) -> u8 {
        if !self.allowable_ig_on_5s {
            return 0;
        }
        let mut allowed = 0u8;
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 7 | 8 | 11 | 12))
        {
            allowed |= ADAS_FAULT_DRSS_FAIL;
        }
        if self
            .pcs_mrcc_type
            .map_or(true, |p| matches!(p, 2 | 4 | 5 | 7 | 8 | 9 | 11 | 12))
        {
            allowed |= ADAS_FAULT_RADAR_BLOCKED;
        }
        allowed
    }

    #[inline]
    fn allows_washer_fluid_warn(&self) -> bool {
        self.allowable_ig_on_5s && self.washer_lvl_equipped != Some(false)
    }
}

/// Per-warning live-CAN Set/Reset debounce timer slot.
///
/// While `allowable` is `true`, assertions must persist continuously for `set_ms` before setting
/// `active = true`, and live-CAN clears must persist continuously for `reset_ms` before clearing
/// `active = false`. Whenever `allowable` drops to `false` (ignition off/ACC, engine stall, or
/// trim mismatch), `active` clears immediately (`0 ms`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WarningDebounceSlot {
    active: bool,
    pending_set_since_ms: Option<u64>,
    pending_reset_since_ms: Option<u64>,
    latched_value: u8,
}

impl WarningDebounceSlot {
    fn update(
        &mut self,
        raw_asserted: bool,
        raw_value: u8,
        allowable: bool,
        set_ms: u64,
        reset_ms: u64,
        now_ms: u64,
    ) {
        if !allowable {
            self.active = false;
            self.pending_set_since_ms = None;
            self.pending_reset_since_ms = None;
            self.latched_value = 0;
            return;
        }
        if raw_asserted {
            self.pending_reset_since_ms = None;
            self.latched_value = raw_value;
            if !self.active {
                let since = *self.pending_set_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= set_ms {
                    self.active = true;
                    self.pending_set_since_ms = None;
                }
            }
        } else {
            self.pending_set_since_ms = None;
            if !self.active {
                self.pending_reset_since_ms = None;
                self.latched_value = 0;
            } else {
                let since = *self.pending_reset_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) >= reset_ms {
                    self.active = false;
                    self.pending_reset_since_ms = None;
                    self.latched_value = 0;
                }
            }
        }
    }

    #[inline]
    fn effective_value(&self, raw_asserted: bool, raw_value: u8) -> u8 {
        if !self.active {
            0
        } else if raw_asserted {
            raw_value
        } else {
            self.latched_value
        }
    }

    #[inline]
    fn is_pending(&self) -> bool {
        self.pending_set_since_ms.is_some() || self.pending_reset_since_ms.is_some()
    }
}

/// Complete bank of per-warning Set/Reset debounce timers across `EvtVehicleWarnings` (`0x0022`),
/// `EvtSafetyAndAdas` (`0x001B`), and `EvtBodyLightingWipers` (`0x001A`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WarningDebounceBank {
    vehicle_warnings: [WarningDebounceSlot; 29],
    safety_adas_faults: [WarningDebounceSlot; 7],
    safety_tpms_display: WarningDebounceSlot,
    safety_tpms_lamp: WarningDebounceSlot,
    safety_tpms_buzzer: WarningDebounceSlot,
    body_washer_fluid: WarningDebounceSlot,
    body_brake_fluid: WarningDebounceSlot,
    body_headlight_fault: WarningDebounceSlot,
    body_oil_pressure: WarningDebounceSlot,
}

impl WarningDebounceBank {
    #[inline]
    const fn vehicle_warning_durations(bit_idx: usize) -> (u64, u64) {
        let bit = 1u64 << bit_idx;
        if bit == WARN_BATTERY_CHARGING {
            (
                WARNING_SET_DEBOUNCE_CHARGING_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            )
        } else if bit == WARN_ACTIVE_BONNET {
            (
                WARNING_SET_DEBOUNCE_ACTIVE_BONNET_MS,
                WARNING_RESET_DEBOUNCE_ACTIVE_BONNET_MS,
            )
        } else {
            (
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
            )
        }
    }

    fn has_pending_timers(&self) -> bool {
        self.vehicle_warnings.iter().any(|s| s.is_pending())
            || self.safety_adas_faults.iter().any(|s| s.is_pending())
            || self.safety_tpms_display.is_pending()
            || self.safety_tpms_lamp.is_pending()
            || self.safety_tpms_buzzer.is_pending()
            || self.body_washer_fluid.is_pending()
            || self.body_brake_fluid.is_pending()
            || self.body_headlight_fault.is_pending()
            || self.body_oil_pressure.is_pending()
    }

    fn clear_vehicle_warnings(&mut self) {
        self.vehicle_warnings = [WarningDebounceSlot::default(); 29];
    }

    fn clear_safety_adas(&mut self) {
        self.safety_adas_faults = [WarningDebounceSlot::default(); 7];
        self.safety_tpms_display = WarningDebounceSlot::default();
        self.safety_tpms_lamp = WarningDebounceSlot::default();
        self.safety_tpms_buzzer = WarningDebounceSlot::default();
    }

    fn clear_body_faults(&mut self) {
        self.body_washer_fluid = WarningDebounceSlot::default();
        self.body_brake_fluid = WarningDebounceSlot::default();
        self.body_headlight_fault = WarningDebounceSlot::default();
        self.body_oil_pressure = WarningDebounceSlot::default();
    }
}

/// Active rendering mode for `mzdd`'s DRM-master failover / hosted prompt ownership.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DrmFailoverMode {
    #[default]
    Off,
    ReverseCamera,
    CrashLoopBanner {
        crashes: u8,
    },
    /// Layer 1 holds DRM master to host `/bin/mzd-boot usb-prompt --stdin-keys --no-hw-io`.
    /// Note: `DrmFailoverController` stays dormant (`MODE_OFF`) while `BootPromptHost` owns DRM.
    BootPrompt,
}

/// Completion outcome reported by `BootPromptHost` when `/bin/mzd-boot usb-prompt` exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootPromptOutcome {
    Dismissed,
    TryLive,
    InstallFastBoot,
    Preempted,
    Error,
}

/// Verified USB OS update / try-live execution request emitted by [`MzdCoreEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbUpdateRequest {
    pub mode: UsbUpdateMode,
    pub bundle: UsbBundleInfo,
}

/// Default Bluetooth adapter alias when no CLI/env/file/OS name override is configured.
pub const DEFAULT_BT_ADAPTER_NAME: &str = "Mazda Connect";

/// Asynchronous Bluetooth controller command emitted by [`MzdCoreEngine`] for the host BlueZ
/// D-Bus worker (ignored in pure in-memory / simulator harnesses without a live BT backend).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtHwCommand {
    StartPairing { timeout_s: u16 },
    CancelPairing,
    RespondSsp { address: String, accepted: bool },
    Connect { address: String },
    Disconnect { address: String },
    Forget { address: String },
    ClearAll,
}

/// Authoritative Bluetooth adapter/device state update pushed from the host BlueZ D-Bus worker
/// into [`MzdCoreEngine::on_bt_backend_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtBackendUpdate {
    AdapterName(String),
    AdapterState {
        discoverable: bool,
        pairable: bool,
    },
    Devices(Vec<BluetoothDevice>),
    DeviceConnected {
        address: String,
        connected: bool,
    },
    /// BlueZ `Agent1` authorized a pairing/service request (including same-phone re-pairing for an
    /// already-known MAC via `JustWorksRepairing`).
    DeviceAuthorized {
        address: String,
        name: String,
    },
    SspRequested {
        address: String,
        name: String,
        passkey: u32,
    },
    SspCancelled,
    Fault(Option<String>),
    /// Authoritative BlueZ D-Bus readiness transition emitted by the host Bluetooth worker:
    /// `true` strictly AFTER `bluetoothd` is online, initial `GetManagedObjects` succeeded,
    /// and the initial `Devices`/`AdapterState` snapshot has been delivered; `false` before
    /// bootstrap completes or whenever BlueZ/adapter/D-Bus disconnects.
    Ready(bool),
}

/// Side effects requested by [`MzdCoreEngine`] for the host server & Linux I/O workers.
/// Hardware source of the first VIP Commander event observed since `mzdd` boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstCommanderKind {
    /// Center-console Commander rotary dial (`0x0086` CW / `0x0087` CCW).
    Rotary { delta: i16 },
    /// Center-console Commander cluster key (`CommanderPush`/`Up`/`Down`/`Left`/`Right`,
    /// `Nav`, `Home`, `Music`, `Back`, `Favorites`).
    Button { key: CarKey, pressed: bool },
}

/// One-shot diagnostic latch recording the first VIP Commander rotary or button event observed
/// since `mzdd` boot, capturing exact `/run/mzd/input.sock` readiness and display stealth/blank
/// state at arrival time (zero heap allocations on all subsequent frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstCommanderRx {
    pub mono_ms: u64,
    pub kind: FirstCommanderKind,
    pub input_client_connected: bool,
    pub stealth_dark: bool,
    pub screen_off: bool,
}

impl FirstCommanderRx {
    pub fn format_summary(&self) -> String {
        match self.kind {
            FirstCommanderKind::Rotary { delta } => format!(
                "first_commander_rx type=rotary delta={delta:+} input_connected={} stealth_dark={} screen_off={}",
                self.input_client_connected, self.stealth_dark, self.screen_off
            ),
            FirstCommanderKind::Button { key, pressed } => format!(
                "first_commander_rx type=button key={key:?} pressed={pressed} input_connected={} stealth_dark={} screen_off={}",
                self.input_client_connected, self.stealth_dark, self.screen_off
            ),
        }
    }
}

#[inline]
fn classify_commander_input(ev: &MzdInputEvent) -> Option<FirstCommanderKind> {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) if ev.code == RotaryId::Commander as u8 => {
            Some(FirstCommanderKind::Rotary { delta: ev.x })
        }
        Ok(InputKind::Button) => {
            let key = CarKey::try_from(ev.code).ok()?;
            let is_commander_key = matches!(
                key,
                CarKey::CommanderPush
                    | CarKey::CommanderUp
                    | CarKey::CommanderDown
                    | CarKey::CommanderLeft
                    | CarKey::CommanderRight
                    | CarKey::Nav
                    | CarKey::Home
                    | CarKey::Music
                    | CarKey::Back
                    | CarKey::Favorites
            );
            is_commander_key.then_some(FirstCommanderKind::Button {
                key,
                pressed: ev.phase == InputPhase::Down as u8,
            })
        }
        _ => None,
    }
}

#[must_use = "EngineStepOutput carries bus_tx, hal_events, and lifecycle requests that must be dispatched"]
#[derive(Debug, Default)]
pub struct EngineStepOutput {
    /// True whenever runtime capabilities (`verified_bcm_mask`, `vehicle_settings`, `hud_support`,
    /// `hud_live_tx`) changed and `MzdRuntimeServer` must broadcast a fresh `HalFrame::Hello` to
    /// all connected clients BEFORE draining `hal_events`.
    pub broadcast_hello: bool,
    pub hal_events: Vec<HalEvent>,
    /// Unicast events sent strictly to the requesting client BEFORE `Ack` (e.g. `EvtFlightRecorder`).
    pub unicast_events: Vec<HalEvent>,
    pub input_events: Vec<MzdInputEvent>,
    pub bus_tx: Vec<HwBusCommand>,
    pub bt_commands: Vec<BtHwCommand>,
    pub audio_hw: Option<AudioHwTarget>,
    pub desired_pwm: Option<u16>,
    pub lvds_wake_requested: bool,
    pub sync_guest_storage: bool,
    pub persist_hw_prefs: bool,
    pub healthy_file_state: Option<bool>,
    pub radio_coex_wifi_priority: Option<bool>,
    pub evict_guest_pid: Option<libc::pid_t>,
    pub request_boot_menu: bool,
    pub request_reboot_stock: bool,
    pub request_uninstall: bool,
    pub request_usb_update: Option<UsbUpdateRequest>,
    /// 1-byte ASCII Commander tokens (`+`/`-`/`u`/`d`/`l`/`r`/`p`/`o`/`b`) forwarded to
    /// `mzd-boot usb-prompt --stdin-keys` while `DrmFailoverMode::BootPrompt` is active.
    pub boot_prompt_keys: Vec<u8>,
    pub drm_failover_changed: Option<bool>,
    pub drm_failover_mode: Option<DrmFailoverMode>,
    /// One-shot latch emitted strictly on the first VIP Commander rotary/button RX since boot.
    pub first_commander_rx: Option<FirstCommanderRx>,
}

/// Configuration for [`MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub board_id: String,
    pub bt_adapter_name: String,
    pub bose_amp: bool,
    pub has_backup_camera: bool,
    pub has_hud: bool,
    /// Opt-in bench/testing override (`MZD_HUD_LIVE_TX=1`) preventing passive non-HUD `0x0124`
    /// frames from demoting `oem.policy.hud_live_tx`. Strictly `false` by default in production.
    pub hud_live_tx_forced: bool,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub allow_sim_inject: bool,
    pub guest_storage_path: String,
    pub guest_storage_backing: GuestStorageBacking,
    pub guest_storage_quota_bytes: u64,
    pub hw_prefs_path: Option<PathBuf>,
    pub power: PowerConfig,
    pub oem_policy: OemBusTxPolicy,
    pub stock_backup_verified: bool,
    /// Set `true` when any valid Stock reboot path exists (`live_usb`, Path A `mmcblk0p3`, or
    /// verified Split-TOOB `stock_backup`). `HalCommand::RebootStock` fails closed with
    /// `AckStatus::Unsupported` when neither `can_reboot_stock`, `stock_backup_verified`, nor
    /// `live_usb` is true.
    pub can_reboot_stock: bool,
    /// Set `true` when `/proc/cmdline` contains exact `mzd_boot.live_usb=1` (Live-USB `Try` mode).
    /// Publishes `MzdFlags::LIVE_USB` (`1 << 21`) and suppresses USB bundle detection/prompts.
    pub live_usb: bool,
    /// When `Some(installed)`, explicitly reflects whether Two-Stage `/dev/mmcblk0p4` OS metadata
    /// is present on this hardware so `CmdUninstall` and `CmdUsbUpdate(Install)` fail closed with
    /// `AckStatus::Unsupported` instead of returning `AckStatus::Ok` on non-Two-Stage boots.
    /// `None` defers to `stock_backup_verified` (simulator and unit-test default).
    pub two_stage_installed: Option<bool>,
    /// Set `true` when `/run/mzd-boot/menu-ran` exists at startup so `mzdd` never double-runs
    /// `mzd-boot menu`.
    pub boot_menu_already_ran: bool,
    /// Optional board-HAL single-source wire-hex formatter for outbound [`HwBusCommand`]s
    /// (e.g. `0187:a04d0201`), recorded in the flight recorder without leaking board wire bytes
    /// into board-neutral `mzdd-core`.
    pub bus_tx_wire_fmt: Option<fn(HwBusCommand) -> String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            board_id: "mazda-gen1-cmu".to_string(),
            bt_adapter_name: DEFAULT_BT_ADAPTER_NAME.to_string(),
            bose_amp: true,
            has_backup_camera: true,
            has_hud: false,
            hud_live_tx_forced: false,
            region: VehicleRegion::Unknown,
            boot1_bytes: 0,
            allow_sim_inject: false,
            guest_storage_path: "/var/lib/mzd/guest/default".to_string(),
            guest_storage_backing: GuestStorageBacking::Memory,
            guest_storage_quota_bytes: 16 * 1024 * 1024,
            hw_prefs_path: None,
            power: PowerConfig::default(),
            oem_policy: OemBusTxPolicy::default(),
            stock_backup_verified: false,
            can_reboot_stock: false,
            live_usb: false,
            two_stage_installed: None,
            boot_menu_already_ran: false,
            bus_tx_wire_fmt: None,
        }
    }
}

/// Complete deterministic Layer-1 engine shared 1:1 between `mzdd` and `mzdd-sim`.
pub struct MzdCoreEngine {
    cfg: EngineConfig,
    pub dual_rev: Arc<DualSourceReverse>,
    pub vip_debouncer: VipReverseDebouncer,
    pub backlight: BacklightController,
    pub audio: AudioController,
    pub tuner: TunerController,
    fm_request: Option<radio::FmRequest>,
    cmu_return_deadline_ms: Option<u64>,
    pub oem: OemControls,
    pub hud_tx: HudTxController,
    pub power: PowerSupervisor,
    pub cam_pwr: CameraPowerPolicy,
    pub early_boot_back: EarlyBootBackTrigger,
    pub flight: FlightRecorder,
    pub time_sources: TimeSourceRegistry,
    pub eco: EcoMaintenanceState,

    bus_last_rx_ms: Option<u64>,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    gear: VehicleGear,
    parking_brake: bool,
    powertrain: PowertrainTelemetry,
    keyless_driver: KeylessDriverEvent,
    body_lighting_wipers: BodyLightingWipersEvent,
    body_washer_fluid_raw: u8,
    body_brake_fluid_raw: u8,
    body_headlight_fault_raw: bool,
    body_oil_pressure_raw: u8,
    body_washer_fluid_sim: u8,
    body_brake_fluid_sim: u8,
    body_headlight_fault_sim: bool,
    body_oil_pressure_sim: u8,
    body_sim_source_mask: u32,
    rear_fog_0101: bool,
    rear_fog_0122: bool,
    safety_adas: SafetyAdasEvent,
    safety_adas_raw_faults: u8,
    safety_adas_sim_faults: u8,
    safety_adas_sim_source_mask: u32,
    safety_tpms_display_raw: u8,
    safety_tpms_display_sim: u8,
    safety_tpms_lamp_raw: u8,
    safety_tpms_lamp_sim: u8,
    safety_tpms_buzzer_raw: u8,
    safety_tpms_buzzer_sim: u8,
    safety_scbs_on_off: Option<bool>,
    safety_ica_type: Option<u8>,
    vehicle_clock: VehicleClockEvent,
    last_emitted_vehicle_clock: Option<VehicleClockEvent>,
    last_vehicle_clock_emit_ms: Option<u64>,
    last_vehicle_clock_grt: Option<(u32, u64)>,
    last_vehicle_clock_ig: Option<(u16, u64)>,
    vehicle_capabilities: VehicleCapabilitiesEvent,
    parking_sensors: ParkingSensorsEvent,
    vehicle_dynamics: VehicleDynamicsEvent,
    last_emitted_vehicle_dynamics: Option<VehicleDynamicsEvent>,
    last_vehicle_dynamics_emit_ms: Option<u64>,
    vehicle_dynamics_ever_valid_mask: u32,
    hud_status: HudStatusEvent,
    hud_type_sim_override: Option<u8>,
    hud_tsr_mode: Option<u8>,
    hud_tsr_status: Option<u8>,
    vehicle_warnings: VehicleWarningsEvent,
    vehicle_warnings_raw: VehicleWarningsEvent,
    vehicle_warnings_sim: VehicleWarningsEvent,
    vehicle_warnings_sim_override_mask: u32,
    vwm_allow: WarningAllowableState,
    vwm_debounce: WarningDebounceBank,
    last_global_real_time_ds: Option<(u32, u64)>,
    last_gnss_fix: Option<GnssFixObservation>,
    cam_signal: CameraSignalState,
    /// Persisted & RAM-latched once `CameraSignalState::Locked` is ever observed so
    /// `CameraPowerPolicy` keeps the 6 V rear camera rail warm `< 15 km/h` across
    /// `IDLE_STREAMOFF` (`cam_signal: Locked -> Unknown`) and across reboots.
    camera_ever_detected: bool,
    cam_standard: VideoStandard,
    cam_power_good: bool,
    boot_phase: u8,
    hal_ready: bool,
    wdi_seq: u32,

    bt_adapter_name: String,
    bt_discoverable: bool,
    bt_pairable: bool,
    bt_bluez_ready: bool,
    bt_remaining_s: u16,
    bt_pairing_deadline_ms: Option<u64>,
    bt_pairing_pending_deadline_ms: Option<u64>,
    bt_devices: Vec<BluetoothDevice>,
    bt_fault: Option<String>,
    bt_worker_unavailable: bool,
    bt_ssp_active: Option<(String, String, u32)>,

    // Fork B: CarPlay-blind single-writer radio coex state (`wifi_priority=true` -> `bt_coex_state=0`)
    requested_wifi_priority: bool,
    effective_wifi_priority: bool,

    // Fork A & Fork C: Guest readiness, SO_PEERCRED PID, cooperative DRM yield & crash recovery
    guest_connected_count: usize,
    input_client_count: usize,
    first_commander_rx: Option<FirstCommanderRx>,
    primary_guest_id: Option<u64>,
    primary_guest_pid: Option<libc::pid_t>,
    backlight_scale_owner_id: Option<u64>,
    hud_nav_owner_client_id: Option<u64>,
    hud_equipped: Option<bool>,
    hud_active: Option<bool>,
    hud_type: Option<u8>,
    hud_version_status: Option<u8>,
    hud_dist_unit_cfg: Option<u8>,
    hud_hw_logged: bool,
    ieloop_equipped: Option<bool>,
    guest_ready: bool,
    /// Persistent `CAP_REVERSE_RENDER = 1` opt-out: once set by `CmdGuestReady`, survives Guest
    /// crash/disconnect for true zero DRM interference until an explicit `CmdGuestReady` clears it.
    reverse_render_opt_out: bool,
    /// Persistent `GUEST_CAP_BOOT_UI = 1` opt-out: Guest renders its own USB OS bundle prompt
    /// from `EvtUsbBundleReady` with zero DRM interference from Layer 1.
    boot_ui_opt_out: bool,
    guest_drm_yielded: bool,
    guest_last_heartbeat_ms: Option<u64>,
    drm_yield_deadline_ms: Option<u64>,
    boot_prompt_yield_deadline_ms: Option<u64>,
    boot_menu_yield_deadline_ms: Option<u64>,
    boot_menu_drm_active: bool,
    usb_bundle: Option<UsbBundleInfo>,
    dismissed_bundle_key: Option<String>,
    consec_crashes_without_ready: u8,
    drm_failover_mode: DrmFailoverMode,
    last_effective_reverse: bool,
    amp_trim_logged: bool,
    deferred_amp_status1: Option<AmpStatus1Snapshot>,
    sim_input_seq: u32,
}

impl MzdCoreEngine {
    pub fn new(cfg: EngineConfig, dual_rev: Arc<DualSourceReverse>) -> Self {
        let stealth_boot = cfg.power.prewake_enabled && !cfg.power.init_acc_on;
        let init_rev = dual_rev.is_effective_reverse();
        let mut backlight = BacklightController::new(stealth_boot);
        let mut audio = AudioController::new(cfg.bose_amp, stealth_boot);
        let mut flight = FlightRecorder::default();

        let mut camera_ever_detected = false;
        let mut hud_equipped = None;
        let mut ieloop_equipped = None;
        if let Some(ref prefs_path) = cfg.hw_prefs_path {
            if let Ok(prefs) = HwPrefs::load_file(prefs_path, audio.max_volume()) {
                backlight.apply_prefs(&prefs);
                audio.apply_prefs(&prefs);
                camera_ever_detected = prefs.camera_ever_detected;
                hud_equipped = prefs.hud_equipped;
                ieloop_equipped = prefs.ieloop_equipped;
                flight.record(0, "prefs", "hydrated persisted hw-prefs");
            }
        }
        if init_rev {
            backlight.set_reverse(true, 0);
        }
        flight.record(
            0,
            "boot",
            &format!(
                "engine init board={} bose={} rev={} acc={} prewake={}",
                cfg.board_id,
                cfg.bose_amp,
                init_rev,
                cfg.power.init_acc_on,
                cfg.power.prewake_enabled
            ),
        );

        let mut oem_policy = cfg.oem_policy;
        if hud_equipped == Some(true)
            && oem_policy.hud_support == CapabilitySupport::Unsupported
            && !oem_policy.hud_live_tx
        {
            oem_policy.hud_support = CapabilitySupport::Verified;
            oem_policy.hud_live_tx = true;
            flight.record(0, "hud", "hud_hw hydrated persisted hud_equipped=true");
        }
        let mut oem = OemControls::new(oem_policy);
        if hud_equipped == Some(true) || oem.policy.hud_support == CapabilitySupport::Verified {
            let _ = oem.sync_hud_settings(true, None, 0);
        }
        let mut eco = EcoMaintenanceState::new();
        if let Some(eq) = ieloop_equipped {
            eco.seed_ieloop_equipped(eq);
            flight.record(
                0,
                "eco",
                &format!("eco_hw hydrated persisted ieloop_equipped={eq}"),
            );
        }
        let power = PowerSupervisor::new(cfg.power);
        let mut tuner = TunerController::with_region(cfg.region);
        if !cfg.allow_sim_inject {
            tuner.clear_hardware_station();
        }
        let early_boot_back = EarlyBootBackTrigger::new(cfg.boot_menu_already_ran);
        let bt_adapter_name = {
            let trimmed = cfg.bt_adapter_name.trim();
            if trimmed.is_empty() {
                DEFAULT_BT_ADAPTER_NAME.to_string()
            } else {
                trimmed.to_string()
            }
        };
        let mut hud_status = HudStatusEvent::default();
        if let Some(eq) = hud_equipped {
            hud_status.valid_mask |= HUD_VALID_EQUIPPED | HUD_VALID_OWNER;
            hud_status.equipped = u8::from(eq);
            hud_status.owner = HUD_OWNER_NONE;
            if !eq {
                hud_status.valid_mask |= HUD_VALID_TYPE;
                hud_status.hud_type = HUD_TYPE_NONE;
            }
        }
        let mut vwm_allow = WarningAllowableState::new(power.acc_on);
        if ieloop_equipped == Some(true) {
            vwm_allow.regen_type = Some(2);
        }
        let bt_bluez_ready = cfg.allow_sim_inject;
        Self {
            cfg,
            dual_rev,
            vip_debouncer: VipReverseDebouncer::new(),
            backlight,
            audio,
            tuner,
            fm_request: None,
            cmu_return_deadline_ms: None,
            oem,
            hud_tx: HudTxController::default(),
            power,
            cam_pwr: CameraPowerPolicy::default(),
            early_boot_back,
            flight,
            time_sources: TimeSourceRegistry::default(),
            eco,
            bus_last_rx_ms: None,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Park,
            parking_brake: true,
            powertrain: PowertrainTelemetry::default(),
            keyless_driver: KeylessDriverEvent::default(),
            body_lighting_wipers: BodyLightingWipersEvent::default(),
            body_washer_fluid_raw: 0,
            body_brake_fluid_raw: 0,
            body_headlight_fault_raw: false,
            body_oil_pressure_raw: 0,
            body_washer_fluid_sim: 0,
            body_brake_fluid_sim: 0,
            body_headlight_fault_sim: false,
            body_oil_pressure_sim: 0,
            body_sim_source_mask: 0,
            rear_fog_0101: false,
            rear_fog_0122: false,
            safety_adas: SafetyAdasEvent::default(),
            safety_adas_raw_faults: 0,
            safety_adas_sim_faults: 0,
            safety_adas_sim_source_mask: 0,
            safety_tpms_display_raw: 0,
            safety_tpms_display_sim: 0,
            safety_tpms_lamp_raw: 0,
            safety_tpms_lamp_sim: 0,
            safety_tpms_buzzer_raw: 0,
            safety_tpms_buzzer_sim: 0,
            safety_scbs_on_off: None,
            safety_ica_type: None,
            vehicle_clock: VehicleClockEvent::default(),
            last_emitted_vehicle_clock: None,
            last_vehicle_clock_emit_ms: None,
            last_vehicle_clock_grt: None,
            last_vehicle_clock_ig: None,
            vehicle_capabilities: VehicleCapabilitiesEvent::default(),
            parking_sensors: ParkingSensorsEvent::default(),
            vehicle_dynamics: VehicleDynamicsEvent::default(),
            last_emitted_vehicle_dynamics: None,
            last_vehicle_dynamics_emit_ms: None,
            vehicle_dynamics_ever_valid_mask: 0,
            hud_status,
            hud_type_sim_override: None,
            hud_tsr_mode: None,
            hud_tsr_status: None,
            vehicle_warnings: VehicleWarningsEvent::default(),
            vehicle_warnings_raw: VehicleWarningsEvent::default(),
            vehicle_warnings_sim: VehicleWarningsEvent::default(),
            vehicle_warnings_sim_override_mask: 0,
            vwm_allow,
            vwm_debounce: WarningDebounceBank::default(),
            last_global_real_time_ds: None,
            last_gnss_fix: None,
            cam_signal: CameraSignalState::Unknown,
            camera_ever_detected,
            cam_standard: VideoStandard::Ntsc,
            cam_power_good: true,
            boot_phase: 0,
            hal_ready: false,
            wdi_seq: 0,
            bt_adapter_name,
            bt_discoverable: false,
            bt_pairable: false,
            bt_bluez_ready,
            bt_remaining_s: 0,
            bt_pairing_deadline_ms: None,
            bt_pairing_pending_deadline_ms: None,
            bt_devices: Vec::new(),
            bt_fault: None,
            bt_worker_unavailable: false,
            bt_ssp_active: None,
            requested_wifi_priority: false,
            effective_wifi_priority: false,
            guest_connected_count: 0,
            input_client_count: 0,
            first_commander_rx: None,
            primary_guest_id: None,
            primary_guest_pid: None,
            backlight_scale_owner_id: None,
            hud_nav_owner_client_id: None,
            hud_equipped,
            hud_active: None,
            hud_type: None,
            hud_version_status: None,
            hud_dist_unit_cfg: None,
            hud_hw_logged: false,
            ieloop_equipped,
            guest_ready: false,
            reverse_render_opt_out: false,
            boot_ui_opt_out: false,
            guest_drm_yielded: false,
            guest_last_heartbeat_ms: None,
            drm_yield_deadline_ms: None,
            boot_prompt_yield_deadline_ms: None,
            boot_menu_yield_deadline_ms: None,
            boot_menu_drm_active: false,
            usb_bundle: None,
            dismissed_bundle_key: None,
            consec_crashes_without_ready: 0,
            drm_failover_mode: DrmFailoverMode::Off,
            last_effective_reverse: init_rev,
            amp_trim_logged: false,
            deferred_amp_status1: None,
            sim_input_seq: 0,
        }
    }

    fn format_bus_tx_suffix(&self, cmd: HwBusCommand) -> String {
        match self.cfg.bus_tx_wire_fmt {
            Some(fmt_fn) => format!(" tx={}", fmt_fn(cmd)),
            None => String::new(),
        }
    }

    fn record_tau_stream_tx(&mut self, now_ms: u64, cmds: &[HwBusCommand]) {
        for &cmd in cmds {
            let tx_suffix = self.format_bus_tx_suffix(cmd);
            match cmd {
                HwBusCommand::TauNaviInterrupt(active) => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream nav_int={active}{tx_suffix}"),
                    );
                }
                HwBusCommand::TauSourceSelect { new_src, old_src } => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream src=0x{new_src:02x}<-0x{old_src:02x}{tx_suffix}"),
                    );
                }
                HwBusCommand::TauMute { muted, mute_type } => {
                    self.flight.record(
                        now_ms,
                        "audio",
                        &format!("tau_stream mute={muted} type=0x{mute_type:02x}{tx_suffix}"),
                    );
                }
                _ => {}
            }
        }
    }

    /// True when guest storage is backed by durable storage (NOT Live-USB Try or volatile `Memory`).
    pub fn is_guest_storage_persistent(&self) -> bool {
        !self.cfg.live_usb && self.cfg.guest_storage_backing != GuestStorageBacking::Memory
    }

    pub fn hw_prefs_path(&self) -> Option<&Path> {
        self.cfg.hw_prefs_path.as_deref()
    }

    /// Latest `0x0123 0xC000` (`GlobalRealTime`) observation `(deciseconds, observed_mono_ms)`.
    /// Strictly passive telemetry ("signals, not decisions" — never mutates `CLOCK_REALTIME`).
    pub const fn last_global_real_time_ds(&self) -> Option<(u32, u64)> {
        self.last_global_real_time_ds
    }

    /// Latched `EvtVehicleClock` (`0x0025`) snapshot, if any valid `0xC000`/`0xBF00` field has arrived.
    pub const fn vehicle_clock(&self) -> VehicleClockEvent {
        self.vehicle_clock
    }

    /// Latched `EvtVehicleCapabilities` (`0x0018`) snapshot accumulated from `0x0123`/`0x0134`/`0x0101`.
    pub const fn vehicle_capabilities(&self) -> VehicleCapabilitiesEvent {
        self.vehicle_capabilities
    }

    /// Latched `EvtParkingSensors` (`0x001C`) snapshot accumulated from `0x0114`/`0x0102`.
    pub const fn parking_sensors(&self) -> ParkingSensorsEvent {
        self.parking_sensors
    }

    /// Latched `EvtVehicleDynamics` (`0x001D`) snapshot accumulated from `0x0116`/`0x0169`.
    pub const fn vehicle_dynamics(&self) -> VehicleDynamicsEvent {
        self.vehicle_dynamics
    }

    /// Latched `EvtHudStatus` (`0x0020`) snapshot accumulated from `0x0124`/`0x0134`/`0x014F` and
    /// Layer 1 HUD guidance ownership state.
    pub const fn hud_status(&self) -> HudStatusEvent {
        self.hud_status
    }

    /// Latched `EvtVehicleWarnings` (`0x0022`) snapshot accumulated from
    /// `0x0157`/`0x0106`/`0x0143`/`0x0102`/`0x0158`.
    pub const fn vehicle_warnings(&self) -> VehicleWarningsEvent {
        self.vehicle_warnings
    }

    fn build_hw_hud_status(&self) -> HudStatusEvent {
        let mut ev = HudStatusEvent::default();
        let mut has_any = false;
        if let Some(eq) = self.hud_equipped {
            ev.valid_mask |= HUD_VALID_EQUIPPED;
            ev.equipped = u8::from(eq);
            has_any = true;
        }
        if let Some(act) = self.hud_active {
            ev.valid_mask |= HUD_VALID_ACTIVE;
            ev.active = u8::from(act);
            has_any = true;
        }
        if let Some(sim_t) = self.hud_type_sim_override {
            ev.valid_mask |= HUD_VALID_TYPE;
            ev.hud_type = sim_t;
            has_any = true;
        } else if self.hud_equipped == Some(false) && self.hud_active != Some(true) {
            ev.valid_mask |= HUD_VALID_TYPE;
            ev.hud_type = HUD_TYPE_NONE;
            has_any = true;
        } else if let Some(raw_type) = self.hud_type {
            // Wire raw `0` is ambiguous between unequipped (`0`) and Gen-1 Mono Combiner (`0`)
            // until `0x0124` (`hud_equipped`) or `0x0134` (`hud_active == true`) confirms
            // equipment; non-zero types (`1` Color Combiner, `2` Windshield Projection) are
            // unambiguously equipped HUD hardware.
            if raw_type > 0 || self.hud_equipped == Some(true) {
                if let Some(mapped) = HudStatusEvent::map_wire_hud_type(raw_type) {
                    ev.valid_mask |= HUD_VALID_TYPE;
                    ev.hud_type = mapped;
                    has_any = true;
                }
            }
        }
        if let (Some(mode), Some(status)) = (self.hud_tsr_mode, self.hud_tsr_status) {
            ev.valid_mask |= HUD_VALID_TSR;
            ev.tsr_mode = mode;
            ev.tsr_status = status;
            has_any = true;
        }
        if has_any || self.oem.hud_owner().is_some() {
            ev.valid_mask |= HUD_VALID_OWNER;
            ev.owner = self.oem.hud_owner().map_or(HUD_OWNER_NONE, |src| src as u8);
        }
        ev
    }

    fn sync_hud_status_from_hw(&mut self, out: &mut EngineStepOutput) {
        let next = self.build_hw_hud_status();
        if !next.is_empty() && next != self.hud_status {
            self.hud_status = next;
            out.hal_events.push(HalEvent::HudStatus(self.hud_status));
        }
    }

    fn sync_hud_owner_in_status(&mut self, out: &mut EngineStepOutput) {
        let owner_opt = self.oem.hud_owner();
        if self.hud_status.is_empty() && owner_opt.is_none() {
            return;
        }
        let mut next = self.hud_status;
        next.valid_mask |= HUD_VALID_OWNER;
        next.owner = owner_opt.map_or(HUD_OWNER_NONE, |src| src as u8);
        if next != self.hud_status {
            self.hud_status = next;
            out.hal_events.push(HalEvent::HudStatus(self.hud_status));
        }
    }

    fn vehicle_dynamics_flush_deadline_ms(&self) -> Option<u64> {
        if self.last_emitted_vehicle_dynamics.is_none() && self.vehicle_dynamics.is_empty() {
            return None;
        }
        if self.last_emitted_vehicle_dynamics == Some(self.vehicle_dynamics) {
            return None;
        }
        self.last_vehicle_dynamics_emit_ms
            .map(|t| t.saturating_add(VEHICLE_DYNAMICS_MIN_CADENCE_MS))
    }

    /// Apply a live IMU / hydraulic brake pressure update (`0x0116` / `0x0169`) and enforce
    /// `<= 20 Hz` (`>= 50 ms`) rate discipline while emitting first observations & newly-discovered
    /// sensors immediately.
    fn apply_vehicle_dynamics_update(
        &mut self,
        delta: &VehicleDynamicsEvent,
        source_mask: u32,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.vehicle_dynamics.apply_source_group(delta, source_mask);
        if self.last_emitted_vehicle_dynamics.is_none() && self.vehicle_dynamics.is_empty() {
            return;
        }
        let first_time_bit =
            (self.vehicle_dynamics.valid_mask & !self.vehicle_dynamics_ever_valid_mask) != 0;
        self.vehicle_dynamics_ever_valid_mask |= self.vehicle_dynamics.valid_mask;
        let immediate = self.last_emitted_vehicle_dynamics.is_none() || first_time_bit;
        let changed_since_emit = self.last_emitted_vehicle_dynamics != Some(self.vehicle_dynamics);
        if !changed_since_emit {
            return;
        }
        let cadence_due = match self.last_vehicle_dynamics_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_DYNAMICS_MIN_CADENCE_MS,
        };
        if immediate || cadence_due {
            self.last_vehicle_dynamics_emit_ms = Some(now_ms);
            self.last_emitted_vehicle_dynamics = Some(self.vehicle_dynamics);
            out.hal_events
                .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
        }
    }

    /// Flush any coalesced `EvtVehicleDynamics` change once the `50 ms` cadence window expires.
    fn flush_pending_vehicle_dynamics(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        if self.last_emitted_vehicle_dynamics.is_none() && self.vehicle_dynamics.is_empty() {
            return;
        }
        if self.last_emitted_vehicle_dynamics == Some(self.vehicle_dynamics) {
            return;
        }
        let due = match self.last_vehicle_dynamics_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_DYNAMICS_MIN_CADENCE_MS,
        };
        if due {
            self.last_vehicle_dynamics_emit_ms = Some(now_ms);
            self.last_emitted_vehicle_dynamics = Some(self.vehicle_dynamics);
            out.hal_events
                .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
        }
    }

    /// Build the effective `EvtVehicleWarnings` (`0x0022`) snapshot by merging any simulator
    /// overrides (ungated, 0 ms instant) with cached live-CAN hardware deltas gated by
    /// [`WarningAllowableState`] and [`WarningDebounceBank`].
    fn build_effective_vehicle_warnings(&mut self, now_ms: u64) -> VehicleWarningsEvent {
        let mut out = VehicleWarningsEvent::default();
        let allowed_bits = self.vwm_allow.allowed_vehicle_warning_bits();
        const SOURCES: [(u32, u64); 5] = [
            (WARN_SRC_0157, WARN_BITS_MASK_0157),
            (WARN_SRC_0106, WARN_BITS_MASK_0106),
            (WARN_SRC_0143, WARN_BITS_MASK_0143),
            (WARN_SRC_0102, WARN_BITS_MASK_0102),
            (WARN_SRC_0158, WARN_BITS_MASK_0158),
        ];
        for (src, mask) in SOURCES {
            if (self.vehicle_warnings_raw.valid_mask & src) != 0 {
                let mut rem = mask;
                while rem != 0 {
                    let idx = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    let bit = 1u64 << idx;
                    let raw_asserted = (self.vehicle_warnings_raw.warning_bits_lo & bit) != 0;
                    let raw_val = if bit == WARN_TPMS {
                        self.vehicle_warnings_raw.tpms_state_raw
                    } else if bit == WARN_COOLANT_TEMP_HIGH {
                        if matches!(self.vehicle_warnings_raw.coolant_warn_raw, 1 | 2) {
                            self.vehicle_warnings_raw.coolant_warn_raw
                        } else {
                            0
                        }
                    } else if bit == WARN_EPB_MALFUNCTION {
                        self.vehicle_warnings_raw.epb_disp_raw
                    } else {
                        u8::from(raw_asserted)
                    };
                    let (set_ms, reset_ms) = WarningDebounceBank::vehicle_warning_durations(idx);
                    self.vwm_debounce.vehicle_warnings[idx].update(
                        raw_asserted,
                        raw_val,
                        (allowed_bits & bit) != 0,
                        set_ms,
                        reset_ms,
                        now_ms,
                    );
                }
            }
            if (self.vehicle_warnings_sim_override_mask & src) != 0 {
                out.valid_mask |= src;
                out.warning_bits_lo |= self.vehicle_warnings_sim.warning_bits_lo & mask;
                if src == WARN_SRC_0143 {
                    out.tpms_state_raw = self.vehicle_warnings_sim.tpms_state_raw;
                    out.coolant_warn_raw = self.vehicle_warnings_sim.coolant_warn_raw;
                } else if src == WARN_SRC_0102 {
                    out.epb_disp_raw = self.vehicle_warnings_sim.epb_disp_raw;
                }
            } else if (self.vehicle_warnings_raw.valid_mask & src) != 0 {
                out.valid_mask |= src;
                let mut rem = mask;
                while rem != 0 {
                    let idx = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    if self.vwm_debounce.vehicle_warnings[idx].active {
                        out.warning_bits_lo |= 1u64 << idx;
                    }
                }
                if src == WARN_SRC_0143 {
                    let tpms_idx = WARN_TPMS.trailing_zeros() as usize;
                    out.tpms_state_raw = self.vwm_debounce.vehicle_warnings[tpms_idx]
                        .effective_value(
                            (self.vehicle_warnings_raw.warning_bits_lo & WARN_TPMS) != 0,
                            self.vehicle_warnings_raw.tpms_state_raw,
                        );
                    let cool_idx = WARN_COOLANT_TEMP_HIGH.trailing_zeros() as usize;
                    let cool_slot = self.vwm_debounce.vehicle_warnings[cool_idx];
                    out.coolant_warn_raw = if cool_slot.active {
                        cool_slot.effective_value(
                            matches!(self.vehicle_warnings_raw.coolant_warn_raw, 1 | 2),
                            self.vehicle_warnings_raw.coolant_warn_raw,
                        )
                    } else if self.vehicle_warnings_raw.coolant_warn_raw == 3 {
                        3
                    } else {
                        0
                    };
                } else if src == WARN_SRC_0102 {
                    let epb_idx = WARN_EPB_MALFUNCTION.trailing_zeros() as usize;
                    out.epb_disp_raw = self.vwm_debounce.vehicle_warnings[epb_idx].effective_value(
                        (self.vehicle_warnings_raw.warning_bits_lo & WARN_EPB_MALFUNCTION) != 0,
                        self.vehicle_warnings_raw.epb_disp_raw,
                    );
                }
            }
        }
        out
    }

    /// Recompute gated fault bits and TPMS display on `self.safety_adas` from cached raw wire
    /// values, simulator overrides (0 ms instant), ignition-settle + trim allowable state,
    /// `1,000 ms` Set/Reset debounce timers, and `CAM_OVERTEMP` corroboration (`LDW==3`, `HBC==3`,
    /// or `SCBS_OnOff==1 && ICA_Types in {4, 5}`).
    fn recompute_safety_adas_gated(&mut self, now_ms: u64) {
        let mut faults = self.safety_adas.adas_fault_flags;
        if (self.safety_adas.valid_mask & SAFETY_VALID_SCBS) != 0 {
            let ldw_overtemp = (self.safety_adas.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0
                && self.safety_adas.adas_lamps_acc_ldw_hbc[1] == 3;
            let hbc_overtemp = (self.safety_adas.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0
                && self.safety_adas.adas_lamps_acc_ldw_hbc[2] == 3;
            let scbs_cam_overtemp = self.safety_scbs_on_off == Some(true)
                && matches!(self.safety_ica_type, Some(4 | 5));
            let cam_corroborated = ldw_overtemp || hbc_overtemp || scbs_cam_overtemp;
            for bit in [
                ADAS_FAULT_SCBS_UNAVAIL,
                ADAS_FAULT_SCBS_BLOCKED,
                ADAS_FAULT_CAM_OVERTEMP,
            ] {
                let idx = bit.trailing_zeros() as usize;
                let raw_asserted = (self.safety_adas_raw_faults & bit) != 0;
                let allowable = if bit == ADAS_FAULT_CAM_OVERTEMP {
                    self.vwm_allow.allowable_ig_on_5s && cam_corroborated
                } else {
                    self.vwm_allow.allowable_ig_on_5s
                };
                self.vwm_debounce.safety_adas_faults[idx].update(
                    raw_asserted,
                    u8::from(raw_asserted),
                    allowable,
                    WARNING_SET_DEBOUNCE_DEFAULT_MS,
                    WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                    now_ms,
                );
            }
            faults &= !SAFETY_SCBS_FAULT_BITS;
            if (self.safety_adas_sim_source_mask & SAFETY_VALID_SCBS) != 0 {
                faults |= self.safety_adas_sim_faults & SAFETY_SCBS_FAULT_BITS;
            } else {
                for bit in [
                    ADAS_FAULT_SCBS_UNAVAIL,
                    ADAS_FAULT_SCBS_BLOCKED,
                    ADAS_FAULT_CAM_OVERTEMP,
                ] {
                    if self.vwm_debounce.safety_adas_faults[bit.trailing_zeros() as usize].active {
                        faults |= bit;
                    }
                }
            }
        }
        if (self.safety_adas.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
            let allowed_sb = self.vwm_allow.allowed_smartbrake_fault_bits();
            for bit in [ADAS_FAULT_ACC_FAIL, ADAS_FAULT_PCS_FAIL] {
                let idx = bit.trailing_zeros() as usize;
                let raw_asserted = (self.safety_adas_raw_faults & bit) != 0;
                self.vwm_debounce.safety_adas_faults[idx].update(
                    raw_asserted,
                    u8::from(raw_asserted),
                    (allowed_sb & bit) != 0,
                    WARNING_SET_DEBOUNCE_DEFAULT_MS,
                    WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                    now_ms,
                );
            }
            faults &= !SAFETY_SMARTBRAKE_FAULT_BITS;
            if (self.safety_adas_sim_source_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
                faults |= self.safety_adas_sim_faults & SAFETY_SMARTBRAKE_FAULT_BITS;
            } else {
                for bit in [ADAS_FAULT_ACC_FAIL, ADAS_FAULT_PCS_FAIL] {
                    if self.vwm_debounce.safety_adas_faults[bit.trailing_zeros() as usize].active {
                        faults |= bit;
                    }
                }
            }
        }
        if (self.safety_adas.valid_mask & SAFETY_VALID_CCM) != 0 {
            let allowed_ccm = self.vwm_allow.allowed_ccm_fault_bits();
            for bit in [ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_DRSS_FAIL] {
                let idx = bit.trailing_zeros() as usize;
                let raw_asserted = (self.safety_adas_raw_faults & bit) != 0;
                self.vwm_debounce.safety_adas_faults[idx].update(
                    raw_asserted,
                    u8::from(raw_asserted),
                    (allowed_ccm & bit) != 0,
                    WARNING_SET_DEBOUNCE_DEFAULT_MS,
                    WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                    now_ms,
                );
            }
            faults &= !SAFETY_CCM_FAULT_BITS;
            if (self.safety_adas_sim_source_mask & SAFETY_VALID_CCM) != 0 {
                faults |= self.safety_adas_sim_faults & SAFETY_CCM_FAULT_BITS;
            } else {
                for bit in [ADAS_FAULT_RADAR_BLOCKED, ADAS_FAULT_DRSS_FAIL] {
                    if self.vwm_debounce.safety_adas_faults[bit.trailing_zeros() as usize].active {
                        faults |= bit;
                    }
                }
            }
        }
        self.safety_adas.adas_fault_flags = faults;

        if (self.safety_adas.valid_mask & SAFETY_VALID_TPMS) != 0 {
            let allow_tpms = self.vwm_allow.allows_tpms_0120();
            let raw_disp = self.safety_tpms_display_raw;
            let raw_lamp = self.safety_tpms_lamp_raw;
            let raw_buzz = self.safety_tpms_buzzer_raw;
            self.vwm_debounce.safety_tpms_display.update(
                raw_disp != 0,
                raw_disp,
                allow_tpms,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.safety_tpms_lamp.update(
                raw_lamp != 0,
                raw_lamp,
                allow_tpms,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.safety_tpms_buzzer.update(
                raw_buzz != 0,
                raw_buzz,
                allow_tpms,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            if (self.safety_adas_sim_source_mask & SAFETY_VALID_TPMS) != 0 {
                self.safety_adas.tpms_display = self.safety_tpms_display_sim;
                self.safety_adas.tpms_lamp = self.safety_tpms_lamp_sim;
                self.safety_adas.tpms_buzzer = self.safety_tpms_buzzer_sim;
            } else {
                self.safety_adas.tpms_display = self
                    .vwm_debounce
                    .safety_tpms_display
                    .effective_value(raw_disp != 0, raw_disp);
                self.safety_adas.tpms_lamp = self
                    .vwm_debounce
                    .safety_tpms_lamp
                    .effective_value(raw_lamp != 0, raw_lamp);
                self.safety_adas.tpms_buzzer = self
                    .vwm_debounce
                    .safety_tpms_buzzer
                    .effective_value(raw_buzz != 0, raw_buzz);
            }
        }
    }

    /// Recompute gated warning/fluid fields on `self.body_lighting_wipers` (`washer_fluid_level`,
    /// `brake_fluid_level`, `EXT_LAMP_HEADLIGHT_FAULT`, `oil_pressure_warn`) while keeping instant
    /// non-fault status fields (doors, turn signals, lamps, wipers) untouched.
    fn recompute_body_faults_gated(&mut self, now_ms: u64) {
        if (self.body_lighting_wipers.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
            let raw_washer = self.body_washer_fluid_raw;
            let raw_brake = self.body_brake_fluid_raw;
            self.vwm_debounce.body_washer_fluid.update(
                raw_washer == 1,
                1,
                self.vwm_allow.allows_washer_fluid_warn(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.body_brake_fluid.update(
                raw_brake == 1,
                1,
                self.vwm_allow.allowable_ig_on_5s,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            if (self.body_sim_source_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
                self.body_lighting_wipers.washer_fluid_level = self.body_washer_fluid_sim;
                self.body_lighting_wipers.brake_fluid_level = self.body_brake_fluid_sim;
            } else {
                self.body_lighting_wipers.washer_fluid_level = self
                    .vwm_debounce
                    .body_washer_fluid
                    .effective_value(raw_washer == 1, 1);
                self.body_lighting_wipers.brake_fluid_level = self
                    .vwm_debounce
                    .body_brake_fluid
                    .effective_value(raw_brake == 1, 1);
            }
        }
        if (self.body_lighting_wipers.valid_mask & BODY_VALID_FBCM) != 0 {
            let raw_hl = self.body_headlight_fault_raw;
            let raw_oil = self.body_oil_pressure_raw;
            self.vwm_debounce.body_headlight_fault.update(
                raw_hl,
                u8::from(raw_hl),
                self.vwm_allow.allowable_ig_on_5s,
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            self.vwm_debounce.body_oil_pressure.update(
                raw_oil != 0,
                raw_oil,
                self.vwm_allow.allows_engine_run_non_hev(),
                WARNING_SET_DEBOUNCE_DEFAULT_MS,
                WARNING_RESET_DEBOUNCE_DEFAULT_MS,
                now_ms,
            );
            let (hl_fault, oil_warn) = if (self.body_sim_source_mask & BODY_VALID_FBCM) != 0 {
                (self.body_headlight_fault_sim, self.body_oil_pressure_sim)
            } else {
                (
                    self.vwm_debounce.body_headlight_fault.active,
                    self.vwm_debounce
                        .body_oil_pressure
                        .effective_value(raw_oil != 0, raw_oil),
                )
            };
            if hl_fault {
                self.body_lighting_wipers.exterior_lamp_mask |= EXT_LAMP_HEADLIGHT_FAULT;
            } else {
                self.body_lighting_wipers.exterior_lamp_mask &= !EXT_LAMP_HEADLIGHT_FAULT;
            }
            self.body_lighting_wipers.oil_pressure_warn = oil_warn;
        }
    }

    /// Re-evaluate all three warning channels (`0x0022`, `0x001B`, `0x001A`) after any ignition,
    /// 5-second timer, debounce tick, or trim/equipment transition and emit events strictly for
    /// changed channels.
    fn recompute_all_warning_gates(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let next_warn = self.build_effective_vehicle_warnings(now_ms);
        if next_warn != self.vehicle_warnings {
            self.vehicle_warnings = next_warn;
            out.hal_events
                .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
        }

        let prev_safety = self.safety_adas;
        self.recompute_safety_adas_gated(now_ms);
        if self.safety_adas != prev_safety {
            out.hal_events
                .push(HalEvent::SafetyAndAdas(self.safety_adas));
        }

        let prev_body = self.body_lighting_wipers;
        self.recompute_body_faults_gated(now_ms);
        if self.body_lighting_wipers != prev_body {
            out.hal_events
                .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
        }
    }

    /// Merge a live `VehicleClockUpdate` (`0x0123 0xC000` / `0xBF00`) and emit `EvtVehicleClock`
    /// (`0x0025`) immediately on first observation, newly-valid flags, `power_mode_raw` change, or
    /// counter discontinuity, and rate-limited (`>= 10 s`) during steady monotonic ticking.
    fn apply_vehicle_clock_update(
        &mut self,
        delta: &VehicleClockEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let mut normalized = *delta;
        if normalized.observed_mono_ms == 0 {
            normalized.observed_mono_ms = now_ms;
        }
        let new_grt = normalized.global_real_time_ds();
        let new_ig = normalized.ig_on_timer_s();
        let new_pm = normalized.power_mode_raw();
        let mut valid_delta_flags = 0u8;
        if new_grt.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
        }
        if new_ig.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
        }
        if new_pm.is_some() {
            valid_delta_flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
        }
        if valid_delta_flags == 0 {
            return;
        }

        let prev = self.vehicle_clock;
        let mut immediate =
            self.last_vehicle_clock_emit_ms.is_none() || (valid_delta_flags & !prev.flags) != 0;

        if let Some(pm) = new_pm {
            if prev.power_mode_raw() != Some(pm) {
                immediate = true;
            }
        }
        if let Some(grt_ds) = new_grt {
            if self.last_global_real_time_ds.is_none() {
                self.flight
                    .record(now_ms, "time", &format!("grt_ds={grt_ds}"));
            }
            self.last_global_real_time_ds = Some((grt_ds, normalized.observed_mono_ms));
            if let Some((old_ds, old_ms)) = self.last_vehicle_clock_grt {
                if grt_ds < old_ds {
                    immediate = true;
                } else if grt_ds > old_ds {
                    let actual_ms = u64::from(grt_ds - old_ds).saturating_mul(100);
                    let expected_ms = normalized.observed_mono_ms.saturating_sub(old_ms);
                    if actual_ms.abs_diff(expected_ms) > VEHICLE_CLOCK_GRT_JUMP_MS {
                        immediate = true;
                    }
                }
            }
            self.last_vehicle_clock_grt = Some((grt_ds, normalized.observed_mono_ms));
        }
        if let Some(ig_s) = new_ig {
            if let Some((old_s, old_ms)) = self.last_vehicle_clock_ig {
                if ig_s < old_s {
                    immediate = true;
                } else if ig_s > old_s {
                    let actual_ms = u64::from(ig_s - old_s).saturating_mul(1_000);
                    let expected_ms = now_ms.saturating_sub(old_ms);
                    if actual_ms.abs_diff(expected_ms) > VEHICLE_CLOCK_IG_JUMP_MS {
                        immediate = true;
                    }
                }
            }
            self.last_vehicle_clock_ig = Some((ig_s, now_ms));
        }

        self.vehicle_clock.merge_from(&normalized);
        let cadence_due = match self.last_vehicle_clock_emit_ms {
            None => true,
            Some(t) => now_ms.saturating_sub(t) >= VEHICLE_CLOCK_STEADY_CADENCE_MS,
        };
        let changed_since_emit = self.last_emitted_vehicle_clock != Some(self.vehicle_clock);
        if immediate || (cadence_due && changed_since_emit) {
            self.last_vehicle_clock_emit_ms = Some(now_ms);
            self.last_emitted_vehicle_clock = Some(self.vehicle_clock);
            out.hal_events
                .push(HalEvent::VehicleClock(self.vehicle_clock));
        }
    }

    /// True once a real OEM backup camera (`CameraSignalState::Locked`) has ever been observed
    /// on this vehicle (either hydrated from `hw-prefs.cfg` or latched in this boot).
    pub const fn camera_ever_detected(&self) -> bool {
        self.camera_ever_detected
    }

    #[inline]
    fn is_camera_detected(&self) -> bool {
        self.camera_ever_detected || self.cam_signal == CameraSignalState::Locked
    }

    /// Evaluate [`CameraPowerPolicy`] with latched `is_camera_detected()` and emit
    /// `HwBusCommand::CameraPower` + a concise flight-recorder line strictly on transitions.
    fn sync_camera_power(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let detected = self.is_camera_detected();
        if let Some(en) = self.cam_pwr.evaluate(
            now_ms,
            rev,
            self.power.quiescing || self.power.safe_shutdown_seen || self.power.stealth_dark,
            detected,
            self.speed_kph_x10,
        ) {
            self.flight.record(
                now_ms,
                "camera",
                &format!(
                    "power_en={en} rev={rev} detected={detected} speed_x10={}",
                    self.speed_kph_x10
                ),
            );
            out.bus_tx.push(HwBusCommand::CameraPower(en));
        }
    }

    /// Ingest live camera lock-state transitions observed from `/run/mzd/camera.shm` (`mzd-cam`).
    /// Latches `camera_ever_detected` (and persists `hw-prefs.cfg` once) on first `Locked` so
    /// `CameraPowerPolicy` keeps 6 V rear camera power warm `< 15 km/h` even after `IDLE_STREAMOFF`
    /// drops instantaneous `cam_signal` back to `Unknown`.
    pub fn on_camera_signal_state(
        &mut self,
        signal: CameraSignalState,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        let newly_detected = signal == CameraSignalState::Locked && !self.camera_ever_detected;
        if newly_detected {
            self.camera_ever_detected = true;
            out.persist_hw_prefs = true;
            self.flight.record(
                now_ms,
                "camera",
                "camera_detected latched (persisting hw-prefs)",
            );
        }
        if self.cam_signal != signal {
            self.cam_signal = signal;
            out.hal_events.push(HalEvent::Camera {
                signal,
                standard: self.cam_standard,
                power_good: self.cam_power_good,
            });
        }
        if newly_detected {
            self.sync_camera_power(now_ms, &mut out);
        }
        out
    }

    /// Snapshot current single-owner display & audio HW policies for atomic persistence.
    pub fn export_hw_prefs(&self) -> HwPrefs {
        let mut prefs = HwPrefs {
            night_mode: self.backlight.night_policy(),
            day_pct: self.backlight.day_percent(),
            night_pct: self.backlight.night_percent(),
            night_trim_step: self.backlight.night_trim_step(),
            screen_off_timeout_s: self.backlight.auto_off_timeout_s(),
            wake_for_nav: self.backlight.wake_for_nav(),
            media_vol: self.audio.media_volume(),
            nav_vol: self.audio.nav_volume(),
            call_vol: self.audio.call_volume(),
            music_muted: self.audio.is_music_muted(),
            camera_ever_detected: self.camera_ever_detected,
            hud_equipped: self.hud_equipped,
            ieloop_equipped: self.ieloop_equipped,
            eq: self.audio.eq_values().clone(),
        };
        prefs.sanitize(self.audio.max_volume());
        prefs
    }

    fn hud_use_imperial(&self) -> bool {
        match self.hud_dist_unit_cfg {
            Some(2) => true,
            Some(1) => false,
            _ => self.cfg.region == VehicleRegion::NorthAmerica,
        }
    }

    fn clear_hud_for_safety(&mut self, reason: &str, now_ms: u64, out: &mut EngineStepOutput) {
        self.oem.release_hud_owner();
        self.hud_nav_owner_client_id = None;
        self.sync_hud_owner_in_status(out);
        if !self.oem.policy.hud_live_tx {
            let _ = self.hud_tx.clear();
            return;
        }
        let cmds = self.hud_tx.clear();
        if !cmds.is_empty() {
            out.bus_tx.extend(cmds);
            self.flight
                .record(now_ms, "hud", &format!("hud_nav_clear reason={reason}"));
        }
    }

    pub fn set_hal_ready(&mut self, ready: bool) {
        self.hal_ready = ready;
        if ready && self.boot_phase == 0 {
            self.boot_phase = 1;
            self.flight.record(0, "boot", "hal_ready boot_phase=1");
        }
    }

    pub fn set_stock_backup_verified(&mut self, verified: bool) {
        self.cfg.stock_backup_verified = verified;
    }

    pub fn drm_failover_mode(&self) -> DrmFailoverMode {
        self.drm_failover_mode
    }

    pub fn is_drm_failover_active(&self) -> bool {
        self.drm_failover_mode != DrmFailoverMode::Off || self.boot_menu_drm_active
    }

    /// True while Layer 1 is waiting for a connected Guest to yield DRM master (or expire the
    /// `150 ms` `Recovery` eviction deadline) before launching `/bin/mzd-boot menu`.
    pub fn is_boot_menu_yield_pending(&self) -> bool {
        self.boot_menu_yield_deadline_ms.is_some()
    }

    pub fn is_guest_ready(&self) -> bool {
        self.guest_ready
    }

    /// True while a Guest has opted out of `mzdd` automatic Reverse DRM takeover
    /// (`CAP_REVERSE_RENDER = 1`). Persists across Guest crash/disconnect until an explicit
    /// `CmdGuestReady` clears bit 0.
    pub fn is_reverse_render_opt_out(&self) -> bool {
        self.reverse_render_opt_out
    }

    /// True while a Guest has opted out of `mzdd`'s hosted USB OS prompt (`GUEST_CAP_BOOT_UI = 1`).
    pub fn is_boot_ui_opt_out(&self) -> bool {
        self.boot_ui_opt_out
    }

    /// Currently verified removable USB OS bundle, if any.
    pub fn current_usb_bundle(&self) -> Option<&UsbBundleInfo> {
        self.usb_bundle.as_ref()
    }

    /// Mark the background Bluetooth D-Bus worker unavailable (e.g. thread spawn failure) so
    /// subsequent `CmdBt*` commands fail closed with `AckStatus::Unsupported` instead of `Ok`.
    pub fn mark_bt_worker_unavailable(&mut self, reason: &str) {
        self.bt_worker_unavailable = true;
        self.bt_bluez_ready = false;
        self.bt_fault = Some(reason.to_string());
    }

    /// True when Two-Stage `/dev/mmcblk0p4` flash actions (`CmdUninstall`, `CmdUsbUpdate(Install)`)
    /// can actually execute on this boot (`!live_usb` and `two_stage_installed != Some(false)`).
    fn can_two_stage_flash(&self) -> bool {
        !self.cfg.live_usb && self.cfg.two_stage_installed.unwrap_or(true)
    }

    /// True if `mzd-boot usb-prompt` may offer the Install Fast-Boot option for the active bundle.
    pub fn can_install_active_bundle(&self) -> bool {
        self.can_two_stage_flash()
            && self.cfg.stock_backup_verified
            && self.usb_bundle.as_ref().is_some_and(|b| b.can_install)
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
            || self.dual_rev.is_effective_reverse()
            || !self.power.acc_on
            || self.power.quiescing
            || self.power.safe_shutdown_seen
            || self.power.stealth_dark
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

    pub fn effective_wifi_priority(&self) -> bool {
        self.effective_wifi_priority
    }

    pub fn desired_backlight_pwm(&self) -> u16 {
        self.backlight.hardware_pwm()
    }

    /// True once DRM modeset is active (either Guest flipped Frame 0 via `CmdGuestReady`
    /// (`boot_phase >= 2`) or `mzdd` itself owns KMS via `DRM_FAILOVER`).
    ///
    /// Keeping LVDS PWM at `0` until DRM pixel clock lock prevents pre-Frame-0 garbage flashes
    /// and ensures the Mazda3 Display MCU never ignores premature UART1 wake/PWM frames.
    pub fn is_display_modeset_ready(&self) -> bool {
        self.boot_phase >= 2 || self.is_drm_failover_active()
    }

    /// Effective hardware LVDS PWM gated strictly on post-DRM modeset (`0` until `CmdGuestReady`
    /// or `DRM_FAILOVER`, and `0` immediately once ACC-OFF / LowVoltage quiesce begins unless
    /// FMVSS 111 Reverse is engaged).
    pub fn effective_lvds_pwm(&self) -> u16 {
        if !self.is_display_modeset_ready() {
            return 0;
        }
        if self.power.quiescing && !self.dual_rev.is_effective_reverse() {
            return 0;
        }
        self.backlight.hardware_pwm()
    }

    /// Returns `true` when external TAU/Bose audio routing and post-ACC profile expiry timers are
    /// permitted (ACC is ON, display/audio are not in stealth pre-wake, and shutdown quiesce /
    /// powerdown has not started).
    #[inline]
    fn is_tau_audio_allowed(&self) -> bool {
        !self.power.stealth_dark
            && self.power.acc_on
            && !self.power.quiescing
            && self.power.power_phase() != crate::power::PowerPhase::PoweringDown
    }

    /// Recommended reactor `epoll`/`poll` sleep timeout (ms): `<= 10 ms` (100 Hz) while ramping,
    /// `<= 20 ms` while a cooperative `EvtYieldDrmMaster` / post-ACC TAU wake / deadline is armed
    /// (clamped to the shorter of ramp cadence and earliest deadline), `100 ms` when idle.
    pub fn next_poll_timeout_ms(&self, now_ms: u64) -> i32 {
        let base: i32 = if self.backlight.has_active_ramp() {
            10
        } else {
            100
        };
        let audio_allowed = self.is_tau_audio_allowed();
        let mut earliest: Option<u64> = None;
        for cand in [
            self.drm_yield_deadline_ms,
            self.boot_prompt_yield_deadline_ms,
            self.boot_menu_yield_deadline_ms,
            self.bt_pairing_pending_deadline_ms,
            self.early_boot_back.hold_deadline_ms(),
            self.audio.tau_gate.next_deadline_ms(audio_allowed),
            self.fm_request.map(|p| p.next_deadline_ms(now_ms)),
            self.cmu_return_deadline_ms,
            self.vehicle_dynamics_flush_deadline_ms(),
        ]
        .into_iter()
        .flatten()
        {
            earliest = Some(earliest.map_or(cand, |cur| cur.min(cand)));
        }
        if let Some(dl) = earliest {
            return (dl.saturating_sub(now_ms).clamp(1, 20) as i32).min(base);
        }
        base
    }

    pub fn guest_connected_count(&self) -> usize {
        self.guest_connected_count
    }

    pub fn set_input_client_count(&mut self, count: usize) {
        self.input_client_count = count;
    }

    pub fn input_client_count(&self) -> usize {
        self.input_client_count
    }

    pub fn first_commander_rx(&self) -> Option<FirstCommanderRx> {
        self.first_commander_rx
    }

    pub fn on_guest_count_changed(&mut self, count: usize, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest_connected_count = count;
        if count == 0 {
            if self.guest_ready {
                self.guest_ready = false;
                out.healthy_file_state = Some(false);
            }
            self.primary_guest_id = None;
            self.primary_guest_pid = None;
            self.backlight_scale_owner_id = None;
            self.guest_drm_yielded = false;
            self.drm_yield_deadline_ms = None;
            self.boot_prompt_yield_deadline_ms = None;
            self.guest_last_heartbeat_ms = None;
            self.cmu_return_deadline_ms = None;
            if self.fm_selected() {
                self.release_fm();
            }
            if self.backlight.reset_transient_scale() {
                let eff_pwm = self.effective_lvds_pwm();
                out.desired_pwm = Some(eff_pwm);
                self.flight.record(
                    now_ms,
                    "display",
                    &format!("scale=100% ramp=0ms pwm={eff_pwm} (guest disconnect)"),
                );
            }
            self.clear_hud_for_safety("guest_disconnect", now_ms, &mut out);
            if self.boot_menu_yield_deadline_ms.take().is_some()
                && !self.dual_rev.is_effective_reverse()
            {
                self.activate_boot_menu_handover(now_ms, &mut out);
            }
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    /// Track peer disconnect with crash-loop classification and Fork A `/run/mzd/healthy` cleanup.
    pub fn on_peer_disconnected(
        &mut self,
        client_id: u64,
        sent_guest_lifecycle: bool,
        sent_utility_cmd: bool,
        remaining_clients: usize,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest_connected_count = remaining_clients;

        let is_primary = self.primary_guest_id == Some(client_id);
        let crashed_unready_guest = if is_primary {
            let was_ready = self.guest_ready;
            self.primary_guest_id = None;
            self.primary_guest_pid = None;
            self.guest_ready = false;
            self.guest_drm_yielded = false;
            self.drm_yield_deadline_ms = None;
            self.boot_prompt_yield_deadline_ms = None;
            self.guest_last_heartbeat_ms = None;
            if was_ready {
                out.healthy_file_state = Some(false);
                self.flight.record(
                    now_ms,
                    "guest",
                    "primary guest disconnected (cleared healthy)",
                );
                false
            } else {
                true
            }
        } else if self.primary_guest_id.is_none()
            && remaining_clients == 0
            && (sent_guest_lifecycle || !sent_utility_cmd)
        {
            self.guest_last_heartbeat_ms = None;
            true
        } else {
            false
        };

        if crashed_unready_guest {
            self.consec_crashes_without_ready = self.consec_crashes_without_ready.saturating_add(1);
            self.flight.record(
                now_ms,
                "fault",
                &format!(
                    "guest exited before CmdGuestReady (consecutive={})",
                    self.consec_crashes_without_ready
                ),
            );
        }

        if is_primary || remaining_clients == 0 {
            self.cmu_return_deadline_ms = None;
            if self.fm_selected() {
                self.release_fm();
            }
        }
        if is_primary || remaining_clients == 0 || self.backlight_scale_owner_id == Some(client_id)
        {
            self.backlight_scale_owner_id = None;
            if self.backlight.reset_transient_scale() {
                let eff_pwm = self.effective_lvds_pwm();
                out.desired_pwm = Some(eff_pwm);
                self.flight.record(
                    now_ms,
                    "display",
                    &format!("scale=100% ramp=0ms pwm={eff_pwm} (guest disconnect)"),
                );
            }
        }
        if is_primary || remaining_clients == 0 || self.hud_nav_owner_client_id == Some(client_id) {
            self.clear_hud_for_safety("guest_disconnect", now_ms, &mut out);
        }

        if self.boot_menu_yield_deadline_ms.is_some()
            && self.primary_guest_id.is_none()
            && remaining_clients == 0
            && !self.dual_rev.is_effective_reverse()
        {
            self.boot_menu_yield_deadline_ms = None;
            self.activate_boot_menu_handover(now_ms, &mut out);
        }

        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    pub fn on_wdi_kick(&mut self, seq: u32, uptime_ms: u64) -> HalEvent {
        self.wdi_seq = seq;
        HalEvent::WatchdogHeartbeat { seq, uptime_ms }
    }

    fn has_hud_hello(&self) -> bool {
        (self.cfg.has_hud && self.hud_equipped != Some(false))
            || self.oem.policy.hud_support != mzd_protocol::CapabilitySupport::Unsupported
    }

    pub fn build_hello(&self) -> HalHello {
        HalHello {
            board_id: self.cfg.board_id.clone(),
            display: [800, 480],
            has_backup_camera: self.cfg.has_backup_camera,
            has_carplay: true,
            has_tuner: self.cfg.allow_sim_inject || self.tuner.bus_tx_enabled,
            has_hud: self.has_hud_hello(),
            hud_support: self.oem.policy.hud_support,
            hud_live_tx_enabled: self.oem.policy.hud_live_tx,
            bose_amp: self.audio.is_bose(),
            max_volume: self.audio.max_volume(),
            region: self.cfg.region,
            boot1_bytes: self.cfg.boot1_bytes,
            verified_eq_mask: self.audio.verified_eq_mask(),
            verified_bcm_mask: self.oem.verified_bcm_mask(),
            audio_eq: self.audio.eq_descriptors(),
            vehicle_settings: self.oem.setting_descriptors(),
            guest_storage: GuestStorageInfo {
                path: self.cfg.guest_storage_path.clone(),
                backing: self.cfg.guest_storage_backing,
                quota_bytes: self.cfg.guest_storage_quota_bytes,
            },
        }
    }

    pub fn initial_events(&self, now_ms: u64) -> Vec<HalEvent> {
        let mut events = vec![
            self.power.to_hal_event(now_ms),
            self.backlight.to_hal_event(self.is_drm_failover_active()),
            self.audio.to_hal_event(now_ms),
            HalEvent::Reverse {
                engaged: self.dual_rev.is_effective_reverse(),
                source: self.dual_rev.primary_source(),
            },
            HalEvent::Camera {
                signal: self.cam_signal,
                standard: self.cam_standard,
                power_good: self.cam_power_good,
            },
            self.vehicle_event(),
            self.tuner.to_hal_event(),
            self.bluetooth_event(),
            self.lifecycle_event(now_ms),
        ];
        events.extend(self.time_sources.replay_events());
        if let Some(ref bundle) = self.usb_bundle {
            events.push(HalEvent::UsbBundleReady(bundle.clone()));
        }
        if !self.powertrain.is_empty() {
            events.push(HalEvent::Powertrain(self.powertrain));
        }
        if let Some(ref fix) = self.last_gnss_fix {
            events.push(HalEvent::GnssFix(fix.clone()));
        }
        events.extend(self.oem.initial_setting_events());
        events
    }

    pub fn snapshot(&self, now_ms: u64) -> StateSnapshot {
        let rev_gpio = self.dual_rev.is_gpio_reverse();
        let rev_vip = self.dual_rev.is_vip_reverse();
        let rev_eff = self.dual_rev.is_effective_reverse();
        let mut flags = 0u32;
        if rev_gpio {
            flags |= MzdFlags::REVERSE_GPIO;
        }
        if rev_vip {
            flags |= MzdFlags::REVERSE_VIP;
        }
        if rev_eff {
            flags |= MzdFlags::REVERSE_ACTIVE;
        }
        if self.power.acc_on {
            flags |= MzdFlags::ACC_ON;
        }
        if self.power.stealth_dark {
            flags |= MzdFlags::STEALTH_DARK;
        }
        if self.backlight.effective_night_mode() {
            flags |= MzdFlags::NIGHT_MODE;
        }
        if self.backlight.is_screen_off() {
            flags |= MzdFlags::SCREEN_OFF;
        }
        if self.audio.is_muted_for_state() {
            flags |= MzdFlags::MUTED;
        }
        if self.audio.is_bose() {
            flags |= MzdFlags::BOSE_AMP;
        }
        if self.is_drm_failover_active() {
            flags |= MzdFlags::DRM_FAILOVER;
        }
        if self.power.prewake_active {
            flags |= MzdFlags::PREWAKE_ACTIVE;
        }
        if self.power.quiescing {
            flags |= MzdFlags::QUIESCING;
        }
        if self.hal_ready {
            flags |= MzdFlags::HAL_READY;
        }
        if self.parking_brake {
            flags |= MzdFlags::PARKING_BRAKE;
        }
        if self.audio.is_ducked() {
            flags |= MzdFlags::DUCKED;
        }
        if self.cam_signal == CameraSignalState::Locked {
            flags |= MzdFlags::CAMERA_LOCKED;
        }
        if self.guest_ready {
            flags |= MzdFlags::GUEST_READY;
        }
        if self.is_bt_pairing_active_or_pending() {
            flags |= MzdFlags::BT_PAIRING_ACTIVE;
        }
        if matches!(
            self.drm_failover_mode,
            DrmFailoverMode::CrashLoopBanner { .. }
        ) {
            flags |= MzdFlags::CRASH_RECOVERY;
        }
        if self.power.is_power_hold_active() {
            flags |= MzdFlags::POWER_HOLD_ACTIVE;
        }
        if self.power.is_battery_fresh(now_ms) {
            flags |= MzdFlags::BATTERY_FRESH;
        }
        if self.cfg.live_usb {
            flags |= MzdFlags::LIVE_USB;
        }

        let latched = self.audio.latched_stream(now_ms);
        StateSnapshot {
            magic: mzd_protocol::MZD_STATE_MAGIC,
            version: mzd_protocol::MZD_STATE_VERSION,
            size_bytes: mzd_protocol::MZD_STATE_SIZE,
            seq: 0,
            flags,
            mono_ms: now_ms,
            battery_mv: self.power.battery_mv.unwrap_or(0),
            speed_kph_x10: self.speed_kph_x10,
            steering_deg_x10: self.steering_deg_x10,
            backlight_pct: self.backlight.backlight_pct(),
            scrim_alpha: self.backlight.scrim_alpha(),
            volume: self.audio.stream_volume(latched),
            max_volume: self.audio.max_volume(),
            active_stream: self.audio.active_stream() as u8,
            gear: self.gear as u8,
            ignition: self.power.ignition as u8,
            camera_sig_state: self.cam_signal as u8,
            boot_phase: self.boot_phase,
            power_phase: self.power.power_phase() as u8,
            _reserved: [0; 24],
        }
    }

    fn vehicle_event(&self) -> HalEvent {
        HalEvent::Vehicle {
            speed_kph_x10: self.speed_kph_x10,
            gear: self.gear,
            parking_brake: self.parking_brake,
            steering_deg_x10: self.steering_deg_x10,
            night_mode: self.backlight.effective_night_mode(),
            dimmer_level: self.backlight.dimmer_level(),
        }
    }

    pub fn bt_ready(&self) -> bool {
        self.bt_bluez_ready && self.bt_fault.is_none()
    }

    fn bluetooth_event(&self) -> HalEvent {
        HalEvent::Bluetooth {
            adapter_name: self.bt_adapter_name.clone(),
            discoverable: self.bt_discoverable,
            remaining_s: self.bt_remaining_s,
            pairable: self.bt_pairable,
            bt_ready: self.bt_ready(),
            devices: self.bt_devices.clone(),
            fault: self.bt_fault.clone(),
        }
    }

    fn is_vip_alive(&self, now_ms: u64) -> bool {
        self.cfg.allow_sim_inject
            || self
                .bus_last_rx_ms
                .is_some_and(|t| now_ms.saturating_sub(t) <= VIP_ALIVE_MAX_AGE_MS)
    }

    fn interlock_inputs(&self, now_ms: u64) -> InterlockInputs {
        let vip_alive = self.is_vip_alive(now_ms);
        let battery_safe = self.power.is_battery_fresh_and_safe(now_ms)
            || (self.cfg.allow_sim_inject
                && self
                    .power
                    .battery_mv
                    .is_some_and(|mv| mv >= crate::power::MIN_SAFE_BATTERY_MV));
        InterlockInputs {
            reverse_active: self.dual_rev.is_effective_reverse(),
            acc_on: self.power.acc_on,
            safe_shutdown_seen: self.power.safe_shutdown_seen,
            vip_alive,
            speed_kph_x10: self.speed_kph_x10,
            battery_safe,
            stock_backup_ok: self.cfg.stock_backup_verified,
        }
    }

    fn can_reboot_stock_available(&self) -> bool {
        self.cfg.can_reboot_stock || self.cfg.stock_backup_verified || self.cfg.live_usb
    }

    fn reboot_stock_interlock(&self, now_ms: u64) -> InterlockBlock {
        let mut inp = self.interlock_inputs(now_ms);
        inp.stock_backup_ok = self.can_reboot_stock_available();
        evaluate_lifecycle_interlock(inp, false)
    }

    fn lifecycle_event(&self, now_ms: u64) -> HalEvent {
        let inp = self.interlock_inputs(now_ms);
        let reboot_block = self.reboot_stock_interlock(now_ms);
        let flash_block = evaluate_lifecycle_interlock(inp, true);
        let block = if reboot_block != InterlockBlock::None {
            reboot_block
        } else {
            flash_block
        };
        HalEvent::Lifecycle {
            storage: self.cfg.guest_storage_backing,
            can_reboot_stock: self.can_reboot_stock_available()
                && reboot_block == InterlockBlock::None,
            can_uninstall: self.can_two_stage_flash() && flash_block == InterlockBlock::None,
            usb_update_ready: self.usb_bundle.is_some(),
            first_boot_notice: false,
            interlock_block: block,
        }
    }

    fn apply_power_actions(
        &mut self,
        actions: Vec<PowerAction>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        for a in actions {
            match a {
                PowerAction::SetPowerHold(h) => out.bus_tx.push(HwBusCommand::PowerHold(h)),
                PowerAction::EmitShutdown {
                    reason,
                    deadline_ms,
                } => {
                    out.sync_guest_storage = true;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    self.audio.tau_gate.on_acc_off();
                    self.clear_hud_for_safety("shutdown", now_ms, out);
                    self.hud_tx.on_power_sleep();
                    if !self.dual_rev.is_effective_reverse() {
                        self.audio.set_stealth_muted(true);
                        out.audio_hw = Some(self.audio.hw_target());
                        if self.audio.is_bose() {
                            out.bus_tx.push(HwBusCommand::TauMute {
                                muted: true,
                                mute_type: crate::audio::MUTE_TYPE_EVENT,
                            });
                        }
                    }
                    out.hal_events.push(HalEvent::ShutdownRequested {
                        reason,
                        deadline_ms,
                    });
                    self.vwm_allow.on_shutdown_requested();
                    self.recompute_all_warning_gates(now_ms, out);
                }
                PowerAction::SignalPowerdownReady => {
                    out.sync_guest_storage = true;
                    out.bus_tx.push(HwBusCommand::PowerdownReady);
                }
                PowerAction::SyncStealth {
                    stealth_dark,
                    stealth_muted,
                } => {
                    self.backlight.set_stealth_dark(stealth_dark);
                    self.audio.set_stealth_muted(stealth_muted);
                    if stealth_dark {
                        self.clear_hud_for_safety("stealth", now_ms, out);
                        self.hud_tx.on_power_sleep();
                    }
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    if !stealth_dark && self.is_display_modeset_ready() {
                        out.lvds_wake_requested = true;
                    }
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
            }
        }
    }

    fn set_failover_mode(
        &mut self,
        mode: DrmFailoverMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.drm_failover_mode == mode {
            return;
        }
        let was_active = self.is_drm_failover_active();
        self.drm_failover_mode = mode;
        let now_active = self.is_drm_failover_active();
        if was_active != now_active {
            out.drm_failover_changed = Some(now_active);
        }
        if now_active {
            self.backlight_scale_owner_id = None;
            let _ = self.backlight.reset_transient_scale();
        }
        out.drm_failover_mode = Some(mode);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events.push(self.backlight.to_hal_event(now_active));
        self.flight.record(
            now_ms,
            "drm",
            &format!("failover_mode={mode:?} active={now_active}"),
        );
    }

    fn evict_primary_guest(&mut self, reason: &str, now_ms: u64, out: &mut EngineStepOutput) {
        let own_pid = unsafe { libc::getpid() };
        if let Some(pid) = self.primary_guest_pid {
            if pid > 1 && pid != own_pid {
                out.evict_guest_pid = Some(pid);
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("evicting guest pid={pid} reason={reason}"),
                );
            } else {
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("skip unsafe kill pid={pid} reason={reason}"),
                );
            }
        } else {
            self.flight.record(
                now_ms,
                "watchdog",
                &format!("evicting guest (no SO_PEERCRED pid) reason={reason}"),
            );
        }
        if self.guest_ready {
            self.guest_ready = false;
            out.healthy_file_state = Some(false);
        }
        self.primary_guest_id = None;
        self.primary_guest_pid = None;
        self.guest_drm_yielded = false;
        self.drm_yield_deadline_ms = None;
        self.boot_prompt_yield_deadline_ms = None;
    }

    fn activate_boot_menu_handover(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.boot_prompt_yield_deadline_ms = None;
        if self.drm_failover_mode != DrmFailoverMode::Off {
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        self.boot_menu_drm_active = true;
        self.backlight_scale_owner_id = None;
        let _ = self.backlight.reset_transient_scale();
        out.drm_failover_changed = Some(true);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events.push(self.backlight.to_hal_event(true));
        out.request_boot_menu = true;
        self.flight
            .record(now_ms, "boot", "drm free -> invoking mzd-boot menu");
    }

    fn request_or_arm_boot_menu(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.boot_prompt_yield_deadline_ms = None;
        if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
            self.guest_drm_yielded = true;
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        if (self.guest_connected_count == 0 && self.primary_guest_id.is_none())
            || self.guest_drm_yielded
        {
            self.boot_menu_yield_deadline_ms = None;
            self.activate_boot_menu_handover(now_ms, out);
            return;
        }
        self.boot_menu_yield_deadline_ms = Some(now_ms.saturating_add(DRM_YIELD_TIMEOUT_MS));
        out.hal_events.push(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Recovery,
            deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
        });
        self.flight.record(
            now_ms,
            "drm",
            "emitted EvtYieldDrmMaster(Recovery, 150ms) for early-boot menu",
        );
    }

    /// Release Layer-1 DRM handover state after `/bin/mzd-boot menu` exits back to the installed OS.
    pub fn finish_boot_menu_handover(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.boot_menu_yield_deadline_ms = None;
        if self.boot_menu_drm_active {
            self.boot_menu_drm_active = false;
            self.guest_drm_yielded = false;
            let now_active = self.is_drm_failover_active();
            out.drm_failover_changed = Some(now_active);
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events.push(self.backlight.to_hal_event(now_active));
            self.flight.record(
                now_ms,
                "boot",
                "mzd-boot menu exited -> restored drm handover",
            );
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    fn is_bt_pairing_active_or_pending(&self) -> bool {
        self.bt_discoverable || self.bt_pairable || self.bt_pairing_pending_deadline_ms.is_some()
    }

    fn sync_radio_coex(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.sync_radio_coex_with_force(now_ms, false, out);
    }

    fn sync_radio_coex_with_force(&mut self, now_ms: u64, force: bool, out: &mut EngineStepOutput) {
        let pairing = self.is_bt_pairing_active_or_pending();
        let want_wifi_prio = if pairing {
            false
        } else {
            self.requested_wifi_priority
        };
        if force || want_wifi_prio != self.effective_wifi_priority {
            self.effective_wifi_priority = want_wifi_prio;
            out.radio_coex_wifi_priority = Some(want_wifi_prio);
            self.flight.record(
                now_ms,
                "coex",
                &format!(
                    "wifi_priority={} (bt_coex_state={}, pairing_override={})",
                    u8::from(want_wifi_prio),
                    u8::from(!want_wifi_prio),
                    u8::from(pairing)
                ),
            );
        }
    }

    fn sync_reverse_change(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev_now = self.dual_rev.is_effective_reverse();
        if rev_now != self.last_effective_reverse {
            self.last_effective_reverse = rev_now;
            self.flight.record(
                now_ms,
                "reverse",
                &format!(
                    "engaged={rev_now} source={:?}",
                    self.dual_rev.primary_source()
                ),
            );
            let was_quiescing = self.power.quiescing;
            if self.backlight.set_reverse(rev_now, now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if rev_now
                    && (self.power.stealth_dark || was_quiescing)
                    && self.is_display_modeset_ready()
                {
                    out.lvds_wake_requested = true;
                }
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
            let p_acts = self.power.on_reverse_changed(rev_now, now_ms);
            if rev_now && was_quiescing {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if self.is_display_modeset_ready() {
                    out.lvds_wake_requested = true;
                }
            }
            if !p_acts.is_empty() {
                self.apply_power_actions(p_acts, now_ms, out);
                out.hal_events.push(self.power.to_hal_event(now_ms));
            }
            if rev_now {
                self.clear_hud_for_safety("reverse", now_ms, out);
            }
            out.hal_events.push(HalEvent::Reverse {
                engaged: rev_now,
                source: self.dual_rev.primary_source(),
            });
            out.hal_events.push(self.lifecycle_event(now_ms));
            if !rev_now {
                self.guest_drm_yielded = false;
            }
            self.sync_camera_power(now_ms, out);
            self.evaluate_drm_failover(now_ms, out);
        }
    }

    /// Update the active verified removable USB OS bundle (inserted or unplugged).
    pub fn on_usb_bundle_changed(
        &mut self,
        bundle: Option<UsbBundleInfo>,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.apply_usb_bundle_changed(bundle, now_ms, &mut out);
        out
    }

    fn apply_usb_bundle_changed(
        &mut self,
        bundle: Option<UsbBundleInfo>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.cfg.live_usb {
            // Never emit EvtUsbBundleReady or launch hosted mzd-boot usb-prompt in Live-USB Try
            // mode — the car is already running from the inserted USB OS stick.
            return;
        }
        let next = bundle.filter(|b| b.present);
        if next == self.usb_bundle {
            return;
        }
        self.usb_bundle = next;
        match self.usb_bundle.clone() {
            Some(info) => {
                let fp = Self::bundle_fingerprint(&info);
                if self.dismissed_bundle_key.as_deref() != Some(fp.as_str()) {
                    self.dismissed_bundle_key = None;
                }
                self.flight.record(
                    now_ms,
                    "usb",
                    &format!(
                        "bundle ready name='{}' dir='{}' can_install={}",
                        info.name, info.bundle_dir, info.can_install
                    ),
                );
                out.hal_events.push(HalEvent::UsbBundleReady(info));
            }
            None => {
                self.dismissed_bundle_key = None;
                self.boot_prompt_yield_deadline_ms = None;
                self.flight.record(now_ms, "usb", "bundle removed");
                out.hal_events
                    .push(HalEvent::UsbBundleReady(UsbBundleInfo::absent()));
                if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                    self.guest_drm_yielded = false;
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
                }
            }
        }
        out.hal_events.push(self.lifecycle_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
    }

    /// Record completion of the hosted `/bin/mzd-boot usb-prompt` process.
    pub fn on_boot_prompt_finished(
        &mut self,
        outcome: BootPromptOutcome,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.boot_prompt_yield_deadline_ms = None;
        self.dismissed_bundle_key = self.current_bundle_key();
        self.flight.record(
            now_ms,
            "usb",
            &format!("boot_prompt finished outcome={outcome:?}"),
        );
        if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
            self.guest_drm_yielded = false;
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
        }
        match outcome {
            BootPromptOutcome::TryLive => {
                if let Some(bundle) = self.usb_bundle.clone() {
                    let block = evaluate_usb_try_interlock(self.interlock_inputs(now_ms));
                    if block == InterlockBlock::None {
                        self.flight.record(now_ms, "usb", "boot_prompt -> TryLive");
                        out.request_usb_update = Some(UsbUpdateRequest {
                            mode: UsbUpdateMode::Try,
                            bundle,
                        });
                    } else {
                        self.flight.record(
                            now_ms,
                            "usb",
                            &format!("boot_prompt TryLive blocked by interlock={block:?}"),
                        );
                    }
                }
            }
            BootPromptOutcome::InstallFastBoot => {
                if let Some(bundle) = self.usb_bundle.clone() {
                    let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
                    if block == InterlockBlock::None {
                        self.flight
                            .record(now_ms, "usb", "boot_prompt -> InstallFastBoot");
                        out.request_usb_update = Some(UsbUpdateRequest {
                            mode: UsbUpdateMode::Install,
                            bundle,
                        });
                    } else {
                        self.flight.record(
                            now_ms,
                            "usb",
                            &format!("boot_prompt Install blocked by interlock={block:?}"),
                        );
                    }
                }
            }
            BootPromptOutcome::Dismissed
            | BootPromptOutcome::Preempted
            | BootPromptOutcome::Error => {}
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    fn evaluate_drm_failover(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        if !rev {
            self.drm_yield_deadline_ms = None;
            if self.drm_failover_mode == DrmFailoverMode::ReverseCamera {
                self.guest_drm_yielded = false;
                self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
            }
            if self.boot_menu_drm_active || self.boot_menu_yield_deadline_ms.is_some() {
                self.boot_prompt_yield_deadline_ms = None;
                return;
            }
            if self.consec_crashes_without_ready >= CRASH_LOOP_BANNER_THRESHOLD
                && self.guest_connected_count == 0
                && !self.guest_ready
            {
                self.boot_prompt_yield_deadline_ms = None;
                self.set_failover_mode(
                    DrmFailoverMode::CrashLoopBanner {
                        crashes: self.consec_crashes_without_ready,
                    },
                    now_ms,
                    out,
                );
                return;
            }

            if !self.is_boot_prompt_eligible() {
                let was_prompting = self.drm_failover_mode == DrmFailoverMode::BootPrompt
                    || self.boot_prompt_yield_deadline_ms.is_some();
                self.boot_prompt_yield_deadline_ms = None;
                if was_prompting && self.usb_bundle.is_some() && !self.boot_ui_opt_out {
                    // Preempted by motion or ACC-OFF: dismiss for this insertion so stopping at
                    // a red light does not re-pop the prompt until re-inserted.
                    self.dismissed_bundle_key = self.current_bundle_key();
                }
                if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                    self.guest_drm_yielded = false;
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
                }
                return;
            }

            if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                return;
            }

            // No Guest connected: host `mzd-boot usb-prompt` directly.
            if self.guest_connected_count == 0 {
                self.boot_prompt_yield_deadline_ms = None;
                self.set_failover_mode(DrmFailoverMode::BootPrompt, now_ms, out);
                return;
            }

            // Safe-by-default (`GUEST_CAP_BOOT_UI == 0`) with a ready Guest: request a
            // NON-LETHAL cooperative DRM yield (`500 ms`); NEVER SIGKILL an uncooperative Guest.
            if self.guest_ready {
                if self.guest_drm_yielded {
                    self.boot_prompt_yield_deadline_ms = None;
                    self.set_failover_mode(DrmFailoverMode::BootPrompt, now_ms, out);
                    return;
                }
                match self.boot_prompt_yield_deadline_ms {
                    None => {
                        self.boot_prompt_yield_deadline_ms =
                            Some(now_ms.saturating_add(BOOT_PROMPT_YIELD_TIMEOUT_MS));
                        out.hal_events.push(HalEvent::YieldDrmMaster {
                            reason: DrmYieldReason::BootPrompt,
                            deadline_ms: BOOT_PROMPT_YIELD_TIMEOUT_MS as u16,
                        });
                        self.flight.record(
                            now_ms,
                            "drm",
                            "emitted EvtYieldDrmMaster(BootPrompt, 500ms, non-lethal)",
                        );
                    }
                    Some(deadline) if now_ms >= deadline => {
                        self.boot_prompt_yield_deadline_ms = None;
                        self.dismissed_bundle_key = self.current_bundle_key();
                        self.flight.record(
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

        // Reverse has absolute FMVSS 111 priority: preempt any pending/active BootPrompt or
        // pending early-boot menu yield immediately.
        let preempted_boot_prompt = self.drm_failover_mode == DrmFailoverMode::BootPrompt
            || self.boot_prompt_yield_deadline_ms.is_some();
        self.boot_prompt_yield_deadline_ms = None;
        self.boot_menu_yield_deadline_ms = None;
        if preempted_boot_prompt && self.usb_bundle.is_some() {
            self.dismissed_bundle_key = self.current_bundle_key();
        }

        // Explicit opt-out (`CAP_REVERSE_RENDER = 1`): true zero DRM interference even across
        // Guest crash/disconnect or Reverse toggles while disconnected. Only an explicit
        // `CmdGuestReady { caps }` with bit 0 clear re-enables automatic `mzdd` Reverse failover.
        if self.reverse_render_opt_out {
            self.drm_yield_deadline_ms = None;
            if self.drm_failover_mode != DrmFailoverMode::Off {
                self.guest_drm_yielded = false;
                self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
            }
            return;
        }

        // No Guest connected during Reverse: Layer 1 owns DRM Reverse camera immediately.
        if self.guest_connected_count == 0 {
            self.drm_yield_deadline_ms = None;
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
            return;
        }

        if self.guest_ready {
            // Safe-by-default (`CAP_REVERSE_RENDER = 0`): request cooperative DRM yield (150 ms)
            // and render `/run/mzd/camera.shm` directly in Layer 1 without killing the Guest.
            if self.drm_failover_mode == DrmFailoverMode::ReverseCamera {
                return;
            }
            // If Guest already yielded DRM master (e.g. for BootPrompt), upgrade immediately!
            if self.drm_failover_mode == DrmFailoverMode::BootPrompt || self.guest_drm_yielded {
                self.drm_yield_deadline_ms = None;
                self.guest_drm_yielded = true;
                self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                return;
            }
            match self.drm_yield_deadline_ms {
                None => {
                    self.drm_yield_deadline_ms = Some(now_ms.saturating_add(DRM_YIELD_TIMEOUT_MS));
                    out.hal_events.push(HalEvent::YieldDrmMaster {
                        reason: DrmYieldReason::Reverse,
                        deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
                    });
                    self.flight
                        .record(now_ms, "drm", "emitted EvtYieldDrmMaster(Reverse, 150ms)");
                }
                Some(deadline) if now_ms >= deadline => {
                    self.evict_primary_guest("drm_yield_timeout_150ms", now_ms, out);
                    self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                }
                Some(_) => {}
            }
            return;
        }

        // Guest is connected but has NOT yet sent `CmdGuestReady`:
        // upgrade CrashLoopBanner / BootPrompt -> ReverseCamera if failover is already active.
        if self.drm_failover_mode != DrmFailoverMode::Off {
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
        }
    }

    pub fn process_input(
        &mut self,
        mut ev: MzdInputEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        // One-shot VIP Commander RX diagnostic latch (0 heap allocs on all subsequent frames).
        if self.first_commander_rx.is_none() {
            if let Some(kind) = classify_commander_input(&ev) {
                let rec = FirstCommanderRx {
                    mono_ms: now_ms,
                    kind,
                    input_client_connected: self.input_client_count > 0,
                    stealth_dark: self.power.stealth_dark,
                    screen_off: self.backlight.is_screen_off(),
                };
                self.first_commander_rx = Some(rec);
                out.first_commander_rx = Some(rec);
                self.flight.record(now_ms, "input", &rec.format_summary());
            }
        }

        let rev = self.dual_rev.is_effective_reverse();
        if rev {
            ev.flags |= INPUT_FLAG_REVERSE_ACTIVE;
        }
        if self.power.stealth_dark && !rev {
            ev.flags |= INPUT_FLAG_STEALTH_DARK;
        }

        match InputKind::try_from(ev.kind) {
            Ok(InputKind::Button) => {
                if let Ok(key) = CarKey::try_from(ev.code) {
                    let pressed = ev.phase == InputPhase::Down as u8;
                    if self
                        .early_boot_back
                        .on_key(key, pressed, now_ms, rev, self.speed_kph_x10)
                    {
                        self.flight.record(
                            now_ms,
                            "boot",
                            "early-boot BACK held (1.2s) -> mzd-boot menu",
                        );
                        self.request_or_arm_boot_menu(now_ms, out);
                        return;
                    }
                    if ev.is_l1_volume_control() {
                        if self.power.stealth_dark && !rev {
                            // Suppress SWC mute/volume adjustments and hw-prefs writes during
                            // stealth-dark Door-Open Pre-Wake (audio is stealth-muted).
                            return;
                        }
                        if pressed {
                            if key == CarKey::SwcMute {
                                self.audio.touch_sticky_latch(now_ms);
                                let next_mute = !self.audio.is_music_muted();
                                out.bus_tx.extend(self.audio.set_mute(next_mute));
                                out.audio_hw = Some(self.audio.hw_target());
                                out.persist_hw_prefs = true;
                                out.hal_events.push(self.audio.to_hal_event(now_ms));
                                // Mute is music-only: always display Media while preserving latched_stream!
                                out.hal_events.push(HalEvent::VolumeUi(
                                    self.audio.volume_ui_event(
                                        AudioStream::Media,
                                        now_ms,
                                        true,
                                        VolumeEventOrigin::UserMute,
                                    ),
                                ));
                            } else if key == CarKey::SwcVolUp {
                                let target = self.audio.latched_stream(now_ms);
                                out.bus_tx.extend(self.audio.adjust_volume(1, now_ms));
                                self.sync_prompt_volumes_to_bus(now_ms, out);
                                out.audio_hw = Some(self.audio.hw_target());
                                out.persist_hw_prefs = true;
                                out.hal_events.push(self.audio.to_hal_event(now_ms));
                                out.hal_events.push(HalEvent::VolumeUi(
                                    self.audio.volume_ui_event(
                                        target,
                                        now_ms,
                                        true,
                                        VolumeEventOrigin::UserSwc,
                                    ),
                                ));
                            } else if key == CarKey::SwcVolDown {
                                let target = self.audio.latched_stream(now_ms);
                                out.bus_tx.extend(self.audio.adjust_volume(-1, now_ms));
                                self.sync_prompt_volumes_to_bus(now_ms, out);
                                out.audio_hw = Some(self.audio.hw_target());
                                out.persist_hw_prefs = true;
                                out.hal_events.push(self.audio.to_hal_event(now_ms));
                                out.hal_events.push(HalEvent::VolumeUi(
                                    self.audio.volume_ui_event(
                                        target,
                                        now_ms,
                                        true,
                                        VolumeEventOrigin::UserSwc,
                                    ),
                                ));
                            }
                        }
                        // Layer 1 consumes hardware volume/mute controls completely below the API;
                        // NEVER emit them raw on `/run/mzd/input.sock`.
                        return;
                    }
                    if pressed && self.backlight.on_user_input("key", now_ms) {
                        ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                        out.desired_pwm = Some(self.effective_lvds_pwm());
                        out.hal_events
                            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    }
                    if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                        let token = match (key, pressed) {
                            (CarKey::CommanderUp, true) => Some(b'u'),
                            (CarKey::CommanderDown, true) => Some(b'd'),
                            (CarKey::CommanderLeft, true) => Some(b'l'),
                            (CarKey::CommanderRight, true) => Some(b'r'),
                            (CarKey::CommanderPush, true) => Some(b'p'),
                            (CarKey::CommanderPush, false) => Some(b'o'),
                            (CarKey::Back, true) => Some(b'b'),
                            _ => None,
                        };
                        if let Some(tok) = token {
                            out.boot_prompt_keys.push(tok);
                        }
                        // Consume non-volume buttons while hosted BootPrompt owns the display.
                        return;
                    }
                }
            }
            Ok(InputKind::Rotary) => {
                if ev.is_l1_volume_control() {
                    if self.power.stealth_dark && !rev {
                        // Suppress volume-knob detents and hw-prefs writes during stealth-dark
                        // Door-Open Pre-Wake (audio is stealth-muted).
                        return;
                    }
                    let target = self.audio.latched_stream(now_ms);
                    out.bus_tx
                        .extend(self.audio.adjust_volume(i32::from(ev.x), now_ms));
                    self.sync_prompt_volumes_to_bus(now_ms, out);
                    out.audio_hw = Some(self.audio.hw_target());
                    out.persist_hw_prefs = true;
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    out.hal_events
                        .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                            target,
                            now_ms,
                            true,
                            VolumeEventOrigin::UserKnob,
                        )));
                    // Layer 1 consumes volume knob detents completely below the API;
                    // NEVER emit them raw on `/run/mzd/input.sock`.
                    return;
                } else {
                    if self.backlight.on_user_input("commander", now_ms) {
                        ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                        out.desired_pwm = Some(self.effective_lvds_pwm());
                        out.hal_events
                            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    }
                    if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                        if ev.code == RotaryId::Commander as u8 && ev.x != 0 {
                            let tok = if ev.x > 0 { b'+' } else { b'-' };
                            let steps = usize::from(ev.x.unsigned_abs().min(16));
                            for _ in 0..steps {
                                out.boot_prompt_keys.push(tok);
                            }
                        }
                        return;
                    }
                }
            }
            Ok(InputKind::Touch) => {
                if ev.phase == InputPhase::Down as u8
                    && self.backlight.on_user_input("touch", now_ms)
                {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
                if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                    return;
                }
            }
            Err(_) => {}
        }

        out.input_events.push(ev);
    }

    /// Record a live VIP link heartbeat/ACK frame so `StaleVip` clears immediately even when VIP
    /// only replies with `ACK` frames between data bursts.
    pub fn on_bus_alive(&mut self, now_ms: u64) -> EngineStepOutput {
        let was_alive = self.is_vip_alive(now_ms);
        self.bus_last_rx_ms = Some(now_ms);
        let mut out = EngineStepOutput::default();
        if !was_alive {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    /// Process normalized hardware bus events emitted by a board HAL adapter.
    pub fn on_bus_events(&mut self, events: &[HwBusEvent], now_ms: u64) -> EngineStepOutput {
        let was_alive = self.is_vip_alive(now_ms);
        self.bus_last_rx_ms = Some(now_ms);
        let mut out = EngineStepOutput::default();
        let mut need_lifecycle = !was_alive;
        let batch_has_ign_change = events.iter().any(|e| {
            matches!(
                e,
                HwBusEvent::IgnitionChanged(_)
                    | HwBusEvent::IgnitionCtrlRaw(_)
                    | HwBusEvent::IgnitionTimer5SecRaw(_)
                    | HwBusEvent::AccChanged(_)
            )
        });
        if !batch_has_ign_change && self.vwm_allow.poll_timers(now_ms) {
            self.recompute_all_warning_gates(now_ms, &mut out);
        }
        for ev in events {
            match ev {
                HwBusEvent::BusHello => {
                    self.set_hal_ready(true);
                    self.flight.record(
                        now_ms,
                        "vip",
                        "MSG_SYS_HELLO vbs_tau_probe_tx 0x0144+0x01d5+0x0241+0x0244",
                    );
                }
                HwBusEvent::VbsReady => {
                    self.audio.tau_gate.on_vbs_ready(now_ms);
                    self.flight.record(now_ms, "vip", "MSG_VBS_READY");
                }
                HwBusEvent::HeartbeatRequest => {}
                HwBusEvent::Input(inp) => {
                    self.process_input(*inp, now_ms, &mut out);
                }
                HwBusEvent::VipSwitchRaw {
                    msg_id,
                    key,
                    pressed,
                } => {
                    self.flight.record(
                        now_ms,
                        "input",
                        &format!("vip_sw 0x{msg_id:04x} key={key:?} pressed={pressed}"),
                    );
                }
                HwBusEvent::ReverseRaw(raw) => {
                    if let Some(latched) = self.vip_debouncer.update(*raw, now_ms) {
                        self.dual_rev.set_vip(latched);
                        self.sync_reverse_change(now_ms, &mut out);
                    }
                }
                HwBusEvent::AccChanged(on) => {
                    self.apply_acc_changed(*on, "vip", false, now_ms, &mut out);
                    need_lifecycle = true;
                }
                HwBusEvent::IgnitionChanged(ign) => {
                    let prev_acc = self.power.acc_on;
                    let prev_ign = self.power.ignition;
                    let prev_phase = self.power.power_phase();
                    let was_stealth_dark = self.power.stealth_dark;
                    let was_quiescing = self.power.quiescing;
                    let acts = self.power.on_ignition(*ign, now_ms);
                    let had_actions = !acts.is_empty();
                    self.apply_power_actions(acts, now_ms, &mut out);
                    self.sync_audio_and_display_on_acc_transition(
                        prev_acc,
                        was_stealth_dark,
                        was_quiescing,
                        now_ms,
                        &mut out,
                    );
                    if self.power.ignition != prev_ign
                        || self.power.acc_on != prev_acc
                        || self.power.power_phase() != prev_phase
                        || had_actions
                    {
                        out.hal_events.push(self.power.to_hal_event(now_ms));
                    }
                    if self.power.acc_on != prev_acc {
                        self.sync_camera_power(now_ms, &mut out);
                        need_lifecycle = true;
                        self.evaluate_drm_failover(now_ms, &mut out);
                    }
                    self.vwm_allow.on_acc_changed(self.power.acc_on, now_ms);
                    self.vwm_allow.on_ignition_state(*ign);
                    self.recompute_all_warning_gates(now_ms, &mut out);
                }
                HwBusEvent::IgnitionCtrlRaw(raw) => {
                    self.vwm_allow.on_ignition_ctrl_raw(*raw, now_ms);
                    self.recompute_all_warning_gates(now_ms, &mut out);
                }
                HwBusEvent::IgnitionTimer5SecRaw(raw) => {
                    self.vwm_allow.on_ignition_timer_5sec(*raw, now_ms);
                    self.recompute_all_warning_gates(now_ms, &mut out);
                }
                HwBusEvent::WasherLevelEquipped(eq) => {
                    if self.vwm_allow.washer_lvl_equipped != Some(*eq) {
                        self.vwm_allow.washer_lvl_equipped = Some(*eq);
                        self.recompute_all_warning_gates(now_ms, &mut out);
                    }
                }
                HwBusEvent::SafeShutdown => {
                    self.flight.record(now_ms, "power", "safe_shutdown");
                    let rev = self.dual_rev.is_effective_reverse();
                    let acts = self.power.on_safe_shutdown_with_reverse(now_ms, rev);
                    self.apply_power_actions(acts, now_ms, &mut out);
                    out.hal_events.push(self.power.to_hal_event(now_ms));
                    self.evaluate_drm_failover(now_ms, &mut out);
                }
                HwBusEvent::Illumination {
                    night_mode,
                    dimmer_level,
                } => {
                    if self
                        .backlight
                        .on_can_illumination(*night_mode, *dimmer_level, now_ms)
                    {
                        let eff_night = self.backlight.effective_night_mode();
                        self.flight.record(
                            now_ms,
                            "display",
                            &format!(
                                "illumination night={eff_night} can_night={night_mode} dimmer={dimmer_level}"
                            ),
                        );
                        out.desired_pwm = Some(self.effective_lvds_pwm());
                        out.hal_events
                            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::WheelSpeed {
                    speed_kph_x10,
                    gear,
                } => {
                    let prev_moving = self.speed_kph_x10 > 0;
                    self.speed_kph_x10 = *speed_kph_x10;
                    if *gear != VehicleGear::Unknown {
                        self.gear = *gear;
                    }
                    if (self.speed_kph_x10 > 0) != prev_moving {
                        need_lifecycle = true;
                        self.evaluate_drm_failover(now_ms, &mut out);
                    }
                    out.hal_events.push(self.vehicle_event());
                }
                HwBusEvent::GearChanged(gear) => {
                    if *gear != VehicleGear::Unknown && self.gear != *gear {
                        self.gear = *gear;
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::ParkingBrake(engaged) => {
                    if self.parking_brake != *engaged {
                        self.parking_brake = *engaged;
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::DimmerLevel(level) => {
                    if self.backlight.on_can_dimmer_level(*level) {
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::SteeringAngle(deg_x10) => {
                    if self.steering_deg_x10 != *deg_x10 {
                        self.steering_deg_x10 = *deg_x10;
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::Powertrain(delta) => {
                    if self.powertrain.merge_from(delta) {
                        out.hal_events.push(HalEvent::Powertrain(self.powertrain));
                    }
                }
                HwBusEvent::BatteryMv(mv) => {
                    let rev = self.dual_rev.is_effective_reverse();
                    let (accepted, acts) = self.power.on_battery_sample(*mv, now_ms, rev);
                    if accepted.is_some() {
                        self.apply_power_actions(acts, now_ms, &mut out);
                        out.hal_events.push(self.power.to_hal_event(now_ms));
                        need_lifecycle = true;
                    }
                }
                HwBusEvent::DoorUnlockWake => {
                    let acts = self.power.on_door_unlock(now_ms);
                    self.apply_power_actions(acts, now_ms, &mut out);
                    out.hal_events.push(HalEvent::DoorUnlockWake);
                    out.hal_events.push(self.power.to_hal_event(now_ms));
                }
                HwBusEvent::AmpStatus2(st) => {
                    let first_amp = !self.audio.has_seen_amp_status();
                    let prev_hw = self.audio.hw_target();
                    let prev_mute = self.audio.is_music_muted();
                    if let Some(outcome) = self.audio.on_amp_status2(*st, now_ms) {
                        let new_hw = self.audio.hw_target();
                        let cur_mute = self.audio.is_music_muted();
                        if new_hw != prev_hw || cur_mute != prev_mute {
                            out.audio_hw = Some(new_hw);
                        }
                        if !outcome.in_boot_burst && !self.audio.tau_gate.in_post_acc_settle(now_ms)
                        {
                            self.sync_prompt_volumes_to_bus(now_ms, &mut out);
                        }
                        if !self.tuner.bus_tx_enabled && self.audio.tau_gate.on_amp_status2_ack(*st)
                        {
                            self.flight.record(
                                now_ms,
                                "audio",
                                &format!(
                                    "tau_route_confirmed via=amp_vol stream={:?} vol={}",
                                    outcome.resolved_stream, outcome.resolved_volume
                                ),
                            );
                        }
                        if first_amp
                            || outcome.vol_changed
                            || outcome.mute_changed
                            || outcome.stream_switched
                        {
                            let (nav_f, bthf_f, ring_f) = self.audio.amp_flags();
                            let raw_suffix = if st.raw_len > 0 {
                                format!(" raw={}", crate::bus::format_hex_bytes(st.raw_slice()))
                            } else {
                                String::new()
                            };
                            self.flight.record(
                                now_ms,
                                "audio",
                                &format!(
                                    "amp_vol stream={:?} vol={} sw_mute={:?} flags=n{}/b{}/r{} ui={}{raw_suffix}",
                                    outcome.resolved_stream,
                                    outcome.resolved_volume,
                                    st.sw_mute,
                                    u8::from(nav_f),
                                    u8::from(bthf_f),
                                    u8::from(ring_f),
                                    u8::from(outcome.ui_event.user_initiated),
                                ),
                            );
                        }
                        out.hal_events.push(self.audio.to_hal_event(now_ms));
                        out.hal_events.push(HalEvent::VolumeUi(outcome.ui_event));
                    }
                }
                HwBusEvent::AmpStatus1(snap) => {
                    self.handle_amp_status1(*snap, now_ms, &mut out);
                }
                HwBusEvent::TauStatus(snap) => {
                    if self.audio.tau_gate.on_tau_status(*snap, now_ms) {
                        let raw_suffix = if snap.raw_len > 0 {
                            format!(" raw={}", crate::bus::format_hex_bytes(snap.raw_slice()))
                        } else {
                            String::new()
                        };
                        let state_name = match snap.connect_standby {
                            Some(crate::bus::TAU_CONNECT_STANDBY) => "Standby",
                            Some(crate::bus::TAU_CONNECT_CONNECTED) => "Connected",
                            Some(crate::bus::TAU_CONNECT_DISCONNECTED) => "Disconnected",
                            Some(_) => "Unknown",
                            None => "None",
                        };
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!(
                                "tau_status connect={:?}({state_name}) type={:?} dest={:?} xm={:?} rses={:?} aux={:?} dab={:?}{raw_suffix}",
                                snap.connect_standby,
                                snap.tau_type,
                                snap.dest_code,
                                snap.xm_config,
                                snap.rses_connect,
                                snap.aux_connect,
                                snap.dab_config,
                            ),
                        );
                    }
                }
                HwBusEvent::FmChannel(step) => self.on_fm_channel(*step, now_ms, &mut out),
                HwBusEvent::RadioStereo(stereo) => {
                    if self.fm_selected()
                        && self.fm_confirmed()
                        && self.fm_request.is_none()
                        && self.tuner.stereo != *stereo
                    {
                        self.tuner.stereo = *stereo;
                        out.hal_events.push(self.tuner.to_hal_event());
                    }
                }
                HwBusEvent::SoundSource(src) => {
                    if self.audio.tau_gate.confirm_source(*src, now_ms) {
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!("short sound_select active_src=0x{src:02x} confirmed=true"),
                        );
                    }
                }
                HwBusEvent::SoundSelectStatus(snap) => {
                    let (changed, confirmed) =
                        self.audio.tau_gate.on_sound_select_status_at(*snap, now_ms);
                    if changed || confirmed {
                        let raw_suffix = if snap.raw_len > 0 {
                            format!(" raw={}", crate::bus::format_hex_bytes(snap.raw_slice()))
                        } else {
                            String::new()
                        };
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!(
                                "sound_select active_src=0x{:02x} int={} duck={} confirmed={confirmed}{raw_suffix}",
                                snap.active_src, snap.interrupt_idx, snap.ducking_state,
                            ),
                        );
                    }
                }
                HwBusEvent::AmpTrim { bose_amp } => {
                    self.handle_amp_status1(
                        AmpStatus1Snapshot {
                            bose_amp: Some(*bose_amp),
                            ..AmpStatus1Snapshot::default()
                        },
                        now_ms,
                        &mut out,
                    );
                }
                HwBusEvent::EntertainmentMute(muted) => {
                    let prev_hw = self.audio.hw_target();
                    let (changed, ui) = self.audio.on_entertainment_mute(*muted, now_ms);
                    let new_hw = self.audio.hw_target();
                    if new_hw != prev_hw || changed {
                        out.audio_hw = Some(new_hw);
                    }
                    if changed {
                        self.flight
                            .record(now_ms, "audio", &format!("ent_mute muted={muted}"));
                    }
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    out.hal_events.push(HalEvent::VolumeUi(ui));
                }
                HwBusEvent::LastMode {
                    ent_muted,
                    active_src,
                    prev_src,
                    broadcast_src,
                    current_src,
                } => {
                    let lm = CachedLastMode {
                        ent_muted: *ent_muted,
                        active_src: *active_src,
                        prev_src: *prev_src,
                        broadcast_src: *broadcast_src,
                        current_src: *current_src,
                    };
                    if self.audio.tau_gate.cached_last_mode() != Some(lm) {
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!(
                                "last_mode ent_muted={ent_muted} active=0x{active_src:02x} prev=0x{prev_src:02x} current=0x{current_src:02x}"
                            ),
                        );
                    }
                    self.audio.tau_gate.on_last_mode(lm);
                }
                HwBusEvent::PromptVolumes {
                    bthf_vol,
                    ringtone_vol,
                    navi_vol,
                } => {
                    let was_hydrated = self.audio.is_vol_mgr_hydrated();
                    let prev_prefs = self.export_hw_prefs();
                    let prev_hw = self.audio.hw_target();
                    let changed = self
                        .audio
                        .on_prompt_volumes(*bthf_vol, *ringtone_vol, *navi_vol);
                    let new_hw = self.audio.hw_target();
                    if new_hw != prev_hw {
                        out.audio_hw = Some(new_hw);
                    }
                    if changed
                        && self.is_tau_audio_allowed()
                        && self.export_hw_prefs() != prev_prefs
                    {
                        out.persist_hw_prefs = true;
                    }
                    if !was_hydrated || changed {
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!(
                                "vol_mgr_rx bthf={} ring={} nav={}",
                                self.audio.call_volume(),
                                self.audio.ringtone_volume(),
                                self.audio.nav_volume(),
                            ),
                        );
                    }
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    let disp = self.audio.latched_stream(now_ms);
                    out.hal_events
                        .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                            disp,
                            now_ms,
                            false,
                            VolumeEventOrigin::HardwareSync,
                        )));
                }
                HwBusEvent::GlobalRealTimeDs(ds) => {
                    if self.last_global_real_time_ds.is_none() {
                        self.flight.record(now_ms, "time", &format!("grt_ds={ds}"));
                    }
                    self.last_global_real_time_ds = Some((*ds, now_ms));
                }
                HwBusEvent::HudEquipment {
                    equipped,
                    active,
                    hud_type,
                    version_status,
                    dist_unit_cfg,
                } => {
                    let prev_state = (
                        self.hud_equipped,
                        self.hud_active,
                        self.hud_type,
                        self.hud_version_status,
                        self.hud_dist_unit_cfg,
                        self.oem.policy.hud_live_tx,
                    );
                    let prev_hud_caps = (
                        self.has_hud_hello(),
                        self.oem.policy.hud_support,
                        self.oem.policy.hud_live_tx,
                    );
                    if let Some(a) = *active {
                        self.hud_active = Some(a);
                    }
                    if let Some(t) = *hud_type {
                        self.hud_type = Some(t);
                    }
                    if equipped.is_some() || hud_type.is_some() {
                        self.hud_type_sim_override = None;
                    }
                    if let Some(v) = *version_status {
                        self.hud_version_status = Some(v);
                    }
                    if let Some(u) = *dist_unit_cfg {
                        self.hud_dist_unit_cfg = Some(u);
                    }
                    let detected_hud = *equipped == Some(true) || *active == Some(true);
                    let confirmed_no_hud = *equipped == Some(false)
                        && *active != Some(true)
                        && self.hud_active != Some(true);
                    if detected_hud {
                        self.oem.policy.hud_support = CapabilitySupport::Verified;
                        self.oem.policy.hud_live_tx = true;
                        if self.hud_equipped != Some(true) {
                            self.hud_equipped = Some(true);
                            out.persist_hw_prefs = true;
                        }
                    } else if confirmed_no_hud && !self.cfg.hud_live_tx_forced {
                        self.oem.policy.hud_support = CapabilitySupport::Unsupported;
                        self.oem.policy.hud_live_tx = false;
                        self.oem.release_hud_owner();
                        self.hud_nav_owner_client_id = None;
                        self.hud_tx.reset();
                        if self.hud_equipped != Some(false) {
                            self.hud_equipped = Some(false);
                            out.persist_hw_prefs = true;
                        }
                    }
                    let hud_effective = self.oem.policy.hud_support == CapabilitySupport::Verified;
                    let vs_hud = self
                        .oem
                        .sync_hud_settings(hud_effective, self.hud_type, now_ms);
                    if vs_hud.hello_changed
                        || (
                            self.has_hud_hello(),
                            self.oem.policy.hud_support,
                            self.oem.policy.hud_live_tx,
                        ) != prev_hud_caps
                    {
                        out.broadcast_hello = true;
                    }
                    out.hal_events.extend(vs_hud.events);
                    let new_state = (
                        self.hud_equipped,
                        self.hud_active,
                        self.hud_type,
                        self.hud_version_status,
                        self.hud_dist_unit_cfg,
                        self.oem.policy.hud_live_tx,
                    );
                    if !self.hud_hw_logged || new_state != prev_state {
                        self.hud_hw_logged = true;
                        self.flight.record(
                            now_ms,
                            "hud",
                            &format!(
                                "hud_hw equipped={:?} active={:?} type={:?} ver={:?} dist_unit={:?} live_tx={}",
                                self.hud_equipped,
                                self.hud_active,
                                self.hud_type,
                                self.hud_version_status,
                                self.hud_dist_unit_cfg,
                                self.oem.policy.hud_live_tx,
                            ),
                        );
                    }
                    self.sync_hud_status_from_hw(&mut out);
                }
                HwBusEvent::TimeObservation(obs) => {
                    let mut normalized = *obs;
                    if normalized.observed_mono_ms == 0 {
                        normalized.observed_mono_ms = now_ms;
                    }
                    out.hal_events.push(self.time_sources.record(normalized));
                }
                HwBusEvent::EcoPulses {
                    odo_roll_count,
                    fuel_pulse,
                } => {
                    let eco_step = self.eco.on_pulses(*odo_roll_count, *fuel_pulse, now_ms);
                    self.apply_eco_step(eco_step, now_ms, &mut out);
                }
                HwBusEvent::EcoUpdate(delta) => {
                    if let Some(v) = delta.fuel_type_primary.filter(|&v| v != 0 && v != 0xff) {
                        self.vwm_allow.fuel_type_primary = Some(v);
                    }
                    if let Some(v) = delta.fuel_type_fallback.filter(|&v| v != 0 && v != 0xff) {
                        self.vwm_allow.fuel_type_fallback = Some(v);
                    }
                    if let Some(v) = delta.regen_type.filter(|&v| v != 0xff) {
                        if self.ieloop_equipped != Some(true) || v == 2 {
                            self.vwm_allow.regen_type = Some(v);
                        }
                    }
                    let eco_step = self.eco.on_eco_delta(delta, now_ms);
                    self.apply_eco_step(eco_step, now_ms, &mut out);
                    self.recompute_all_warning_gates(now_ms, &mut out);
                }
                HwBusEvent::MaintUpdate(delta) => {
                    if let Some(v) = delta.fuel_type.filter(|&v| v != 0 && v != 0xff) {
                        self.vwm_allow.fuel_type_primary = Some(v);
                    }
                    let eco_step = self.eco.on_maint_delta(delta);
                    self.apply_eco_step(eco_step, now_ms, &mut out);
                    self.recompute_all_warning_gates(now_ms, &mut out);
                }
                HwBusEvent::KeylessDriverUpdate(delta) => {
                    if !delta.is_empty() {
                        let prev = self.keyless_driver;
                        self.keyless_driver.merge_from(delta);
                        if self.keyless_driver != prev {
                            out.hal_events
                                .push(HalEvent::KeylessAndDriver(self.keyless_driver));
                        }
                    }
                }
                HwBusEvent::BodyLightingWipersUpdate(delta) => {
                    if !delta.is_empty() {
                        let prev = self.body_lighting_wipers;
                        self.body_sim_source_mask &= !delta.valid_mask;
                        if (delta.valid_mask & BODY_VALID_DOORS) != 0 {
                            self.rear_fog_0122 =
                                (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
                        }
                        if (delta.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
                            self.rear_fog_0101 =
                                (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
                            self.body_washer_fluid_raw = delta.washer_fluid_level;
                            self.body_brake_fluid_raw = delta.brake_fluid_level;
                        }
                        if (delta.valid_mask & BODY_VALID_FBCM) != 0 {
                            self.body_headlight_fault_raw =
                                (delta.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0;
                            self.body_oil_pressure_raw = delta.oil_pressure_warn;
                        }
                        self.body_lighting_wipers.merge_from(delta);
                        if (self.body_lighting_wipers.valid_mask
                            & (BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS))
                            != 0
                        {
                            if self.rear_fog_0101 || self.rear_fog_0122 {
                                self.body_lighting_wipers.exterior_lamp_mask |= EXT_LAMP_REAR_FOG;
                            } else {
                                self.body_lighting_wipers.exterior_lamp_mask &= !EXT_LAMP_REAR_FOG;
                            }
                        }
                        self.recompute_body_faults_gated(now_ms);
                        if self.body_lighting_wipers != prev {
                            out.hal_events
                                .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
                        }
                    }
                }
                HwBusEvent::SafetyAdasUpdate(delta) => {
                    if !delta.is_empty() {
                        let prev = self.safety_adas;
                        self.safety_adas_sim_source_mask &= !delta.valid_mask;
                        if (delta.valid_mask & SAFETY_VALID_SCBS) != 0 {
                            self.safety_adas_raw_faults = (self.safety_adas_raw_faults
                                & !SAFETY_SCBS_FAULT_BITS)
                                | (delta.adas_fault_flags & SAFETY_SCBS_FAULT_BITS);
                        }
                        if (delta.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
                            self.safety_adas_raw_faults = (self.safety_adas_raw_faults
                                & !SAFETY_SMARTBRAKE_FAULT_BITS)
                                | (delta.adas_fault_flags & SAFETY_SMARTBRAKE_FAULT_BITS);
                        }
                        if (delta.valid_mask & SAFETY_VALID_CCM) != 0 {
                            self.safety_adas_raw_faults = (self.safety_adas_raw_faults
                                & !SAFETY_CCM_FAULT_BITS)
                                | (delta.adas_fault_flags & SAFETY_CCM_FAULT_BITS);
                        }
                        if (delta.valid_mask & SAFETY_VALID_TPMS) != 0 {
                            self.safety_tpms_display_raw = delta.tpms_display;
                            self.safety_tpms_lamp_raw = delta.tpms_lamp;
                            self.safety_tpms_buzzer_raw = delta.tpms_buzzer;
                        }
                        self.safety_adas.merge_from(delta);
                        self.recompute_safety_adas_gated(now_ms);
                        if self.safety_adas != prev {
                            out.hal_events
                                .push(HalEvent::SafetyAndAdas(self.safety_adas));
                        }
                    }
                }
                HwBusEvent::ScbsControlUpdate {
                    safety,
                    cam_overtemp_raw,
                } => {
                    if !safety.is_empty() {
                        let prev = self.safety_adas;
                        self.safety_adas_sim_source_mask &= !SAFETY_VALID_SCBS;
                        let mut scbs_raw = safety.adas_fault_flags
                            & (ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_SCBS_BLOCKED);
                        if *cam_overtemp_raw {
                            scbs_raw |= ADAS_FAULT_CAM_OVERTEMP;
                        }
                        self.safety_adas_raw_faults =
                            (self.safety_adas_raw_faults & !SAFETY_SCBS_FAULT_BITS) | scbs_raw;
                        self.safety_adas.merge_from(safety);
                        self.recompute_safety_adas_gated(now_ms);
                        if self.safety_adas != prev {
                            out.hal_events
                                .push(HalEvent::SafetyAndAdas(self.safety_adas));
                        }
                    }
                }
                HwBusEvent::ScbsOnOff(on) => {
                    if self.safety_scbs_on_off != Some(*on) {
                        self.safety_scbs_on_off = Some(*on);
                        let prev = self.safety_adas;
                        self.recompute_safety_adas_gated(now_ms);
                        if self.safety_adas != prev {
                            out.hal_events
                                .push(HalEvent::SafetyAndAdas(self.safety_adas));
                        }
                    }
                }
                HwBusEvent::IcaType(ica) => {
                    if self.safety_ica_type != Some(*ica) {
                        self.safety_ica_type = Some(*ica);
                        let prev = self.safety_adas;
                        self.recompute_safety_adas_gated(now_ms);
                        if self.safety_adas != prev {
                            out.hal_events
                                .push(HalEvent::SafetyAndAdas(self.safety_adas));
                        }
                    }
                }
                HwBusEvent::VehicleClockUpdate(delta) => {
                    self.apply_vehicle_clock_update(delta, now_ms, &mut out);
                }
                HwBusEvent::VehicleCapabilitiesUpdate(delta) => {
                    if !delta.is_empty() {
                        let prev = self.vehicle_capabilities;
                        self.vehicle_capabilities.merge_from(delta);
                        if self.vehicle_capabilities != prev {
                            out.hal_events
                                .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                        }
                        if delta.has_block(VEH_CAP_BLK_BF01) && delta.drive_type != 0xff {
                            self.vwm_allow.drive_type = Some(delta.drive_type);
                        }
                        if delta.has_block(VEH_CAP_BLK_BF05) && delta.pcs_mrcc_type != 0xff {
                            self.vwm_allow.pcs_mrcc_type = Some(delta.pcs_mrcc_type);
                        }
                        if delta.has_block(VEH_CAP_BLK_BF10)
                            && delta.regen_type != 0xff
                            && (self.ieloop_equipped != Some(true) || delta.regen_type == 2)
                        {
                            self.vwm_allow.regen_type = Some(delta.regen_type);
                        }
                        if delta.has_block(VEH_CAP_BLK_C103)
                            && delta.fuel_capability != 0
                            && delta.fuel_capability != 0xff
                        {
                            self.vwm_allow.fuel_type_fallback = Some(delta.fuel_capability);
                        }
                        self.recompute_all_warning_gates(now_ms, &mut out);
                    }
                }
                HwBusEvent::ParkingSensorsUpdate(delta) => {
                    if !delta.is_empty() {
                        let prev = self.parking_sensors;
                        self.parking_sensors.merge_from(delta);
                        if self.parking_sensors != prev {
                            out.hal_events
                                .push(HalEvent::ParkingSensors(self.parking_sensors));
                        }
                    }
                }
                HwBusEvent::VehicleDynamicsUpdate { delta, source_mask } => {
                    self.apply_vehicle_dynamics_update(delta, *source_mask, now_ms, &mut out);
                }
                HwBusEvent::TsrStatus {
                    tsr_mode,
                    tsr_status,
                } => {
                    self.hud_tsr_mode = Some(*tsr_mode);
                    self.hud_tsr_status = Some(*tsr_status);
                    self.sync_hud_status_from_hw(&mut out);
                }
                HwBusEvent::VehicleWarningsUpdate(delta) => {
                    if !delta.is_empty() {
                        let mut probe = VehicleWarningsEvent::default();
                        probe.merge_from(delta);
                        if !probe.is_empty() {
                            self.vehicle_warnings_sim_override_mask &= !probe.valid_mask;
                            self.vehicle_warnings_raw.merge_from(delta);
                            let next = self.build_effective_vehicle_warnings(now_ms);
                            if next != self.vehicle_warnings {
                                self.vehicle_warnings = next;
                                out.hal_events
                                    .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
                            }
                        }
                    }
                }
                HwBusEvent::VehicleSettingsRx(delta) => {
                    let policy_changed = self
                        .oem
                        .settings
                        .sync_policy(self.oem.policy.bcm_live_tx, self.oem.policy.hud_live_tx);
                    let vs_step = self.oem.settings.on_rx(delta, now_ms);
                    if policy_changed || vs_step.hello_changed {
                        out.broadcast_hello = true;
                    }
                    if !vs_step.newly_discovered.is_empty() {
                        let names: Vec<&str> = vs_step
                            .newly_discovered
                            .iter()
                            .map(|k| k.as_str())
                            .collect();
                        self.flight.record(
                            now_ms,
                            "veh_setting",
                            &format!(
                                "veh_settings_discovered count={} mask=0x{:08x} door_lock={:?} keys={}",
                                names.len(),
                                self.oem.verified_bcm_mask(),
                                self.oem.settings.door_lock_variant(),
                                names.join(","),
                            ),
                        );
                    }
                    out.hal_events.extend(vs_step.events);
                }
            }
        }
        if self.vwm_debounce.has_pending_timers() {
            self.recompute_all_warning_gates(now_ms, &mut out);
        }
        if need_lifecycle {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    fn apply_eco_step(&mut self, eco_step: EcoStepOutput, now_ms: u64, out: &mut EngineStepOutput) {
        if let Some(eq) = eco_step.persist_ieloop_equipped {
            if eq {
                self.vwm_allow.regen_type = Some(2);
            }
            if self.ieloop_equipped != Some(eq) {
                self.ieloop_equipped = Some(eq);
                out.persist_hw_prefs = true;
                self.flight.record(
                    now_ms,
                    "eco",
                    &format!("eco_hw persisted ieloop_equipped={eq}"),
                );
            }
        }
        if let Some(ev) = eco_step.emit_eco {
            out.hal_events.push(HalEvent::EnergyEconomy(ev));
        }
        if let Some(ev) = eco_step.emit_maint {
            out.hal_events.push(HalEvent::Maintenance(ev));
        }
        if let Some(line) = eco_step.eco_flight_log {
            self.flight.record(now_ms, "eco", &line);
        }
        if let Some(line) = eco_step.maint_flight_log {
            self.flight.record(now_ms, "maint", &line);
        }
    }

    /// Record a completed onboard GNSS epoch (`EvtGnssFix` `0x0017` + optional `EvtTimeObservation`
    /// `0x0014` for `TimeSource::Gnss`) while keeping Layer 1 completely CarPlay- and OS-agnostic.
    ///
    /// Valid time observations are always emitted; repeated consecutive invalid time observations
    /// are suppressed once `TimeSource::Gnss` is already marked invalid so indoor void epochs do
    /// not spam redundant invalidations while still publishing 1 Hz `EvtGnssFix` diagnostics.
    pub fn on_gnss_epoch(
        &mut self,
        fix: GnssFixObservation,
        time_obs: Option<TimeObservation>,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.last_gnss_fix = Some(fix.clone());
        out.hal_events.push(HalEvent::GnssFix(fix));
        if let Some(obs) = time_obs {
            let prev_valid = self
                .time_sources
                .get(TimeSource::Gnss)
                .map(|prev| prev.valid);
            if obs.valid || prev_valid != Some(false) {
                out.hal_events.push(self.time_sources.record(obs));
            }
        }
        out
    }

    fn sync_prompt_volumes_to_bus(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let allowed =
            self.is_tau_audio_allowed() && !self.audio.tau_gate.has_pending_bose_transient();
        if let Some(cmd) = self.audio.take_prompt_volumes_persist_cmd(allowed) {
            if let HwBusCommand::TauSetPromptVolumes {
                bthf_vol,
                ringtone_vol,
                navi_vol,
            } = cmd
            {
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!("vol_mgr_tx bthf={bthf_vol} ring={ringtone_vol} nav={navi_vol}"),
                );
            }
            out.bus_tx.push(cmd);
        }
    }

    fn handle_amp_status1(
        &mut self,
        snap: AmpStatus1Snapshot,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let audio_allowed = self.is_tau_audio_allowed();
        let prev_bose = self.audio.is_bose();
        if let Some(bose_amp) = snap.bose_amp {
            match self
                .audio
                .tau_gate
                .on_amp_trim(bose_amp, prev_bose, audio_allowed, now_ms)
            {
                AmpTrimDecision::DeferredPrewakeBoot { first_deferred } => {
                    self.deferred_amp_status1 = Some(snap);
                    if first_deferred {
                        self.flight.record(
                            now_ms,
                            "audio",
                            "amp_trim bose=false deferred_prewake_boot",
                        );
                    }
                }
                AmpTrimDecision::Apply => {
                    self.deferred_amp_status1 = None;
                    let prev_prefs = self.export_hw_prefs();
                    let prev_hw = self.audio.hw_target();
                    self.audio.set_bose_amp(bose_amp);
                    let eq_changed = self.audio.apply_amp_status1_eq(&snap, now_ms);
                    let new_hw = self.audio.hw_target();
                    if new_hw != prev_hw || prev_bose != bose_amp {
                        out.audio_hw = Some(new_hw);
                    }
                    if eq_changed && audio_allowed && self.export_hw_prefs() != prev_prefs {
                        out.persist_hw_prefs = true;
                    }
                    if !self.amp_trim_logged || prev_bose != bose_amp {
                        self.amp_trim_logged = true;
                        self.flight
                            .record(now_ms, "audio", &format!("amp_trim bose={bose_amp}"));
                    }
                    if eq_changed {
                        self.flight.record(
                            now_ms,
                            "audio",
                            &format!(
                                "amp_eq_rx bose={bose_amp} bass={:?} treble={:?} bal={:?} fade={:?} alc={:?} cp={:?} ap={:?}",
                                snap.bass,
                                snap.treble,
                                snap.balance,
                                snap.fade,
                                snap.speed_volume,
                                snap.centerpoint,
                                snap.audiopilot,
                            ),
                        );
                    }
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
            }
        } else {
            if self.audio.tau_gate.has_pending_bose_transient() {
                if let Some(deferred) = self.deferred_amp_status1.as_mut() {
                    if snap.audiopilot.is_some() {
                        deferred.audiopilot = snap.audiopilot;
                    }
                    if snap.centerpoint.is_some() {
                        deferred.centerpoint = snap.centerpoint;
                    }
                    if snap.bass.is_some() {
                        deferred.bass = snap.bass;
                    }
                    if snap.treble.is_some() {
                        deferred.treble = snap.treble;
                    }
                    if snap.balance.is_some() {
                        deferred.balance = snap.balance;
                    }
                    if snap.fade.is_some() {
                        deferred.fade = snap.fade;
                    }
                    if snap.speed_volume.is_some() {
                        deferred.speed_volume = snap.speed_volume;
                    }
                }
                return;
            }
            let prev_prefs = self.export_hw_prefs();
            let eq_changed = self.audio.apply_amp_status1_eq(&snap, now_ms);
            if eq_changed {
                if audio_allowed && self.export_hw_prefs() != prev_prefs {
                    out.persist_hw_prefs = true;
                }
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "amp_eq_rx bose={} bass={:?} treble={:?} bal={:?} fade={:?} alc={:?} cp={:?} ap={:?}",
                        self.audio.is_bose(),
                        snap.bass,
                        snap.treble,
                        snap.balance,
                        snap.fade,
                        snap.speed_volume,
                        snap.centerpoint,
                        snap.audiopilot,
                    ),
                );
                out.hal_events.push(self.audio.to_hal_event(now_ms));
            }
        }
    }

    fn sync_audio_and_display_on_acc_transition(
        &mut self,
        was_acc: bool,
        was_stealth_dark: bool,
        was_quiescing: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.power.acc_on && (!was_acc || was_stealth_dark || was_quiescing) {
            if was_quiescing {
                self.audio.set_stealth_muted(false);
                out.audio_hw = Some(self.audio.hw_target());
                out.desired_pwm = Some(self.effective_lvds_pwm());
                if self.is_display_modeset_ready() {
                    out.lvds_wake_requested = true;
                }
            }
            // TAU & Bose external amp power down during Door-Open Stealth Pre-Wake,
            // ACC-OFF PowerHold, and Quiescing. Arm the post-ACC wake window instead of
            // firing CMUMEDIA at `T_acc + 0 ms` while the amp is still powered off.
            self.audio.on_acc_wake(now_ms);
            self.hud_tx.on_power_sleep();
            self.amp_trim_logged = false;
            self.deferred_amp_status1 = None;
            if self.is_tau_audio_allowed() {
                out.bus_tx.push(HwBusCommand::TauQueryStatus);
                out.bus_tx.push(HwBusCommand::TauGetPromptVolumes);
            }
            if !was_acc && self.backlight.on_acc_on(now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
            }
        } else if was_acc && !self.power.acc_on {
            self.audio.tau_gate.on_acc_off();
            self.deferred_amp_status1 = None;
            self.clear_hud_for_safety("acc_off", now_ms, out);
            self.hud_tx.on_power_sleep();
        }
    }

    fn apply_acc_changed(
        &mut self,
        on: bool,
        source: &str,
        from_gpio106: bool,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        self.flight
            .record(now_ms, "power", &format!("acc_changed={on} src={source}"));
        let was_acc = self.power.acc_on;
        let was_stealth_dark = self.power.stealth_dark;
        let was_quiescing = self.power.quiescing;
        let rev = self.dual_rev.is_effective_reverse();
        let acts = if from_gpio106 {
            self.power.on_gpio106_acc(on, now_ms, rev)
        } else {
            self.power.on_acc_changed_with_reverse(on, now_ms, rev)
        };
        self.apply_power_actions(acts, now_ms, out);
        self.sync_audio_and_display_on_acc_transition(
            was_acc,
            was_stealth_dark,
            was_quiescing,
            now_ms,
            out,
        );
        self.sync_camera_power(now_ms, out);
        out.hal_events.push(self.power.to_hal_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
        if self.vwm_allow.on_acc_changed(self.power.acc_on, now_ms) {
            self.recompute_all_warning_gates(now_ms, out);
        }
    }

    /// Apply a debounced edge from Mazda Gen-1 `GPIO106` (`DI_ACC_SENSE`, active-low).
    pub fn on_gpio106_acc(&mut self, acc_on: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.apply_acc_changed(acc_on, "gpio106", true, now_ms, &mut out);
        out.hal_events.push(self.lifecycle_event(now_ms));
        out
    }

    pub fn on_gpio43_edge(&mut self, engaged: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.dual_rev.set_gpio(engaged);
        self.sync_reverse_change(now_ms, &mut out);
        out
    }

    pub fn on_rds_groups(&mut self, groups: &[crate::rds::RdsRawGroup]) -> Option<HalEvent> {
        if self.tuner.bus_tx_enabled
            && (!self.fm_confirmed() || self.tuner.freq_khz == 0 || self.fm_request.is_some())
        {
            return None;
        }
        let mut changed = false;
        for &group in groups {
            if self.tuner.push_rds_group(group) {
                changed = true;
            }
        }
        changed.then(|| self.tuner.to_hal_event())
    }

    pub fn on_rds_update(&mut self, update: &crate::rds::RdsMetadataUpdate) -> Option<HalEvent> {
        if self.tuner.bus_tx_enabled
            && (!self.fm_confirmed() || self.tuner.freq_khz == 0 || self.fm_request.is_some())
        {
            return None;
        }
        self.tuner
            .apply_rds_update(update)
            .then(|| self.tuner.to_hal_event())
    }

    pub fn tick(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();

        if let Some(latched) = self.vip_debouncer.tick(now_ms) {
            self.dual_rev.set_vip(latched);
            self.sync_reverse_change(now_ms, &mut out);
        }

        let bl_tick = self.backlight.tick_detailed(now_ms);
        if bl_tick.pwm_changed {
            out.desired_pwm = Some(self.effective_lvds_pwm());
        }
        if bl_tick.display_event_changed {
            out.hal_events
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }

        if let Some(pending_dl) = self.bt_pairing_pending_deadline_ms {
            if now_ms >= pending_dl {
                self.bt_pairing_pending_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.bt_fault = Some("Bluetooth adapter unavailable".to_string());
                self.sync_radio_coex(now_ms, &mut out);
                out.bt_commands.push(BtHwCommand::CancelPairing);
                out.hal_events.push(self.bluetooth_event());
                self.flight.record(
                    now_ms,
                    "bt",
                    "pairing confirm timed out (3s) — adapter not discoverable",
                );
            }
        }

        if let Some(deadline) = self.bt_pairing_deadline_ms {
            if now_ms >= deadline {
                self.bt_pairing_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.sync_radio_coex(now_ms, &mut out);
                out.bt_commands.push(BtHwCommand::CancelPairing);
                out.hal_events.push(self.bluetooth_event());
            } else {
                let rem_s = (deadline.saturating_sub(now_ms) / 1_000) as u16;
                if rem_s != self.bt_remaining_s {
                    self.bt_remaining_s = rem_s;
                    out.hal_events.push(self.bluetooth_event());
                }
            }
        }

        let rev = self.dual_rev.is_effective_reverse();
        let p_acts = self.power.tick(now_ms, rev);
        if !p_acts.is_empty() {
            self.apply_power_actions(p_acts, now_ms, &mut out);
            out.hal_events.push(self.power.to_hal_event(now_ms));
        }

        let audio_allowed = self.is_tau_audio_allowed();
        if self
            .audio
            .tau_gate
            .poll_bose_transient_expiry(now_ms, audio_allowed)
        {
            let prev_prefs = self.export_hw_prefs();
            let prev_bose = self.audio.is_bose();
            let prev_hw = self.audio.hw_target();
            self.audio.set_bose_amp(false);
            let deferred_snap = self.deferred_amp_status1.take();
            let eq_changed =
                deferred_snap.is_some_and(|snap| self.audio.apply_amp_status1_eq(&snap, now_ms));
            let new_hw = self.audio.hw_target();
            if new_hw != prev_hw || prev_bose {
                out.audio_hw = Some(new_hw);
            }
            if eq_changed && self.export_hw_prefs() != prev_prefs {
                out.persist_hw_prefs = true;
            }
            if let Some(snap) = deferred_snap.filter(|_| eq_changed) {
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "amp_eq_rx bose=false bass={:?} treble={:?} bal={:?} fade={:?} alc={:?} cp={:?} ap={:?}",
                        snap.bass,
                        snap.treble,
                        snap.balance,
                        snap.fade,
                        snap.speed_volume,
                        snap.centerpoint,
                        snap.audiopilot,
                    ),
                );
            }
            self.amp_trim_logged = true;
            self.flight.record(
                now_ms,
                "audio",
                "amp_trim bose=false prewake_boot_window_expired",
            );
            out.hal_events.push(self.audio.to_hal_event(now_ms));
        }

        let had_last_mode = self.audio.tau_gate.has_last_mode();
        if let Some(em) = self.poll_audio_route(now_ms, &mut out) {
            let tx_suffix = match self.cfg.bus_tx_wire_fmt {
                Some(fmt_fn) if !em.cmds.is_empty() => {
                    let joined = em
                        .cmds
                        .iter()
                        .map(|&c| fmt_fn(c))
                        .collect::<Vec<_>>()
                        .join(",");
                    format!(" tx={joined}")
                }
                _ => String::new(),
            };
            if em.seq_started {
                let reason_suffix = match em.reason {
                    TauRouteReason::ColdBoot => String::new(),
                    TauRouteReason::MediaChange => " media_change=true".to_string(),
                    TauRouteReason::PrewakeAccWake { bose_confirmed } => {
                        format!(" prewake_acc_wake=true bose_confirmed={bose_confirmed}")
                    }
                    TauRouteReason::LateBoseReroute => " reroute_on_bose_wake=true".to_string(),
                    TauRouteReason::ClosedLoopRetry { attempt } => {
                        format!(" retry=true attempt={attempt}")
                    }
                };
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "tau_routed {} off_src=0x{:02x} timeout={} soft_unmute={}{reason_suffix}{tx_suffix}",
                        if self.audio.tau_gate.media_input() == crate::audio::MediaInput::Fm { "fm" } else { "cmumedia" },
                        em.off_src, !had_last_mode, em.soft_unmute
                    ),
                );
            } else {
                self.flight.record(
                    now_ms,
                    "audio",
                    &format!(
                        "tau_route_step attempt={} done={}{tx_suffix}",
                        em.attempt, em.seq_completed
                    ),
                );
            }
            out.bus_tx.extend(em.cmds);
            if em.seq_completed {
                let force_resync = matches!(
                    em.reason,
                    TauRouteReason::LateBoseReroute | TauRouteReason::ClosedLoopRetry { .. }
                );
                let stream_tx = self.audio.sync_tau_router_after_route(now_ms, force_resync);
                if !stream_tx.is_empty() {
                    self.record_tau_stream_tx(now_ms, &stream_tx);
                    out.bus_tx.extend(stream_tx);
                }
            }
        }

        self.sync_camera_power(now_ms, &mut out);

        if self.early_boot_back.tick(now_ms, rev, self.speed_kph_x10) {
            self.flight.record(
                now_ms,
                "boot",
                "early-boot BACK held (1.2s) -> mzd-boot menu",
            );
            self.request_or_arm_boot_menu(now_ms, &mut out);
        }

        if let Some(deadline) = self.boot_menu_yield_deadline_ms {
            if rev || self.speed_kph_x10 > 0 {
                self.boot_menu_yield_deadline_ms = None;
            } else if now_ms >= deadline {
                self.boot_menu_yield_deadline_ms = None;
                self.evict_primary_guest("boot_menu_drm_yield_timeout_150ms", now_ms, &mut out);
                self.activate_boot_menu_handover(now_ms, &mut out);
            }
        }

        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);
        self.flush_pending_vehicle_dynamics(now_ms, &mut out);
        let allow_changed = self.vwm_allow.poll_timers(now_ms);
        if allow_changed || self.vwm_debounce.has_pending_timers() {
            self.recompute_all_warning_gates(now_ms, &mut out);
        }

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    pub fn bt_adapter_name(&self) -> &str {
        &self.bt_adapter_name
    }

    /// Apply an authoritative update from the host BlueZ 5 D-Bus worker and emit `HalEvent::Bluetooth`
    /// / `HalEvent::BtSspRequest` / `HalEvent::BtSspCleared` whenever observable state changes.
    pub fn on_bt_backend_update(
        &mut self,
        update: BtBackendUpdate,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        match update {
            BtBackendUpdate::AdapterName(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty() && self.bt_adapter_name != trimmed {
                    self.bt_adapter_name = trimmed.to_string();
                    out.hal_events.push(self.bluetooth_event());
                }
            }
            BtBackendUpdate::AdapterState {
                discoverable,
                pairable,
            } => {
                let mut changed = false;
                let was_pending = self.bt_pairing_pending_deadline_ms.is_some();
                let confirmed_on = discoverable && pairable;
                if confirmed_on {
                    self.bt_pairing_pending_deadline_ms = None;
                    if self.bt_fault.take().is_some() {
                        changed = true;
                    }
                    if !self.bt_discoverable || was_pending || self.bt_pairing_deadline_ms.is_none()
                    {
                        self.bt_remaining_s = 120;
                        self.bt_pairing_deadline_ms = Some(now_ms.saturating_add(120_000));
                        changed = true;
                        self.flight
                            .record(now_ms, "bt", "pairing confirmed discoverable (120s)");
                    }
                } else if !discoverable && !was_pending {
                    if self.bt_remaining_s != 0 {
                        self.bt_remaining_s = 0;
                        changed = true;
                    }
                    self.bt_pairing_deadline_ms = None;
                }
                // Ignore stale pre-command `(false, false)` adapter snapshots while `BtStartPairing`
                // is awaiting BlueZ confirmation; real failures deliver `BtBackendUpdate::Fault` or
                // hit the 3 s confirmation deadline cleanly.
                if !(was_pending && !discoverable && !pairable) {
                    if self.bt_discoverable != discoverable {
                        self.bt_discoverable = discoverable;
                        changed = true;
                    }
                    if self.bt_pairable != pairable {
                        self.bt_pairable = pairable;
                        changed = true;
                    }
                }
                self.sync_radio_coex_with_force(now_ms, confirmed_on && was_pending, &mut out);
                if changed {
                    out.hal_events.push(self.bluetooth_event());
                }
            }
            BtBackendUpdate::Devices(mut devices) => {
                for d in &mut devices {
                    if !d.connected {
                        if let Some(prev) = self
                            .bt_devices
                            .iter()
                            .find(|p| p.address.eq_ignore_ascii_case(&d.address))
                        {
                            d.connecting = prev.connecting;
                        }
                    } else {
                        d.connecting = false;
                    }
                }
                if self.bt_devices != devices {
                    self.bt_devices = devices;
                    out.hal_events.push(self.bluetooth_event());
                }
            }
            BtBackendUpdate::DeviceConnected { address, connected } => {
                let mut changed = false;
                for d in &mut self.bt_devices {
                    if d.address.eq_ignore_ascii_case(&address)
                        && (d.connected != connected || d.connecting)
                    {
                        d.connected = connected;
                        d.connecting = false;
                        changed = true;
                    }
                }
                if changed {
                    out.hal_events.push(self.bluetooth_event());
                }
            }
            BtBackendUpdate::DeviceAuthorized { address, name } => {
                // Only update & emit for devices ALREADY in `bt_devices` (same-phone re-pairing
                // via `JustWorksRepairing`). Never push unbonded/unknown MACs on `Agent1` calls,
                // because `RequestConfirmation` fires mid-SSP BEFORE the user accepts on iPhone!
                let norm = address.trim().to_ascii_uppercase();
                if !norm.is_empty() {
                    if let Some(existing) = self
                        .bt_devices
                        .iter_mut()
                        .find(|d| d.address.eq_ignore_ascii_case(&norm))
                    {
                        let trimmed = name.trim();
                        if existing.name == "Bluetooth Device"
                            && !trimmed.is_empty()
                            && trimmed != "Bluetooth Device"
                        {
                            existing.name = trimmed.to_string();
                        }
                        existing.connected = true;
                        existing.connecting = false;
                        self.flight.record(
                            now_ms,
                            "bt",
                            &format!("agent re-authorized paired addr={norm}"),
                        );
                        // Always emit a fresh HalEvent::Bluetooth (even when `norm` was already
                        // listed) so Layer-2 Guests observe same-phone re-pairing immediately.
                        out.hal_events.push(self.bluetooth_event());
                    }
                }
            }
            BtBackendUpdate::SspRequested {
                address,
                name,
                passkey,
            } => {
                self.bt_ssp_active = Some((address.clone(), name.clone(), passkey));
                out.hal_events.push(HalEvent::BtSspRequest {
                    address,
                    name,
                    passkey,
                });
            }
            BtBackendUpdate::SspCancelled => {
                if self.bt_ssp_active.take().is_some() {
                    out.hal_events.push(HalEvent::BtSspCleared);
                }
            }
            BtBackendUpdate::Fault(fault) => {
                let mut changed = self.bt_fault != fault;
                let failed_pending = fault.is_some()
                    && (self.bt_pairing_pending_deadline_ms.take().is_some()
                        || self.bt_discoverable
                        || self.bt_pairable);
                if failed_pending {
                    self.bt_discoverable = false;
                    self.bt_pairable = false;
                    self.bt_remaining_s = 0;
                    self.bt_pairing_deadline_ms = None;
                    self.sync_radio_coex(now_ms, &mut out);
                    changed = true;
                }
                if let Some(ref reason) = fault {
                    self.flight
                        .record(now_ms, "bt", &format!("fault: {reason}"));
                }
                self.bt_fault = fault;
                if changed {
                    out.hal_events.push(self.bluetooth_event());
                }
            }
            BtBackendUpdate::Ready(ready) => {
                let prev_effective = self.bt_ready();
                self.bt_bluez_ready = ready;
                if self.bt_ready() != prev_effective {
                    self.flight.record(
                        now_ms,
                        "bt",
                        &format!("bluez ready={ready} effective_bt_ready={}", self.bt_ready()),
                    );
                    out.hal_events.push(self.bluetooth_event());
                }
            }
        }
        out
    }

    fn is_authorized_primary_guest(&self, client_id: u64, peer_pid: Option<libc::pid_t>) -> bool {
        if let Some(primary_id) = self.primary_guest_id {
            if client_id != primary_id {
                return false;
            }
        }
        if let (Some(primary_pid), Some(caller_pid)) = (self.primary_guest_pid, peer_pid) {
            if caller_pid != primary_pid {
                return false;
            }
        }
        true
    }

    pub fn handle_command(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        self.handle_command_from_peer(cmd, None, 0, now_ms)
    }

    pub fn handle_command_from_peer(
        &mut self,
        cmd: HalCommand,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
    ) -> (HalAck, EngineStepOutput) {
        let mut out = EngineStepOutput::default();
        let rev = self.dual_rev.is_effective_reverse();

        let ack = match cmd {
            HalCommand::SetVolume { level, stream } => {
                let target = stream.unwrap_or_else(|| self.audio.latched_stream(now_ms));
                out.bus_tx
                    .extend(self.audio.set_volume(level, stream, now_ms));
                self.sync_prompt_volumes_to_bus(now_ms, &mut out);
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        target,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserKnob,
                    )));
                ok_ack("volume updated", true)
            }
            HalCommand::AdjustVolume { delta } => {
                let target = self.audio.latched_stream(now_ms);
                out.bus_tx.extend(self.audio.adjust_volume(delta, now_ms));
                self.sync_prompt_volumes_to_bus(now_ms, &mut out);
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        target,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserKnob,
                    )));
                ok_ack("volume adjusted", true)
            }
            HalCommand::SetMute { muted } => {
                self.audio.touch_sticky_latch(now_ms);
                out.bus_tx.extend(self.audio.set_mute(muted));
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        AudioStream::Media,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserMute,
                    )));
                ok_ack("mute updated", true)
            }
            HalCommand::SetAudioFocus { stream, active } => {
                if active && stream == AudioStream::Media && self.tuner.bus_tx_enabled {
                    if let Err(ack) = self.request_cmu(now_ms, &mut out) {
                        return (ack, out);
                    }
                }
                let focus_tx = self.audio.set_focus(stream, active, now_ms);
                self.record_tau_stream_tx(now_ms, &focus_tx);
                out.bus_tx.extend(focus_tx);
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("focus updated", false)
            }
            HalCommand::SetVolumeHudHold { active } => {
                let hold_tx = self.audio.set_volume_hud_hold(active, now_ms);
                self.record_tau_stream_tx(now_ms, &hold_tx);
                out.bus_tx.extend(hold_tx);
                ok_ack("volume hud hold updated", false)
            }
            HalCommand::SetEq { param, value } => {
                match self.audio.set_eq(param, value, rev, now_ms) {
                    Ok(cmd_tx) => {
                        if let Some(m) = cmd_tx {
                            let tx_suffix = self.format_bus_tx_suffix(m);
                            self.flight.record(
                                now_ms,
                                "audio",
                                &format!("amp_eq_tx param={param:?} val={value}{tx_suffix}"),
                            );
                            out.bus_tx.push(m);
                        }
                        out.persist_hw_prefs = true;
                        out.hal_events.push(self.audio.to_hal_event(now_ms));
                        ok_ack("eq updated", true)
                    }
                    Err(status) => err_ack(status, "eq rejected"),
                }
            }
            HalCommand::SetBrightness { percent } => {
                if percent > 100 {
                    err_ack(AckStatus::InvalidValue, "percent must be 0..=100")
                } else {
                    self.backlight.set_percent(percent, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    ok_ack("brightness updated", true)
                }
            }
            HalCommand::SetBrightnessStep { step } => {
                if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "step must be -5..=5")
                } else {
                    self.backlight.set_stock_step(step, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    ok_ack("brightness step updated", true)
                }
            }
            HalCommand::SetNightTrimStep { step } => {
                if !(BRIGHTNESS_STEP_MIN..=BRIGHTNESS_STEP_MAX).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "night trim step must be -5..=5")
                } else {
                    self.backlight.set_night_trim_step(step, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    self.flight.record(
                        now_ms,
                        "display",
                        &format!("night_trim_step={step} pwm={}", self.effective_lvds_pwm()),
                    );
                    ok_ack("night trim step updated", true)
                }
            }
            HalCommand::SetBacklightScale { scale_pct, ramp_ms } => {
                let clamped_pct = scale_pct.min(100);
                let clamped_ramp = ramp_ms.min(mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS);
                let modeset_ready = self.is_display_modeset_ready();
                // Scope transient-scale disconnect ownership strictly to the primary Guest (or
                // pre-`CmdGuestReady` sender while `primary_guest_id` is still `None`) so a
                // one-shot `mzdctl backlight-scale` CLI disconnecting <1 ms later neither cancels
                // its own ramp nor clobbers an active Guest scale while a primary Guest is running.
                if client_id != 0
                    && (self.primary_guest_id.is_none() || self.primary_guest_id == Some(client_id))
                {
                    if clamped_pct < 100 || clamped_ramp > 0 {
                        self.backlight_scale_owner_id = Some(client_id);
                    } else if self.backlight_scale_owner_id == Some(client_id) {
                        self.backlight_scale_owner_id = None;
                    }
                }
                self.backlight.set_transient_scale(
                    clamped_pct,
                    clamped_ramp,
                    now_ms,
                    modeset_ready,
                );
                let eff_pwm = self.effective_lvds_pwm();
                out.desired_pwm = Some(eff_pwm);
                self.flight.record(
                    now_ms,
                    "display",
                    &format!("scale={clamped_pct}% ramp={clamped_ramp}ms pwm={eff_pwm}"),
                );
                ok_ack("backlight scale updated", false)
            }
            HalCommand::SetNightMode { mode } => {
                self.backlight.set_night_policy(mode, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.persist_hw_prefs = true;
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                ok_ack("night mode updated", true)
            }
            HalCommand::SetScreenOff { off } => {
                self.backlight.set_screen_off(off, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                ok_ack("screen_off updated", false)
            }
            HalCommand::SetScreenOffTimeout {
                seconds,
                wake_for_nav,
            } => {
                self.backlight
                    .set_auto_screen_off(seconds, wake_for_nav, now_ms);
                out.persist_hw_prefs = true;
                ok_ack("auto screen-off updated", true)
            }
            HalCommand::ClaimDrmMaster => {
                if client_id != 0 {
                    self.primary_guest_id = Some(client_id);
                }
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                self.guest_drm_yielded = false;
                self.drm_yield_deadline_ms = None;
                self.boot_prompt_yield_deadline_ms = None;
                if self.drm_failover_mode == DrmFailoverMode::BootPrompt {
                    self.dismissed_bundle_key = self.current_bundle_key();
                }
                if self.is_drm_failover_active() {
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
                }
                self.flight
                    .record(now_ms, "drm", "guest claimed DRM master");
                ok_ack("drm master yielded to guest", false)
            }
            HalCommand::DrmYielded => {
                if !self.is_authorized_primary_guest(client_id, peer_pid) {
                    err_ack(AckStatus::BadRequest, "drm yield requires primary guest")
                } else {
                    if client_id != 0 && self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(client_id);
                    }
                    if peer_pid.is_some() && self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_drm_yielded = true;
                    self.drm_yield_deadline_ms = None;
                    self.boot_prompt_yield_deadline_ms = None;
                    self.flight
                        .record(now_ms, "drm", "guest confirmed CmdDrmYielded");
                    if self.boot_menu_yield_deadline_ms.take().is_some() && !rev {
                        self.activate_boot_menu_handover(now_ms, &mut out);
                    } else {
                        self.evaluate_drm_failover(now_ms, &mut out);
                    }
                    ok_ack("drm yield acknowledged", false)
                }
            }
            HalCommand::TuneRadio { band, freq_khz } => {
                self.radio_command(radio::Request::Tune { band, freq_khz }, now_ms, &mut out)
            }
            HalCommand::SeekRadio { up } => {
                self.radio_command(radio::Request::Seek { up }, now_ms, &mut out)
            }
            HalCommand::SetHudNav {
                source,
                maneuver,
                distance_m,
                road,
                speed_limit_kph,
            } => {
                if self.backlight.on_nav_maneuver(now_ms) {
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
                match self.oem.set_hud_nav(source, rev) {
                    Ok(()) => {
                        if client_id != 0 {
                            self.hud_nav_owner_client_id = Some(client_id);
                        }
                        let hud_tx_allowed = self.oem.policy.hud_live_tx
                            && self.power.acc_on
                            && !self.power.stealth_dark
                            && !self.power.quiescing;
                        if hud_tx_allowed {
                            let use_imperial = self.hud_use_imperial();
                            let em = self.hud_tx.update(
                                &maneuver,
                                distance_m,
                                road.as_deref(),
                                speed_limit_kph,
                                use_imperial,
                            );
                            if !em.cmds.is_empty() {
                                out.bus_tx.extend(em.cmds);
                                if em.cleared {
                                    self.flight.record(
                                        now_ms,
                                        "hud",
                                        "hud_nav_clear reason=noturn",
                                    );
                                } else {
                                    let safe_street = em.street_display.replace('"', "'");
                                    self.flight.record(
                                        now_ms,
                                        "hud",
                                        &format!(
                                            "hud_nav_tx icon={} dist={}u{} spd={}u{} sync={} street=\"{}\"",
                                            em.dir_icon,
                                            em.dist_x10,
                                            em.dist_unit,
                                            em.speed_limit,
                                            em.speed_unit,
                                            em.sync_bit,
                                            safe_street,
                                        ),
                                    );
                                }
                            }
                        }
                        self.sync_hud_owner_in_status(&mut out);
                        ok_ack("hud guidance updated", false)
                    }
                    Err(status) => err_ack(status, "hud guidance rejected"),
                }
            }
            HalCommand::SetHudBrightness { percent } => {
                if rev {
                    err_ack(
                        AckStatus::InhibitedByReverse,
                        "hud brightness inhibited in reverse",
                    )
                } else if self.oem.policy.hud_support == CapabilitySupport::Unsupported {
                    err_ack(AckStatus::Unsupported, "hud unsupported on this vehicle")
                } else if !self.oem.policy.hud_live_tx {
                    err_ack(
                        AckStatus::DisabledByPolicy,
                        "hud live TX disabled by policy",
                    )
                } else if self.power.ignition != IgnitionState::Run
                    || !self.power.acc_on
                    || self.power.stealth_dark
                    || self.power.quiescing
                {
                    err_ack(
                        AckStatus::BlockedByInterlock,
                        "hud brightness requires ignition on",
                    )
                } else {
                    match self.oem.set_hud_brightness(percent, rev) {
                        Ok(()) => {
                            if let Some((bus_cmd, setting_ev)) = self
                                .oem
                                .settings
                                .record_hud_brightness_pct_tx(percent, now_ms)
                            {
                                let tx_suffix = self.format_bus_tx_suffix(bus_cmd);
                                self.flight.record(
                                    now_ms,
                                    "hud",
                                    &format!("hud_brightness_tx pct={percent}{tx_suffix}"),
                                );
                                out.bus_tx.push(bus_cmd);
                                if let Some(ev) = setting_ev {
                                    out.hal_events.push(ev);
                                }
                            }
                            ok_ack("hud brightness updated", true)
                        }
                        Err(status) => err_ack(status, "hud brightness rejected"),
                    }
                }
            }
            HalCommand::ClearHud { source } => match self.oem.clear_hud(source) {
                Ok(()) => {
                    if self.oem.hud_owner().is_none() {
                        self.hud_nav_owner_client_id = None;
                        if self.oem.policy.hud_live_tx {
                            let cmds = self.hud_tx.clear();
                            if !cmds.is_empty() {
                                out.bus_tx.extend(cmds);
                                self.flight
                                    .record(now_ms, "hud", "hud_nav_clear reason=cmd");
                            }
                        }
                    }
                    self.sync_hud_owner_in_status(&mut out);
                    ok_ack("hud cleared", false)
                }
                Err(status) => err_ack(status, "hud clear rejected"),
            },
            HalCommand::SetVehicleSetting { key_id, key, value } => {
                let ignition_active = self.power.ignition == IgnitionState::Run
                    && self.power.acc_on
                    && !self.power.stealth_dark
                    && !self.power.quiescing;
                let is_parked = self.speed_kph_x10 == 0
                    && !matches!(
                        self.gear,
                        VehicleGear::Drive | VehicleGear::Low | VehicleGear::Reverse
                    );
                match self.oem.set_vehicle_setting(
                    key_id,
                    &key,
                    value,
                    rev,
                    ignition_active,
                    is_parked,
                    now_ms,
                ) {
                    Ok((resolved_id, resolved_key, bus_cmd)) => {
                        let tx_suffix = self.format_bus_tx_suffix(bus_cmd);
                        self.flight.record(
                            now_ms,
                            "veh_setting",
                            &format!("veh_setting_tx key={resolved_key} val={value:?}{tx_suffix}"),
                        );
                        out.bus_tx.push(bus_cmd);
                        out.hal_events.push(HalEvent::VehicleSetting {
                            key_id: resolved_id,
                            key: resolved_key,
                            value,
                        });
                        ok_ack("vehicle setting updated", true)
                    }
                    Err((status, reason)) => err_ack(status, reason),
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
                            || self.power.ignition != IgnitionState::Run
                            || !self.power.acc_on
                            || self.power.stealth_dark
                            || self.power.quiescing)
                    {
                        err_ack(
                            AckStatus::BlockedByInterlock,
                            "maintenance write requires parked IG-ON active state",
                        )
                    } else if let Err(reason) = act.validate() {
                        err_ack(AckStatus::InvalidValue, reason)
                    } else {
                        let bus_cmd = HwBusCommand::MaintenanceAction(act);
                        let wire = match self.cfg.bus_tx_wire_fmt {
                            Some(fmt_fn) => fmt_fn(bus_cmd),
                            None => format!(
                                "action={} val={} dist={}",
                                act.action, act.value_u8, act.distance_u32
                            ),
                        };
                        self.flight.record(
                            now_ms,
                            "maint",
                            &format!("maint_tx action={kind:?} wire={wire}"),
                        );
                        out.bus_tx.push(bus_cmd);
                        ok_ack("maintenance action queued", false)
                    }
                }
            },
            HalCommand::BtStartPairing => {
                if self.bt_worker_unavailable {
                    self.flight.record(
                        now_ms,
                        "bt",
                        "CmdBtStartPairing rejected (bluetooth worker unavailable)",
                    );
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                let had_fault = self.bt_fault.take().is_some();
                if self.cfg.allow_sim_inject {
                    // Simulator mode (mzdd-sim / mzd-conformance) has no live BlueZ daemon.
                    self.bt_pairing_pending_deadline_ms = None;
                    self.bt_discoverable = true;
                    self.bt_pairable = true;
                    self.bt_remaining_s = 120;
                    self.bt_pairing_deadline_ms = Some(now_ms.saturating_add(120_000));
                    self.sync_radio_coex_with_force(now_ms, true, &mut out);
                    out.bt_commands
                        .push(BtHwCommand::StartPairing { timeout_s: 120 });
                    out.hal_events.push(self.bluetooth_event());
                    self.flight
                        .record(now_ms, "bt", "pairing started (120s, sim)");
                } else {
                    // Hardware mode: NEVER fake a 120 s timer before BlueZ confirms
                    // `Adapter1.Powered == true && Pairable == true && Discoverable == true`.
                    self.bt_pairing_pending_deadline_ms =
                        Some(now_ms.saturating_add(BT_PAIRING_CONFIRM_TIMEOUT_MS));
                    self.sync_radio_coex_with_force(now_ms, true, &mut out);
                    out.bt_commands
                        .push(BtHwCommand::StartPairing { timeout_s: 120 });
                    if had_fault {
                        out.hal_events.push(self.bluetooth_event());
                    }
                    self.flight
                        .record(now_ms, "bt", "pairing requested (awaiting BlueZ confirm)");
                }
                ok_ack("bluetooth pairing started", false)
            }
            HalCommand::BtCancelPairing => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                self.bt_pairing_pending_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.sync_radio_coex(now_ms, &mut out);
                out.bt_commands.push(BtHwCommand::CancelPairing);
                out.hal_events.push(self.bluetooth_event());
                self.flight.record(now_ms, "bt", "pairing cancelled");
                ok_ack("bluetooth pairing cancelled", false)
            }
            HalCommand::BtRespondSsp { address, accepted } => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                if address.trim().is_empty() {
                    return (
                        err_ack(AckStatus::BadRequest, "bluetooth address must not be empty"),
                        out,
                    );
                }
                out.bt_commands.push(BtHwCommand::RespondSsp {
                    address: address.clone(),
                    accepted,
                });
                if let Some((addr, name, _)) = self.bt_ssp_active.take() {
                    if self.cfg.allow_sim_inject
                        && accepted
                        && !self
                            .bt_devices
                            .iter()
                            .any(|d| d.address.eq_ignore_ascii_case(&addr))
                    {
                        self.bt_devices.push(BluetoothDevice {
                            address: addr,
                            name,
                            connected: true,
                            connecting: false,
                        });
                    }
                    out.hal_events.push(HalEvent::BtSspCleared);
                    out.hal_events.push(self.bluetooth_event());
                }
                ok_ack("ssp response handled", false)
            }
            HalCommand::BtConnect { address } => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                if address.trim().is_empty() {
                    return (
                        err_ack(AckStatus::BadRequest, "bluetooth address must not be empty"),
                        out,
                    );
                }
                out.bt_commands.push(BtHwCommand::Connect {
                    address: address.clone(),
                });
                if self.cfg.allow_sim_inject {
                    for d in &mut self.bt_devices {
                        d.connected = d.address.eq_ignore_ascii_case(&address);
                        d.connecting = false;
                    }
                } else {
                    for d in &mut self.bt_devices {
                        if d.address.eq_ignore_ascii_case(&address) && !d.connected {
                            d.connecting = true;
                        }
                    }
                }
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt connect requested", false)
            }
            HalCommand::BtDisconnect { address } => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                if address.trim().is_empty() {
                    return (
                        err_ack(AckStatus::BadRequest, "bluetooth address must not be empty"),
                        out,
                    );
                }
                out.bt_commands.push(BtHwCommand::Disconnect {
                    address: address.clone(),
                });
                for d in &mut self.bt_devices {
                    if d.address.eq_ignore_ascii_case(&address) {
                        d.connected = false;
                        d.connecting = false;
                    }
                }
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt disconnect requested", false)
            }
            HalCommand::BtForget { address } => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                if address.trim().is_empty() {
                    return (
                        err_ack(AckStatus::BadRequest, "bluetooth address must not be empty"),
                        out,
                    );
                }
                out.bt_commands.push(BtHwCommand::Forget {
                    address: address.clone(),
                });
                self.bt_devices
                    .retain(|d| !d.address.eq_ignore_ascii_case(&address));
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt device forgotten", true)
            }
            HalCommand::BtClearAll => {
                if self.bt_worker_unavailable {
                    return (
                        err_ack(AckStatus::Unsupported, "bluetooth worker unavailable"),
                        out,
                    );
                }
                self.bt_devices.clear();
                self.bt_pairing_pending_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.bt_fault = None;
                self.sync_radio_coex(now_ms, &mut out);
                out.bt_commands.push(BtHwCommand::ClearAll);
                out.hal_events.push(self.bluetooth_event());
                ok_ack("all bt pairings cleared", true)
            }
            HalCommand::SetRadioCoex { wifi_priority } => {
                self.requested_wifi_priority = wifi_priority;
                self.sync_radio_coex(now_ms, &mut out);
                if wifi_priority && !self.effective_wifi_priority {
                    ok_ack("radio coex deferred while bt pairing active", false)
                } else {
                    ok_ack("radio coex updated", false)
                }
            }
            HalCommand::PowerHold { hold } => {
                match self.power.set_client_power_hold_checked(hold, now_ms, rev) {
                    Ok(acts) => {
                        self.apply_power_actions(acts, now_ms, &mut out);
                        out.hal_events.push(self.power.to_hal_event(now_ms));
                        ok_ack("power hold updated", false)
                    }
                    Err(status) => err_ack(status, "power hold release inhibited in reverse"),
                }
            }
            HalCommand::GuestReady { caps } => {
                if client_id != 0 {
                    self.primary_guest_id = Some(client_id);
                }
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                self.boot_phase = 2;
                self.guest_ready = true;
                self.reverse_render_opt_out = (caps & GUEST_CAP_REVERSE_RENDER) != 0;
                self.boot_ui_opt_out = (caps & GUEST_CAP_BOOT_UI) != 0;
                self.guest_drm_yielded = false;
                self.boot_prompt_yield_deadline_ms = None;
                self.consec_crashes_without_ready = 0;
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                out.healthy_file_state = Some(true);
                out.bus_tx.push(HwBusCommand::NormalMode);
                if matches!(
                    self.drm_failover_mode,
                    DrmFailoverMode::CrashLoopBanner { .. }
                ) {
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
                }
                // Arm any pre-ready zero-flash transient scale ramp strictly at Frame 0 reveal,
                // then wake LVDS panel & apply PWM!
                self.backlight.on_display_modeset_ready(now_ms);
                out.lvds_wake_requested = true;
                out.desired_pwm = Some(self.effective_lvds_pwm());
                self.flight.record(
                    now_ms,
                    "guest",
                    &format!(
                        "CmdGuestReady caps=0x{caps:08X} pid={:?}",
                        self.primary_guest_pid
                    ),
                );
                // Replay cached extended telemetry strictly to clients that opted in via
                // `GUEST_CAP_EXTENDED_TELEMETRY` (`1 << 2`), keeping older Guests 100% shielded.
                if (caps & GUEST_CAP_EXTENDED_TELEMETRY) != 0 {
                    if let Some(eem) = self.eco.eco_snapshot() {
                        out.unicast_events.push(HalEvent::EnergyEconomy(eem));
                    }
                    if let Some(maint) = self.eco.maint_snapshot() {
                        out.unicast_events.push(HalEvent::Maintenance(maint));
                    }
                    if !self.vehicle_capabilities.is_empty() {
                        out.unicast_events
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                    if !self.keyless_driver.is_empty() {
                        out.unicast_events
                            .push(HalEvent::KeylessAndDriver(self.keyless_driver));
                    }
                    if !self.body_lighting_wipers.is_empty() {
                        out.unicast_events
                            .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
                    }
                    if !self.safety_adas.is_empty() {
                        out.unicast_events
                            .push(HalEvent::SafetyAndAdas(self.safety_adas));
                    }
                    if !self.parking_sensors.is_empty() {
                        out.unicast_events
                            .push(HalEvent::ParkingSensors(self.parking_sensors));
                    }
                    if !self.vehicle_dynamics.is_empty() {
                        out.unicast_events
                            .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
                    }
                    if !self.hud_status.is_empty() {
                        out.unicast_events
                            .push(HalEvent::HudStatus(self.hud_status));
                    }
                    if !self.vehicle_warnings.is_empty() {
                        out.unicast_events
                            .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
                    }
                    if !self.vehicle_clock.is_empty() {
                        out.unicast_events
                            .push(HalEvent::VehicleClock(self.vehicle_clock));
                    }
                }
                // If HW Reverse is already active, immediately enforce Fork C policy!
                self.evaluate_drm_failover(now_ms, &mut out);
                ok_ack("normal mode signaled", false)
            }
            HalCommand::PowerdownReady => match self.power.on_guest_powerdown_ready_checked(rev) {
                Ok(acts) => {
                    self.apply_power_actions(acts, now_ms, &mut out);
                    out.hal_events.push(self.power.to_hal_event(now_ms));
                    self.flight.record(now_ms, "power", "guest PowerdownReady");
                    ok_ack("powerdown ready recorded", false)
                }
                Err(status) => err_ack(status, "powerdown inhibited in reverse"),
            },
            HalCommand::GuestHeartbeat { .. } => {
                if !self.is_authorized_primary_guest(client_id, peer_pid) {
                    err_ack(
                        AckStatus::BadRequest,
                        "guest heartbeat requires primary guest",
                    )
                } else {
                    if client_id != 0 && self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(client_id);
                    }
                    if peer_pid.is_some() && self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_last_heartbeat_ms = Some(now_ms);
                    ok_ack("heartbeat ok", false)
                }
            }
            HalCommand::SyncGuestStorage => {
                let durable = self.is_guest_storage_persistent();
                out.sync_guest_storage = durable;
                if durable {
                    ok_ack("guest storage synced", true)
                } else {
                    ok_ack("guest storage is volatile memory (not persisted)", false)
                }
            }
            HalCommand::RebootStock => {
                if !self.can_reboot_stock_available() {
                    self.flight.record(
                        now_ms,
                        "lifecycle",
                        "CmdRebootStock unsupported (no stock reboot path)",
                    );
                    return (
                        err_ack(
                            AckStatus::Unsupported,
                            "stock reboot unavailable: missing stock backup",
                        ),
                        out,
                    );
                }
                let block = self.reboot_stock_interlock(now_ms);
                if block == InterlockBlock::None {
                    self.flight.record(now_ms, "lifecycle", "CmdRebootStock ok");
                    out.request_reboot_stock = true;
                    ok_ack("rebooting to stock", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "reboot_stock blocked")
                }
            }
            HalCommand::EnterBootMenu => {
                if !self.can_reboot_stock_available() {
                    self.flight.record(
                        now_ms,
                        "lifecycle",
                        "CmdEnterBootMenu unsupported (no boot menu path)",
                    );
                    return (
                        err_ack(
                            AckStatus::Unsupported,
                            "boot menu unavailable: missing Path A boot-state or stock backup",
                        ),
                        out,
                    );
                }
                let block = self.reboot_stock_interlock(now_ms);
                if block == InterlockBlock::None {
                    self.flight
                        .record(now_ms, "lifecycle", "CmdEnterBootMenu ok");
                    out.sync_guest_storage = true;
                    self.request_or_arm_boot_menu(now_ms, &mut out);
                    ok_ack("entering boot menu", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "enter_boot_menu blocked")
                }
            }
            HalCommand::Uninstall => {
                if !self.can_two_stage_flash() {
                    let detail = if self.cfg.live_usb {
                        "uninstall unavailable in Live-USB Try mode"
                    } else {
                        "uninstall unavailable: Two-Stage /dev/mmcblk0p4 not installed"
                    };
                    self.flight.record(
                        now_ms,
                        "lifecycle",
                        &format!("CmdUninstall unsupported ({detail})"),
                    );
                    return (err_ack(AckStatus::Unsupported, detail), out);
                }
                let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
                if block == InterlockBlock::None {
                    self.flight.record(now_ms, "lifecycle", "CmdUninstall ok");
                    out.request_uninstall = true;
                    ok_ack("uninstall scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "uninstall blocked")
                }
            }
            HalCommand::UsbUpdate { mode } => {
                let Some(bundle) = self
                    .usb_bundle
                    .clone()
                    .filter(|b| b.present && !b.bundle_dir.is_empty())
                else {
                    return (
                        err_ack(AckStatus::BadRequest, "no verified usb bundle present"),
                        out,
                    );
                };
                if mode == UsbUpdateMode::Install {
                    if !self.can_two_stage_flash() {
                        let detail = if self.cfg.live_usb {
                            "usb install unavailable in Live-USB Try mode"
                        } else {
                            "usb install unavailable: Two-Stage /dev/mmcblk0p4 not installed"
                        };
                        self.flight.record(
                            now_ms,
                            "lifecycle",
                            &format!("CmdUsbUpdate(Install) unsupported ({detail})"),
                        );
                        return (err_ack(AckStatus::Unsupported, detail), out);
                    }
                    if !bundle.can_install {
                        self.flight.record(
                            now_ms,
                            "lifecycle",
                            "CmdUsbUpdate(Install) unsupported (bundle can_install=false)",
                        );
                        return (
                            err_ack(
                                AckStatus::Unsupported,
                                "usb bundle does not support install (try-only)",
                            ),
                            out,
                        );
                    }
                }
                let block = match mode {
                    UsbUpdateMode::Install => {
                        evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true)
                    }
                    UsbUpdateMode::Try => evaluate_usb_try_interlock(self.interlock_inputs(now_ms)),
                };
                if block == InterlockBlock::None {
                    self.flight
                        .record(now_ms, "lifecycle", &format!("CmdUsbUpdate({mode:?}) ok"));
                    out.request_usb_update = Some(UsbUpdateRequest { mode, bundle });
                    ok_ack("usb_update scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "usb_update blocked")
                }
            }
            HalCommand::DumpFlightRecorder => {
                let chunks = self.flight.dump_chunks(FLIGHT_RECORDER_CHUNK_BYTES);
                let total_chunks = chunks.len().min(u16::MAX as usize) as u16;
                let total_entries = self.flight.total_entries();
                let dropped_entries = self.flight.dropped_entries();
                for (idx, text) in chunks.into_iter().take(u16::MAX as usize).enumerate() {
                    out.unicast_events.push(HalEvent::FlightRecorder {
                        chunk_index: idx as u16,
                        total_chunks,
                        total_entries,
                        dropped_entries,
                        text,
                    });
                }
                ok_ack("flight recorder dumped", false)
            }
            HalCommand::CameraTestPattern { .. } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "blocked in reverse")
                } else if self.speed_kph_x10 > 0 {
                    err_ack(AckStatus::BlockedByInterlock, "blocked while moving")
                } else if !self.cfg.allow_sim_inject {
                    err_ack(AckStatus::DisabledByPolicy, "bench diagnostic only")
                } else {
                    ok_ack("test pattern toggled", false)
                }
            }
            HalCommand::SimInject(inj) => {
                if !self.cfg.allow_sim_inject {
                    err_ack(AckStatus::Unsupported, "sim_inject disabled on hardware")
                } else {
                    self.apply_sim_inject(inj, now_ms, &mut out);
                    ok_ack("sim injected", false)
                }
            }
        };

        (ack, out)
    }

    fn apply_sim_inject(&mut self, inj: SimInject, now_ms: u64, out: &mut EngineStepOutput) {
        match inj {
            SimInject::Reverse { engaged, source } => {
                match source {
                    ReverseSource::Gpio => {
                        self.dual_rev.set_gpio(engaged);
                    }
                    ReverseSource::Vip => {
                        self.dual_rev.set_vip(engaged);
                    }
                    ReverseSource::Sim => {
                        self.dual_rev.set_sim(engaged);
                    }
                }
                self.sync_reverse_change(now_ms, out);
            }
            SimInject::Acc { on, ignition } => {
                let was_acc = self.power.acc_on;
                let rev = self.dual_rev.is_effective_reverse();
                let acts = self.power.on_ignition(ignition, now_ms);
                self.apply_power_actions(acts, now_ms, out);
                let acts2 = self.power.on_acc_changed_with_reverse(on, now_ms, rev);
                self.apply_power_actions(acts2, now_ms, out);
                if was_acc && !self.power.acc_on {
                    self.clear_hud_for_safety("acc_off", now_ms, out);
                    self.hud_tx.on_power_sleep();
                } else if !was_acc && self.power.acc_on {
                    self.hud_tx.on_power_sleep();
                }
                if !was_acc && self.power.acc_on && self.backlight.on_acc_on(now_ms) {
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
                out.hal_events.push(self.power.to_hal_event(now_ms));
                out.hal_events.push(self.lifecycle_event(now_ms));
                self.evaluate_drm_failover(now_ms, out);
                self.vwm_allow.on_ignition_state(ignition);
                self.vwm_allow.on_acc_changed(self.power.acc_on, now_ms);
                self.recompute_all_warning_gates(now_ms, out);
            }
            SimInject::DoorUnlockWake => {
                let acts = self.power.on_door_unlock(now_ms);
                self.apply_power_actions(acts, now_ms, out);
                out.hal_events.push(HalEvent::DoorUnlockWake);
                out.hal_events.push(self.power.to_hal_event(now_ms));
            }
            SimInject::BatteryMv { mv } => {
                let rev = self.dual_rev.is_effective_reverse();
                let (accepted, acts) = self.power.on_battery_sample(mv, now_ms, rev);
                if accepted.is_some() {
                    self.apply_power_actions(acts, now_ms, out);
                }
                out.hal_events.push(self.power.to_hal_event(now_ms));
                out.hal_events.push(self.lifecycle_event(now_ms));
                self.evaluate_drm_failover(now_ms, out);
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
                self.parking_brake = parking_brake;
                out.hal_events.push(self.vehicle_event());
                out.hal_events.push(self.lifecycle_event(now_ms));
                self.evaluate_drm_failover(now_ms, out);
            }
            SimInject::Illumination {
                night_mode,
                dimmer_level,
            } => {
                if self
                    .backlight
                    .on_can_illumination(night_mode, dimmer_level, now_ms)
                {
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
                out.hal_events.push(self.vehicle_event());
            }
            SimInject::Input(mut ev) => {
                self.sim_input_seq = self.sim_input_seq.wrapping_add(1);
                ev.seq = self.sim_input_seq;
                if ev.ts_ms == 0 {
                    ev.ts_ms = now_ms as u32;
                }
                ev.flags |= INPUT_FLAG_SIM;
                self.process_input(ev, now_ms, out);
            }
            SimInject::Tuner {
                band,
                freq_khz,
                signal,
                stereo,
                station,
                radio_text,
            } => {
                self.tuner.band = band;
                self.tuner.freq_khz = freq_khz;
                self.tuner.signal = signal;
                self.tuner.stereo = stereo;
                self.tuner.station = station;
                self.tuner.radio_text = radio_text;
                out.hal_events.push(self.tuner.to_hal_event());
            }
            SimInject::AmpProfile { bose_amp } => {
                self.audio.set_bose_amp(bose_amp);
                out.broadcast_hello = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                if self.vehicle_capabilities.has_block(VEH_CAP_BLK_BF10) {
                    let prev = self.vehicle_capabilities;
                    self.vehicle_capabilities.amp_type = if bose_amp { 2 } else { 0 };
                    if bose_amp {
                        self.vehicle_capabilities.feature_flags |= VEH_CAP_FEAT_BOSE;
                    } else {
                        self.vehicle_capabilities.feature_flags &= !VEH_CAP_FEAT_BOSE;
                    }
                    if self.vehicle_capabilities != prev {
                        out.hal_events
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                }
            }
            SimInject::CameraSignal {
                signal,
                standard,
                power_good,
            } => {
                if signal == CameraSignalState::Locked && !self.camera_ever_detected {
                    self.camera_ever_detected = true;
                    out.persist_hw_prefs = true;
                }
                self.cam_signal = signal;
                self.cam_standard = standard;
                self.cam_power_good = power_good;
                out.hal_events.push(HalEvent::Camera {
                    signal,
                    standard,
                    power_good,
                });
                self.sync_camera_power(now_ms, out);
            }
            SimInject::TimeObservation(mut obs) => {
                if obs.observed_mono_ms == 0 {
                    obs.observed_mono_ms = now_ms;
                }
                out.hal_events.push(self.time_sources.record(obs));
            }
            SimInject::UsbBundle(info) => {
                self.apply_usb_bundle_changed(info.present.then_some(info), now_ms, out);
            }
            SimInject::Powertrain(delta) => {
                if delta.is_empty() {
                    self.powertrain = PowertrainTelemetry::default();
                } else {
                    self.powertrain.merge_from(&delta);
                }
                out.hal_events.push(HalEvent::Powertrain(self.powertrain));
            }
            SimInject::GnssFix(mut fix) => {
                if fix.observed_mono_ms == 0 {
                    fix.observed_mono_ms = now_ms;
                }
                self.last_gnss_fix = Some(fix.clone());
                out.hal_events.push(HalEvent::GnssFix(fix));
            }
            SimInject::EnergyEconomy(ev) => {
                let merged = self.eco.set_sim_eco(ev);
                if !merged.is_empty() {
                    out.hal_events.push(HalEvent::EnergyEconomy(merged));
                }
            }
            SimInject::Maintenance(ev) => {
                let merged = self.eco.set_sim_maint(ev);
                if !merged.is_empty() {
                    out.hal_events.push(HalEvent::Maintenance(merged));
                }
            }
            SimInject::KeylessAndDriver(ev) => {
                if ev.is_empty() {
                    self.keyless_driver = KeylessDriverEvent::default();
                } else {
                    self.keyless_driver.merge_from(&ev);
                    out.hal_events
                        .push(HalEvent::KeylessAndDriver(self.keyless_driver));
                }
            }
            SimInject::BodyLightingWipers(ev) => {
                if ev.is_empty() {
                    self.body_lighting_wipers = BodyLightingWipersEvent::default();
                    self.body_washer_fluid_raw = 0;
                    self.body_brake_fluid_raw = 0;
                    self.body_headlight_fault_raw = false;
                    self.body_oil_pressure_raw = 0;
                    self.body_washer_fluid_sim = 0;
                    self.body_brake_fluid_sim = 0;
                    self.body_headlight_fault_sim = false;
                    self.body_oil_pressure_sim = 0;
                    self.body_sim_source_mask = 0;
                    self.vwm_debounce.clear_body_faults();
                    self.rear_fog_0101 = false;
                    self.rear_fog_0122 = false;
                } else {
                    let rear_fog_in = (ev.exterior_lamp_mask & EXT_LAMP_REAR_FOG) != 0;
                    if (ev.valid_mask & BODY_VALID_DOORS) != 0 {
                        self.rear_fog_0122 = rear_fog_in;
                    }
                    if (ev.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 {
                        self.rear_fog_0101 = rear_fog_in;
                        if (ev.valid_mask & BODY_VALID_DOORS) == 0 && !rear_fog_in {
                            self.rear_fog_0122 = false;
                        }
                        self.body_washer_fluid_sim = ev.washer_fluid_level;
                        self.body_brake_fluid_sim = ev.brake_fluid_level;
                    }
                    if (ev.valid_mask & BODY_VALID_FBCM) != 0 {
                        self.body_headlight_fault_sim =
                            (ev.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0;
                        self.body_oil_pressure_sim = ev.oil_pressure_warn;
                    }
                    self.body_sim_source_mask |= ev.valid_mask;
                    self.body_lighting_wipers.merge_from(&ev);
                    if (self.body_lighting_wipers.valid_mask
                        & (BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS))
                        != 0
                    {
                        if self.rear_fog_0101 || self.rear_fog_0122 {
                            self.body_lighting_wipers.exterior_lamp_mask |= EXT_LAMP_REAR_FOG;
                        } else {
                            self.body_lighting_wipers.exterior_lamp_mask &= !EXT_LAMP_REAR_FOG;
                        }
                    }
                    self.recompute_body_faults_gated(now_ms);
                    out.hal_events
                        .push(HalEvent::BodyLightingWipers(self.body_lighting_wipers));
                }
            }
            SimInject::SafetyAndAdas(ev) => {
                if ev.is_empty() {
                    self.safety_adas = SafetyAdasEvent::default();
                    self.safety_adas_raw_faults = 0;
                    self.safety_adas_sim_faults = 0;
                    self.safety_adas_sim_source_mask = 0;
                    self.safety_tpms_display_raw = 0;
                    self.safety_tpms_display_sim = 0;
                    self.safety_tpms_lamp_raw = 0;
                    self.safety_tpms_lamp_sim = 0;
                    self.safety_tpms_buzzer_raw = 0;
                    self.safety_tpms_buzzer_sim = 0;
                    self.safety_scbs_on_off = None;
                    self.safety_ica_type = None;
                    self.vwm_debounce.clear_safety_adas();
                } else {
                    self.safety_adas_sim_source_mask |= ev.valid_mask;
                    if (ev.valid_mask & SAFETY_VALID_SCBS) != 0 {
                        self.safety_adas_sim_faults = (self.safety_adas_sim_faults
                            & !SAFETY_SCBS_FAULT_BITS)
                            | (ev.adas_fault_flags & SAFETY_SCBS_FAULT_BITS);
                    }
                    if (ev.valid_mask & SAFETY_VALID_SMARTBRAKE) != 0 {
                        self.safety_adas_sim_faults = (self.safety_adas_sim_faults
                            & !SAFETY_SMARTBRAKE_FAULT_BITS)
                            | (ev.adas_fault_flags & SAFETY_SMARTBRAKE_FAULT_BITS);
                    }
                    if (ev.valid_mask & SAFETY_VALID_CCM) != 0 {
                        self.safety_adas_sim_faults = (self.safety_adas_sim_faults
                            & !SAFETY_CCM_FAULT_BITS)
                            | (ev.adas_fault_flags & SAFETY_CCM_FAULT_BITS);
                    }
                    if (ev.valid_mask & SAFETY_VALID_TPMS) != 0 {
                        self.safety_tpms_display_sim = ev.tpms_display;
                        self.safety_tpms_lamp_sim = ev.tpms_lamp;
                        self.safety_tpms_buzzer_sim = ev.tpms_buzzer;
                    }
                    self.safety_adas.merge_from(&ev);
                    self.recompute_safety_adas_gated(now_ms);
                    out.hal_events
                        .push(HalEvent::SafetyAndAdas(self.safety_adas));
                }
            }
            SimInject::VehicleClock(mut ev) => {
                if ev.is_empty() {
                    self.vehicle_clock = VehicleClockEvent::default();
                    self.last_emitted_vehicle_clock = None;
                    self.last_vehicle_clock_emit_ms = None;
                    self.last_vehicle_clock_grt = None;
                    self.last_vehicle_clock_ig = None;
                    self.last_global_real_time_ds = None;
                } else {
                    let new_grt = ev.global_real_time_ds();
                    let new_ig = ev.ig_on_timer_s();
                    let new_pm = ev.power_mode_raw();
                    let has_valid_delta = new_grt.is_some() || new_ig.is_some() || new_pm.is_some();
                    if has_valid_delta {
                        if ev.observed_mono_ms == 0 {
                            ev.observed_mono_ms = now_ms;
                        }
                        self.vehicle_clock.merge_from(&ev);
                        if let Some(grt) = new_grt {
                            self.last_global_real_time_ds = Some((grt, ev.observed_mono_ms));
                            self.last_vehicle_clock_grt = Some((grt, ev.observed_mono_ms));
                        }
                        if let Some(ig_s) = new_ig {
                            self.last_vehicle_clock_ig = Some((ig_s, now_ms));
                        }
                        self.last_vehicle_clock_emit_ms = Some(now_ms);
                        self.last_emitted_vehicle_clock = Some(self.vehicle_clock);
                        out.hal_events
                            .push(HalEvent::VehicleClock(self.vehicle_clock));
                    }
                }
            }
            SimInject::VehicleCapabilities(ev) => {
                if ev.observed_blocks_mask == 0 {
                    self.vehicle_capabilities = VehicleCapabilitiesEvent::default();
                } else {
                    let mut probe = VehicleCapabilitiesEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.vehicle_capabilities.merge_from(&ev);
                        out.hal_events
                            .push(HalEvent::VehicleCapabilities(self.vehicle_capabilities));
                    }
                }
            }
            SimInject::ParkingSensors(ev) => {
                if ev.valid_mask == 0 {
                    self.parking_sensors = ParkingSensorsEvent::default();
                } else if !ev.is_empty() {
                    self.parking_sensors.merge_from(&ev);
                    out.hal_events
                        .push(HalEvent::ParkingSensors(self.parking_sensors));
                }
            }
            SimInject::VehicleDynamics(ev) => {
                if ev.valid_mask == 0 {
                    self.vehicle_dynamics = VehicleDynamicsEvent::default();
                    self.last_emitted_vehicle_dynamics = None;
                    self.last_vehicle_dynamics_emit_ms = None;
                    self.vehicle_dynamics_ever_valid_mask = 0;
                } else if ev.has_any_valid_sensor() {
                    self.vehicle_dynamics.merge_from(&ev);
                    self.vehicle_dynamics_ever_valid_mask |= self.vehicle_dynamics.valid_mask;
                    self.last_emitted_vehicle_dynamics = Some(self.vehicle_dynamics);
                    self.last_vehicle_dynamics_emit_ms = Some(now_ms);
                    out.hal_events
                        .push(HalEvent::VehicleDynamics(self.vehicle_dynamics));
                }
            }
            SimInject::HudStatus(ev) => {
                let prev_hud_caps = (
                    self.has_hud_hello(),
                    self.oem.policy.hud_support,
                    self.oem.policy.hud_live_tx,
                );
                if ev.valid_mask == 0 {
                    self.hud_status = HudStatusEvent::default();
                    self.hud_equipped = None;
                    self.hud_active = None;
                    self.hud_type = None;
                    self.hud_type_sim_override = None;
                    self.hud_tsr_mode = None;
                    self.hud_tsr_status = None;
                    self.oem.release_hud_owner();
                    self.hud_nav_owner_client_id = None;
                    self.oem.policy.hud_support = self.cfg.oem_policy.hud_support;
                    self.oem.policy.hud_live_tx = self.cfg.oem_policy.hud_live_tx;
                    self.oem.settings.reset_hud_type_for_sim();
                    let hud_effective = self.oem.policy.hud_support == CapabilitySupport::Verified;
                    let vs_hud = self.oem.sync_hud_settings(hud_effective, None, now_ms);
                    if vs_hud.hello_changed
                        || (
                            self.has_hud_hello(),
                            self.oem.policy.hud_support,
                            self.oem.policy.hud_live_tx,
                        ) != prev_hud_caps
                    {
                        out.broadcast_hello = true;
                    }
                    out.hal_events.extend(vs_hud.events);
                } else {
                    let mut probe = HudStatusEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.hud_status.merge_from(&ev);
                        if (probe.valid_mask & HUD_VALID_ACTIVE) != 0 {
                            self.hud_active = Some(probe.active != 0);
                        }
                        if (probe.valid_mask & HUD_VALID_TYPE) != 0 {
                            self.hud_type_sim_override = Some(probe.hud_type);
                            self.hud_type = match probe.hud_type {
                                HUD_TYPE_NONE => None,
                                HUD_TYPE_MONO_COMBINER => Some(0),
                                HUD_TYPE_COLOR_COMBINER => Some(1),
                                HUD_TYPE_J78_WINDSHIELD => Some(2),
                                _ => None,
                            };
                            if self.hud_type.is_none() {
                                self.oem.settings.reset_hud_type_for_sim();
                            }
                        }
                        if (probe.valid_mask & HUD_VALID_EQUIPPED) != 0 {
                            let eq = probe.equipped != 0;
                            self.hud_equipped = Some(eq);
                            if eq {
                                self.oem.policy.hud_support = CapabilitySupport::Verified;
                                self.oem.policy.hud_live_tx = true;
                                if (probe.valid_mask & HUD_VALID_TYPE) == 0
                                    && self.hud_status.hud_type() == Some(HUD_TYPE_NONE)
                                {
                                    self.hud_type_sim_override = None;
                                    self.hud_status.valid_mask &= !HUD_VALID_TYPE;
                                }
                            } else {
                                if (probe.valid_mask & HUD_VALID_TYPE) == 0 {
                                    self.hud_type = None;
                                    self.hud_type_sim_override = Some(HUD_TYPE_NONE);
                                    self.oem.settings.reset_hud_type_for_sim();
                                    self.hud_status.valid_mask |= HUD_VALID_TYPE;
                                    self.hud_status.hud_type = HUD_TYPE_NONE;
                                }
                                if (probe.valid_mask & HUD_VALID_ACTIVE) == 0
                                    && self.hud_active == Some(true)
                                {
                                    self.hud_active = Some(false);
                                    if (self.hud_status.valid_mask & HUD_VALID_ACTIVE) != 0 {
                                        self.hud_status.active = 0;
                                    }
                                }
                                if !self.cfg.hud_live_tx_forced {
                                    self.oem.policy.hud_support = CapabilitySupport::Unsupported;
                                    self.oem.policy.hud_live_tx = false;
                                    if (probe.valid_mask & HUD_VALID_OWNER) == 0 {
                                        self.oem.release_hud_owner();
                                        self.hud_nav_owner_client_id = None;
                                        if (self.hud_status.valid_mask & HUD_VALID_OWNER) != 0 {
                                            self.hud_status.owner = HUD_OWNER_NONE;
                                        }
                                    }
                                }
                            }
                        }
                        if (probe.valid_mask & HUD_VALID_TSR) != 0 {
                            self.hud_tsr_mode = Some(probe.tsr_mode);
                            self.hud_tsr_status = Some(probe.tsr_status);
                        }
                        if (probe.valid_mask & HUD_VALID_OWNER) != 0 {
                            self.oem
                                .set_hud_owner_for_sim(self.hud_status.guidance_owner());
                            self.hud_nav_owner_client_id = None;
                        }
                        if (probe.valid_mask & (HUD_VALID_EQUIPPED | HUD_VALID_TYPE)) != 0 {
                            let hud_effective =
                                self.oem.policy.hud_support == CapabilitySupport::Verified;
                            let vs_hud =
                                self.oem
                                    .sync_hud_settings(hud_effective, self.hud_type, now_ms);
                            if vs_hud.hello_changed
                                || (
                                    self.has_hud_hello(),
                                    self.oem.policy.hud_support,
                                    self.oem.policy.hud_live_tx,
                                ) != prev_hud_caps
                            {
                                out.broadcast_hello = true;
                            }
                            out.hal_events.extend(vs_hud.events);
                        }
                        out.hal_events.push(HalEvent::HudStatus(self.hud_status));
                    }
                }
            }
            SimInject::VehicleWarnings(ev) => {
                if ev.valid_mask == 0 {
                    self.vehicle_warnings = VehicleWarningsEvent::default();
                    self.vehicle_warnings_raw = VehicleWarningsEvent::default();
                    self.vehicle_warnings_sim = VehicleWarningsEvent::default();
                    self.vehicle_warnings_sim_override_mask = 0;
                    self.vwm_debounce.clear_vehicle_warnings();
                } else {
                    let mut probe = VehicleWarningsEvent::default();
                    probe.merge_from(&ev);
                    if !probe.is_empty() {
                        self.vehicle_warnings_sim_override_mask |= probe.valid_mask;
                        self.vehicle_warnings_sim.merge_from(&ev);
                        self.vehicle_warnings = self.build_effective_vehicle_warnings(now_ms);
                        out.hal_events
                            .push(HalEvent::VehicleWarnings(self.vehicle_warnings));
                    }
                }
            }
            SimInject::BtSsp {
                address,
                name,
                passkey,
                clear,
            } => {
                if clear {
                    out.hal_events.push(HalEvent::BtSspCleared);
                } else {
                    out.hal_events.push(HalEvent::BtSspRequest {
                        address,
                        name,
                        passkey,
                    });
                }
            }
            SimInject::BtDevices(devices) => {
                self.bt_devices = devices;
                out.hal_events.push(self.bluetooth_event());
            }
        }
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

    #[test]
    fn real_hardware_engine_rejects_sim_inject_fail_closed() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let (ack, out) = eng.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
            100,
        );
        assert_eq!(ack.status, AckStatus::Unsupported);
        assert!(out.hal_events.is_empty());
        assert!(!eng.snapshot(100).is_reverse());
    }

    #[test]
    fn crash_proof_drm_failover_activates_on_guest_disconnect_in_reverse_and_yields_on_claim() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        let _ = eng.on_guest_count_changed(1, 100);
        let _ = eng.handle_command(HalCommand::GuestHeartbeat { seq: 1 }, 100);
        let _ = eng.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            }),
            200,
        );
        assert!(eng.snapshot(200).is_reverse());
        assert!(!eng.snapshot(200).is_drm_failover());

        let out = eng.on_guest_count_changed(0, 250);
        assert_eq!(out.drm_failover_changed, Some(true));
        assert!(eng.snapshot(250).is_drm_failover());

        let _ = eng.on_guest_count_changed(1, 400);
        let (ack, claim_out) = eng.handle_command(HalCommand::ClaimDrmMaster, 405);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(claim_out.drm_failover_changed, Some(false));
        assert!(!eng.snapshot(405).is_drm_failover());
    }

    #[test]
    fn vip_alive_and_battery_mv_clear_stale_vip_and_low_battery_interlocks() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: false,
            stock_backup_verified: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        // Before any VIP frame arrives, Lifecycle must fail-closed with StaleVip.
        assert!(matches!(
            eng.lifecycle_event(100),
            HalEvent::Lifecycle {
                can_reboot_stock: false,
                interlock_block: InterlockBlock::StaleVip,
                ..
            }
        ));

        // First VIP ACK clears StaleVip immediately and transitions flash block to LowBattery.
        let out_alive = eng.on_bus_alive(200);
        assert!(out_alive.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: false,
                interlock_block: InterlockBlock::LowBattery,
                ..
            }
        )));

        // Valid ATOD battery voltage clears LowBattery and updates state.shm.battery_mv.
        let out_bat = eng.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 250);
        assert_eq!(eng.snapshot(250).battery_mv, 13_796);
        assert!(out_bat.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: true,
                interlock_block: InterlockBlock::None,
                ..
            }
        )));

        // When BatteryMv arrives as the very first VIP event on a stale engine, emit ONE
        // deduplicated HalEvent::Lifecycle (InterlockBlock::None) — never a stale LowBattery first!
        let mut fresh = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                stock_backup_verified: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let first_bat = fresh.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 300);
        let lc_events: Vec<&HalEvent> = first_bat
            .hal_events
            .iter()
            .filter(|e| matches!(e, HalEvent::Lifecycle { .. }))
            .collect();
        assert_eq!(lc_events.len(), 1);
        assert!(matches!(
            lc_events[0],
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: true,
                interlock_block: InterlockBlock::None,
                ..
            }
        ));
    }

    #[test]
    fn lvds_pwm_stays_dark_until_guest_ready_or_drm_failover_and_requests_post_drm_wake() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        // Before CmdGuestReady (and !drm_failover): LVDS stays dark (0) even though backlight
        // target is non-zero -> prevents pre-Frame-0 flash and premature Display MCU wake!
        assert!(eng.desired_backlight_pwm() > 0);
        assert!(!eng.is_display_modeset_ready());
        assert_eq!(eng.effective_lvds_pwm(), 0);

        // Brightness commands before GuestReady update backlight policy but keep LVDS dark (0).
        let (ack_b, b_out) = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 50);
        assert_eq!(ack_b.status, AckStatus::Ok);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert_eq!(b_out.desired_pwm, Some(0));

        // On CmdGuestReady (after Guest drmModeSetCrtc + Frame 0 flip), LVDS unlocks to target PWM
        // and explicitly requests post-DRM cold wake!
        let (ack_r, ready_out) = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 100);
        assert_eq!(ack_r.status, AckStatus::Ok);
        assert!(eng.is_display_modeset_ready());
        assert!(ready_out.lvds_wake_requested);
        assert_eq!(ready_out.healthy_file_state, Some(true));
        assert!(eng.snapshot(100).is_guest_ready());
        let target_pwm = eng.desired_backlight_pwm();
        assert!(target_pwm > 0);
        assert_eq!(eng.effective_lvds_pwm(), target_pwm);
        assert_eq!(ready_out.desired_pwm, Some(target_pwm));

        // Cold-boot Reverse failover with no Guest ALSO unlocks LVDS PWM for FMVSS 111!
        let mut cold_rev = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert_eq!(cold_rev.effective_lvds_pwm(), 0);
        let rev_out = cold_rev.on_gpio43_edge(true, 10);
        assert_eq!(rev_out.drm_failover_changed, Some(true));
        assert!(cold_rev.is_display_modeset_ready());
        assert!(cold_rev.effective_lvds_pwm() > 0);
        assert_eq!(rev_out.desired_pwm, Some(cold_rev.effective_lvds_pwm()));
    }

    #[test]
    fn fork_b_radio_coex_single_writer_and_unconditional_bt_pairing_override() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        assert!(!eng.effective_wifi_priority());

        // Guest requests Wi-Fi priority -> bt_coex_state = 0
        let (ack1, out1) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            100,
        );
        assert_eq!(ack1.status, AckStatus::Ok);
        assert_eq!(out1.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());

        // BtStartPairing unconditionally overrides coex back to bt_coex_state = 1!
        let (ack2, out2) = eng.handle_command(HalCommand::BtStartPairing, 200);
        assert_eq!(ack2.status, AckStatus::Ok);
        assert_eq!(out2.radio_coex_wifi_priority, Some(false));
        assert!(!eng.effective_wifi_priority());
        assert!(eng.snapshot(200).is_bt_pairing_active());

        // Even if Guest re-requests wifi_priority=true during pairing, override holds!
        let (ack3, out3) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            300,
        );
        assert_eq!(ack3.status, AckStatus::Ok);
        assert_eq!(out3.radio_coex_wifi_priority, None);
        assert!(!eng.effective_wifi_priority());

        // Cancelling pairing cleanly restores requested wifi_priority=true!
        let (ack4, out4) = eng.handle_command(HalCommand::BtCancelPairing, 400);
        assert_eq!(ack4.status, AckStatus::Ok);
        assert_eq!(out4.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(!eng.snapshot(400).is_bt_pairing_active());
    }

    #[test]
    fn fork_c_cap_reverse_render_zero_cooperative_yield_and_150ms_eviction() {
        // A. Cooperative CAP_REVERSE_RENDER=0 Guest yields DRM master in < 5 ms and recovers on exit
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let _ = eng.on_guest_count_changed(1, 50);
        let peer_pid = unsafe { libc::getpid() } + 10_000;
        let (ack, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(peer_pid),
            1,
            100,
        );
        assert_eq!(ack.status, AckStatus::Ok);

        // Engage Reverse -> emits EvtYieldDrmMaster(Reverse, 150ms), does NOT evict immediately
        let out_rev = eng.on_gpio43_edge(true, 1_000);
        assert!(out_rev.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150
            }
        )));
        assert_eq!(out_rev.evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Guest confirms CmdDrmYielded at +4 ms -> ReverseCamera failover arms cleanly!
        let (yack, yout) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer_pid), 1, 1_004);
        assert_eq!(yack.status, AckStatus::Ok);
        assert_eq!(yout.evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
        assert!(eng.snapshot(1_004).is_drm_failover());

        // Reverse exits -> drm_failover disarms so Guest regains DRM master!
        let out_exit = eng.on_gpio43_edge(false, 4_000);
        assert_eq!(out_exit.drm_failover_changed, Some(false));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // B. Unresponsive CAP_REVERSE_RENDER=0 Guest evicted via SO_PEERCRED at 150 ms
        let rev2 = Arc::new(DualSourceReverse::new());
        let mut eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
        let _ = eng2.on_guest_count_changed(1, 50);
        let _ = eng2.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(peer_pid),
            1,
            100,
        );
        let _ = eng2.on_gpio43_edge(true, 1_000);
        assert_eq!(eng2.tick(1_149).evict_guest_pid, None);
        let evict = eng2.tick(1_150);
        assert_eq!(evict.evict_guest_pid, Some(peer_pid));
        assert_eq!(evict.healthy_file_state, Some(false));
        assert_eq!(eng2.drm_failover_mode(), DrmFailoverMode::ReverseCamera);

        // C. Safety guard: PID <= 1 and own PID are NEVER populated in evict_guest_pid!
        let own_pid = unsafe { libc::getpid() };
        for unsafe_pid in [1, own_pid] {
            let mut safe_eng =
                MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
            let _ = safe_eng.on_guest_count_changed(1, 10);
            let _ = safe_eng.handle_command_from_peer(
                HalCommand::GuestReady { caps: 0 },
                Some(unsafe_pid),
                1,
                20,
            );
            let _ = safe_eng.on_gpio43_edge(true, 100);
            let t = safe_eng.tick(260);
            assert_eq!(t.evict_guest_pid, None);
            assert_eq!(safe_eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
        }
    }

    #[test]
    fn cap_reverse_render_one_gives_true_zero_interference_across_crash_until_re_enabled() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let peer1 = unsafe { libc::getpid() } + 20_001;
        let peer2 = peer1 + 1;

        let _ = eng.on_guest_count_changed(1, 50);
        let _ = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer1),
            1,
            100,
        );
        assert!(eng.is_reverse_render_opt_out());

        // 1. Reverse engages -> NO EvtYieldDrmMaster, NO watchdog eviction, NO DRM failover!
        let out_rev = eng.on_gpio43_edge(true, 1_000);
        assert!(!out_rev
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::YieldDrmMaster { .. })));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert_eq!(eng.tick(10_000).evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // 2. Guest crashes/disconnects during Reverse -> clears healthy & guest_ready,
        //    but stays TRUE ZERO-INTERFERENCE (`drm_failover_mode == Off`, never claims DRM!).
        let crash = eng.on_peer_disconnected(1, true, false, 0, 12_000);
        assert_eq!(crash.healthy_file_state, Some(false));
        assert!(!eng.is_guest_ready());
        assert!(eng.is_reverse_render_opt_out());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(!eng.snapshot(12_000).is_drm_failover());
        assert_eq!(eng.tick(20_000).evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Even toggling Reverse off -> on while 0 Guests are connected keeps zero interference!
        let _ = eng.on_gpio43_edge(false, 21_000);
        let _ = eng.on_gpio43_edge(true, 22_000);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // 3. Respawned Guest reconnects with CAP_REVERSE_RENDER=1 -> still zero interference!
        let _ = eng.on_guest_count_changed(1, 23_000);
        let (_, ready_out) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer2),
            2,
            23_500,
        );
        assert_eq!(ready_out.healthy_file_state, Some(true));
        assert_eq!(eng.tick(30_000).evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // 4. Explicit `CmdGuestReady { caps: 0 }` clears opt-out and immediately re-enables
        //    safe-by-default cooperative DRM yield (`EvtYieldDrmMaster`, 150 ms)!
        let (_, reenable_out) = eng.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(peer2),
            2,
            31_000,
        );
        assert!(!eng.is_reverse_render_opt_out());
        assert!(reenable_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150
            }
        )));
        let (_, y_out) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 2, 31_010);
        assert_eq!(
            y_out.drm_failover_mode,
            Some(DrmFailoverMode::ReverseCamera)
        );
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }

    #[test]
    fn gpio43_reverse_release_logs_source_gpio_in_flight_recorder_and_hal_event() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        let enter = eng.on_gpio43_edge(true, 1_000);
        assert!(enter.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Gpio
            }
        )));

        let exit = eng.on_gpio43_edge(false, 2_000);
        assert!(exit.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Reverse {
                engaged: false,
                source: ReverseSource::Gpio
            }
        )));

        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 2_001);
        let log: String = dump
            .unicast_events
            .into_iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            log.contains("[reverse] engaged=true source=Gpio"),
            "flight log:\n{log}"
        );
        assert!(
            log.contains("[reverse] engaged=false source=Gpio"),
            "GPIO43 release must log source=Gpio (not source=Sim):\n{log}"
        );
        assert!(
            !log.contains("engaged=false source=Sim"),
            "flight log:\n{log}"
        );
    }

    #[test]
    fn non_primary_peer_cannot_forge_drm_yield_or_heartbeat() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let peer1 = unsafe { libc::getpid() } + 10_200;
        let peer2 = peer1 + 1;

        let _ = eng.on_guest_count_changed(2, 50);
        let (ack_ready, _) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(peer1), 1, 100);
        assert_eq!(ack_ready.status, AckStatus::Ok);
        let (hb1, _) = eng.handle_command_from_peer(
            HalCommand::GuestHeartbeat { seq: 1 },
            Some(peer1),
            1,
            150,
        );
        assert_eq!(hb1.status, AckStatus::Ok);

        // Engage Reverse -> emits EvtYieldDrmMaster(150ms) for caps=0 Guest
        let _ = eng.on_gpio43_edge(true, 1_000);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Second client (client_id=2, peer_pid=peer2) MUST NOT be able to forge DrmYielded or GuestHeartbeat!
        let (yield_spoof, yield_out) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 2, 1_050);
        assert_eq!(yield_spoof.status, AckStatus::BadRequest);
        assert_eq!(yield_out.drm_failover_mode, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Even matching client_id with a different SO_PEERCRED PID MUST fail closed!
        let (pid_spoof, _) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 1, 1_070);
        assert_eq!(pid_spoof.status, AckStatus::BadRequest);

        let (hb_spoof, _) = eng.handle_command_from_peer(
            HalCommand::GuestHeartbeat { seq: 99 },
            Some(peer2),
            2,
            1_100,
        );
        assert_eq!(hb_spoof.status, AckStatus::BadRequest);

        // Because every spoofed DrmYielded was rejected, unresponsive primary Guest peer1 MUST
        // still be evicted on exact 150 ms cooperative yield deadline (t = 1_150)!
        let evict = eng.tick(1_150);
        assert_eq!(evict.evict_guest_pid, Some(peer1));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }

    #[test]
    fn crash_loop_recovery_banner_arms_after_three_unready_crashes_and_yields_to_reverse_and_ready()
    {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // 2 crashes without CmdGuestReady -> still Off
        for cid in 1..=2u64 {
            let _ = eng.on_guest_count_changed(1, cid * 100);
            let out = eng.on_peer_disconnected(cid, true, false, 0, cid * 100 + 20);
            assert_eq!(out.drm_failover_mode, None);
            assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        }

        // 3rd crash without CmdGuestReady -> CrashLoopBanner(3) arms + unlocks LVDS PWM!
        let _ = eng.on_guest_count_changed(1, 300);
        let out3 = eng.on_peer_disconnected(3, false, false, 0, 320);
        assert_eq!(
            out3.drm_failover_mode,
            Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
        );
        assert!(eng.snapshot(320).is_crash_recovery());
        assert!(eng.snapshot(320).is_drm_failover());
        assert!(eng.effective_lvds_pwm() > 0);

        // Shifting into Reverse immediately upgrades CrashLoopBanner -> ReverseCamera!
        let out_rev = eng.on_gpio43_edge(true, 400);
        assert_eq!(
            out_rev.drm_failover_mode,
            Some(DrmFailoverMode::ReverseCamera)
        );
        let out_exit = eng.on_gpio43_edge(false, 500);
        assert_eq!(
            out_exit.drm_failover_mode,
            Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
        );

        // Recovered Guest sends CmdGuestReady -> clears CrashLoopBanner and resets crash counter!
        let _ = eng.on_guest_count_changed(1, 600);
        let (_, ready_out) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, None, 4, 620);
        assert_eq!(ready_out.drm_failover_mode, Some(DrmFailoverMode::Off));
        assert!(!eng.snapshot(620).is_crash_recovery());
    }

    #[test]
    fn night_trim_step_stock_curve_and_hw_prefs_persistence_hydrate_on_reboot() {
        let dir = std::env::temp_dir().join(format!("mzd-eng-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs_path = dir.join("hw-prefs.cfg");

        let cfg = EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg.clone(), Arc::new(DualSourceReverse::new()));
        let _ = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 10);

        // Set Day brightness = 80%, then switch to Night mode and set NightTrimStep = -5 (exact 10 PWM)
        let _ = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 20);
        assert_eq!(eng.backlight.day_percent(), 80);

        let (ack_nt, out_nt) = eng.handle_command(HalCommand::SetNightTrimStep { step: -5 }, 30);
        assert_eq!(ack_nt.status, AckStatus::Ok);
        assert!(out_nt.persist_hw_prefs);
        // Day brightness must stay untouched!
        assert_eq!(eng.backlight.day_percent(), 80);

        let _ = eng.handle_command(
            HalCommand::SetNightMode {
                mode: mzd_protocol::NightModePolicy::Night,
            },
            40,
        );
        // Stock 74.00.324A Night step -5 == exact 10 PWM (lowest flicker-free LED duty, NOT 0 off!)
        assert_eq!(
            eng.effective_lvds_pwm(),
            crate::backlight::STOCK_NIGHT_CURVE[0]
        );
        assert_eq!(eng.effective_lvds_pwm(), 10);

        // Out-of-range night trim step rejected fail-closed!
        let (bad_ack, _) = eng.handle_command(HalCommand::SetNightTrimStep { step: -6 }, 50);
        assert_eq!(bad_ack.status, AckStatus::InvalidValue);

        let _ = eng.handle_command(
            HalCommand::SetVolume {
                level: 33,
                stream: Some(AudioStream::Media),
            },
            60,
        );
        eng.export_hw_prefs()
            .save_file_atomic(&prefs_path)
            .expect("save prefs");

        // Fresh engine cold boot hydrates persisted night mode, night trim, day %, & volume!
        let eng2 = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        assert_eq!(eng2.backlight.day_percent(), 80);
        assert_eq!(eng2.backlight.night_trim_step(), Some(-5));
        assert!(eng2.backlight.effective_night_mode());
        assert_eq!(eng2.audio.media_volume(), 33);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_usb_bundle() -> UsbBundleInfo {
        UsbBundleInfo {
            present: true,
            can_install: true,
            has_initramfs: true,
            schema: 1,
            kernel_bytes: 4_123_456,
            initramfs_bytes: 5_123_456,
            total_bytes: 9_292_590,
            name: "Greenlight OS 0.4.0".to_owned(),
            version: "0.4.0".to_owned(),
            board: "mazda-gen1-imx6q".to_owned(),
            sha256: "a".repeat(64),
            bundle_dir: "/run/mzd/usb-bundle/sda1".to_owned(),
        }
    }

    #[test]
    fn usb_bundle_default_guest_cooperative_prompt_keys_and_reverse_preemption() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);
        let _ = eng.on_guest_count_changed(1, 100);
        let (ack, _) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 100);
        assert_eq!(ack.status, AckStatus::Ok);

        // Insert verified USB OS bundle -> EvtUsbBundleReady + EvtYieldDrmMaster(BootPrompt, 500ms).
        let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
        assert!(out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::UsbBundleReady(b) if b.present && b.name == "Greenlight OS 0.4.0")));
        assert!(out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::BootPrompt,
                deadline_ms: 500
            }
        )));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(eng.next_poll_timeout_ms(210) <= 20);

        // Cooperative Guest sends CmdDrmYielded -> BootPrompt activates immediately.
        let (ack, y_out) = eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 250);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(y_out.drm_failover_mode, Some(DrmFailoverMode::BootPrompt));
        assert!(eng.snapshot(250).is_drm_failover());

        // Commander input is forwarded as exact 1-byte ASCII tokens and NOT leaked to input.sock;
        // Volume knob continues operating below the API!
        let mut key_out = EngineStepOutput::default();
        eng.process_input(
            MzdInputEvent::rotary(260, RotaryId::Commander, 2, 1),
            260,
            &mut key_out,
        );
        eng.process_input(
            MzdInputEvent::button(265, CarKey::CommanderPush, true, 2),
            265,
            &mut key_out,
        );
        eng.process_input(
            MzdInputEvent::button(270, CarKey::CommanderPush, false, 3),
            270,
            &mut key_out,
        );
        eng.process_input(
            MzdInputEvent::button(275, CarKey::Back, true, 4),
            275,
            &mut key_out,
        );
        assert_eq!(key_out.boot_prompt_keys, b"++pob");
        assert!(
            key_out.input_events.is_empty(),
            "BootPrompt must not leak Commander keys to hidden Guest"
        );

        let mut vol_out = EngineStepOutput::default();
        eng.process_input(
            MzdInputEvent::rotary(280, RotaryId::Volume, 1, 5),
            280,
            &mut vol_out,
        );
        assert!(vol_out.boot_prompt_keys.is_empty());
        assert!(vol_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::VolumeUi(_))));

        // Reverse engages during BootPrompt -> instant 0 ms transition BootPrompt -> ReverseCamera!
        let rev_out = eng.on_gpio43_edge(true, 300);
        assert_eq!(
            rev_out.drm_failover_mode,
            Some(DrmFailoverMode::ReverseCamera)
        );
        assert!(rev_out.evict_guest_pid.is_none());

        // Exiting Reverse returns cleanly to Off without re-popping the preempted bundle!
        let exit_out = eng.on_gpio43_edge(false, 400);
        assert_eq!(exit_out.drm_failover_mode, Some(DrmFailoverMode::Off));
        assert!(!eng.snapshot(400).is_drm_failover());
    }

    #[test]
    fn usb_bundle_uncooperative_guest_timeout_is_strictly_non_lethal() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let _ = eng.on_guest_count_changed(1, 100);
        let _ =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(7777), 1, 100);

        let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
        assert!(out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::BootPrompt,
                deadline_ms: 500
            }
        )));

        // Guest ignores EvtYieldDrmMaster(BootPrompt) well past 500 ms -> NEVER SIGKILL, NEVER clear healthy!
        let t_out = eng.tick(750);
        assert!(
            t_out.evict_guest_pid.is_none(),
            "BootPrompt timeout MUST NEVER kill Guest"
        );
        assert!(
            t_out.healthy_file_state.is_none(),
            "BootPrompt timeout MUST NEVER remove /run/mzd/healthy"
        );
        assert!(eng.is_guest_ready());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(!eng.snapshot(750).is_drm_failover());

        // Subsequent ticks do NOT spam EvtYieldDrmMaster again for the same insertion.
        let t_out2 = eng.tick(1_500);
        assert!(t_out2
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::YieldDrmMaster { .. })));
    }

    #[test]
    fn guest_cap_boot_ui_zero_interference_and_usb_update_modes() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            stock_backup_verified: false, // No internal backup -> Try allowed, Install blocked!
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);
        let _ = eng.on_guest_count_changed(1, 100);
        let _ = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_BOOT_UI,
            },
            Some(8888),
            1,
            100,
        );
        assert!(eng.is_boot_ui_opt_out());

        // Before bundle inserted -> CmdUsbUpdate rejects with BadRequest.
        let (no_bundle_ack, _) = eng.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Try,
            },
            150,
        );
        assert_eq!(no_bundle_ack.status, AckStatus::BadRequest);

        // Insert bundle -> EvtUsbBundleReady delivered with ZERO EvtYieldDrmMaster and ZERO DRM failover!
        let out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
        assert!(out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::UsbBundleReady(b) if b.present)));
        assert!(out
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::YieldDrmMaster { .. })));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Try mode works even without stock_backup_verified or 11.0V flash gate!
        let (try_ack, try_out) = eng.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Try,
            },
            250,
        );
        assert_eq!(try_ack.status, AckStatus::Ok);
        assert_eq!(
            try_out.request_usb_update.as_ref().map(|r| r.mode),
            Some(UsbUpdateMode::Try)
        );

        // Install mode requires full flash interlock (11.0V + verified stock backup).
        let (inst_blk, inst_out) = eng.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
            260,
        );
        assert_eq!(inst_blk.status, AckStatus::BlockedByInterlock);
        assert!(inst_out.request_usb_update.is_none());

        eng.set_stock_backup_verified(true);
        let _ = eng.handle_command(
            HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
            270,
        );
        let (inst_ok, inst_ok_out) = eng.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
            280,
        );
        assert_eq!(inst_ok.status, AckStatus::Ok);
        assert_eq!(
            inst_ok_out.request_usb_update.as_ref().map(|r| r.mode),
            Some(UsbUpdateMode::Install)
        );
    }

    #[test]
    fn early_boot_back_triggers_menu_once_and_retired_back_nav_never_reboots() {
        // 1. Cooperative Guest ready before 4 s: Back held 1.2 s emits EvtYieldDrmMaster(Recovery, 150 ms),
        //    waits for CmdDrmYielded, sets DRM_FAILOVER=1 + request_boot_menu, and restores cleanly on finish.
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = eng.on_guest_count_changed(1, 100);
        let _ =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 1_500);
        let mut out = EngineStepOutput::default();
        eng.process_input(
            MzdInputEvent::button(2_000, CarKey::Back, true, 1),
            2_000,
            &mut out,
        );
        assert!(
            !out.request_boot_menu,
            "brief press must not trigger immediately"
        );
        assert!(!eng.tick(3_199).request_boot_menu);
        let hold_out = eng.tick(3_200);
        assert!(
            !hold_out.request_boot_menu,
            "must yield Guest DRM before launching menu"
        );
        assert!(eng.is_boot_menu_yield_pending());
        assert!(hold_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Recovery,
                deadline_ms: 150,
            }
        )));
        let (ack, yield_out) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 3_240);
        assert_eq!(ack.status, AckStatus::Ok);
        assert!(yield_out.request_boot_menu);
        assert!(eng.is_drm_failover_active());
        assert!(eng.is_guest_ready(), "cooperative Guest stays alive");
        let done_out = eng.finish_boot_menu_handover(3_500);
        assert!(!eng.is_drm_failover_active());
        assert_eq!(done_out.drm_failover_changed, Some(false));
        assert!(!eng.tick(3_800).request_boot_menu, "must fire at most once");

        // 2. Frozen/uncooperative Guest ignoring EvtYieldDrmMaster(Recovery) past 150 ms is evicted
        //    so mzd-boot menu gets DRM master even when the Guest hangs!
        let mut eng_frozen =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = eng_frozen.on_guest_count_changed(1, 100);
        let _ = eng_frozen.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(9876),
            1,
            500,
        );
        let mut f_out = EngineStepOutput::default();
        eng_frozen.process_input(
            MzdInputEvent::button(1_000, CarKey::Back, true, 1),
            1_000,
            &mut f_out,
        );
        let armed = eng_frozen.tick(2_200);
        assert!(!armed.request_boot_menu);
        assert!(eng_frozen.is_boot_menu_yield_pending());
        let evicted = eng_frozen.tick(2_350);
        assert!(evicted.request_boot_menu);
        assert_eq!(evicted.evict_guest_pid, Some(9876));
        assert_eq!(evicted.healthy_file_state, Some(false));
        assert!(!eng_frozen.is_guest_ready());
        assert!(eng_frozen.is_drm_failover_active());

        // 3. Zero Guests connected: Back held 1.2 s triggers mzd-boot menu immediately without yield wait.
        let mut eng_empty =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let mut e_out = EngineStepOutput::default();
        eng_empty.process_input(
            MzdInputEvent::button(500, CarKey::Back, true, 1),
            500,
            &mut e_out,
        );
        let empty_fire = eng_empty.tick(1_700);
        assert!(empty_fire.request_boot_menu);
        assert!(eng_empty.is_drm_failover_active());

        // 4. After the 4 s early-boot window expires, holding Back + Nav for 6+ seconds MUST NOT
        //    trigger either RebootStock or boot menu!
        let mut eng2 = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                stock_backup_verified: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng2.handle_command(HalCommand::GuestReady { caps: 0 }, 100);
        let _ = eng2.tick(4_500); // window expired with 0 ms overhead
        let mut inp_out = EngineStepOutput::default();
        eng2.process_input(
            MzdInputEvent::button(5_000, CarKey::Back, true, 1),
            5_000,
            &mut inp_out,
        );
        eng2.process_input(
            MzdInputEvent::button(5_010, CarKey::Nav, true, 2),
            5_010,
            &mut inp_out,
        );
        assert!(!inp_out.request_boot_menu);
        let tick_out = eng2.tick(12_000);
        assert!(!tick_out.request_reboot_stock);
        assert!(!tick_out.request_boot_menu);
    }

    #[test]
    fn bluetooth_commands_emit_hw_ops_and_backend_updates_drive_authoritative_state() {
        // Default adapter name is "Mazda Connect" (never "Mazda mzd-kit").
        let rev = Arc::new(DualSourceReverse::new());
        let eng_default = MzdCoreEngine::new(EngineConfig::default(), Arc::clone(&rev));
        assert_eq!(eng_default.bt_adapter_name(), "Mazda Connect");

        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bt_adapter_name: "Mazda Greenlight".to_string(),
                ..EngineConfig::default()
            },
            rev,
        );
        assert_eq!(eng.bt_adapter_name(), "Mazda Greenlight");

        // StartPairing emits BtHwCommand::StartPairing, forces bt_coex_state=1, sets BT_PAIRING_ACTIVE,
        // and waits for BlueZ AdapterState(true, true) before starting the 120 s countdown.
        let (ack, out) = eng.handle_command(HalCommand::BtStartPairing, 1_000);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(
            out.bt_commands,
            vec![BtHwCommand::StartPairing { timeout_s: 120 }]
        );
        assert_eq!(out.radio_coex_wifi_priority, Some(false));
        assert!(eng.snapshot(1_000).is_bt_pairing_active());
        let out_confirm = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: true,
                pairable: true,
            },
            1_050,
        );
        assert!(out_confirm.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: true,
                pairable: true,
                remaining_s: 120,
                fault: None,
                ..
            }
        )));

        // Backend pushes real paired device from BlueZ ObjectManager.
        let dev = BluetoothDevice {
            address: "02:00:00:00:00:11".to_string(),
            name: "Test Phone".to_string(),
            connected: false,
            connecting: false,
        };
        let out_dev = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![dev]), 2_000);
        assert!(out_dev.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth { adapter_name, devices, .. }
                if adapter_name == "Mazda Greenlight" && devices.len() == 1 && !devices[0].connected
        )));

        // Connect marks connecting=true optimistically and emits BtHwCommand::Connect;
        // backend DeviceConnected clears connecting and flips connected=true.
        let (_, out_conn) = eng.handle_command(
            HalCommand::BtConnect {
                address: "02:00:00:00:00:11".to_string(),
            },
            3_000,
        );
        assert_eq!(
            out_conn.bt_commands,
            vec![BtHwCommand::Connect {
                address: "02:00:00:00:00:11".to_string()
            }]
        );
        assert!(out_conn.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth { devices, .. } if devices[0].connecting && !devices[0].connected
        )));
        let out_live = eng.on_bt_backend_update(
            BtBackendUpdate::DeviceConnected {
                address: "02:00:00:00:00:11".to_string(),
                connected: true,
            },
            3_500,
        );
        assert!(out_live.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth { devices, .. } if devices[0].connected && !devices[0].connecting
        )));

        // Pairing timeout expiry (120 s after 1_050 confirm) emits BtHwCommand::CancelPairing.
        let out_exp = eng.tick(121_050);
        assert_eq!(out_exp.bt_commands, vec![BtHwCommand::CancelPairing]);
        assert!(!eng.snapshot(121_050).is_bt_pairing_active());

        // Forget & ClearAll emit exact BtHwCommand variants.
        let (_, out_forget) = eng.handle_command(
            HalCommand::BtForget {
                address: "02:00:00:00:00:11".to_string(),
            },
            122_000,
        );
        assert_eq!(
            out_forget.bt_commands,
            vec![BtHwCommand::Forget {
                address: "02:00:00:00:00:11".to_string()
            }]
        );
        let (_, out_clear) = eng.handle_command(HalCommand::BtClearAll, 123_000);
        assert_eq!(out_clear.bt_commands, vec![BtHwCommand::ClearAll]);

        // Radio coex regression: after idle bootstrap AdapterState(false, false), SetRadioCoex
        // wifi_priority=true takes effect cleanly; BtStartPairing overrides it to false; and
        // BlueZ DiscoverableTimeout expiry clearing (false, false) immediately restores wifi_priority=true!
        let _ = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            124_000,
        );
        let (ack_coex, out_coex) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            125_000,
        );
        assert_eq!(ack_coex.status, AckStatus::Ok);
        assert_eq!(out_coex.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(!eng.snapshot(125_000).is_bt_pairing_active());

        let (_, out_pair2) = eng.handle_command(HalCommand::BtStartPairing, 126_000);
        assert_eq!(out_pair2.radio_coex_wifi_priority, Some(false));
        assert!(!eng.effective_wifi_priority());
        assert!(eng.snapshot(126_000).is_bt_pairing_active());

        let _ = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: true,
                pairable: true,
            },
            126_050,
        );
        let out_bluez_exp = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            130_000,
        );
        assert_eq!(out_bluez_exp.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(!eng.snapshot(130_000).is_bt_pairing_active());
    }

    #[test]
    fn live_usb_flag_suppresses_usb_bundle_detection_and_enables_reboot_stock() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                stock_backup_verified: false,
                can_reboot_stock: true,
                live_usb: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        // 1. LIVE_USB bit (1 << 21) is exposed in state.shm snapshot.
        let snap = eng.snapshot(100);
        assert!(snap.is_live_usb());
        assert_ne!(snap.flags & MzdFlags::LIVE_USB, 0);

        // 2. USB bundle insertions are completely suppressed in Live-USB Try mode
        //    (zero EvtUsbBundleReady, zero hosted usb-prompt, usb_update_ready=false).
        let usb_out = eng.on_usb_bundle_changed(Some(sample_usb_bundle()), 200);
        assert!(usb_out.hal_events.is_empty());
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(eng.current_usb_bundle().is_none());
        assert!(matches!(
            eng.lifecycle_event(200),
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: false,
                usb_update_ready: false,
                ..
            }
        ));

        // 3. RebootStock succeeds in Live-USB Try mode even without stock_backup_verified!
        let (ack_ok, out_ok) = eng.handle_command(HalCommand::RebootStock, 250);
        assert_eq!(ack_ok.status, AckStatus::Ok);
        assert!(out_ok.request_reboot_stock);

        // 4. RebootStock fails closed with explicit Unsupported (never silent Ok!) when no
        //    stock reboot path is configured (not live_usb, no Path A p3, no stock backup).
        let mut no_stock = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                stock_backup_verified: false,
                can_reboot_stock: false,
                live_usb: false,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(!no_stock.snapshot(100).is_live_usb());
        assert!(matches!(
            no_stock.lifecycle_event(100),
            HalEvent::Lifecycle {
                can_reboot_stock: false,
                ..
            }
        ));
        let (ack_unsup, out_unsup) = no_stock.handle_command(HalCommand::RebootStock, 150);
        assert_eq!(ack_unsup.status, AckStatus::Unsupported);
        assert!(ack_unsup.detail.contains("stock reboot unavailable"));
        assert!(!out_unsup.request_reboot_stock);
    }

    #[test]
    fn post_pair_adapter_autoclose_clears_deadline_and_flushes_pending_wifi_coex() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bt_adapter_name: "Mazda Greenlight".to_string(),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Open 120 s pairing window and wait for BlueZ AdapterState(true, true) confirmation.
        let (ack_pair, out_pair) = eng.handle_command(HalCommand::BtStartPairing, 5_000);
        assert_eq!(ack_pair.status, AckStatus::Ok);
        assert_eq!(
            out_pair.bt_commands,
            vec![BtHwCommand::StartPairing { timeout_s: 120 }]
        );
        assert!(eng.snapshot(5_000).is_bt_pairing_active());
        let _ = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: true,
                pairable: true,
            },
            5_050,
        );

        // 2. CarPlay requests Wi-Fi priority while pairing is still open -> deferred by override.
        let (ack_coex, out_coex) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            13_500,
        );
        assert_eq!(ack_coex.status, AckStatus::Ok);
        assert_eq!(out_coex.radio_coex_wifi_priority, None);
        assert!(!eng.effective_wifi_priority());

        // 3. BlueZ worker delivers newly paired phone + auto-closed AdapterState(false, false).
        let phone = BluetoothDevice {
            address: "02:00:00:00:00:17".to_string(),
            name: "Test Phone".to_string(),
            connected: true,
            connecting: false,
        };
        let out_devs =
            eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 13_600);
        assert!(out_devs.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth { devices, .. } if devices == &vec![phone.clone()]
        )));

        let out_closed = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            13_610,
        );
        assert!(!eng.snapshot(13_610).is_bt_pairing_active());
        assert_eq!(out_closed.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(out_closed.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: false,
                remaining_s: 0,
                devices,
                ..
            } if devices == &vec![phone.clone()]
        )));

        // 4. Pairing deadline must already be cleared: ticking past 125 s emits zero CancelPairing.
        let out_late = eng.tick(130_000);
        assert!(out_late.bt_commands.is_empty());
        assert!(!eng.snapshot(130_000).is_bt_pairing_active());
    }

    #[test]
    fn bt_start_pairing_never_fakes_120s_timer_and_fails_loud_on_timeout_or_fault() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bt_adapter_name: "Mazda Greenlight".to_string(),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // Even when cached effective_wifi_priority is ALREADY false (e.g. startup wl12xx node
        // wasn't probed yet), BtStartPairing MUST unconditionally emit radio_coex_wifi_priority=Some(false).
        assert!(!eng.effective_wifi_priority());
        let (ack, out) = eng.handle_command(HalCommand::BtStartPairing, 1_000);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(out.radio_coex_wifi_priority, Some(false));
        assert!(
            out.hal_events.is_empty(),
            "must NOT optimistically emit discoverable=true/120s before BlueZ confirms"
        );
        assert!(eng.snapshot(1_000).is_bt_pairing_active());
        assert!(
            eng.next_poll_timeout_ms(3_990) <= 20,
            "reactor must wake promptly for 3 s pairing confirm deadline"
        );

        // Stale pre-command AdapterState(false, false) while pending must NOT cancel wait.
        let stale = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            1_200,
        );
        assert!(stale.hal_events.is_empty());
        assert!(eng.snapshot(1_200).is_bt_pairing_active());

        // Still no fake 120 s countdown ticks before 3 s deadline.
        let mid = eng.tick(3_999);
        assert!(mid.hal_events.is_empty());
        assert!(mid.bt_commands.is_empty());

        // Request Wi-Fi priority while pending -> deferred until pairing fails or cancels.
        let _ = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            3_500,
        );
        assert!(!eng.effective_wifi_priority());

        // At 3.0 s with no BlueZ confirmation -> fail loud with Fault, clear BT_PAIRING_ACTIVE,
        // emit CancelPairing, and restore deferred Wi-Fi coex priority!
        let timeout_out = eng.tick(1_000 + BT_PAIRING_CONFIRM_TIMEOUT_MS);
        assert_eq!(timeout_out.bt_commands, vec![BtHwCommand::CancelPairing]);
        assert_eq!(timeout_out.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(!eng.snapshot(4_000).is_bt_pairing_active());
        assert!(timeout_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: false,
                pairable: false,
                remaining_s: 0,
                fault: Some(msg),
                ..
            } if msg.contains("unavailable")
        )));

        // Starting pairing again clears the stale prior fault immediately, and an immediate worker
        // Fault clears pending pairing atomically and restores Wi-Fi priority.
        let (_, out_retry) = eng.handle_command(HalCommand::BtStartPairing, 5_000);
        assert_eq!(out_retry.radio_coex_wifi_priority, Some(false));
        assert!(out_retry.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: false,
                remaining_s: 0,
                fault: None,
                ..
            }
        )));
        let fault_out = eng.on_bt_backend_update(
            BtBackendUpdate::Fault(Some("Bluetooth adapter (hci0) unavailable".into())),
            5_200,
        );
        assert!(!eng.snapshot(5_200).is_bt_pairing_active());
        assert_eq!(fault_out.radio_coex_wifi_priority, Some(true));
        assert!(fault_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: false,
                pairable: false,
                remaining_s: 0,
                fault: Some(msg),
                ..
            } if msg == "Bluetooth adapter (hci0) unavailable"
        )));
    }

    #[test]
    fn bt_same_phone_repairing_emits_fresh_event_without_closing_discoverable() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bt_adapter_name: "Mazda Greenlight".to_string(),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let phone = BluetoothDevice {
            address: "02:00:00:00:00:AA".to_string(),
            name: "Test Phone".to_string(),
            connected: false,
            connecting: false,
        };
        let _ = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone]), 500);
        let _ = eng.handle_command(HalCommand::BtStartPairing, 1_000);
        let _ = eng.on_bt_backend_update(
            BtBackendUpdate::AdapterState {
                discoverable: true,
                pairable: true,
            },
            1_050,
        );

        // Unpaired/unknown MAC firing DeviceAuthorized mid-SSP (before user accepts on phone)
        // MUST NOT insert a phantom unpaired device or emit HalEvent::Bluetooth!
        let unbonded_out = eng.on_bt_backend_update(
            BtBackendUpdate::DeviceAuthorized {
                address: "02:00:00:00:00:BB".to_string(),
                name: "Unbonded Phone".to_string(),
            },
            1_500,
        );
        assert!(
            unbonded_out.hal_events.is_empty(),
            "DeviceAuthorized for unknown/unpaired MAC must not emit HalEvent::Bluetooth"
        );
        assert!(matches!(
            eng.bluetooth_event(),
            HalEvent::Bluetooth { devices, .. } if devices.len() == 1 && devices[0].address == "02:00:00:00:00:AA"
        ));

        // Same-phone re-pair via JustWorksRepairing triggers Agent1 authorization for an already
        // listed MAC -> MUST emit a fresh HalEvent::Bluetooth with connected=true while keeping
        // Discoverable/Pairable open until Guest explicitly cancels!
        let auth_out = eng.on_bt_backend_update(
            BtBackendUpdate::DeviceAuthorized {
                address: "02:00:00:00:00:aa".to_string(),
                name: "Test Phone".to_string(),
            },
            2_000,
        );
        assert!(auth_out.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                discoverable: true,
                pairable: true,
                devices,
                ..
            } if devices.len() == 1
                && devices[0].address == "02:00:00:00:00:AA"
                && devices[0].connected
                && !devices[0].connecting
        )));

        // Repeated authorization on the same already-connected MAC still emits a fresh event.
        let auth_out2 = eng.on_bt_backend_update(
            BtBackendUpdate::DeviceAuthorized {
                address: "02:00:00:00:00:AA".to_string(),
                name: "Test Phone".to_string(),
            },
            2_100,
        );
        assert_eq!(auth_out2.hal_events.len(), 1);
    }

    #[test]
    fn enter_boot_menu_enforces_availability_interlocks_and_drm_handover() {
        // 1. Fail closed with Unsupported when neither Path A boot-state, stock backup, nor live_usb exists.
        let mut eng_unavail =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = eng_unavail.on_bus_alive(100);
        let (ack_unavail, out_unavail) = eng_unavail.handle_command(HalCommand::EnterBootMenu, 200);
        assert_eq!(ack_unavail.status, AckStatus::Unsupported);
        assert!(!out_unavail.request_boot_menu);

        // 2. When available, enforce moving & Reverse interlocks fail-closed.
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            can_reboot_stock: true,
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);
        let _ = eng.on_bus_alive(100);
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 120,
                gear: VehicleGear::Drive,
            }],
            200,
        );
        let (ack_moving, out_moving) = eng.handle_command(HalCommand::EnterBootMenu, 250);
        assert_eq!(ack_moving.status, AckStatus::BlockedByInterlock);
        assert!(!out_moving.request_boot_menu);

        // Stop moving, engage Reverse -> still blocked.
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: VehicleGear::Park,
            }],
            300,
        );
        let _ = eng.on_gpio43_edge(true, 350);
        let (ack_rev, out_rev) = eng.handle_command(HalCommand::EnterBootMenu, 400);
        assert_eq!(ack_rev.status, AckStatus::BlockedByInterlock);
        assert!(!out_rev.request_boot_menu);

        // Exit Reverse -> parked with connected Guest: syncs storage + emits YieldDrmMaster(Recovery).
        let _ = eng.on_gpio43_edge(false, 450);
        eng.guest_connected_count = 1;
        let (ack_ready, _) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4242), 1, 460);
        assert_eq!(ack_ready.status, AckStatus::Ok);

        let (ack_ok, out_ok) =
            eng.handle_command_from_peer(HalCommand::EnterBootMenu, Some(4242), 1, 500);
        assert_eq!(ack_ok.status, AckStatus::Ok);
        assert!(out_ok.sync_guest_storage);
        assert!(!out_ok.request_boot_menu);
        assert!(out_ok.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Recovery,
                ..
            }
        )));

        // Cooperative CmdDrmYielded immediately triggers boot menu handover.
        let (ack_yield, out_yield) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(4242), 1, 520);
        assert_eq!(ack_yield.status, AckStatus::Ok);
        assert!(out_yield.request_boot_menu);
    }

    #[test]
    fn door_open_prewake_gpio106_wake_reverse_override_swc_and_cam_gating() {
        // 1. Door-open Pre-Wake boot (prewake_enabled=true, init_acc_on=false):
        //    starts stealth-dark, muted, 6 V camera rail OFF, LVDS PWM = 0.
        let cfg = EngineConfig {
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        assert!(eng.power.prewake_active);
        assert!(eng.power.stealth_dark);
        assert!(eng.audio.is_muted_for_state());
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert_ne!(eng.snapshot(0).flags & MzdFlags::STEALTH_DARK, 0);
        assert_ne!(eng.snapshot(0).flags & MzdFlags::PREWAKE_ACTIVE, 0);

        // Guest finishes warming in the dark and sends CmdGuestReady:
        // modeset becomes ready, lvds_wake_requested bumps so mzd-lvds sends SleepDark (mode 6),
        // while PWM stays 0 and 6 V camera power stays OFF.
        eng.guest_connected_count = 1;
        let (ack, ready_out) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 1 }, Some(9001), 1, 1_500);
        assert_eq!(ack.status, AckStatus::Ok);
        assert!(ready_out.lvds_wake_requested);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        let tick_dark = eng.tick(1_600);
        assert_eq!(tick_dark.bus_tx, vec![HwBusCommand::CameraPower(false)]);

        // SWC Mute / VolUp / VolDown and volume knob are suppressed during stealth-dark (no bus_tx,
        // no persist_hw_prefs, audio state unchanged).
        let init_vol = eng.audio.media_volume();
        let init_mute = eng.audio.is_music_muted();
        for ev in [
            MzdInputEvent::button(1_700, CarKey::SwcMute, true, 1),
            MzdInputEvent::button(1_710, CarKey::SwcVolUp, true, 2),
            MzdInputEvent::button(1_720, CarKey::SwcVolDown, true, 3),
            MzdInputEvent::rotary(1_730, RotaryId::Volume, 2, 4),
        ] {
            let mut inp_out = EngineStepOutput::default();
            eng.process_input(ev, 1_750, &mut inp_out);
            assert!(inp_out.bus_tx.is_empty());
            assert!(!inp_out.persist_hw_prefs);
            assert!(inp_out.input_events.is_empty());
        }
        assert_eq!(eng.audio.media_volume(), init_vol);
        assert_eq!(eng.audio.is_music_muted(), init_mute);

        // FMVSS 111: Reverse mid-Pre-Wake snaps LVDS >= 2500 PWM + lvds_wake_requested + 6 V camera ON!
        let rev_on = eng.on_gpio43_edge(true, 2_000);
        assert!(rev_on.lvds_wake_requested);
        assert!(eng.effective_lvds_pwm() >= 2_500);
        assert!(rev_on.bus_tx.contains(&HwBusCommand::CameraPower(true)));

        // Exiting Reverse while ACC is still OFF returns cleanly to dark (PWM=0, camera OFF).
        let rev_off = eng.on_gpio43_edge(false, 3_000);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert!(eng.power.stealth_dark);
        assert!(rev_off.bus_tx.contains(&HwBusCommand::CameraPower(false)));

        // Driver turns ACC ON (GPIO106 1 -> 0 debounced edge): exits stealth_dark + unmutes +
        // requests immediate LVDS cold-wake (mode 18) + restores bright PWM + powers 6 V camera!
        let wake_out = eng.on_gpio106_acc(true, 4_000);
        assert!(!eng.power.prewake_active);
        assert!(!eng.power.stealth_dark);
        assert!(eng.power.acc_on);
        assert!(wake_out.lvds_wake_requested);
        assert!(eng.effective_lvds_pwm() > 0);
        assert_eq!(wake_out.desired_pwm, Some(eng.effective_lvds_pwm()));
        assert!(wake_out.bus_tx.contains(&HwBusCommand::CameraPower(true)));
        assert_eq!(eng.snapshot(4_000).flags & MzdFlags::STEALTH_DARK, 0);
        assert_eq!(eng.snapshot(4_000).flags & MzdFlags::PREWAKE_ACTIVE, 0);

        // Duplicate GPIO106 / VIP ACC ON confirmation is a clean idempotent no-op (no duplicate cold-wake).
        let dup_out = eng.on_bus_events(&[HwBusEvent::AccChanged(true)], 4_100);
        assert!(!dup_out.lvds_wake_requested);

        // 2. Normal ACC-ON boot (prewake_enabled=true, init_acc_on=true): zero regression!
        let normal_cfg = EngineConfig {
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        };
        let mut normal = MzdCoreEngine::new(normal_cfg, Arc::new(DualSourceReverse::new()));
        assert!(!normal.power.prewake_active);
        assert!(!normal.power.stealth_dark);
        assert!(normal.power.acc_on);
        assert_eq!(normal.snapshot(0).flags & MzdFlags::STEALTH_DARK, 0);
        let normal_tick = normal.tick(100);
        assert_eq!(normal_tick.bus_tx, vec![HwBusCommand::CameraPower(true)]);
    }

    #[test]
    fn door_open_prewake_reverse_at_t0_overrides_stealth_dark_immediately() {
        let rev = Arc::new(DualSourceReverse::new());
        rev.set_gpio(true);
        let cfg = EngineConfig {
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);
        assert!(eng.power.prewake_active);
        assert!(eng.power.stealth_dark);
        // First tick activates DRM_FAILOVER ReverseCamera + powers 6 V camera rail ON.
        let t0 = eng.tick(10);
        assert!(eng.is_drm_failover_active());
        assert!(eng.effective_lvds_pwm() >= 2_500);
        assert!(t0.bus_tx.contains(&HwBusCommand::CameraPower(true)));
    }

    #[test]
    fn first_commander_rx_latches_once_on_rotary_and_ignores_non_commander_and_repeats() {
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        eng.set_input_client_count(1);
        assert!(eng.first_commander_rx().is_none());

        // Non-Commander inputs (touch, volume knob, SWC keys) MUST NOT latch first_commander_rx.
        for non_cmd in [
            MzdInputEvent::touch(100, 0, InputPhase::Down, 400, 240, 1),
            MzdInputEvent::rotary(110, RotaryId::Volume, 1, 2),
            MzdInputEvent::button(120, CarKey::SwcVolUp, true, 3),
            MzdInputEvent::button(130, CarKey::SwcTrackNext, true, 4),
        ] {
            let out = eng.on_bus_events(&[HwBusEvent::Input(non_cmd)], 500);
            assert!(out.first_commander_rx.is_none());
            assert!(eng.first_commander_rx().is_none());
        }

        // First Commander rotary event latches once with exact timestamp, delta, and live flags.
        let first = eng.on_bus_events(
            &[HwBusEvent::Input(MzdInputEvent::rotary(
                3_450,
                RotaryId::Commander,
                2,
                5,
            ))],
            3_450,
        );
        let expected = FirstCommanderRx {
            mono_ms: 3_450,
            kind: FirstCommanderKind::Rotary { delta: 2 },
            input_client_connected: true,
            stealth_dark: false,
            screen_off: false,
        };
        assert_eq!(first.first_commander_rx, Some(expected));
        assert_eq!(eng.first_commander_rx(), Some(expected));

        // Subsequent Commander rotary and button events MUST NOT overwrite or re-emit.
        let second = eng.on_bus_events(
            &[HwBusEvent::Input(MzdInputEvent::rotary(
                4_000,
                RotaryId::Commander,
                -3,
                6,
            ))],
            4_000,
        );
        assert!(second.first_commander_rx.is_none());
        let third = eng.on_bus_events(
            &[HwBusEvent::Input(MzdInputEvent::button(
                4_500,
                CarKey::CommanderPush,
                true,
                7,
            ))],
            4_500,
        );
        assert!(third.first_commander_rx.is_none());
        assert_eq!(eng.first_commander_rx(), Some(expected));

        // Flight recorder dump contains exactly ONE `first_commander_rx` entry matching the latch.
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 4_600);
        let log: String = dump
            .unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let matches: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("first_commander_rx"))
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "expected exactly 1 flight entry, got: {log}"
        );
        assert!(
            matches[0].contains(
                "[    3450ms] [input] first_commander_rx type=rotary delta=+2 input_connected=true stealth_dark=false screen_off=false"
            ),
            "unexpected flight entry: {}",
            matches[0]
        );
    }

    #[test]
    fn first_commander_rx_captures_button_and_stealth_screen_off_disconnected_state() {
        let cfg = EngineConfig {
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        assert_eq!(eng.input_client_count(), 0);
        assert!(eng.power.stealth_dark);
        assert!(eng.backlight.is_screen_off());

        let first = eng.on_bus_events(
            &[HwBusEvent::Input(MzdInputEvent::button(
                1_200,
                CarKey::CommanderPush,
                true,
                1,
            ))],
            1_200,
        );
        let expected = FirstCommanderRx {
            mono_ms: 1_200,
            kind: FirstCommanderKind::Button {
                key: CarKey::CommanderPush,
                pressed: true,
            },
            input_client_connected: false,
            stealth_dark: true,
            screen_off: true,
        };
        assert_eq!(first.first_commander_rx, Some(expected));
        assert_eq!(eng.first_commander_rx(), Some(expected));
        assert_eq!(
            expected.format_summary(),
            "first_commander_rx type=button key=CommanderPush pressed=true input_connected=false stealth_dark=true screen_off=true"
        );

        // Subsequent rotary after ACC wakes does NOT overwrite the latched button entry.
        let _ = eng.on_gpio106_acc(true, 2_000);
        eng.set_input_client_count(1);
        let later = eng.on_bus_events(
            &[HwBusEvent::Input(MzdInputEvent::rotary(
                2_500,
                RotaryId::Commander,
                1,
                2,
            ))],
            2_500,
        );
        assert!(later.first_commander_rx.is_none());
        assert_eq!(eng.first_commander_rx(), Some(expected));
    }

    #[test]
    fn bt_ready_tracks_bluez_bootstrap_fault_and_disconnect_deterministically() {
        // Hardware mode (`allow_sim_inject = false`) MUST boot with `bt_ready = false` until
        // BlueZ finishes initial `GetManagedObjects` bootstrap + `Ready(true)` with zero fault.
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bt_adapter_name: "Mazda Greenlight".to_string(),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(!eng.bt_ready());
        assert!(eng.initial_events(100).iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: false,
                devices,
                fault: None,
                ..
            } if devices.is_empty()
        )));

        // Pre-bootstrap paired device delivery keeps `bt_ready = false` until `Ready(true)`.
        let phone = BluetoothDevice {
            address: "02:00:00:00:00:42".to_string(),
            name: "Driver iPhone".to_string(),
            connected: false,
            connecting: false,
        };
        let out_devs = eng.on_bt_backend_update(BtBackendUpdate::Devices(vec![phone.clone()]), 500);
        assert!(out_devs.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: false,
                devices,
                ..
            } if devices == &vec![phone.clone()]
        )));

        // Clearing a pre-bootstrap fault MUST NOT flip `bt_ready` to true before `Ready(true)`.
        let _ = eng.on_bt_backend_update(
            BtBackendUpdate::Fault(Some("Bluetooth D-Bus service unavailable".into())),
            600,
        );
        let out_clr_early = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 700);
        assert!(!eng.bt_ready());
        assert!(out_clr_early.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: false,
                fault: None,
                ..
            }
        )));

        // Bootstrap completion emits `bt_ready = true` alongside the authoritative device list!
        let out_ready = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 1_000);
        assert!(eng.bt_ready());
        assert!(out_ready.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: true,
                devices,
                fault: None,
                ..
            } if devices == &vec![phone.clone()]
        )));

        // Duplicate `Ready(true)` is a clean no-op (no event churn).
        assert!(eng
            .on_bt_backend_update(BtBackendUpdate::Ready(true), 1_050)
            .hal_events
            .is_empty());

        // Any active fault forces `bt_ready = false` immediately; clearing restores `bt_ready = true`.
        let out_fault = eng.on_bt_backend_update(
            BtBackendUpdate::Fault(Some("Bluetooth adapter not ready".into())),
            1_200,
        );
        assert!(!eng.bt_ready());
        assert!(out_fault.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: false,
                fault: Some(_),
                ..
            }
        )));
        let out_unfault = eng.on_bt_backend_update(BtBackendUpdate::Fault(None), 1_300);
        assert!(eng.bt_ready());
        assert!(out_unfault.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: true,
                fault: None,
                ..
            }
        )));

        // BlueZ restart / D-Bus drop (`Ready(false)`) immediately drops `bt_ready = false` even
        // while `fault` stays `None`, and subsequent `Ready(true)` restores it cleanly.
        let out_drop = eng.on_bt_backend_update(BtBackendUpdate::Ready(false), 1_500);
        assert!(!eng.bt_ready());
        assert!(out_drop.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: false,
                fault: None,
                ..
            }
        )));
        let out_recover = eng.on_bt_backend_update(BtBackendUpdate::Ready(true), 1_800);
        assert!(eng.bt_ready());
        assert!(out_recover.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: true,
                fault: None,
                ..
            }
        )));

        // Simulator mode (`allow_sim_inject = true`) starts immediately `bt_ready = true`.
        let sim_eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(sim_eng.bt_ready());
        assert!(sim_eng.initial_events(100).iter().any(|e| matches!(
            e,
            HalEvent::Bluetooth {
                bt_ready: true,
                fault: None,
                ..
            }
        )));
    }

    #[test]
    fn cmd_set_backlight_scale_zero_flash_cold_reveal_reverse_bypass_and_disconnect_reset() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let prefs_before = eng.export_hw_prefs();

        // 1. Pre-CmdGuestReady `SetBacklightScale(28%, 380ms)`: zero persistence, PWM stays 0!
        let (ack_pre, out_pre) = eng.handle_command_from_peer(
            HalCommand::SetBacklightScale {
                scale_pct: 28,
                ramp_ms: 380,
            },
            Some(1001),
            1,
            500,
        );
        assert_eq!(ack_pre.status, AckStatus::Ok);
        assert!(!ack_pre.persisted);
        assert!(!out_pre.persist_hw_prefs);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert_eq!(eng.export_hw_prefs(), prefs_before);

        // 2. `CmdGuestReady` at t=1000ms unlocks modeset with `effective_lvds_pwm == 0` (ZERO
        //    5000-PWM flash!) and drops reactor poll cadence to 10 ms (100 Hz) for the ramp!
        let (ack_rdy, out_rdy) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 1_000);
        assert_eq!(ack_rdy.status, AckStatus::Ok);
        assert!(out_rdy.lvds_wake_requested);
        assert_eq!(out_rdy.desired_pwm, Some(0));
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert_eq!(eng.next_poll_timeout_ms(1_000), 10);

        // 3. 100 Hz ticks ramp smoothly 0 -> 1400 with ZERO HalEvent::Display IPC chatter!
        let mut saw_mid = false;
        for step in (10..=380).step_by(10) {
            let t_out = eng.tick(1_000 + step);
            assert!(
                !t_out
                    .hal_events
                    .iter()
                    .any(|e| matches!(e, HalEvent::Display { .. })),
                "100 Hz transient scale tick must not spam HalEvent::Display"
            );
            let pwm = eng.effective_lvds_pwm();
            assert!(pwm <= 1_400);
            if step == 190 {
                assert!(pwm > 1_000 && pwm < 1_400);
                saw_mid = true;
            }
        }
        assert!(saw_mid);
        assert_eq!(eng.effective_lvds_pwm(), 1_400);
        assert_eq!(eng.next_poll_timeout_ms(1_380), 100);

        // 4. Secondary utility client (mzdctl, client_id=2) disconnecting MUST NOT reset Guest's scale!
        let util_disc = eng.on_peer_disconnected(2, false, true, 1, 1_400);
        assert_eq!(util_disc.desired_pwm, None);
        assert_eq!(eng.effective_lvds_pwm(), 1_400);

        // 5. FMVSS 111 Reverse 0 ms bypass snaps immediately to full 5000 PWM and restores 1400 on exit!
        let rev_in = eng.on_gpio43_edge(true, 1_500);
        assert_eq!(rev_in.desired_pwm, Some(5_000));
        assert_eq!(eng.effective_lvds_pwm(), 5_000);
        let rev_out = eng.on_gpio43_edge(false, 1_600);
        assert_eq!(rev_out.desired_pwm, Some(1_400));
        assert_eq!(eng.effective_lvds_pwm(), 1_400);

        // 6. Primary Guest crash/disconnect resets scale unconditionally to 100% (5000 PWM)!
        let disc = eng.on_peer_disconnected(1, true, false, 0, 1_700);
        assert_eq!(disc.desired_pwm, Some(5_000));
        assert_eq!(eng.effective_lvds_pwm(), 5_000);

        // 7. HwPrefs remained 100% untouched; flight recorder captured compact telemetry lines!
        assert_eq!(eng.export_hw_prefs(), prefs_before);
        let rec = eng.flight.dump_text();
        assert!(rec.contains("scale=28% ramp=380ms pwm=0"), "log:\n{rec}");
        assert!(
            rec.contains("scale=100% ramp=0ms pwm=5000 (guest disconnect)"),
            "log:\n{rec}"
        );
    }

    #[test]
    fn legacy_guest_without_backlight_scale_wakes_immediately_at_full_pwm() {
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let (_, out) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(2002), 1, 200);
        assert!(out.lvds_wake_requested);
        assert_eq!(out.desired_pwm, Some(5_000));
        assert_eq!(eng.effective_lvds_pwm(), 5_000);
        assert!(!eng.backlight.has_active_ramp());
    }

    #[test]
    fn secondary_mzdctl_backlight_scale_survives_cli_disconnect_and_resets_on_primary_guest_exit() {
        let mut eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        // Primary Guest (cid=1) completes CmdGuestReady and holds the display.
        let _ =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 100);
        assert_eq!(eng.effective_lvds_pwm(), 5_000);

        // One-shot `mzdctl backlight-scale 28 380` connects as secondary client (cid=2), sends the
        // command, and exits <1 ms later while primary Guest (cid=1) remains connected.
        let (ack, _) = eng.handle_command_from_peer(
            HalCommand::SetBacklightScale {
                scale_pct: 28,
                ramp_ms: 380,
            },
            Some(2002),
            2,
            200,
        );
        assert_eq!(ack.status, AckStatus::Ok);
        let cli_disc = eng.on_peer_disconnected(2, false, true, 1, 201);
        assert_eq!(cli_disc.desired_pwm, None);
        assert!(eng.backlight.has_active_ramp());

        // Shorter deadline (e.g. 3 ms remaining on a BT pairing confirm timer) must NOT be delayed
        // to 10 ms by the active backlight scale ramp (`P2-1`).
        eng.bt_pairing_pending_deadline_ms = Some(204);
        assert_eq!(eng.next_poll_timeout_ms(201), 3);
        eng.bt_pairing_pending_deadline_ms = None;
        assert_eq!(eng.next_poll_timeout_ms(201), 10);

        // Ramp completes smoothly to 1400 PWM despite `mzdctl` having already exited!
        for step in (10..=380).step_by(10) {
            let _ = eng.tick(200 + step);
        }
        assert_eq!(eng.effective_lvds_pwm(), 1_400);
        assert!(!eng.backlight.has_active_ramp());

        // Primary Guest (cid=1) disconnect MUST unconditionally reset back to 100% (5000 PWM).
        let guest_disc = eng.on_peer_disconnected(1, true, false, 0, 700);
        assert_eq!(guest_disc.desired_pwm, Some(5_000));
        assert_eq!(eng.effective_lvds_pwm(), 5_000);
    }

    fn dump_flight_log(eng: &mut MzdCoreEngine, now_ms: u64) -> String {
        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, now_ms);
        dump.unicast_events
            .iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn has_tau_route_cmd(cmds: &[HwBusCommand]) -> bool {
        cmds.iter().any(|c| {
            matches!(
                c,
                HwBusCommand::TauSourceSelect { .. }
                    | HwBusCommand::TauMute { .. }
                    | HwBusCommand::TauSetLastMode { .. }
            )
        })
    }

    #[test]
    fn wave22_boot003_door_open_prewake_acc_on_waits_for_bose_amp_wake_and_routes_cleanly() {
        // Exact real-car Wave 22 `boot-003` replay (`acc=false, prewake=true, bose=true`):
        // - t=737ms: MSG_VBS_READY + t=739ms: LastMode(active=0x23 prev=0x03 current=0x00) -> 0 bus_tx
        // - t=23,496ms: GPIO106 ACC ON -> MUST emit 0 TAU bus_tx at T_acc + 0 ms!
        // - t=23,724ms: TAU placeholder 0x019b(vol=0) + 23,725ms: 0x019c(bose=false) -> suppressed!
        // - t=24,320ms: Bose amp wakes (0x019c bose=true) -> +100 ms settle routes at 24,420ms!
        // - t=24,473ms: Bose real 0x019b(vol=11) -> hydrates silently (ui=0, NO Volume HUD flash)!
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(eng.power.stealth_dark);
        assert!(eng.audio.is_bose());

        // Pre-Wake: VBS Ready + LastMode arrive at 737/739 ms while TAU & Bose amp are powered off.
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 737);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            739,
        );
        assert_eq!(eng.next_poll_timeout_ms(1_500), 100);
        let dark_tick = eng.tick(1_500);
        assert!(!has_tau_route_cmd(&dark_tick.bus_tx));
        assert!(!eng.audio.tau_gate.routed);

        // T_acc + 0 ms (23,496 ms): Driver turns ACC ON -> exits stealth_dark, arms wake gate,
        // emits ZERO TAU commands at T+0!
        let acc_out = eng.on_gpio106_acc(true, 23_496);
        assert!(!eng.power.stealth_dark);
        assert!(!has_tau_route_cmd(&acc_out.bus_tx));
        let t0_tick = eng.tick(23_496);
        assert!(!has_tau_route_cmd(&t0_tick.bus_tx));
        assert!(!eng.audio.tau_gate.routed);
        assert!(
            eng.next_poll_timeout_ms(23_496) <= 20,
            "tau_gate fallback deadline must wake reactor promptly"
        );

        // T_acc + 228 ms (23,724 ms): TAU booting placeholder `0x019b vol=0` + `0x019c bose=false`.
        let _ = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(0),
                ..crate::bus::AmpStatus2Snapshot::default()
            })],
            23_724,
        );
        let blip_out = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 23_725);
        assert!(
            eng.audio.is_bose(),
            "transient T_acc + 225 ms bose=false must NOT flip bose_amp=false"
        );
        assert!(
            blip_out
                .hal_events
                .iter()
                .all(|e| !matches!(e, HalEvent::Audio { .. })),
            "deferred bose=false blip must NOT emit spurious EvtAudio"
        );
        assert!(!has_tau_route_cmd(&eng.tick(23_725).bus_tx));

        // T_acc + 824 ms (24,320 ms): Bose external amp finishes cold boot -> `AmpTrim(bose=true)`.
        let bose_up = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 24_320);
        assert!(eng.audio.is_bose());
        assert!(!has_tau_route_cmd(&bose_up.bus_tx));
        assert!(!has_tau_route_cmd(&eng.tick(24_320).bus_tx));
        assert!(!has_tau_route_cmd(&eng.tick(24_419).bus_tx));
        assert!(!eng.audio.tau_gate.routed);
        assert_eq!(
            eng.next_poll_timeout_ms(24_415),
            5,
            "next_poll_timeout_ms must wake on exact +100 ms Bose settle deadline"
        );

        // T_acc + 924 ms (24,420 ms = +100 ms settle): emits exact 3-frame CMUMEDIA sequence
        // spaced 60 ms apart (`24,420` EventMute ON -> `24,480` SourceSelect -> `24,540` EventMute OFF)!
        let step0 = eng.tick(24_420);
        assert_eq!(
            step0.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        assert!(!eng.audio.tau_gate.routed);
        assert_eq!(eng.next_poll_timeout_ms(24_475), 5);
        assert!(!has_tau_route_cmd(&eng.tick(24_479).bus_tx));
        let step1 = eng.tick(24_480);
        assert_eq!(
            step1.bus_tx,
            vec![HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_NONE,
            }]
        );
        assert_eq!(eng.next_poll_timeout_ms(24_535), 5);
        let step2 = eng.tick(24_540);
        assert!(eng.audio.tau_gate.routed);
        assert_eq!(
            step2.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );

        // T_route + 53 ms (24,593 ms): Bose replies with real Media vol=11 -> updates silently
        // (`ui=0`), confirms routing, and cancels remaining retries -> reactor returns to 100 ms idle!
        let real_vol = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(11),
                ..crate::bus::AmpStatus2Snapshot::default()
            })],
            24_593,
        );
        assert!(eng.audio.tau_gate.is_route_confirmed());
        assert_eq!(
            eng.next_poll_timeout_ms(24_594),
            100,
            "once routed, confirmed, and bose_false refuted, reactor returns to 100 ms idle"
        );
        assert_eq!(eng.audio.media_volume(), 11);
        let sync_ui = real_vol
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("VolumeUi emitted");
        assert!(
            !sync_ui.user_initiated,
            "post-route Bose vol=11 sync must NOT flash an unsolicited Volume HUD"
        );

        // Post-settle user knob turn (`25,100 ms`, `> 500 ms` after `24,540`, `11 -> 12`) pops Volume HUD cleanly!
        let user_turn = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(12),
                ..crate::bus::AmpStatus2Snapshot::default()
            })],
            25_100,
        );
        let turn_ui = user_turn
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("VolumeUi on knob turn");
        assert!(turn_ui.user_initiated);
        assert_eq!(turn_ui.level, 12);

        let log = dump_flight_log(&mut eng, 25_100);
        assert!(
            log.contains("amp_trim bose=false deferred_prewake_boot"),
            "{log}"
        );
        assert!(log.contains("amp_trim bose=true"), "{log}");
        assert!(
            log.contains(
                "tau_routed cmumedia off_src=0x00 timeout=false soft_unmute=false prewake_acc_wake=true bose_confirmed=true"
            ),
            "{log}"
        );
    }

    #[test]
    fn wave22_boot002_normal_acc_on_cold_boot_routes_immediately_without_delay() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: true,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 862);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            863,
        );
        // Starts spaced sequence immediately on the very same millisecond (`0 ms` added delay!):
        // `863` EventMute ON -> `923` SourceSelect -> `983` EventMute OFF.
        let step0 = eng.tick(863);
        assert!(step0.bus_tx.contains(&HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }));
        let step1 = eng.tick(923);
        assert!(step1.bus_tx.contains(&HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }));
        let _ = eng.tick(983);
        assert!(eng.audio.tau_gate.routed);

        // Confirmation `AmpTrim(bose=true)` + `SoundSelectStatus(CMUMEDIA)` must NOT schedule a re-route.
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::AmpTrim { bose_amp: true },
                HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    ..crate::bus::SoundSelectStatusSnapshot::default()
                }),
            ],
            990,
        );
        assert_eq!(eng.next_poll_timeout_ms(990), 100);
        assert!(!has_tau_route_cmd(&eng.tick(1_200).bus_tx));

        let log = dump_flight_log(&mut eng, 1_300);
        assert!(!log.contains("prewake_acc_wake"), "{log}");
        assert!(!log.contains("reroute_on_bose_wake"), "{log}");
    }

    #[test]
    fn prewake_bose_fallback_routes_at_1200ms_and_late_bose_1500ms_self_heals_once_with_stream_resync(
    ) {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            702,
        );

        let _ = eng.on_gpio106_acc(true, 10_000);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
        assert!(eng.audio.is_bose());

        // No `bose=true` by +1,199 ms -> still waiting; exact +1,200 ms starts bounded fallback!
        assert_eq!(eng.next_poll_timeout_ms(11_195), 5);
        assert!(!has_tau_route_cmd(&eng.tick(11_199).bus_tx));
        let fb0 = eng.tick(11_200);
        assert!(fb0.bus_tx.contains(&HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }));
        let fb1 = eng.tick(11_260);
        assert!(fb1.bus_tx.contains(&HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }));
        let _ = eng.tick(11_320);
        assert!(eng.audio.tau_gate.routed);

        // Guest starts a Nav prompt at 11_350 (before slow Bose amp finishes waking at 11_500).
        let (_, nav_out) = eng.handle_command(
            HalCommand::SetAudioFocus {
                stream: AudioStream::Nav,
                active: true,
            },
            11_350,
        );
        assert_eq!(nav_out.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);

        // Slow Bose amp wakes at T_acc + 1,500 ms (11_500): refutes deferred `bose=false` AND
        // schedules EXACTLY ONE self-healing re-route +100 ms later (11_600 -> 11_660 -> 11_720)!
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 11_500);
        assert_eq!(eng.next_poll_timeout_ms(11_595), 5);
        assert!(!has_tau_route_cmd(&eng.tick(11_599).bus_tx));

        let heal0 = eng.tick(11_600);
        assert_eq!(
            heal0.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        let heal1 = eng.tick(11_660);
        assert_eq!(
            heal1.bus_tx,
            vec![HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_NONE,
            }]
        );
        let heal2 = eng.tick(11_720);
        assert_eq!(
            heal2.bus_tx,
            vec![
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: crate::audio::MUTE_TYPE_EVENT,
                },
                // Active Nav stream MUST be re-synced right after spaced CMUMEDIA re-route finishes!
                HwBusCommand::TauNaviInterrupt(true),
            ]
        );
        let _ = eng.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                crate::bus::SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    ..crate::bus::SoundSelectStatusSnapshot::default()
                },
            )],
            11_750,
        );
        assert_eq!(eng.next_poll_timeout_ms(11_751), 100);

        // Passing 12_000 (T_acc + 2,000 ms) must NOT drop `bose_amp` (refuted at 11_500), and
        // repeated `bose=true` echoes must NEVER trigger a second re-route (no infinite loop!).
        let _ = eng.tick(12_000);
        assert!(eng.audio.is_bose());
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 12_500);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 20_000);
        assert!(!has_tau_route_cmd(&eng.tick(12_700).bus_tx));
        assert!(!has_tau_route_cmd(&eng.tick(20_200).bus_tx));

        let log = dump_flight_log(&mut eng, 20_300);
        assert!(
            log.contains("prewake_acc_wake=true bose_confirmed=false"),
            "{log}"
        );
        assert_eq!(
            log.lines()
                .filter(|l| l.contains("reroute_on_bose_wake=true"))
                .count(),
            1,
            "self-healing late-Bose re-route must execute AT MOST ONCE:\n{log}"
        );
    }

    #[test]
    fn prewake_non_bose_routes_at_900ms_and_unrefuted_bose_false_expires_at_2000ms() {
        // 1. Non-Bose expected (`bose_amp = false`): waits exact `900 ms` post-ACC settle.
        let mut non_bose = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: false,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = non_bose.on_bus_events(&[HwBusEvent::VbsReady], 500);
        let _ = non_bose.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            502,
        );
        let _ = non_bose.on_gpio106_acc(true, 5_000);
        assert_eq!(non_bose.next_poll_timeout_ms(5_895), 5);
        assert!(!has_tau_route_cmd(&non_bose.tick(5_899).bus_tx));
        let _ = non_bose.tick(5_900);
        let nb_route = non_bose.tick(5_960);
        assert!(nb_route.bus_tx.contains(&HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }));
        let _ = non_bose.tick(6_020);
        assert!(non_bose.audio.tau_gate.routed);
        let _ = non_bose.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                crate::bus::SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    ..crate::bus::SoundSelectStatusSnapshot::default()
                },
            )],
            6_040,
        );
        assert_eq!(non_bose.next_poll_timeout_ms(6_041), 100);

        // 2. Storage card moved from a Bose car to a genuine non-Bose car: `bose_amp=true` starts
        //    optimistic, suppresses `bose=false` at +225 ms, routes fallback at +1,200 ms, and
        //    cleanly flips `bose_amp=false` at +2,000 ms when no `bose=true` ever arrives.
        let mut moved = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = moved.on_bus_events(&[HwBusEvent::VbsReady], 500);
        let _ = moved.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            502,
        );
        let _ = moved.on_gpio106_acc(true, 10_000);
        let deferred = moved.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
        assert!(moved.audio.is_bose());
        assert!(deferred
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::Audio { .. })));

        let _ = moved.tick(11_200);
        let _ = moved.tick(11_260);
        let _ = moved.tick(11_320);
        assert!(moved.audio.tau_gate.routed);
        let _ = moved.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                crate::bus::SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    ..crate::bus::SoundSelectStatusSnapshot::default()
                },
            )],
            11_350,
        );
        assert!(moved.audio.is_bose());
        assert_eq!(moved.next_poll_timeout_ms(11_995), 5);
        let pre_exp = moved.tick(11_999);
        assert!(moved.audio.is_bose());
        assert!(pre_exp.audio_hw.is_none());

        let exp = moved.tick(12_000);
        assert!(
            !moved.audio.is_bose(),
            "unrefuted bose=false must cleanly flip to non-Bose after 2,000 ms"
        );
        assert_eq!(exp.audio_hw.map(|h| h.bose_amp), Some(false));
        assert!(exp.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Audio {
                bose_amp: false,
                ..
            }
        )));
        assert_eq!(moved.next_poll_timeout_ms(12_001), 100);
    }

    #[test]
    fn quiesce_recovery_rearms_tau_wake_gate_and_aborted_acc_off_cancels_pending_drop() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: true,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 800);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            802,
        );
        assert!(has_tau_route_cmd(&eng.tick(803).bus_tx));
        let _ = eng.tick(863);
        let _ = eng.tick(923);
        assert!(eng.audio.tau_gate.routed);

        // ACC drops OFF -> enters Quiescing after debounce (`500 ms`).
        let _ = eng.on_gpio106_acc(false, 10_000);
        let _ = eng.tick(10_550);
        assert!(eng.power.quiescing);

        // ACC returns ON out of Quiescing: resets `tau_gate.routed = false` and does NOT emit
        // premature TAU commands at T_acc + 0 ms; waits for Bose wake (`+825 ms`) + 100 ms settle!
        let rec = eng.on_gpio106_acc(true, 10_600);
        assert!(!eng.power.quiescing);
        assert!(!eng.audio.tau_gate.routed);
        assert!(!has_tau_route_cmd(&rec.bus_tx));
        assert!(!has_tau_route_cmd(&eng.tick(10_600).bus_tx));

        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_825);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 11_425);
        assert!(!has_tau_route_cmd(&eng.tick(11_524).bus_tx));
        let _ = eng.tick(11_525);
        let rerouted = eng.tick(11_585);
        assert!(rerouted.bus_tx.contains(&HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }));
        let _ = eng.tick(11_645);
        assert!(eng.audio.tau_gate.routed);

        // Aborted ACC-ON pulse (ACC OFF mid-wake while `bose=false` is deferred) cancels the
        // pending non-Bose drop so `bose_amp` never spuriously flips while ACC is OFF!
        let _ = eng.on_gpio106_acc(false, 20_000);
        let _ = eng.tick(20_550);
        let _ = eng.on_gpio106_acc(true, 20_600);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 20_825);
        let _ = eng.on_gpio106_acc(false, 21_000);
        let _ = eng.tick(23_500);
        assert!(
            eng.audio.is_bose(),
            "aborted ACC-ON pulse must cancel deferred bose=false drop"
        );
    }

    #[test]
    fn post_acc_settle_suppresses_pre_route_bose_sync_and_quiesce_placeholder_hud_flashes() {
        let vol_frame = |vol| {
            HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(vol),
                ..crate::bus::AmpStatus2Snapshot::default()
            })
        };
        let find_ui = |out: &EngineStepOutput| {
            out.hal_events
                .iter()
                .find_map(|e| match e {
                    HalEvent::VolumeUi(u) => Some(*u),
                    _ => None,
                })
                .expect("expected VolumeUi")
        };

        // (a) Door-Open Pre-Wake: Bose sends initial `0x019b vol=11` at T_acc + 830 ms (> 500 ms
        //     after TAU's T_acc + 228 ms placeholder, and BEFORE T_route = T_acc + 924 ms while
        //     `routed_at_ms == None`): MUST stay `user_initiated == false`!
        let mut pw = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = pw.on_bus_events(&[HwBusEvent::VbsReady], 737);
        let _ = pw.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            739,
        );
        let _ = pw.on_gpio106_acc(true, 23_496);
        let ph = pw.on_bus_events(&[vol_frame(0)], 23_724);
        assert!(!find_ui(&ph).user_initiated);
        let _ = pw.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 23_725);
        let _ = pw.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 24_320);
        assert!(!pw.audio.tau_gate.routed);

        // Pre-route Bose sync at T_acc + 830 ms (`24_326 ms`, `602 ms` after `first_amp_rx_ms`!):
        let early_sync = pw.on_bus_events(&[vol_frame(11)], 24_326);
        assert_eq!(pw.audio.media_volume(), 11);
        assert!(
            !find_ui(&early_sync).user_initiated,
            "pre-route Bose 0x019b vol=11 at T_acc + 830 ms must NOT flash Volume HUD"
        );
        // Pre-route `0x01aa` mute echo must likewise stay silent.
        let early_mute = pw.on_bus_events(&[HwBusEvent::EntertainmentMute(true)], 24_327);
        assert!(!find_ui(&early_mute).user_initiated);
        let _ = pw.on_bus_events(&[HwBusEvent::EntertainmentMute(false)], 24_328);

        // Routes cleanly spaced at 24_420 -> 24_480 -> 24_540, confirms via 0x019D, and
        // post-settle knob turn at 25_100 (> 500 ms after 24_540) pops HUD immediately!
        assert!(has_tau_route_cmd(&pw.tick(24_420).bus_tx));
        assert!(has_tau_route_cmd(&pw.tick(24_480).bus_tx));
        assert!(has_tau_route_cmd(&pw.tick(24_540).bus_tx));
        let _ = pw.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                crate::bus::SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    ..crate::bus::SoundSelectStatusSnapshot::default()
                },
            )],
            24_560,
        );
        let user_turn = pw.on_bus_events(&[vol_frame(12)], 25_100);
        assert!(find_ui(&user_turn).user_initiated);
        assert_eq!(find_ui(&user_turn).level, 12);

        // (b) Quiesce / starter-crank recovery: `first_amp_rx_ms` was already established during
        //     earlier driving (`vol=11`). On ACC recovery, TAU's booting placeholder `vol=0` at
        //     T_acc + 228 ms AND Bose's real `vol=11` at T_route + 53 ms MUST BOTH stay silent!
        let mut q = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: true,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = q.on_bus_events(&[HwBusEvent::VbsReady], 800);
        let _ = q.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            802,
        );
        let _ = q.tick(803);
        let _ = q.tick(863);
        let _ = q.tick(923);
        let _ = q.on_bus_events(&[vol_frame(11)], 950);
        assert_eq!(q.audio.media_volume(), 11);

        // ACC OFF -> Quiescing -> ACC ON at 10_600:
        let _ = q.on_gpio106_acc(false, 10_000);
        let _ = q.tick(10_550);
        assert!(q.power.quiescing);
        let _ = q.on_gpio106_acc(true, 10_600);
        assert!(!q.audio.tau_gate.routed);

        let q_placeholder = q.on_bus_events(&[vol_frame(0)], 10_828);
        assert!(
            !find_ui(&q_placeholder).user_initiated,
            "quiesce recovery placeholder vol=0 at T_acc + 228 ms must NOT flash Volume HUD"
        );
        let _ = q.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_829);
        let _ = q.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 11_425);
        assert!(has_tau_route_cmd(&q.tick(11_525).bus_tx));
        assert!(has_tau_route_cmd(&q.tick(11_585).bus_tx));
        assert!(has_tau_route_cmd(&q.tick(11_645).bus_tx));

        let q_restore = q.on_bus_events(&[vol_frame(11)], 11_698);
        assert_eq!(q.audio.media_volume(), 11);
        assert!(q.audio.tau_gate.is_route_confirmed());
        assert!(
            !find_ui(&q_restore).user_initiated,
            "post-route Bose vol=11 sync at T_route + 53 ms must NOT flash Volume HUD"
        );

        let q_knob = q.on_bus_events(&[vol_frame(12)], 12_200);
        assert!(find_ui(&q_knob).user_initiated);
        assert_eq!(find_ui(&q_knob).level, 12);
    }

    #[test]
    fn safe_shutdown_during_post_acc_wake_blocks_cmumedia_unmute_and_cancels_bose_drop() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            702,
        );
        let _ = eng.on_gpio106_acc(true, 10_000);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
        assert!(eng.audio.is_bose());

        // SafeShutdown arrives mid-wake while `power.acc_on` is STILL `true`: EmitShutdown mutes
        // Bose (`TauMute(true, EVENT)`), sets `quiescing = true`, and cancels pending wake drops.
        let ss = eng.on_bus_events(&[HwBusEvent::SafeShutdown], 10_400);
        assert!(eng.power.acc_on);
        assert!(eng.power.quiescing);
        assert!(ss.bus_tx.contains(&HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }));
        assert_eq!(eng.next_poll_timeout_ms(10_400), 100);

        // Even if `AmpTrim(bose=true)` arrives and time advances past both 1,200 ms fallback and
        // 2,000 ms transient expiry (and into `powerdown_sent`), TauRouteGate MUST emit ZERO
        // CMUMEDIA / TauMute(false) commands and MUST NOT flip `bose_amp = false`!
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 10_825);
        for t in [10_925u64, 11_200, 12_000, 12_500] {
            let step = eng.tick(t);
            assert!(
                !has_tau_route_cmd(&step.bus_tx),
                "SafeShutdown/quiescing must NEVER unmute or route TAU at t={t}: {:?}",
                step.bus_tx
            );
        }
        assert!(!eng.audio.tau_gate.routed);
        assert!(eng.audio.is_bose());
    }

    #[test]
    fn wave24a_prewake_acc_on_defers_transient_019c_eq_polls_0244_and_gates_0243_in_stealth() {
        use mzd_protocol::AudioEqParam;
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(eng.power.stealth_dark);

        // 1. Pre-Wake: VBS Ready + LastMode + 0x0245 arrive while stealth_dark=true.
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 737);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            739,
        );
        let pw_vol = eng.on_bus_events(
            &[HwBusEvent::PromptVolumes {
                bthf_vol: 20,
                ringtone_vol: 15,
                navi_vol: 18,
            }],
            745,
        );
        assert!(eng.audio.is_vol_mgr_hydrated());
        assert!(!pw_vol.persist_hw_prefs, "no hw-prefs write during stealth");
        assert!(pw_vol.bus_tx.is_empty());

        // Even with vol_mgr_hydrated=true, prompt volume edits during stealth_dark MUST NOT emit 0x0243!
        let (_, stealth_cmd) = eng.handle_command(
            HalCommand::SetVolume {
                level: 25,
                stream: Some(AudioStream::Nav),
            },
            1_000,
        );
        assert!(
            stealth_cmd
                .bus_tx
                .iter()
                .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })),
            "must NOT emit 0x0243 while stealth_dark: {:?}",
            stealth_cmd.bus_tx
        );

        // 2. ACC ON wake emits TauGetPromptVolumes (0x0244) and ZERO TAU routing commands at T+0!
        let acc_out = eng.on_gpio106_acc(true, 10_000);
        assert!(acc_out.bus_tx.contains(&HwBusCommand::TauGetPromptVolumes));
        assert!(!has_tau_route_cmd(&acc_out.bus_tx));

        // Re-hydrate 0x0245 response right after ACC-ON wake poll (`nav=18`).
        let _ = eng.on_bus_events(
            &[HwBusEvent::PromptVolumes {
                bthf_vol: 20,
                ringtone_vol: 15,
                navi_vol: 18,
            }],
            10_020,
        );

        // P1-2: At T_acc + 100 ms (`10_100 ms`, BEFORE 0x019C bose=false arrives at 10_225 ms so
        // `has_pending_bose_transient()` is still false!), a booting TAU placeholder `0x019B`
        // (`Nav vol=0`) during `in_post_acc_settle` MUST NOT clobber `nav_vol=18` or emit `0x0243`!
        let early_019b = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                navi_vol_active: Some(true),
                volume: Some(0),
                ..crate::bus::AmpStatus2Snapshot::default()
            })],
            10_100,
        );
        assert!(
            early_019b.bus_tx.is_empty(),
            "post-ACC pre-route 0x019B must NEVER emit 0x0243: {:?}",
            early_019b.bus_tx
        );
        assert_eq!(eng.audio.nav_volume(), 18);

        // 3. T_acc + 225 ms: transient `0x019c` with `bose_amp=false` + bogus EQ MUST be deferred
        //    without mutating `bose_amp` OR `AudioController::eq`!
        let blip = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                audiopilot: Some(false),
                centerpoint: Some(false),
                bose_amp: Some(false),
                bass: Some(6),
                treble: Some(-6),
                balance: Some(8),
                fade: Some(-8),
                speed_volume: Some(7),
            })],
            10_225,
        );
        assert!(eng.audio.is_bose());
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Treble), Some(&0));
        assert!(!eng
            .audio
            .eq_values()
            .contains_key(&AudioEqParam::SpeedVolume));
        assert!(!blip.persist_hw_prefs);
        assert!(blip
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::Audio { .. })));

        // Partial-mask EQ-only 0x019c while `pending_bose_false_drop` is active is also suppressed!
        let partial_blip = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                bass: Some(5),
                ..AmpStatus1Snapshot::default()
            })],
            10_250,
        );
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));
        assert!(partial_blip.hal_events.is_empty());

        // 4. T_acc + 824 ms: real Bose 0x019c wakes -> hydrates Treble=-1, Centerpoint=1, AudioPilot=1!
        let bose_wake = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                audiopilot: Some(true),
                centerpoint: Some(true),
                bose_amp: Some(true),
                bass: Some(0),
                treble: Some(-1),
                balance: Some(0),
                fade: Some(0),
                speed_volume: Some(0),
            })],
            10_824,
        );
        assert!(eng.audio.is_bose());
        assert!(bose_wake.persist_hw_prefs);
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Treble), Some(&-1));
        assert_eq!(
            eng.audio.eq_values().get(&AudioEqParam::Centerpoint),
            Some(&1)
        );
        assert_eq!(
            eng.audio.eq_values().get(&AudioEqParam::Audiopilot),
            Some(&1)
        );
        assert!(!eng
            .audio
            .eq_values()
            .contains_key(&AudioEqParam::SpeedVolume));

        // +100 ms settle starts spaced CMUMEDIA route cleanly (`10_924` -> `10_984` -> `11_044`).
        let route_tick0 = eng.tick(10_924);
        assert!(has_tau_route_cmd(&route_tick0.bus_tx));
        let _ = eng.tick(10_984);
        let _ = eng.tick(11_044);
        assert!(eng.audio.tau_gate.routed);
    }

    #[test]
    fn wave24a_prewake_standard_car_preserves_deferred_019c_eq_on_expiry() {
        use mzd_protocol::AudioEqParam;
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true, // Default before standard trim is detected
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x03,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x03,
            }],
            710,
        );
        let _ = eng.on_gpio106_acc(true, 10_000);

        // Standard car emits 0x019C (bose=false + custom EQ) at T_acc + 225 ms -> deferred for 2 s.
        let _ = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                audiopilot: Some(false),
                centerpoint: Some(false),
                bose_amp: Some(false),
                bass: Some(2),
                treble: Some(-2),
                balance: Some(3),
                fade: Some(-3),
                speed_volume: Some(5),
            })],
            10_225,
        );
        // Partial-mask follow-up merges into deferred snapshot while still keeping live EQ untouched.
        let _ = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                bass: Some(4),
                ..AmpStatus1Snapshot::default()
            })],
            10_250,
        );
        assert!(eng.audio.is_bose());
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));

        // At T_acc + 2,000 ms (12,000 ms), suppression window expires -> flips to Standard trim
        // AND hydrates the cached deferred 0x019C EQ values (including SpeedVolume=5)!
        let exp = eng.tick(12_000);
        assert!(!eng.audio.is_bose());
        assert!(exp.persist_hw_prefs);
        assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&4));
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
    }

    #[test]
    fn camera_ever_detected_keeps_6v_warm_after_idle_streamoff_and_persists_across_boots() {
        let dir =
            std::env::temp_dir().join(format!("mzd-w25-cam-detected-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs_path = dir.join("hw-prefs.cfg");

        // 1. Cameraless / bench CMU: never sees Locked -> camera_ever_detected stays false,
        //    no hw-prefs write, and 6 V rail turns OFF after 30 s boot cooldown.
        let mut bench =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        assert!(!bench.camera_ever_detected());
        assert_eq!(
            bench.tick(100).bus_tx,
            vec![HwBusCommand::CameraPower(true)]
        );
        let bench_no_sig = bench.on_camera_signal_state(CameraSignalState::NoSignal, 1_000);
        assert!(!bench.camera_ever_detected());
        assert!(!bench_no_sig.persist_hw_prefs);
        assert_eq!(
            bench.tick(35_000).bus_tx,
            vec![HwBusCommand::CameraPower(false)]
        );

        // 2. Real car (exact Wave 24B boot-005 @ 1890 s sequence):
        //    Reverse locks camera -> latches camera_ever_detected + persists hw-prefs once ->
        //    exits Reverse -> mzd-cam IDLE_STREAMOFF drops cam_signal back to Unknown ->
        //    highway >= 20 km/h for 10 s turns 6 V OFF -> slowing <= 15 km/h to park
        //    RE-ENABLES 6 V power BEFORE Reverse engages!
        let mut car = MzdCoreEngine::new(
            EngineConfig {
                hw_prefs_path: Some(prefs_path.clone()),
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(!car.camera_ever_detected());
        let _ = car.on_gpio43_edge(true, 1_000);
        let lock_out = car.on_camera_signal_state(CameraSignalState::Locked, 1_350);
        assert!(car.camera_ever_detected());
        assert!(lock_out.persist_hw_prefs);
        // Repeat Locked must NOT re-trigger hw-prefs writes.
        let dup_lock = car.on_camera_signal_state(CameraSignalState::Locked, 1_400);
        assert!(!dup_lock.persist_hw_prefs);

        // Persist hw-prefs to disk for Boot #2 check below.
        car.export_hw_prefs()
            .save_file_atomic(&prefs_path)
            .expect("save hw-prefs");

        // Exit Reverse at 5 s; 3 s later (8 s) mzd-cam enters IDLE_STREAMOFF (cam_signal -> Unknown).
        let _ = car.on_gpio43_edge(false, 5_000);
        let idle_out = car.on_camera_signal_state(CameraSignalState::Unknown, 8_000);
        assert!(!idle_out.persist_hw_prefs);
        assert_eq!(
            car.snapshot(8_000).camera_sig_state,
            CameraSignalState::Unknown as u8
        );
        assert!(car.camera_ever_detected());

        // Past 30 s post-Reverse cooldown at low speed (10 km/h): 6 V power MUST STAY ON!
        let _ = car.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 100,
                gear: VehicleGear::Drive,
            }],
            40_000,
        );
        assert!(
            car.tick(40_000).bus_tx.is_empty(),
            "6 V rail must stay warm <= 15 km/h even after IDLE_STREAMOFF dropped cam_signal to Unknown"
        );

        // Highway cruise (>= 20 km/h for 10 s): 6 V rail turns OFF cleanly.
        let _ = car.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 500,
                gear: VehicleGear::Drive,
            }],
            50_000,
        );
        assert!(car.tick(50_000).bus_tx.is_empty());
        assert_eq!(
            car.tick(60_000).bus_tx,
            vec![HwBusCommand::CameraPower(false)]
        );

        // 30 minutes later (1890 s), driver slows to 12 km/h to park -> 6 V rail RE-ENABLES
        // BEFORE shifting into Reverse so ADV7182 has pre_lock=1!
        let _ = car.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 120,
                gear: VehicleGear::Drive,
            }],
            1_885_000,
        );
        assert_eq!(
            car.tick(1_885_000).bus_tx,
            vec![HwBusCommand::CameraPower(true)]
        );

        // 3. Boot #2 (forward-pullout drive — NEVER shifts into Reverse at departure!):
        //    Hydrates camera_ever_detected=true from hw-prefs.cfg so 6 V stays warm & re-enables < 15 km/h!
        let mut car2 = MzdCoreEngine::new(
            EngineConfig {
                hw_prefs_path: Some(prefs_path.clone()),
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(car2.camera_ever_detected());
        assert_eq!(car2.tick(100).bus_tx, vec![HwBusCommand::CameraPower(true)]);
        // Past 30 s boot cooldown at 0 km/h with cam_signal still Unknown -> MUST stay ON!
        assert!(car2.tick(35_000).bus_tx.is_empty());
        // Highway >= 20 km/h for 10 s -> OFF, then slow <= 15 km/h -> ON!
        let _ = car2.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 400,
                gear: VehicleGear::Drive,
            }],
            40_000,
        );
        assert!(car2.tick(40_000).bus_tx.is_empty());
        assert_eq!(
            car2.tick(50_000).bus_tx,
            vec![HwBusCommand::CameraPower(false)]
        );
        let _ = car2.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 100,
                gear: VehicleGear::Drive,
            }],
            90_000,
        );
        assert_eq!(
            car2.tick(90_000).bus_tx,
            vec![HwBusCommand::CameraPower(true)]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave25b_w25_boot002_prewake_dropped_01b4_bounded_retry_019d_confirm_and_zero_hud_flash() {
        use crate::bus::{
            SoundSelectStatusSnapshot, TauStatusSnapshot, TAU_CONNECT_CONNECTED,
            TAU_CONNECT_DISCONNECTED,
        };

        // Exact real-car Wave 25 `boot-002` Pre-Wake replay (`acc=false, prewake=true, bose=true`):
        // - Pre-Wake: VBS Ready @ 858, LastMode @ 860, VolMgr @ 864 -> ZERO TAU route TX.
        // - ACC ON @ 5,423 ms -> emits `TauQueryStatus` (0x01D5 [95,01]) + `TauGetPromptVolumes`,
        //   ZERO premature TAU route TX at T+0.
        // - VIP replies `0x0195 Disconnected (2)` @ 5,440 ms; TAU placeholder `0x019B vol=0` @ 5,654;
        //   transient `0x019C bose=false` @ 5,655 (deferred!); `0x019C bose=true` @ 6,252.
        // - Because `0x0195` explicitly said `Disconnected`, gate waits for `0x0195 Connected (1)`
        //   @ 6,300 ms -> +100 ms settle starts Attempt #1 @ 6,400 ms (60 ms spaced!).
        // - Waking TAU drops Attempt #1 (sends `0x019D active_src=0x00`) & Retry #1 (+600 ms = 7,000);
        //   Retry #2 (+1,400 ms = 7,800) succeeds -> TAU replies `0x019D active_src=0x10` @ 7,890
        //   (while `EventMute OFF` STILL fires at 7,920!) and `0x019B vol=9` @ 7,950 (SILENT `ui=0`!).
        // - Remaining retries (+2,600 / +4,200 ms) are cancelled immediately (`next_poll_timeout_ms=100`);
        //   post-settle physical knob turn @ 8,500 pops Volume HUD (`ui=1`).
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert!(eng.power.stealth_dark);

        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 858);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            860,
        );
        let _ = eng.on_bus_events(
            &[HwBusEvent::PromptVolumes {
                bthf_vol: 25,
                ringtone_vol: 14,
                navi_vol: 28,
            }],
            864,
        );
        assert!(!has_tau_route_cmd(&eng.tick(4_000).bus_tx));

        // 1. ACC ON @ 5,423 ms -> proactively sends `0x01D5 [95, 01]` (`TauQueryStatus`) + `0x0244`.
        let acc_out = eng.on_gpio106_acc(true, 5_423);
        assert!(acc_out.bus_tx.contains(&HwBusCommand::TauQueryStatus));
        assert!(acc_out.bus_tx.contains(&HwBusCommand::TauGetPromptVolumes));
        assert!(!has_tau_route_cmd(&acc_out.bus_tx));

        // 2. VIP replies `0x0195 Disconnected (2)` @ 5,440 ms while TAU is still powered off.
        let _ = eng.on_bus_events(
            &[HwBusEvent::TauStatus(
                TauStatusSnapshot {
                    tau_type: Some(0),
                    dest_code: Some(1),
                    xm_config: Some(1),
                    connect_standby: Some(TAU_CONNECT_DISCONNECTED),
                    rses_connect: Some(0),
                    aux_connect: Some(0),
                    dab_config: Some(0),
                    ..TauStatusSnapshot::default()
                }
                .with_raw(&[0x7f, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00]),
            )],
            5_440,
        );

        // 3. TAU placeholder `0x019B vol=0` @ 5,654 + transient `0x019C bose=false` @ 5,655 + `bose=true` @ 6,252.
        let vol_frame = |vol| {
            HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(false),
                volume: Some(vol),
                ..crate::bus::AmpStatus2Snapshot::default()
            })
        };
        let _ = eng.on_bus_events(&[vol_frame(0)], 5_654);
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 5_655);
        assert!(eng.audio.is_bose());
        let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 6_252);

        // Even at 6,352 (+100 ms after bose=true), `0x0195` still says Disconnected -> waits for
        // `0x0195 Connected (1)` (bounded by 5,423 + 1,200 = 6,623)!
        assert!(!has_tau_route_cmd(&eng.tick(6_299).bus_tx));

        // 4. `0x0195 Connected (1)` arrives @ 6,300 -> +100 ms settle starts Attempt #1 @ 6,400!
        let _ = eng.on_bus_events(
            &[HwBusEvent::TauStatus(
                TauStatusSnapshot {
                    tau_type: Some(0),
                    dest_code: Some(1),
                    xm_config: Some(1),
                    connect_standby: Some(TAU_CONNECT_CONNECTED),
                    rses_connect: Some(0),
                    aux_connect: Some(0),
                    dab_config: Some(0),
                    ..TauStatusSnapshot::default()
                }
                .with_raw(&[0x7f, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00]),
            )],
            6_300,
        );
        assert_eq!(eng.next_poll_timeout_ms(6_395), 5);
        assert!(!has_tau_route_cmd(&eng.tick(6_399).bus_tx));

        // Attempt #1 spaced 60 ms apart (`6,400` -> `6,460` -> `6,520`).
        let a1_s0 = eng.tick(6_400);
        assert_eq!(
            a1_s0.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        assert!(!has_tau_route_cmd(&eng.tick(6_459).bus_tx));
        let a1_s1 = eng.tick(6_460);
        assert_eq!(
            a1_s1.bus_tx,
            vec![HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_NONE,
            }]
        );
        let a1_s2 = eng.tick(6_520);
        assert_eq!(
            a1_s2.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        assert!(eng.audio.tau_gate.routed);
        assert!(!eng.audio.tau_gate.is_route_confirmed());

        // 5. Waking TAU dropped Attempt #1 (`0x019D active_src=0x00 NONE` does NOT confirm!).
        let _ = eng.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                SoundSelectStatusSnapshot {
                    active_src: 0x00,
                    interrupt_idx: 0,
                    ducking_state: 0,
                    ..SoundSelectStatusSnapshot::default()
                }
                .with_raw(&[0x01, 0x00, 0x00, 0x00]),
            )],
            6_600,
        );
        assert!(!eng.audio.tau_gate.is_route_confirmed());

        // 6. Retry #1 fires at 6,400 + 600 = 7,000 ms (spaced 60 ms apart: 7,000 / 7,060 / 7,120).
        assert!(!has_tau_route_cmd(&eng.tick(6_999).bus_tx));
        let r1_s0 = eng.tick(7_000);
        assert_eq!(
            r1_s0.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        let r1_s1 = eng.tick(7_060);
        assert_eq!(
            r1_s1.bus_tx,
            vec![HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_NONE,
            }]
        );
        let r1_s2 = eng.tick(7_120);
        assert_eq!(
            r1_s2.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        assert!(!eng.audio.tau_gate.is_route_confirmed());

        // 7. Retry #2 fires at 6,400 + 1,400 = 7,800 ms (7,800 EventMute ON -> 7,860 SourceSelect).
        assert!(!has_tau_route_cmd(&eng.tick(7_799).bus_tx));
        assert!(has_tau_route_cmd(&eng.tick(7_800).bus_tx));
        assert_eq!(
            eng.tick(7_860).bus_tx,
            vec![HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_NONE,
            }]
        );

        // TAU accepts Retry #2 and emits `0x019D active_src=0x10 CMUMEDIA` at 7,890 ms!
        let _ = eng.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    interrupt_idx: 0,
                    ducking_state: 0,
                    ..SoundSelectStatusSnapshot::default()
                }
                .with_raw(&[0x01, 0x10, 0x00, 0x00]),
            )],
            7_890,
        );
        assert!(eng.audio.tau_gate.is_route_confirmed());

        // EventMute OFF MUST STILL emit at 7,920 ms (never leave TAU stuck event-muted!).
        let r2_s2 = eng.tick(7_920);
        assert_eq!(
            r2_s2.bus_tx,
            vec![HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            }]
        );
        assert_eq!(
            eng.next_poll_timeout_ms(7_921),
            100,
            "confirmation must cancel remaining retries immediately -> 100 ms idle"
        );

        // 8. Initial post-retry `0x019B vol=9` @ 7,950 hydrates silently (`ui=0`, ZERO Volume HUD!).
        let recover_vol = eng.on_bus_events(&[vol_frame(9)], 7_950);
        let recover_ui = recover_vol
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("VolumeUi on recovery");
        assert!(
            !recover_ui.user_initiated,
            "initial post-retry 0x019B vol=9 must NOT flash unsolicited Volume HUD"
        );
        assert_eq!(eng.audio.media_volume(), 9);

        // 9. Remaining retry timestamps (`9,000` & `10,600`) emit ZERO TAU route commands!
        assert!(!has_tau_route_cmd(&eng.tick(9_000).bus_tx));
        assert!(!has_tau_route_cmd(&eng.tick(10_600).bus_tx));

        // 10. Post-settle physical volume knob turn (`8,500 ms` -> `> 500 ms` after `7,920`, `9 -> 10`)
        //     immediately pops Volume HUD (`ui=1`)!
        let knob_turn = eng.on_bus_events(&[vol_frame(10)], 8_500);
        let knob_ui = knob_turn
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("VolumeUi on knob turn");
        assert!(knob_ui.user_initiated);
        assert_eq!(knob_ui.level, 10);

        // Verify flight recorder contains every single Wave 25B telemetry milestone!
        let log = dump_flight_log(&mut eng, 10_700);
        assert!(
            log.contains("tau_status connect=Some(2)(Disconnected)"),
            "{log}"
        );
        assert!(
            log.contains("tau_status connect=Some(1)(Connected)"),
            "{log}"
        );
        assert!(log.contains("tau_route_step attempt=1 done=false"), "{log}");
        assert!(log.contains("tau_route_step attempt=1 done=true"), "{log}");
        assert!(log.contains("retry=true attempt=2"), "{log}");
        assert!(log.contains("retry=true attempt=3"), "{log}");
        assert!(
            log.contains("sound_select active_src=0x10 int=0 duck=0 confirmed=true raw=01100000"),
            "{log}"
        );
    }

    #[test]
    fn wave27_eq_pending_tx_settle_and_flight_recorder_logs() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // User drags Bass -> +4 at t=1_000 ms
        let (ack, set_out) = eng.handle_command(
            HalCommand::SetEq {
                param: mzd_protocol::AudioEqParam::Bass,
                value: 4,
            },
            1_000,
        );
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(
            set_out.bus_tx,
            vec![HwBusCommand::TauEq {
                param: mzd_protocol::AudioEqParam::Bass,
                value: 4,
            }]
        );

        // Stale pre-TX 0x019c (Bass=0) at t=1_150 ms is suppressed (zero snap-back, zero Audio event!)
        let stale_out = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                bass: Some(0),
                ..AmpStatus1Snapshot::default()
            })],
            1_150,
        );
        assert!(
            !stale_out
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::Audio { .. })),
            "stale pre-TX 0x019c echo must not emit HalEvent::Audio: {:?}",
            stale_out.hal_events
        );
        assert_eq!(
            eng.audio.eq_values().get(&mzd_protocol::AudioEqParam::Bass),
            Some(&4)
        );

        // After 450 ms settle window expires (t=1_500), authoritative TAU Bass=3 applies & logs!
        let exp_out = eng.on_bus_events(
            &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
                bass: Some(3),
                ..AmpStatus1Snapshot::default()
            })],
            1_500,
        );
        assert!(exp_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::Audio { .. })));
        assert_eq!(
            eng.audio.eq_values().get(&mzd_protocol::AudioEqParam::Bass),
            Some(&3)
        );

        let log = dump_flight_log(&mut eng, 1_600);
        assert!(log.contains("amp_eq_tx param=Bass val=4"), "{log}");
        assert!(log.contains("amp_eq_rx bose=true bass=Some(3)"), "{log}");
    }

    #[test]
    fn wave27_hud_auto_detect_prefs_persistence_tx_and_safety_auto_clears() {
        use mzd_protocol::HudGuidanceSource;

        let dir =
            std::env::temp_dir().join(format!("mzd-w27-hud-engine-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prefs_path = dir.join("hw-prefs.cfg");

        // 1. Fresh default engine starts fail-closed (Unsupported, hud_live_tx=false, ZERO TX).
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                hw_prefs_path: Some(prefs_path.clone()),
                region: VehicleRegion::Europe,
                ..EngineConfig::default()
            },
            Arc::clone(&rev),
        );
        assert_eq!(eng.oem.policy.hud_support, CapabilitySupport::Unsupported);
        assert!(!eng.oem.policy.hud_live_tx);
        let (ack_un, out_un) = eng.handle_command(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "Right".to_string(),
                distance_m: 400,
                road: Some("Main St".to_string()),
                speed_limit_kph: Some(89),
            },
            100,
        );
        assert_eq!(ack_un.status, AckStatus::Unsupported);
        assert!(out_un.bus_tx.is_empty());

        // 2. Passive 0x0124 reports equipped=true + Imperial (dist_unit_cfg=2) -> promotes & persists!
        let det_out = eng.on_bus_events(
            &[HwBusEvent::HudEquipment {
                equipped: Some(true),
                active: None,
                hud_type: None,
                version_status: Some(1),
                dist_unit_cfg: Some(2),
            }],
            200,
        );
        assert!(det_out.persist_hw_prefs);
        assert_eq!(eng.oem.policy.hud_support, CapabilitySupport::Verified);
        assert!(eng.oem.policy.hud_live_tx);
        assert!(eng.build_hello().has_hud);
        assert!(eng.build_hello().hud_live_tx_enabled);
        eng.export_hw_prefs().save_file_atomic(&prefs_path).unwrap();

        // 3. Cold-boot reload from persisted hw-prefs pre-enables HUD immediately!
        let mut cold = MzdCoreEngine::new(
            EngineConfig {
                hw_prefs_path: Some(prefs_path.clone()),
                region: VehicleRegion::NorthAmerica,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert_eq!(cold.oem.policy.hud_support, CapabilitySupport::Verified);
        assert!(cold.oem.policy.hud_live_tx);
        assert!(cold.build_hello().has_hud);
        // Non-HUD 0x0124 demotes back to Unsupported and persists hud_equipped=Some(false)!
        let demote = cold.on_bus_events(
            &[HwBusEvent::HudEquipment {
                equipped: Some(false),
                active: None,
                hud_type: None,
                version_status: Some(0),
                dist_unit_cfg: Some(1),
            }],
            300,
        );
        assert!(demote.persist_hw_prefs);
        assert_eq!(cold.oem.policy.hud_support, CapabilitySupport::Unsupported);
        assert!(!cold.oem.policy.hud_live_tx);
        assert_eq!(cold.export_hw_prefs().hud_equipped, Some(false));

        // 4. Forced bench override (`hud_live_tx_forced=true`) ignores non-HUD 0x0124 demotion!
        let mut forced = MzdCoreEngine::new(
            EngineConfig {
                has_hud: true,
                hud_live_tx_forced: true,
                oem_policy: OemBusTxPolicy {
                    hud_support: CapabilitySupport::Verified,
                    hud_live_tx: true,
                    bcm_live_tx: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = forced.on_bus_events(
            &[HwBusEvent::HudEquipment {
                equipped: Some(false),
                active: None,
                hud_type: None,
                version_status: None,
                dist_unit_cfg: None,
            }],
            350,
        );
        assert!(forced.oem.policy.hud_live_tx);

        // 5. SetHudNav from primary Guest (cid=1) emits 0x0132 + DE5E (Imperial from 0x0124!) + DE5F;
        //    secondary CLI (cid=2) disconnect MUST NOT clear primary Guest's HUD!
        let _ = eng.on_guest_count_changed(1, 350);
        let _ =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(1001), 1, 360);
        let (ack_nav, nav_out) = eng.handle_command_from_peer(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "Right".to_string(),
                distance_m: 403,
                road: Some("Main St".to_string()),
                speed_limit_kph: Some(89),
            },
            Some(1001),
            1,
            400,
        );
        assert_eq!(ack_nav.status, AckStatus::Ok);
        assert_eq!(nav_out.bus_tx.len(), 4); // 0x0132 + DE5E + 2x DE5F
        assert_eq!(
            nav_out.bus_tx[0],
            HwBusCommand::HudNaviSignal { state: 0x01 }
        );
        assert_eq!(
            nav_out.bus_tx[1],
            HwBusCommand::HudNavPrimary {
                dir_icon: 3,
                dist_x10: 3, // 0.3 mi (Imperial from 0x0124 overrides region=Europe!)
                dist_unit: crate::hud::HUD_DIST_UNIT_MILES,
                speed_limit: 55,
                speed_unit: crate::hud::HUD_SPEED_UNIT_MPH,
                sync_bit: 1,
            }
        );

        // Secondary utility client disconnect preserves active HUD!
        let util_disc = eng.on_peer_disconnected(2, false, true, 1, 450);
        assert!(util_disc.bus_tx.is_empty());
        assert!(eng.hud_tx.is_active());

        // Non-owner ClearHud(Guest) preserves CarPlay's active HUD!
        let (ack_other_clr, other_clr_out) = eng.handle_command_from_peer(
            HalCommand::ClearHud {
                source: HudGuidanceSource::Guest,
            },
            Some(1001),
            1,
            460,
        );
        assert_eq!(ack_other_clr.status, AckStatus::Ok);
        assert!(other_clr_out.bus_tx.is_empty());
        assert!(eng.hud_tx.is_active());

        // 6. Safety auto-clear (a): Reverse engaged clears HUD with exact 3-frame Clear sequence!
        let rev_out = eng.on_gpio43_edge(true, 500);
        let expected_clear = [
            HwBusCommand::HudNavPrimary {
                dir_icon: 0,
                dist_x10: 0,
                dist_unit: 0,
                speed_limit: 0,
                speed_unit: 0,
                sync_bit: 0,
            },
            HwBusCommand::HudNavStreetPage {
                page_info: crate::hud::HUD_EMPTY_STREET_PAGE_INFO,
                sync_bit: 0,
                chars: [0; 5],
            },
            HwBusCommand::HudClearLanes,
        ];
        assert!(
            rev_out.bus_tx.windows(3).any(|w| w == expected_clear),
            "Reverse must emit exact 3-frame HUD clear sequence: {:?}",
            rev_out.bus_tx
        );
        assert!(!eng.hud_tx.is_active());
        assert_eq!(eng.oem.hud_owner(), None);
        let _ = eng.on_gpio43_edge(false, 600);

        // Re-activate HUD, then test safety auto-clear (b): ACC-OFF clears HUD & resets navi signal!
        let (ack_nav2, _) = eng.handle_command_from_peer(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "Left".to_string(),
                distance_m: 150,
                road: Some("Oak Ave".to_string()),
                speed_limit_kph: None,
            },
            Some(1001),
            1,
            700,
        );
        assert_eq!(ack_nav2.status, AckStatus::Ok);
        assert!(eng.hud_tx.is_active());
        let acc_off_out = eng.on_gpio106_acc(false, 800);
        assert!(acc_off_out.bus_tx.contains(&HwBusCommand::HudClearLanes));
        assert!(!eng.hud_tx.is_active());
        assert!(!eng.hud_tx.navi_signal_sent());

        // Restore ACC-ON -> re-activate HUD -> test safety auto-clear (c): primary Guest disconnect!
        let _ = eng.on_gpio106_acc(true, 900);
        let (ack_nav3, nav3_out) = eng.handle_command_from_peer(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "Straight".to_string(),
                distance_m: 1_000,
                road: Some("US-1".to_string()),
                speed_limit_kph: None,
            },
            Some(1001),
            1,
            1_000,
        );
        assert_eq!(ack_nav3.status, AckStatus::Ok);
        assert_eq!(
            nav3_out.bus_tx[0],
            HwBusCommand::HudNaviSignal { state: 0x01 },
            "must re-emit 0x0132 DD58 0x01 after ACC-OFF wake"
        );
        let disc_out = eng.on_peer_disconnected(1, true, false, 0, 1_100);
        assert_eq!(disc_out.bus_tx.len(), 3);
        assert_eq!(disc_out.bus_tx[2], HwBusCommand::HudClearLanes);
        assert!(!eng.hud_tx.is_active());

        let log = dump_flight_log(&mut eng, 1_200);
        assert!(log.contains("hud_hw equipped=Some(true)"), "{log}");
        assert!(
            log.contains("hud_nav_tx icon=3 dist=3u2 spd=55u1 sync=1 street=\"Main St\""),
            "{log}"
        );
        assert!(log.contains("hud_nav_clear reason=reverse"), "{log}");
        assert!(log.contains("hud_nav_clear reason=acc_off"), "{log}");
        assert!(
            log.contains("hud_nav_clear reason=guest_disconnect"),
            "{log}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave28_maintenance_action_safety_interlocks_and_flight_logging() {
        use mzd_protocol::{
            MaintenanceAction, MAINT_ACTION_POLL_ENGINE_CONF, MAINT_ACTION_RESET_AVG_FUEL,
            MAINT_ACTION_RESET_OIL_CHANGE, MAINT_ACTION_RESET_OIL_DETERIORATION,
            MAINT_ACTION_RESET_SCHEDULED_MAINT, MAINT_ACTION_RESET_TIRE_ROTATION,
            MAINT_ACTION_SET_OIL_MONITOR_MODE, MAINT_ACTION_SET_SCHEDULED_DIST,
            MAINT_ACTION_SET_SCHEDULED_PERIOD, MAINT_SCHED_DIST_MAX,
        };

        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // 1. Unknown action fails closed with InvalidValue and ZERO bus TX.
        let (ack_unk, out_unk) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: 9,
                value_u8: 0,
                distance_u32: 0,
            }),
            100,
        );
        assert_eq!(ack_unk.status, AckStatus::InvalidValue);
        assert!(out_unk.bus_tx.is_empty());

        // 2. Reverse inhibits write actions (`InhibitedByReverse`) while allowing read-only poll.
        let _ = eng.on_gpio43_edge(true, 200);
        let (ack_rev_w, out_rev_w) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            }),
            210,
        );
        assert_eq!(ack_rev_w.status, AckStatus::InhibitedByReverse);
        assert!(out_rev_w.bus_tx.is_empty());

        let (ack_rev_poll, out_rev_poll) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_POLL_ENGINE_CONF,
                value_u8: 0,
                distance_u32: 0,
            }),
            220,
        );
        assert_eq!(ack_rev_poll.status, AckStatus::Ok);
        assert_eq!(
            out_rev_poll.bus_tx,
            vec![HwBusCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_POLL_ENGINE_CONF,
                value_u8: 0,
                distance_u32: 0,
            })]
        );
        let _ = eng.on_gpio43_edge(false, 250);

        // 3. Moving (`speed_kph_x10 > 0`) blocks writes with `BlockedByInterlock` (poll still allowed).
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 50,
                gear: mzd_protocol::VehicleGear::Drive,
            }],
            300,
        );
        let (ack_mv, out_mv) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_DIST,
                value_u8: 0,
                distance_u32: 10_000,
            }),
            310,
        );
        assert_eq!(ack_mv.status, AckStatus::BlockedByInterlock);
        assert!(out_mv.bus_tx.is_empty());

        let (ack_mv_poll, out_mv_poll) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_POLL_ENGINE_CONF,
                value_u8: 0,
                distance_u32: 0,
            }),
            320,
        );
        assert_eq!(ack_mv_poll.status, AckStatus::Ok);
        assert_eq!(out_mv_poll.bus_tx.len(), 1);

        // Stop vehicle -> parked!
        let _ = eng.on_bus_events(
            &[HwBusEvent::WheelSpeed {
                speed_kph_x10: 0,
                gear: mzd_protocol::VehicleGear::Park,
            }],
            350,
        );

        // 4. ACC-OFF / stealth_dark / quiescing block writes with `BlockedByInterlock`.
        let _ = eng.on_gpio106_acc(false, 400);
        let (ack_acc, out_acc) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            }),
            410,
        );
        assert_eq!(ack_acc.status, AckStatus::BlockedByInterlock);
        assert!(out_acc.bus_tx.is_empty());
        let _ = eng.on_gpio106_acc(true, 450);

        // 4b. Wave 30: IG1 OFF (`Off`, `Acc`) and cranking (`Start`) MUST fail closed on writes
        //     (`BlockedByInterlock`, 0 bus TX) while read-only `PollEngineConf` stays allowed!
        for (idx, blocked_ign) in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start]
            .iter()
            .copied()
            .enumerate()
        {
            let ts = 460 + (idx as u64) * 10;
            let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(blocked_ign)], ts);
            let (ack_ign, out_ign) = eng.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                ts + 2,
            );
            assert_eq!(
                ack_ign.status,
                AckStatus::BlockedByInterlock,
                "maintenance write must fail closed in {blocked_ign:?}"
            );
            assert!(out_ign.bus_tx.is_empty());

            let (ack_poll_ign, out_poll_ign) = eng.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_POLL_ENGINE_CONF,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                ts + 4,
            );
            assert_eq!(
                ack_poll_ign.status,
                AckStatus::Ok,
                "PollEngineConf must stay allowed in {blocked_ign:?}"
            );
            assert_eq!(out_poll_ign.bus_tx.len(), 1);
        }

        // Transition to IgnitionState::Run (IG1 ON) so write validation & valid writes execute.
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionChanged(IgnitionState::Run)], 495);

        // 5. Invalid parameter values rejected fail-closed (`distance > 0x0001_FFFF`,
        //    `period == 31 || > 67`, `oil_mode != 1|2`, reset actions `4..=7` `> 1`).
        for bad in [
            MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_DIST,
                value_u8: 0,
                distance_u32: MAINT_SCHED_DIST_MAX + 1,
            },
            MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
                value_u8: 31,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
                value_u8: 68,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
                value_u8: 2,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_RESET_TIRE_ROTATION,
                value_u8: 2,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_CHANGE,
                value_u8: 2,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                value_u8: 0,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
                value_u8: 3,
                distance_u32: 0,
            },
            MaintenanceAction {
                action: MAINT_ACTION_RESET_AVG_FUEL,
                value_u8: 2,
                distance_u32: 0,
            },
        ] {
            let (ack_bad, out_bad) = eng.handle_command(HalCommand::MaintenanceAction(bad), 500);
            assert_eq!(ack_bad.status, AckStatus::InvalidValue, "for {bad:?}");
            assert!(out_bad.bus_tx.is_empty(), "for {bad:?}");
        }

        // Valid 17-bit max sentinel (`0x0001_FFFF`) succeeds on parked ACC-ON!
        let (ack_dist_max, out_dist_max) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_SET_SCHEDULED_DIST,
                value_u8: 0,
                distance_u32: MAINT_SCHED_DIST_MAX,
            }),
            550,
        );
        assert_eq!(ack_dist_max.status, AckStatus::Ok);
        assert_eq!(out_dist_max.bus_tx.len(), 1);

        // 6. Valid parked ACC-ON write queues bus TX and logs loudly in FlightRecorder!
        let (ack_ok, out_ok) = eng.handle_command(
            HalCommand::MaintenanceAction(MaintenanceAction {
                action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                value_u8: 0,
                distance_u32: 0,
            }),
            600,
        );
        assert_eq!(ack_ok.status, AckStatus::Ok);
        assert_eq!(out_ok.bus_tx.len(), 1);

        let log = dump_flight_log(&mut eng, 650);
        assert!(
            log.contains("maint_tx action=ResetOilDeterioration"),
            "flight log must record executed maintenance TX:\n{log}"
        );
    }

    #[test]
    fn wave30_ieloop_passive_promotion_persists_and_hydrates_frame1_across_cold_boot() {
        use crate::bus::EcoBusDelta;
        use mzd_protocol::{EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS, EEM_VALID_REGEN_EQUIP};

        let dir = std::env::temp_dir().join(format!("mzd-w30-ieloop-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs_path = dir.join("hw-prefs.cfg");

        // Boot 1 (no persisted hw-prefs.cfg yet): eco_snapshot starts empty.
        let cfg1 = EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        };
        let mut eng1 = MzdCoreEngine::new(cfg1, Arc::new(DualSourceReverse::new()));
        assert!(eng1.eco.eco_snapshot().is_none());
        assert_eq!(eng1.export_hw_prefs().ieloop_equipped, None);

        // Passive 0x0153 DC-DC proof promotes i-ELOOP and requests hw-prefs persistence once.
        let out1 = eng1.on_bus_events(
            &[HwBusEvent::EcoUpdate(EcoBusDelta {
                dcdc_ctl_start: Some(false),
                dcdc_dir_cnnct_rly: Some(false),
                dcdc_out_u_rq: Some(107),
                dcdc_soc_chrg_over_u_rq: Some(31),
                is_continuous_tick: true,
                ..EcoBusDelta::default()
            })],
            1_000,
        );
        assert!(out1.persist_hw_prefs);
        assert_eq!(eng1.export_hw_prefs().ieloop_equipped, Some(true));
        let snap1 = eng1.eco.eco_snapshot().expect("eco snapshot armed");
        assert_eq!(snap1.ieloop_equipped(), Some(true));
        assert_ne!(snap1.valid_mask & EEM_VALID_DCDC, 0);
        assert_ne!(snap1.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
        assert_ne!(snap1.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
        eng1.export_hw_prefs()
            .save_file_atomic(&prefs_path)
            .expect("atomic save hw-prefs.cfg");

        // Boot 2 (cold boot with persisted hw-prefs.cfg): Frame-1 eco_snapshot IMMEDIATELY knows
        // ieloop_equipped=true before ANY 0x0123 BF10 or 0x0153 frame arrives!
        let cfg2 = EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        };
        let mut eng2 = MzdCoreEngine::new(cfg2, Arc::new(DualSourceReverse::new()));
        let snap2 = eng2
            .eco
            .eco_snapshot()
            .expect("cold boot must pre-hydrate Frame-1 eco_snapshot from hw-prefs.cfg");
        assert_eq!(snap2.ieloop_equipped(), Some(true));
        assert_eq!(snap2.regen_type, 2);
        assert_ne!(snap2.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
        assert_ne!(snap2.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
        assert_eq!(snap2.istop_equipped(), None);
        let (ack_ready, out_ready) = eng2.handle_command(
            HalCommand::GuestReady {
                caps: mzd_protocol::GUEST_CAP_EXTENDED_TELEMETRY,
            },
            100,
        );
        assert_eq!(ack_ready.status, AckStatus::Ok);
        assert!(out_ready
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::EnergyEconomy(v) if v.ieloop_equipped() == Some(true))));

        // Subsequent live 0x0153 MUST NOT trigger redundant eMMC hw-prefs writes!
        let out2 = eng2.on_bus_events(
            &[HwBusEvent::EcoUpdate(EcoBusDelta {
                dcdc_ctl_start: Some(true),
                dcdc_dir_cnnct_rly: Some(true),
                dcdc_out_u_rq: Some(170),
                dcdc_soc_chrg_over_u_rq: Some(31),
                is_continuous_tick: true,
                ..EcoBusDelta::default()
            })],
            2_000,
        );
        assert!(!out2.persist_hw_prefs);

        // SimInject::EnergyEconomy fails closed on real hardware engine, succeeds on sim engine.
        let (ack_hw, _) = eng2.handle_command(
            HalCommand::SimInject(SimInject::EnergyEconomy(snap2)),
            2_100,
        );
        assert_eq!(ack_hw.status, AckStatus::Unsupported);

        let sim_cfg = EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        };
        let mut sim_eng = MzdCoreEngine::new(sim_cfg, Arc::new(DualSourceReverse::new()));
        let (ack_sim, out_sim) = sim_eng.handle_command(
            HalCommand::SimInject(SimInject::EnergyEconomy(snap2)),
            2_100,
        );
        assert_eq!(ack_sim.status, AckStatus::Ok);
        assert!(out_sim
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::EnergyEconomy(v) if *v == snap2)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fail_loudly_lifecycle_and_bt_commands_never_return_ok_when_unexecutable() {
        // 1. Uninstall & UsbUpdate(Install) fail closed with Unsupported when Two-Stage p4 is
        //    not installed (even if stock_backup_verified=true and battery>=11V!).
        let mut no_p4 = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                stock_backup_verified: true,
                two_stage_installed: Some(false),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = no_p4.handle_command(
            HalCommand::SimInject(SimInject::BatteryMv { mv: 13_200 }),
            100,
        );
        assert!(matches!(
            no_p4.lifecycle_event(100),
            HalEvent::Lifecycle {
                can_uninstall: false,
                ..
            }
        ));
        let (uninst_ack, uninst_out) = no_p4.handle_command(HalCommand::Uninstall, 110);
        assert_eq!(uninst_ack.status, AckStatus::Unsupported);
        assert!(!uninst_out.request_uninstall);

        let _ = no_p4.on_usb_bundle_changed(Some(sample_usb_bundle()), 120);
        assert!(!no_p4.can_install_active_bundle());
        let (inst_ack, inst_out) = no_p4.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
            130,
        );
        assert_eq!(inst_ack.status, AckStatus::Unsupported);
        assert!(inst_out.request_usb_update.is_none());

        // 2. Live-USB Try mode rejects Uninstall with Unsupported even if stock_backup_verified=true.
        let mut live_usb = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                live_usb: true,
                stock_backup_verified: true,
                two_stage_installed: Some(true),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let (live_uninst, live_out) = live_usb.handle_command(HalCommand::Uninstall, 100);
        assert_eq!(live_uninst.status, AckStatus::Unsupported);
        assert!(live_uninst.detail.contains("Live-USB"));
        assert!(!live_out.request_uninstall);

        // 3. Try-only USB bundle (`can_install=false`) rejects Install with Unsupported, and
        //    empty `bundle_dir` rejects both Try & Install with BadRequest (never silent Ok).
        let mut p4 = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                stock_backup_verified: true,
                two_stage_installed: Some(true),
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = p4.handle_command(
            HalCommand::SimInject(SimInject::BatteryMv { mv: 13_400 }),
            100,
        );
        let mut try_only = sample_usb_bundle();
        try_only.can_install = false;
        let _ = p4.on_usb_bundle_changed(Some(try_only), 110);
        let (try_only_ack, try_only_out) = p4.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Install,
            },
            120,
        );
        assert_eq!(try_only_ack.status, AckStatus::Unsupported);
        assert!(try_only_out.request_usb_update.is_none());

        let mut empty_dir = sample_usb_bundle();
        empty_dir.bundle_dir.clear();
        let _ = p4.on_usb_bundle_changed(Some(empty_dir), 130);
        let (empty_ack, empty_out) = p4.handle_command(
            HalCommand::UsbUpdate {
                mode: UsbUpdateMode::Try,
            },
            140,
        );
        assert_eq!(empty_ack.status, AckStatus::BadRequest);
        assert!(empty_out.request_usb_update.is_none());

        // 4. Empty BT addresses fail closed with BadRequest; unavailable BT worker fails closed
        //    with Unsupported across all CmdBt* commands.
        let (empty_bt_ack, _) = p4.handle_command(
            HalCommand::BtConnect {
                address: "   ".to_string(),
            },
            150,
        );
        assert_eq!(empty_bt_ack.status, AckStatus::BadRequest);
        let (empty_ssp_ack, _) = p4.handle_command(
            HalCommand::BtRespondSsp {
                address: String::new(),
                accepted: true,
            },
            155,
        );
        assert_eq!(empty_ssp_ack.status, AckStatus::BadRequest);

        p4.mark_bt_worker_unavailable("spawn failed");
        for cmd in [
            HalCommand::BtStartPairing,
            HalCommand::BtCancelPairing,
            HalCommand::BtRespondSsp {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                accepted: true,
            },
            HalCommand::BtConnect {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
            },
            HalCommand::BtDisconnect {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
            },
            HalCommand::BtForget {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
            },
            HalCommand::BtClearAll,
        ] {
            let (ack, out) = p4.handle_command(cmd, 160);
            assert_eq!(ack.status, AckStatus::Unsupported);
            assert!(out.bt_commands.is_empty());
        }
    }

    #[test]
    fn keyless_body_safety_change_only_dedup_rear_fog_coalescing_and_opt_in_replay() {
        use mzd_protocol::{
            ADAS_FAULT_CAM_OVERTEMP, BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS,
            BODY_VALID_STOP_HAZARD, DOOR_AJAR_PASSENGER, EXT_LAMP_HIGH_BEAM, EXT_LAMP_REAR_FOG,
            EXT_LAMP_STOP, KEYLESS_VALID_START_KEY, KEYLESS_VALID_STATUS, KEY_FLAG_GREEN,
            OCCUPANT_BUCKLE_DRIVER, SAFETY_VALID_RCM, SAFETY_VALID_SCBS,
        };

        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // 1. Keyless 0x0105 then duplicate -> emits once, then 0x0176 -> merges without wiping 0x0105.
        let k1 = KeylessDriverEvent {
            valid_mask: KEYLESS_VALID_STATUS,
            key_flags: KEY_FLAG_GREEN,
            escl_display: 3,
            ..KeylessDriverEvent::default()
        };
        let out = eng.on_bus_events(&[HwBusEvent::KeylessDriverUpdate(k1)], 100);
        assert_eq!(
            out.hal_events
                .iter()
                .filter(|e| matches!(e, HalEvent::KeylessAndDriver(_)))
                .count(),
            1
        );
        let dup = eng.on_bus_events(&[HwBusEvent::KeylessDriverUpdate(k1)], 110);
        assert!(
            !dup.hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::KeylessAndDriver(_))),
            "duplicate keyless snapshot must not spam hal_events"
        );
        let k2 = KeylessDriverEvent {
            valid_mask: KEYLESS_VALID_START_KEY,
            engine_start_key: 2,
            ..KeylessDriverEvent::default()
        };
        let out2 = eng.on_bus_events(&[HwBusEvent::KeylessDriverUpdate(k2)], 120);
        let merged_k = out2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::KeylessAndDriver(v) => Some(*v),
                _ => None,
            })
            .expect("0x0176 must emit merged EvtKeylessAndDriver");
        assert!(merged_k.is_key_green());
        assert_eq!(merged_k.escl_display, 3);
        assert_eq!(merged_k.driver_id(), Some(2));

        // 2. Body rear-fog coalescing across 0x0122 and 0x0101:
        //    0x0122 asserts rear fog -> 0x0101 with rear_fog=0 must NOT clobber it ->
        //    0x0122 clearing rear fog clears EXT_LAMP_REAR_FOG cleanly!
        let b_122_on = BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            doors_ajar_mask: DOOR_AJAR_PASSENGER,
            exterior_lamp_mask: EXT_LAMP_REAR_FOG,
            ..BodyLightingWipersEvent::default()
        };
        let b_101_off = BodyLightingWipersEvent {
            valid_mask: BODY_VALID_LIGHTS_WIPERS,
            exterior_lamp_mask: EXT_LAMP_HIGH_BEAM,
            headlight_mode: 3,
            ..BodyLightingWipersEvent::default()
        };
        let b_122_off = BodyLightingWipersEvent {
            valid_mask: BODY_VALID_DOORS,
            doors_ajar_mask: 0,
            exterior_lamp_mask: 0,
            ..BodyLightingWipersEvent::default()
        };
        let b_120 = BodyLightingWipersEvent {
            valid_mask: BODY_VALID_STOP_HAZARD,
            exterior_lamp_mask: EXT_LAMP_STOP,
            ..BodyLightingWipersEvent::default()
        };
        let _ = eng.on_bus_events(&[HwBusEvent::BodyLightingWipersUpdate(b_122_on)], 200);
        let out_b2 = eng.on_bus_events(&[HwBusEvent::BodyLightingWipersUpdate(b_101_off)], 210);
        let b2 = out_b2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(b2.passenger_door_ajar());
        assert!(b2.is_high_beam());
        assert_ne!(
            b2.exterior_lamp_mask & EXT_LAMP_REAR_FOG,
            0,
            "0x0101 rear_fog=0 must not clobber active 0x0122 rear fog"
        );
        let out_b3 = eng.on_bus_events(&[HwBusEvent::BodyLightingWipersUpdate(b_122_off)], 220);
        let b3 = out_b3
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert!(!b3.any_door_ajar());
        assert_eq!(
            b3.exterior_lamp_mask & EXT_LAMP_REAR_FOG,
            0,
            "clearing both 0x0101 and 0x0122 rear fog must clear EXT_LAMP_REAR_FOG"
        );
        let _ = eng.on_bus_events(&[HwBusEvent::BodyLightingWipersUpdate(b_120)], 230);

        // 3. Safety change-only suppression (simulating 4,895x repeated 0x010C ticks!).
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 290);
        let s_scbs = SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SCBS,
            scbs_status: 1,
            ..SafetyAdasEvent::default()
        };
        let out_s1 = eng.on_bus_events(&[HwBusEvent::SafetyAdasUpdate(s_scbs)], 300);
        assert_eq!(
            out_s1
                .hal_events
                .iter()
                .filter(|e| matches!(e, HalEvent::SafetyAndAdas(_)))
                .count(),
            1
        );
        for t in 310..320 {
            let dup_s = eng.on_bus_events(&[HwBusEvent::SafetyAdasUpdate(s_scbs)], t);
            assert!(
                !dup_s
                    .hal_events
                    .iter()
                    .any(|e| matches!(e, HalEvent::SafetyAndAdas(_))),
                "unchanged 0x010C must never emit redundant EvtSafetyAndAdas"
            );
        }
        let s_rcm = SafetyAdasEvent {
            valid_mask: SAFETY_VALID_RCM,
            occupant_flags: OCCUPANT_BUCKLE_DRIVER,
            pad_ind: 2,
            ocs_status: 1,
            ..SafetyAdasEvent::default()
        };
        let s_scbs_hot = SafetyAdasEvent {
            valid_mask: SAFETY_VALID_SCBS,
            scbs_status: 1,
            adas_fault_flags: ADAS_FAULT_CAM_OVERTEMP,
            ..SafetyAdasEvent::default()
        };
        let _ = eng.on_bus_events(&[HwBusEvent::SafetyAdasUpdate(s_rcm)], 330);
        // Uncorroborated 0x010C p[10] toggle (no LDW==3, no HBC==3, no Gen-2 ICA_Types 4|5)
        // MUST NOT emit ADAS_FAULT_CAM_OVERTEMP or spurious EvtSafetyAndAdas wakes!
        let out_uncorr = eng.on_bus_events(&[HwBusEvent::SafetyAdasUpdate(s_scbs_hot)], 335);
        assert!(
            !out_uncorr
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::SafetyAndAdas(_))),
            "uncorroborated 0x010C p[10]=1 must emit ZERO spurious EvtSafetyAndAdas"
        );
        // Once corroborated by 0x010E LDW_Status_Lamp == 3, ADAS_FAULT_CAM_OVERTEMP latches after
        // the 1,000 ms live-CAN warning Set debounce!
        let _ = eng.on_bus_events(
            &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SMARTBRAKE,
                adas_lamps_acc_ldw_hbc: [0, 3, 0],
                ..SafetyAdasEvent::default()
            })],
            340,
        );
        let out_hot = eng.tick(340 + WARNING_SET_DEBOUNCE_DEFAULT_MS);
        let hot = out_hot
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(hot.driver_seatbelt_buckled(), Some(true));
        assert_ne!(hot.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // 4. CmdGuestReady gating: caps=0x0003 gets 0 extended events; caps with bit 2 gets all 3!
        let (_, legacy_out) = eng.handle_command(HalCommand::GuestReady { caps: 0x0003 }, 400);
        assert!(!legacy_out.unicast_events.iter().any(|e| matches!(
            e,
            HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
        )));
        let (_, ext_out) = eng.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            410,
        );
        assert!(ext_out
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::KeylessAndDriver(v) if v.driver_id() == Some(2))));
        assert!(ext_out
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::BodyLightingWipers(v) if v.is_brake_lamp_on())));
        assert!(ext_out.unicast_events.iter().any(|e| matches!(
            e,
            HalEvent::SafetyAndAdas(v) if v.driver_seatbelt_buckled() == Some(true)
        )));

        // 5. SimInject fails closed on hardware engine, works on simulator engine (merge + reset).
        let (ack_hw, _) =
            eng.handle_command(HalCommand::SimInject(SimInject::KeylessAndDriver(k1)), 420);
        assert_eq!(ack_hw.status, AckStatus::Unsupported);

        let sim_cfg = EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        };
        let mut sim = MzdCoreEngine::new(sim_cfg, Arc::new(DualSourceReverse::new()));
        let (ack_s1, out_sim1) =
            sim.handle_command(HalCommand::SimInject(SimInject::KeylessAndDriver(k1)), 500);
        assert_eq!(ack_s1.status, AckStatus::Ok);
        assert!(out_sim1
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::KeylessAndDriver(v) if v.is_key_green())));
        let (ack_rst, out_rst) = sim.handle_command(
            HalCommand::SimInject(SimInject::KeylessAndDriver(KeylessDriverEvent::default())),
            510,
        );
        assert_eq!(ack_rst.status, AckStatus::Ok);
        assert!(out_rst.hal_events.is_empty());
        let (_, after_rst) = sim.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            520,
        );
        assert!(!after_rst
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::KeylessAndDriver(_))));

        // 6. Regression (rear-fog coalescing across HwBusEvent & SimInject):
        //    (a) 0x0101(off) -> 0x0122(on) -> 0x0122(off) sets then clears EXT_LAMP_REAR_FOG.
        let mut eng2 = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_LIGHTS_WIPERS,
                    exterior_lamp_mask: 0,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            600,
        );
        let out_on = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    exterior_lamp_mask: EXT_LAMP_REAR_FOG,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            610,
        );
        let b_on = out_on
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_ne!(b_on.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);

        let out_off = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    exterior_lamp_mask: 0,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            620,
        );
        let b_off = out_off
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(b_off.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);

        //    (b) SimInject combined BODY_VALID_DOORS|BODY_VALID_LIGHTS_WIPERS clearing rear fog
        //        must also clear rear_fog_0122 so a subsequent 0x0101 frame does not resurrect it!
        let _ = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    exterior_lamp_mask: EXT_LAMP_REAR_FOG,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            630,
        );
        let (_, sim_clr) = eng2.handle_command(
            HalCommand::SimInject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS,
                exterior_lamp_mask: 0,
                ..BodyLightingWipersEvent::default()
            })),
            640,
        );
        let b_clr = sim_clr
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(b_clr.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
        let post_101 = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_LIGHTS_WIPERS,
                    headlight_mode: 2,
                    exterior_lamp_mask: 0,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            650,
        );
        let b_post = post_101
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            b_post.exterior_lamp_mask & EXT_LAMP_REAR_FOG,
            0,
            "stale rear_fog_0122 must never resurrect EXT_LAMP_REAR_FOG after combined SimInject clear"
        );

        //    (c) SimInject BODY_VALID_DOORS-only clearing rear fog after 0x0122(on) clears
        //        EXT_LAMP_REAR_FOG immediately without desyncing rear_fog_0122!
        let _ = eng2.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    exterior_lamp_mask: EXT_LAMP_REAR_FOG,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            660,
        );
        let (_, sim_doors_off) = eng2.handle_command(
            HalCommand::SimInject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_DOORS,
                exterior_lamp_mask: 0,
                ..BodyLightingWipersEvent::default()
            })),
            670,
        );
        let b_doff = sim_doors_off
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(v) => Some(*v),
                _ => None,
            })
            .unwrap();
        assert_eq!(b_doff.exterior_lamp_mask & EXT_LAMP_REAR_FOG, 0);
    }

    #[test]
    fn scbs_010c_chatter_suppressed_while_stock_vwm_corroborated_cam_overtemp_emits() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Healthy 2016 Mazda3 BM state: settled engine-running ignition (0x0167=5),
        //    0x0118 LowSpeedCMbBOnOff=true, 0x0123 BF09 ICA_Types=2 (Gen-1 IR-laser SCBS),
        //    0x010E LDW=0/HBC=1, and 0x010C p[10] toggling at 5 Hz (100 ms).
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::IgnitionTimer5SecRaw(5),
                HwBusEvent::ScbsOnOff(true),
                HwBusEvent::IcaType(2),
                HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_SMARTBRAKE,
                    adas_lamps_acc_ldw_hbc: [0, 0, 1],
                    ..SafetyAdasEvent::default()
                }),
            ],
            100,
        );
        let mut scbs_emits = 0usize;
        for step in 0u64..100 {
            let t = 200 + step * 100;
            let raw = (step & 1) == 1;
            let out = eng.on_bus_events(
                &[HwBusEvent::ScbsControlUpdate {
                    safety: SafetyAdasEvent {
                        valid_mask: SAFETY_VALID_SCBS,
                        scbs_status: 1,
                        ..SafetyAdasEvent::default()
                    },
                    cam_overtemp_raw: raw,
                }],
                t,
            );
            for ev in &out.hal_events {
                if let HalEvent::SafetyAndAdas(s) = ev {
                    scbs_emits += 1;
                    assert_eq!(
                        s.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP,
                        0,
                        "uncorroborated 5 Hz 0x010C p[10] toggle must never set ADAS_FAULT_CAM_OVERTEMP"
                    );
                }
            }
        }
        assert_eq!(
            scbs_emits, 1,
            "100 frames of 5 Hz 0x010C p[10] chatter must emit strictly 1 initial EvtSafetyAndAdas"
        );

        // 2. Corroboration Path A: 0x010E LDW_Status_Lamp == 3 sets ADAS_FAULT_CAM_OVERTEMP
        //    after the 1 s Set debounce when cam_overtemp_raw == true; clearing p[10] -> false
        //    holds for the 1 s Reset debounce then clears.
        let _ = eng.on_bus_events(
            &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SMARTBRAKE,
                adas_lamps_acc_ldw_hbc: [0, 3, 0],
                ..SafetyAdasEvent::default()
            })],
            11_000,
        );
        // Before 1,000 ms Set debounce: still suppressed!
        let _ = eng.tick(11_999);
        assert_eq!(
            eng.safety_adas.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP,
            0
        );
        let out_ldw = eng.tick(12_000);
        let ldw_ev = out_ldw
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("LDW==3 with cam_overtemp_raw=true must emit at 1,000 ms Set debounce");
        assert_ne!(ldw_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        let _ = eng.on_bus_events(
            &[HwBusEvent::ScbsControlUpdate {
                safety: SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_SCBS,
                    scbs_status: 1,
                    ..SafetyAdasEvent::default()
                },
                cam_overtemp_raw: false,
            }],
            12_100,
        );
        let _ = eng.tick(13_099);
        assert_ne!(
            eng.safety_adas.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP,
            0
        );
        let out_clr = eng.tick(13_100);
        let clr_ev = out_clr
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("clearing cam_overtemp_raw must clear ADAS_FAULT_CAM_OVERTEMP after 1 s Reset debounce");
        assert_eq!(clr_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // 3. Corroboration Path B: 0x010E HBC_Status_Lamp == 3.
        let _ = eng.on_bus_events(
            &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SMARTBRAKE,
                adas_lamps_acc_ldw_hbc: [0, 0, 3],
                ..SafetyAdasEvent::default()
            })],
            13_200,
        );
        let _ = eng.on_bus_events(
            &[HwBusEvent::ScbsControlUpdate {
                safety: SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_SCBS,
                    scbs_status: 1,
                    ..SafetyAdasEvent::default()
                },
                cam_overtemp_raw: true,
            }],
            13_300,
        );
        let out_hbc = eng.tick(14_300);
        let hbc_ev = out_hbc
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("HBC==3 + cam_overtemp_raw=true must emit at 1,000 ms");
        assert_ne!(hbc_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // Clear HBC lamp (allowable corroboration lost) -> ADAS_FAULT_CAM_OVERTEMP clears immediately (0 ms).
        let out_hbc_clr = eng.on_bus_events(
            &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SMARTBRAKE,
                adas_lamps_acc_ldw_hbc: [0, 0, 0],
                ..SafetyAdasEvent::default()
            })],
            14_400,
        );
        let hbc_clr = out_hbc_clr
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .unwrap();
        assert_eq!(hbc_clr.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // 4. Corroboration Path C (W=96 Gen-2 camera SCBS): ICA_Types == 4|5 AND SCBS_OnOff == true.
        let _ = eng.on_bus_events(&[HwBusEvent::IcaType(4)], 14_500);
        let out_ica4 = eng.tick(15_500);
        let ica4_ev = out_ica4
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("ICA_Types=4 + SCBS_OnOff=true + cam_overtemp_raw=true must emit at 1,000 ms");
        assert_ne!(ica4_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // Turning SCBS off clears W=96 corroboration immediately (0 ms).
        let out_scbs_off = eng.on_bus_events(&[HwBusEvent::ScbsOnOff(false)], 15_600);
        let scbs_off_ev = out_scbs_off
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("SCBS_OnOff=false must clear Gen-2 camera overtemp immediately");
        assert_eq!(scbs_off_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

        // 5. SimInject::SafetyAndAdas still lets simulator/tests inject ADAS_FAULT_CAM_OVERTEMP
        //    directly (0 ms instant), and --reset clears all latches cleanly.
        let (_, sim_out) = eng.handle_command(
            HalCommand::SimInject(SimInject::SafetyAndAdas(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SCBS,
                scbs_status: 1,
                adas_fault_flags: ADAS_FAULT_CAM_OVERTEMP,
                ..SafetyAdasEvent::default()
            })),
            16_000,
        );
        let sim_ev = sim_out
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .unwrap();
        assert_ne!(sim_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);
    }

    #[test]
    fn vehicle_clock_rate_discipline_discontinuity_bypass_and_latched_replay() {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. First 0xC000 observation emits immediately.
        let base_grt: u32 = 0xc060_bc3b;
        let out1 = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 1_000,
                global_real_time_ds: base_grt,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 6,
            })],
            1_000,
        );
        let vc1 = out1
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("first 0xC000 must emit immediately");
        assert_eq!(vc1.observed_mono_ms, 1_000);
        assert_eq!(vc1.global_real_time_ds(), Some(base_grt));
        assert_eq!(vc1.power_mode_raw(), Some(6));
        assert_eq!(vc1.ig_on_timer_s(), None);

        // 2. First 0xBF00 emits immediately (newly-valid HAS_IG_TIMER) while preserving GRT mono anchor.
        let out2 = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 1_400,
                global_real_time_ds: 0,
                ig_on_timer_s: 20,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                power_mode_raw: 0,
            })],
            1_400,
        );
        let vc2 = out2
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("first 0xBF00 must emit immediately");
        assert_eq!(vc2.observed_mono_ms, 1_000);
        assert_eq!(vc2.ig_on_timer_s(), Some(20));

        // 3. Steady 1 Hz ticking for 9 seconds produces ZERO IPC emissions (rate-limited >= 10 s).
        for sec in 1u64..=9 {
            let t_c000 = 1_000 + sec * 1_000;
            let t_bf00 = 1_400 + sec * 1_000;
            let out_a = eng.on_bus_events(
                &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                    observed_mono_ms: t_c000,
                    global_real_time_ds: base_grt + (sec as u32) * 10,
                    ig_on_timer_s: 0,
                    flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                    power_mode_raw: 6,
                })],
                t_c000,
            );
            assert!(
                !out_a
                    .hal_events
                    .iter()
                    .any(|e| matches!(e, HalEvent::VehicleClock(_))),
                "steady 1 Hz GRT tick at {t_c000} ms must be rate-limited"
            );
            let out_b = eng.on_bus_events(
                &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                    observed_mono_ms: t_bf00,
                    global_real_time_ds: 0,
                    ig_on_timer_s: 20 + sec as u16,
                    flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                    power_mode_raw: 0,
                })],
                t_bf00,
            );
            assert!(
                !out_b
                    .hal_events
                    .iter()
                    .any(|e| matches!(e, HalEvent::VehicleClock(_))),
                "steady 1 Hz IG timer tick at {t_bf00} ms must be rate-limited"
            );
        }

        // 4. At t = 11_400 ms (>= 10_000 ms since last emit at 1_400 ms), steady refresh emits!
        let out_steady = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 11_400,
                global_real_time_ds: base_grt + 104,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 6,
            })],
            11_400,
        );
        let vc_steady = out_steady
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("steady cadence >= 10 s must emit");
        assert_eq!(vc_steady.observed_mono_ms, 11_400);
        assert_eq!(vc_steady.global_real_time_ds(), Some(base_grt + 104));

        // 5. Power mode transition (6 -> 7) emits IMMEDIATELY inside 10 s window!
        let out_pm = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 12_400,
                global_real_time_ds: base_grt + 114,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            })],
            12_400,
        );
        let vc_pm = out_pm
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("power_mode_raw transition 6 -> 7 must emit immediately");
        assert_eq!(vc_pm.power_mode_raw(), Some(7));

        // 6. Discontinuous GRT jump (+50 s in 1 s) and backward step both emit IMMEDIATELY!
        let out_jump = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 13_400,
                global_real_time_ds: base_grt + 614,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            })],
            13_400,
        );
        assert!(out_jump
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleClock(_))));

        let out_back = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 14_400,
                global_real_time_ds: base_grt,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            })],
            14_400,
        );
        assert!(out_back
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleClock(_))));

        // 6b. Throttled GRT advance buffered before 10 s cadence is still flushed when an unchanged
        //     0xBF00 arrives after >= 10 s, and a subsequent identical 0xBF00 emits nothing.
        let out_buf = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 15_400,
                global_real_time_ds: base_grt + 10,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            })],
            15_400,
        );
        assert!(out_buf.hal_events.is_empty());
        let out_flush = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 25_000,
                global_real_time_ds: 0,
                ig_on_timer_s: 29,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                power_mode_raw: 0,
            })],
            25_000,
        );
        let flushed = out_flush
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("buffered GRT advance must flush once cadence elapses");
        assert_eq!(flushed.global_real_time_ds(), Some(base_grt + 10));
        assert_eq!(flushed.observed_mono_ms, 15_400);
        let out_dup = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 36_000,
                global_real_time_ds: 0,
                ig_on_timer_s: 29,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                power_mode_raw: 0,
            })],
            36_000,
        );
        assert!(out_dup.hal_events.is_empty());

        // 7. CmdGuestReady gating: legacy client gets 0; GUEST_CAP_EXTENDED_TELEMETRY gets latched snapshot!
        let (_, leg_out) = eng.handle_command(HalCommand::GuestReady { caps: 0x0003 }, 36_100);
        assert!(!leg_out
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleClock(_))));
        let (_, ext_out) = eng.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            36_200,
        );
        let replayed = ext_out
            .unicast_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VehicleClock(v) => Some(*v),
                _ => None,
            })
            .expect("opt-in client must receive latched EvtVehicleClock");
        assert_eq!(replayed.global_real_time_ds(), Some(base_grt + 10));
        assert_eq!(replayed.ig_on_timer_s(), Some(29));
        assert_eq!(replayed.power_mode_raw(), Some(7));

        // 7b. SNA-only SimInject::VehicleClock must emit zero spurious broadcasts and leave
        //     latched state/cadence intact; partial GRT-only SimInject must preserve
        //     last_vehicle_clock_ig so the next smooth 1 Hz 0xBF00 tick is not falsely flagged
        //     as an IG-timer discontinuity.
        let before_sna = eng.vehicle_clock();
        let (_, sna_out) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleClock(VehicleClockEvent {
                observed_mono_ms: 0,
                global_real_time_ds: mzd_protocol::VEHICLE_CLOCK_GRT_SNA,
                ig_on_timer_s: mzd_protocol::VEHICLE_CLOCK_IG_TIMER_SNA,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                    | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                    | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: mzd_protocol::VEHICLE_CLOCK_POWER_MODE_SNA,
            })),
            36_250,
        );
        assert!(
            sna_out.hal_events.is_empty(),
            "SNA-only SimInject::VehicleClock must not emit a spurious broadcast"
        );
        assert_eq!(eng.vehicle_clock(), before_sna);

        // Anchor IG timer at t=40_000 (ig=50), then inject a GRT-only SimInject at t=45_000
        // (5 s later). Next smooth 0xBF00 at t=46_000 (ig=56, matching 6 s elapsed since t=40_000)
        // must NOT trigger a false immediate IG discontinuity!
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 40_000,
                global_real_time_ds: 0,
                ig_on_timer_s: 50,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                power_mode_raw: 0,
            })],
            40_000,
        );
        let (_, partial_grt_out) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleClock(VehicleClockEvent {
                observed_mono_ms: 0,
                global_real_time_ds: base_grt + 310,
                ig_on_timer_s: 0,
                flags: VEHICLE_CLOCK_FLAG_HAS_GRT,
                power_mode_raw: 0,
            })),
            45_000,
        );
        assert_eq!(partial_grt_out.hal_events.len(), 1);
        let smooth_ig_after_partial = eng.on_bus_events(
            &[HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                observed_mono_ms: 46_000,
                global_real_time_ds: 0,
                ig_on_timer_s: 56,
                flags: VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
                power_mode_raw: 0,
            })],
            46_000,
        );
        assert!(
            smooth_ig_after_partial.hal_events.is_empty(),
            "partial GRT SimInject must preserve last_vehicle_clock_ig baseline"
        );

        // 8. SimInject::VehicleClock reset clears latch cleanly.
        let (_, reset_out) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleClock(VehicleClockEvent::default())),
            46_300,
        );
        assert!(reset_out.hal_events.is_empty());
        assert!(eng.vehicle_clock().is_empty());
        let (_, ext_after_reset) = eng.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            46_400,
        );
        assert!(!ext_after_reset
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleClock(_))));
    }

    #[test]
    fn tier2_capabilities_parking_and_dynamics_cadence_replay_and_sim_inject() {
        use mzd_protocol::{
            DYNAMICS_INVALID_I16, DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL,
            DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, PARKING_STATUS_ACTIVE,
            PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, VEH_CAP_BLK_BF01, VEH_CAP_BLK_BF10,
            VEH_CAP_BLK_BF11_P1, VEH_CAP_BLK_C104, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_CARPLAY_OEM,
            VEH_CAP_FEAT_IELOOP,
        };

        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. EvtVehicleCapabilities: merge isolation, change-only dedup, BF01 precedence over BF11_P1.
        let out_c1 = eng.on_bus_events(
            &[HwBusEvent::VehicleCapabilitiesUpdate(
                VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF10,
                    feature_flags: VEH_CAP_FEAT_BOSE | VEH_CAP_FEAT_IELOOP,
                    amp_type: 2,
                    regen_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                },
            )],
            100,
        );
        assert!(out_c1.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c)
                if c.has_bose_amp() == Some(true) && c.has_ieloop() == Some(true)
        )));
        // Duplicate update produces zero chatter.
        let out_c1_dup = eng.on_bus_events(
            &[HwBusEvent::VehicleCapabilitiesUpdate(
                VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF10,
                    feature_flags: VEH_CAP_FEAT_BOSE | VEH_CAP_FEAT_IELOOP,
                    amp_type: 2,
                    regen_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                },
            )],
            110,
        );
        assert!(out_c1_dup.hal_events.is_empty());
        // BF11_P1 fallback destination overridden by BF01.
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF11_P1,
                    feature_flags: VEH_CAP_FEAT_CARPLAY_OEM,
                    destination_region: 9,
                    ..VehicleCapabilitiesEvent::default()
                }),
                HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF01,
                    destination_region: 1,
                    drive_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                }),
            ],
            120,
        );
        assert_eq!(eng.vehicle_capabilities().destination_region, 1);
        assert_eq!(eng.vehicle_capabilities().drive_type, 2);
        assert!(eng
            .vehicle_capabilities()
            .has_feature(VEH_CAP_FEAT_CARPLAY_OEM));

        // 2. EvtParkingSensors: 0x0114 sonar + 0x0102 view merge isolation + change-only dedup.
        let out_p1 = eng.on_bus_events(
            &[HwBusEvent::ParkingSensorsUpdate(ParkingSensorsEvent {
                valid_mask: PARKING_VALID_SONAR_0114,
                status_flags: PARKING_STATUS_ACTIVE,
                sys_variation: 2,
                zones: [1, 2, 3, 4, 5, 6],
                ..ParkingSensorsEvent::default()
            })],
            200,
        );
        assert_eq!(out_p1.hal_events.len(), 1);
        let out_p1_dup = eng.on_bus_events(
            &[HwBusEvent::ParkingSensorsUpdate(ParkingSensorsEvent {
                valid_mask: PARKING_VALID_SONAR_0114,
                status_flags: PARKING_STATUS_ACTIVE,
                sys_variation: 2,
                zones: [1, 2, 3, 4, 5, 6],
                ..ParkingSensorsEvent::default()
            })],
            210,
        );
        assert!(out_p1_dup.hal_events.is_empty());
        let out_p2 = eng.on_bus_events(
            &[HwBusEvent::ParkingSensorsUpdate(ParkingSensorsEvent {
                valid_mask: PARKING_VALID_VIEW_0102,
                camera_view_status: 3,
                view_system_status: 1,
                ..ParkingSensorsEvent::default()
            })],
            220,
        );
        assert!(out_p2.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::ParkingSensors(p)
                if p.has_sonar()
                    && p.has_view()
                    && p.zones == [1, 2, 3, 4, 5, 6]
                    && p.camera_view_status == 3
                    && p.view_system_status == 1
        )));

        // 3. EvtVehicleDynamics: all-SNA before first valid observation emits 0 events.
        let src_0116 =
            DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE;
        let out_sna_boot = eng.on_bus_events(
            &[HwBusEvent::VehicleDynamicsUpdate {
                delta: VehicleDynamicsEvent::default(),
                source_mask: src_0116,
            }],
            300,
        );
        assert!(out_sna_boot.hal_events.is_empty());
        assert!(eng.vehicle_dynamics().is_empty());

        // First valid 0x0116 emits immediately at t=1000.
        let d_0116_a = VehicleDynamicsEvent {
            valid_mask: src_0116,
            yaw_rate_sum_raw: 10_152,
            yaw_sample_count: 5,
            yaw_rate_deg_s_x10: -6,
            long_accel_raw: 3955,
            long_accel_qf: 3,
            long_accel_cm_s2: -45,
            brake_pressure_raw: 152,
            brake_pressure_qf: 3,
            brake_pressure_kpa: -19,
            ..VehicleDynamicsEvent::default()
        };
        let out_d1 = eng.on_bus_events(
            &[HwBusEvent::VehicleDynamicsUpdate {
                delta: d_0116_a,
                source_mask: src_0116,
            }],
            1_000,
        );
        assert_eq!(out_d1.hal_events.len(), 1);

        // First valid 0x0169 10 ms later emits immediately (first-time LAT_ACCEL sensor bit).
        let d_0169_a = VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_LAT_ACCEL,
            lat_accel_raw: 3918,
            lat_accel_qf: 3,
            lat_accel_cm_s2: -82,
            ..VehicleDynamicsEvent::default()
        };
        let out_d2 = eng.on_bus_events(
            &[HwBusEvent::VehicleDynamicsUpdate {
                delta: d_0169_a,
                source_mask: DYNAMICS_VALID_LAT_ACCEL,
            }],
            1_010,
        );
        assert!(out_d2.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleDynamics(d)
                if d.yaw_rate_deg_s_x10() == Some(-6) && d.lat_accel_cm_s2() == Some(-82)
        )));

        // Rapid burst within < 50 ms window is coalesced and schedules a <= 20 ms wakeup deadline.
        for (idx, dt) in [10u64, 20, 30, 40].into_iter().enumerate() {
            let mut d = d_0116_a;
            d.brake_pressure_kpa = 100 + (idx as i16) * 50;
            let burst = eng.on_bus_events(
                &[HwBusEvent::VehicleDynamicsUpdate {
                    delta: d,
                    source_mask: src_0116,
                }],
                1_010 + dt,
            );
            assert!(
                burst.hal_events.is_empty(),
                "updates within 50 ms window must be rate-limited (dt={dt})"
            );
        }
        assert!(
            eng.next_poll_timeout_ms(1_040) <= 20,
            "pending dynamics flush must tighten reactor poll timeout"
        );

        // tick(1_060) (>= 50 ms since 1_010) flushes the latest coalesced value (250 kPa).
        let flush = eng.tick(1_060);
        assert!(flush.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleDynamics(d)
                if d.brake_pressure_kpa() == Some(250) && d.lat_accel_cm_s2() == Some(-82)
        )));
        assert_eq!(
            eng.next_poll_timeout_ms(1_060),
            100,
            "no pending dynamics flush -> idle 100 ms reactor timeout"
        );

        // Flapping SNA drop + recovery within < 50 ms NEVER bypasses the 50 ms ceiling, while a
        // sustained SNA drop clears stale validity cleanly after >= 50 ms.
        let drop_lat = VehicleDynamicsEvent {
            valid_mask: 0,
            lat_accel_raw: 0xffff,
            lat_accel_qf: 0,
            lat_accel_cm_s2: DYNAMICS_INVALID_I16,
            ..VehicleDynamicsEvent::default()
        };
        assert!(eng
            .on_bus_events(
                &[HwBusEvent::VehicleDynamicsUpdate {
                    delta: drop_lat,
                    source_mask: DYNAMICS_VALID_LAT_ACCEL,
                }],
                1_070,
            )
            .hal_events
            .is_empty());
        let drop_flush = eng.tick(1_110);
        assert!(drop_flush.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleDynamics(d)
                if d.lat_accel_cm_s2().is_none()
                    && d.lat_accel_cm_s2 == DYNAMICS_INVALID_I16
                    && d.yaw_rate_deg_s_x10() == Some(-6)
        )));
        // Re-acquiring LAT_ACCEL only 10 ms later (1_120) must STILL respect the 50 ms throttle!
        assert!(eng
            .on_bus_events(
                &[HwBusEvent::VehicleDynamicsUpdate {
                    delta: d_0169_a,
                    source_mask: DYNAMICS_VALID_LAT_ACCEL,
                }],
                1_120,
            )
            .hal_events
            .is_empty());
        let recover_flush = eng.tick(1_160);
        assert!(recover_flush.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleDynamics(d) if d.lat_accel_cm_s2() == Some(-82)
        )));

        // 4. CmdGuestReady gating: legacy client gets 0; opt-in client gets all 3 snapshots.
        let (_, legacy) = eng.handle_command(HalCommand::GuestReady { caps: 0x0003 }, 1_200);
        assert!(!legacy.unicast_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(_)
                | HalEvent::ParkingSensors(_)
                | HalEvent::VehicleDynamics(_)
        )));
        let (_, opt_in) = eng.handle_command(
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
            1_210,
        );
        assert!(opt_in
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleCapabilities(_))));
        assert!(opt_in
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::ParkingSensors(_))));
        assert!(opt_in
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::VehicleDynamics(_))));

        // 5. SimInject unknown-bit / SNA-only no-op & reset hygiene for all 3 events.
        let (_, cap_noop) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleCapabilities(VehicleCapabilitiesEvent {
                observed_blocks_mask: VEH_CAP_BLK_C104 | 0x8000_0000,
                tire_circumference_mm: u16::MAX,
                ..VehicleCapabilitiesEvent::default()
            })),
            1_300,
        );
        assert!(cap_noop.hal_events.is_empty());
        assert!(!eng.vehicle_capabilities().is_empty());

        let (_, park_noop) = eng.handle_command(
            HalCommand::SimInject(SimInject::ParkingSensors(ParkingSensorsEvent {
                valid_mask: 0x80,
                ..ParkingSensorsEvent::default()
            })),
            1_310,
        );
        assert!(park_noop.hal_events.is_empty());
        assert!(!eng.parking_sensors().is_empty());

        let (_, dyn_noop) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleDynamics(VehicleDynamicsEvent {
                valid_mask: DYNAMICS_VALID_YAW,
                yaw_rate_deg_s_x10: DYNAMICS_INVALID_I16,
                ..VehicleDynamicsEvent::default()
            })),
            1_320,
        );
        assert!(dyn_noop.hal_events.is_empty());
        assert!(!eng.vehicle_dynamics().is_empty());

        // 5b. SimInject::AmpProfile keeps latched BF10 EvtVehicleCapabilities synced with Bose profile.
        let (_, amp_off) = eng.handle_command(
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
            1_325,
        );
        assert!(amp_off.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c) if c.amp_type == 0 && c.has_bose_amp() == Some(false)
        )));
        assert_eq!(eng.vehicle_capabilities().amp_type, 0);
        assert_eq!(eng.vehicle_capabilities().has_bose_amp(), Some(false));
        let (_, amp_on) = eng.handle_command(
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: true }),
            1_326,
        );
        assert!(amp_on.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(c) if c.amp_type == 2 && c.has_bose_amp() == Some(true)
        )));
        assert_eq!(eng.vehicle_capabilities().amp_type, 2);
        assert_eq!(eng.vehicle_capabilities().has_bose_amp(), Some(true));

        // Reset all 3 via zero masks -> zero broadcasts, clean empty state.
        let (_, r1) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleCapabilities(
                VehicleCapabilitiesEvent::default(),
            )),
            1_330,
        );
        let (_, r2) = eng.handle_command(
            HalCommand::SimInject(SimInject::ParkingSensors(ParkingSensorsEvent::default())),
            1_340,
        );
        let (_, r3) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleDynamics(VehicleDynamicsEvent::default())),
            1_350,
        );
        assert!(r1.hal_events.is_empty() && eng.vehicle_capabilities().is_empty());
        assert!(r2.hal_events.is_empty() && eng.parking_sensors().is_empty());
        assert!(r3.hal_events.is_empty() && eng.vehicle_dynamics().is_empty());
    }

    #[test]
    fn hud_status_and_vehicle_warnings_engine_lifecycle_owner_replay_and_sim_inject() {
        use mzd_protocol::{
            HudGuidanceSource, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, HUD_TYPE_MONO_COMBINER,
            HUD_TYPE_NONE, WARN_COOLANT_TEMP_HIGH, WARN_MIL, WARN_OVER_REV, WARN_SRC_0143,
            WARN_SRC_0157, WARN_SRC_0158,
        };

        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        assert!(eng.hud_status().is_empty());
        assert!(eng.vehicle_warnings().is_empty());

        // 1. Ambiguous 0x0134 (active=false, raw_type=0) before 0x0124 does not assert HUD_VALID_TYPE.
        let s1 = eng.on_bus_events(
            &[HwBusEvent::HudEquipment {
                equipped: None,
                active: Some(false),
                hud_type: Some(0),
                version_status: None,
                dist_unit_cfg: None,
            }],
            100,
        );
        assert!(s1.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.is_active() == Some(false) && h.hud_type().is_none()
        )));

        // 0x0124 confirms unequipped -> hud_type transitions cleanly to HUD_TYPE_NONE.
        let s2 = eng.on_bus_events(
            &[HwBusEvent::HudEquipment {
                equipped: Some(false),
                active: None,
                hud_type: None,
                version_status: None,
                dist_unit_cfg: None,
            }],
            120,
        );
        assert!(s2.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.is_equipped() == Some(false) && h.hud_type() == Some(HUD_TYPE_NONE)
        )));

        // Equipped car + TSR + SetHudNav + ClearHud tracks owner transitions cleanly.
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::HudEquipment {
                    equipped: Some(true),
                    active: Some(true),
                    hud_type: Some(0),
                    version_status: Some(1),
                    dist_unit_cfg: Some(2),
                },
                HwBusEvent::TsrStatus {
                    tsr_mode: 2,
                    tsr_status: 1,
                },
            ],
            150,
        );
        assert_eq!(eng.hud_status().hud_type, HUD_TYPE_MONO_COMBINER);
        assert_eq!(eng.hud_status().tsr(), Some((2, 1)));
        assert_eq!(eng.hud_status().owner, HUD_OWNER_NONE);

        let (ack_nav, out_nav) = eng.handle_command(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Carplay,
                maneuver: "Left".into(),
                distance_m: 120,
                road: Some("Main St".into()),
                speed_limit_kph: None,
            },
            200,
        );
        assert_eq!(ack_nav.status, AckStatus::Ok);
        assert!(out_nav.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.owner == HudGuidanceSource::Carplay as u8
                    && h.guidance_owner() == Some(HudGuidanceSource::Carplay)
        )));

        let (ack_clr, out_clr) = eng.handle_command(
            HalCommand::ClearHud {
                source: HudGuidanceSource::Carplay,
            },
            220,
        );
        assert_eq!(ack_clr.status, AckStatus::Ok);
        assert!(out_clr.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE && h.guidance_owner().is_none()
        )));

        // 2. VehicleWarnings per-source merge, change-only dedup, 1 s Set/Reset debounce, and
        //    selective source clearing (after 5 s settled engine-running allowable gate).
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 290);
        let w1 = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            })],
            300,
        );
        // First observation records valid_mask while WARN_MIL debounces for 1,000 ms.
        assert_eq!(w1.hal_events.len(), 1);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        let w1_set = eng.tick(1_300);
        assert_eq!(w1_set.hal_events.len(), 1);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), WARN_MIL);
        // Identical repeat emits zero chatter.
        let w1_dup = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            })],
            1_310,
        );
        assert!(w1_dup.hal_events.is_empty());
        // Adding 0x0143 + 0x0158 preserves 0x0157 MIL; clearing 0x0157 keeps 0x0143/0x0158!
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0143,
                    warning_bits_lo: WARN_COOLANT_TEMP_HIGH,
                    coolant_warn_raw: 1,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0158,
                    warning_bits_lo: WARN_OVER_REV,
                    ..VehicleWarningsEvent::default()
                }),
            ],
            1_320,
        );
        let _ = eng.tick(2_320);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits(),
            WARN_MIL | WARN_COOLANT_TEMP_HIGH | WARN_OVER_REV
        );
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: 0,
                ..VehicleWarningsEvent::default()
            })],
            2_330,
        );
        let _ = eng.tick(3_330);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits(),
            WARN_COOLANT_TEMP_HIGH | WARN_OVER_REV
        );

        // 3. Invalid SimInject payloads are silent no-ops; valid SimInject + zero-mask reset work.
        let (_, hud_bad) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_TYPE,
                hud_type: 99,
                ..HudStatusEvent::default()
            })),
            400,
        );
        assert!(hud_bad.hal_events.is_empty());

        let (_, hud_ok) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED
                    | HUD_VALID_ACTIVE
                    | HUD_VALID_TYPE
                    | HUD_VALID_OWNER,
                equipped: 1,
                active: 1,
                hud_type: HUD_TYPE_COLOR_COMBINER,
                owner: HudGuidanceSource::Carplay as u8,
                ..HudStatusEvent::default()
            })),
            410,
        );
        assert!(hud_ok.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::HudStatus(h)
                if h.hud_type == HUD_TYPE_COLOR_COMBINER
                    && h.guidance_owner() == Some(HudGuidanceSource::Carplay)
        )));
        // Follow-up HwBusEvent::TsrStatus preserves injected equipped/active/type/owner fields,
        // and CmdSetHudNav from a competing source enforces InhibitedByTbtOwner!
        let _ = eng.on_bus_events(
            &[HwBusEvent::TsrStatus {
                tsr_mode: 3,
                tsr_status: 2,
            }],
            415,
        );
        assert_eq!(eng.hud_status().is_equipped(), Some(true));
        assert_eq!(eng.hud_status().is_active(), Some(true));
        assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_COLOR_COMBINER));
        assert_eq!(
            eng.hud_status().guidance_owner(),
            Some(HudGuidanceSource::Carplay)
        );
        assert_eq!(eng.hud_status().tsr(), Some((3, 2)));
        let (ack_tbt, _) = eng.handle_command(
            HalCommand::SetHudNav {
                source: HudGuidanceSource::Guest,
                maneuver: "Right".into(),
                distance_m: 80,
                road: None,
                speed_limit_kph: None,
            },
            418,
        );
        assert_eq!(ack_tbt.status, AckStatus::InhibitedByTbtOwner);

        let (_, warn_bad) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent {
                valid_mask: 1u32 << 20,
                warning_bits_lo: WARN_MIL,
                ..VehicleWarningsEvent::default()
            })),
            420,
        );
        assert!(warn_bad.hal_events.is_empty());

        // Injecting --equipped off without --type normalizes hud_type to HUD_TYPE_NONE and
        // active to 0, demotes policy + triggers broadcast_hello, and stays HUD_TYPE_NONE across
        // follow-up TSR and real HwBusEvent::HudEquipment(equipped=false).
        let (_, hud_j78) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_TYPE,
                hud_type: HUD_TYPE_J78_WINDSHIELD,
                ..HudStatusEvent::default()
            })),
            421,
        );
        assert!(hud_j78.broadcast_hello);
        assert!(eng
            .build_hello()
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

        let (_, hud_off) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 0,
                ..HudStatusEvent::default()
            })),
            422,
        );
        assert!(hud_off.broadcast_hello);
        assert_eq!(eng.hud_status().is_equipped(), Some(false));
        assert_eq!(eng.hud_status().is_active(), Some(false));
        assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_NONE));
        assert_eq!(eng.hud_status().owner, HUD_OWNER_NONE);
        assert!(!eng.build_hello().has_hud);
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::TsrStatus {
                    tsr_mode: 2,
                    tsr_status: 2,
                },
                HwBusEvent::HudEquipment {
                    equipped: Some(false),
                    active: None,
                    hud_type: None,
                    version_status: None,
                    dist_unit_cfg: None,
                },
            ],
            424,
        );
        assert_eq!(eng.hud_status().hud_type(), Some(HUD_TYPE_NONE));

        // Re-enable equipped=on -> hello flips back on, clears stale HUD_TYPE_NONE override,
        // and does NOT spuriously re-promote J78 HudTilt after --equipped off!
        let (_, hud_re_on) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 1,
                ..HudStatusEvent::default()
            })),
            426,
        );
        assert!(hud_re_on.broadcast_hello && eng.build_hello().has_hud);
        assert_eq!(eng.hud_status().hud_type(), None);
        assert!(!eng
            .build_hello()
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

        let (_, hud_rst) = eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
            430,
        );
        let (_, warn_rst) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent::default())),
            440,
        );
        assert!(hud_rst.hal_events.is_empty() && eng.hud_status().is_empty());
        assert!(hud_rst.broadcast_hello && !eng.build_hello().has_hud);
        assert!(warn_rst.hal_events.is_empty() && eng.vehicle_warnings().is_empty());

        // Verified-policy engine matching `mzdd-sim --with-hud` (`has_hud=true`,
        // `hud_support=Verified`, `hud_live_tx=true`, `hud_live_tx_forced=false`):
        // - `--type j78` (without `--equipped`) preserves all 5 base `Hud*` keys & promotes `HudTilt`
        // - `--type none` drops `HudTilt` while keeping the 5 base `Hud*` keys
        // - `--equipped off` clears `HalHello.has_hud` & strips all 6 `Hud*` keys
        // - `--reset` restores `has_hud`, base `Hud*` keys (no `HudTilt`), and cached RX hydration
        let mut v_cfg = EngineConfig {
            has_hud: true,
            allow_sim_inject: true,
            ..EngineConfig::default()
        };
        v_cfg.oem_policy.hud_support = CapabilitySupport::Verified;
        v_cfg.oem_policy.hud_live_tx = true;
        let mut v_eng = MzdCoreEngine::new(v_cfg, Arc::new(DualSourceReverse::new()));
        let _ = v_eng.on_bus_events(
            &[HwBusEvent::VehicleSettingsRx(
                crate::bus::VehicleSettingsBusDelta {
                    hud_height_raw: Some(15),
                    ..crate::bus::VehicleSettingsBusDelta::default()
                },
            )],
            10,
        );
        let base_hud_keys = [
            mzd_protocol::VehicleSettingKey::HudHeight,
            mzd_protocol::VehicleSettingKey::HudBrightness,
            mzd_protocol::VehicleSettingKey::HudActive,
            mzd_protocol::VehicleSettingKey::HudAutoBrightness,
            mzd_protocol::VehicleSettingKey::HudCalibration,
        ];
        let has_all_base_hud = |h: &HalHello| {
            base_hud_keys
                .iter()
                .all(|k| h.vehicle_settings.iter().any(|d| d.key_id == *k))
        };
        let has_any_hud = |h: &HalHello| {
            base_hud_keys
                .iter()
                .chain(std::iter::once(&mzd_protocol::VehicleSettingKey::HudTilt))
                .any(|k| h.vehicle_settings.iter().any(|d| d.key_id == *k))
        };
        let (_, v_j78_only) = v_eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_TYPE,
                hud_type: HUD_TYPE_J78_WINDSHIELD,
                ..HudStatusEvent::default()
            })),
            15,
        );
        assert!(v_j78_only.broadcast_hello && v_eng.build_hello().has_hud);
        let v_j78_hello = v_eng.build_hello();
        assert!(has_all_base_hud(&v_j78_hello));
        assert!(v_j78_hello
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

        let (_, v_none_type) = v_eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_TYPE,
                hud_type: HUD_TYPE_NONE,
                ..HudStatusEvent::default()
            })),
            18,
        );
        assert!(v_none_type.broadcast_hello && v_eng.build_hello().has_hud);
        let v_none_hello = v_eng.build_hello();
        assert!(has_all_base_hud(&v_none_hello));
        assert!(!v_none_hello
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));

        let _ = v_eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED | HUD_VALID_TYPE,
                equipped: 1,
                hud_type: HUD_TYPE_J78_WINDSHIELD,
                ..HudStatusEvent::default()
            })),
            20,
        );
        assert!(v_eng
            .build_hello()
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));
        let (_, v_off) = v_eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
                valid_mask: HUD_VALID_EQUIPPED,
                equipped: 0,
                ..HudStatusEvent::default()
            })),
            30,
        );
        assert!(v_off.broadcast_hello && !v_eng.build_hello().has_hud);
        assert!(!has_any_hud(&v_eng.build_hello()));
        let (_, v_rst) = v_eng.handle_command(
            HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
            40,
        );
        assert!(v_rst.broadcast_hello && v_eng.build_hello().has_hud);
        assert!(has_all_base_hud(&v_eng.build_hello()));
        assert!(!v_eng
            .build_hello()
            .vehicle_settings
            .iter()
            .any(|d| d.key_id == mzd_protocol::VehicleSettingKey::HudTilt));
        assert!(v_rst.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleSetting {
                key_id: mzd_protocol::VehicleSettingKey::HudHeight,
                ..
            }
        )));
        // Follow-up HwBusEvent::TsrStatus after --reset MUST NOT resurrect cleared equipped/active/type/owner!
        let _ = eng.on_bus_events(
            &[HwBusEvent::TsrStatus {
                tsr_mode: 1,
                tsr_status: 1,
            }],
            445,
        );
        assert_eq!(eng.hud_status().is_equipped(), None);
        assert_eq!(eng.hud_status().is_active(), None);
        assert_eq!(eng.hud_status().hud_type(), None);
        assert_eq!(eng.hud_status().guidance_owner(), None);
        assert_eq!(eng.hud_status().tsr(), Some((1, 1)));

        // 4. Persisted hw-prefs hud_equipped=Some(false) hydrates initial hud_status cleanly.
        let tmp =
            std::env::temp_dir().join(format!("mzd-engine-hud-prefs-{}.json", std::process::id()));
        let p_cfg = EngineConfig {
            hw_prefs_path: Some(tmp.clone()),
            ..EngineConfig::default()
        };
        let prefs = HwPrefs {
            hud_equipped: Some(false),
            ..HwPrefs::default()
        };
        prefs.save_file_atomic(&tmp).unwrap();
        let hydrated = MzdCoreEngine::new(p_cfg, Arc::new(DualSourceReverse::new()));
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(hydrated.hud_status().is_equipped(), Some(false));
        assert_eq!(hydrated.hud_status().hud_type, HUD_TYPE_NONE);
        assert_eq!(hydrated.hud_status().owner, HUD_OWNER_NONE);
    }

    #[test]
    fn warning_allowable_gating_boot_koeo_5s_fallback_shutdown_trim_and_sim_isolation() {
        use mzd_protocol::{
            DOOR_AJAR_DRIVER, EXT_LAMP_HIGH_BEAM, OCCUPANT_BUCKLE_DRIVER, SAFETY_VALID_RCM,
            WARN_LOW_FUEL, WARN_OIL_LEVEL,
        };

        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );

        // 1. Boot fail-closed: pre-5 s bulb-check and KOEO frames across 0x0022, 0x001B, 0x001A
        //    must suppress all warning bits/fields while preserving blue cold-coolant (raw=3) and
        //    instant non-fault telemetry (doors, high beam, driver seatbelt).
        let out_boot = eng.on_bus_events(
            &[
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: WARN_MIL
                        | WARN_BATTERY_CHARGING
                        | WARN_FUEL_CAP_OFF
                        | WARN_OIL_PRESSURE
                        | WARN_DPF
                        | WARN_GLOWPLUG
                        | WARN_FUEL_FILTER
                        | WARN_SEDIMENT
                        | WARN_OIL_LEVEL,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0106,
                    warning_bits_lo: WARN_REGEN_BRK_FAIL,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0143,
                    warning_bits_lo: WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4,
                    coolant_warn_raw: 3, // blue cold-coolant indicator must remain visible!
                    tpms_state_raw: 4,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0102,
                    warning_bits_lo: WARN_EPB_MALFUNCTION,
                    epb_disp_raw: 1,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_RCM
                        | SAFETY_VALID_SCBS
                        | SAFETY_VALID_SMARTBRAKE
                        | SAFETY_VALID_CCM
                        | SAFETY_VALID_TPMS,
                    occupant_flags: OCCUPANT_BUCKLE_DRIVER,
                    scbs_status: 1,
                    tpms_display: 2,
                    adas_lamps_acc_ldw_hbc: [0, 3, 0],
                    adas_fault_flags: ADAS_FAULT_SCBS_UNAVAIL
                        | ADAS_FAULT_CAM_OVERTEMP
                        | ADAS_FAULT_ACC_FAIL
                        | ADAS_FAULT_PCS_FAIL
                        | ADAS_FAULT_DRSS_FAIL
                        | ADAS_FAULT_RADAR_BLOCKED,
                    ..SafetyAdasEvent::default()
                }),
                HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS | BODY_VALID_LIGHTS_WIPERS | BODY_VALID_FBCM,
                    doors_ajar_mask: DOOR_AJAR_DRIVER,
                    exterior_lamp_mask: EXT_LAMP_HIGH_BEAM | EXT_LAMP_HEADLIGHT_FAULT,
                    washer_fluid_level: 1,
                    brake_fluid_level: 1,
                    oil_pressure_warn: 1,
                    ..BodyLightingWipersEvent::default()
                }),
            ],
            100,
        );
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert!(eng.vehicle_warnings().is_coolant_cold());
        assert_eq!(eng.vehicle_warnings().tpms_state_raw, 0);
        assert_eq!(eng.vehicle_warnings().epb_disp_raw, 0);
        let safety_boot = out_boot
            .hal_events
            .iter()
            .rev()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .unwrap();
        assert_eq!(safety_boot.driver_seatbelt_buckled(), Some(true));
        assert_eq!(safety_boot.adas_fault_flags, 0);
        assert_eq!(safety_boot.tpms_display, 0);
        let body_boot = out_boot
            .hal_events
            .iter()
            .rev()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(b) => Some(*b),
                _ => None,
            })
            .unwrap();
        assert!(body_boot.driver_door_ajar());
        assert!(body_boot.is_high_beam());
        assert_eq!(body_boot.washer_fluid_level, 0);
        assert_eq!(body_boot.brake_fluid_level, 0);
        assert_eq!(body_boot.oil_pressure_warn, 0);
        assert_eq!(body_boot.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);

        // Also confirm red overheat coolant_warn_raw (2) is suppressed before 5 s, then restored.
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0143,
                warning_bits_lo: WARN_COOLANT_TEMP_HIGH | WARN_LOW_FUEL | WARN_TPMS | WARN_AWD_4X4,
                coolant_warn_raw: 2,
                tpms_state_raw: 4,
                ..VehicleWarningsEvent::default()
            })],
            150,
        );
        assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 0);
        assert!(!eng.vehicle_warnings().is_coolant_overheat());

        // 2. KOEO (`0x0118[9] = 4`, then `0x0167 [01 04]` at 5 s):
        //    - Arms 1,000 ms Set debounce on IG-ON warnings across 0x0022, 0x001B, 0x001A
        //      (suppressed at 999 ms, active at 1,000 ms).
        //    - Keeps all 4 engine-running 0x0157 telltales + Body.oil_pressure_warn suppressed!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 200);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(4)], 5_200);
        // Still inside 1,000 ms Set debounce at 5,200 + 999 = 6,199 ms!
        let _ = eng.tick(6_199);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert_eq!(eng.safety_adas.adas_fault_flags, 0);
        assert_eq!(eng.safety_adas.tpms_display, 0);
        assert_eq!(eng.body_lighting_wipers.washer_fluid_level, 0);
        let out_koeo_5s = eng.tick(6_200);
        let vw_koeo = eng.vehicle_warnings();
        assert_eq!(
            vw_koeo.active_warning_bits()
                & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
            0,
            "KOEO must keep engine-running 0x0157 warnings suppressed even past 5 s"
        );
        assert!(vw_koeo.has_warning(
            WARN_COOLANT_TEMP_HIGH
                | WARN_LOW_FUEL
                | WARN_TPMS
                | WARN_AWD_4X4
                | WARN_EPB_MALFUNCTION
                | WARN_REGEN_BRK_FAIL
                | WARN_DPF
                | WARN_OIL_LEVEL
        ));
        assert_eq!(vw_koeo.coolant_warn_raw, 2);
        assert_eq!(vw_koeo.tpms_state_raw, 4);
        assert_eq!(vw_koeo.epb_disp_raw, 1);
        let safety_koeo = out_koeo_5s
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::SafetyAndAdas(s) => Some(*s),
                _ => None,
            })
            .expect("KOEO 5 s + 1 s Set debounce must unlock cached SafetyAndAdas faults");
        assert_eq!(
            safety_koeo.adas_fault_flags,
            ADAS_FAULT_SCBS_UNAVAIL
                | ADAS_FAULT_CAM_OVERTEMP
                | ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED
        );
        assert_eq!(safety_koeo.tpms_display, 2);
        let body_koeo = out_koeo_5s
            .hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::BodyLightingWipers(b) => Some(*b),
                _ => None,
            })
            .expect("KOEO 5 s + 1 s Set debounce must unlock cached Body faults");
        assert_eq!(body_koeo.washer_fluid_level, 1);
        assert_eq!(body_koeo.brake_fluid_level, 1);
        assert_ne!(body_koeo.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT, 0);
        assert_eq!(
            body_koeo.oil_pressure_warn, 0,
            "KOEO must keep FBCM oil_pressure_warn suppressed"
        );

        // Stale 0x0167=5 arriving while current ig_raw is KOEO (4) must NOT unlock engine-running!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 6_300);
        let _ = eng.tick(12_000);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
            0
        );

        // 3. Transition KOEO (4) -> Start (6) -> Running (5) without a second 0x0167:
        //    monotonic 5,000 ms fallback unlocks engine-running allowable gate cleanly, and any
        //    interruption (`5 -> 4 -> 5`) resets the 5,000 ms dwell timer. Once allowable,
        //    MIL/FuelCap/OilPressure debounce for 1,000 ms while WARN_BATTERY_CHARGING requires
        //    a full 5,000 ms continuous assertion!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(6)], 13_000);
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 14_000);
        let _ = eng.tick(17_000); // 3 s in Running -> still suppressed
        assert_eq!(eng.vehicle_warnings().active_warning_bits() & WARN_MIL, 0);
        // Brief dip to 4 resets the 5 s engine-running dwell timer.
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 17_100);
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 17_500);
        let _ = eng.tick(22_499); // 4,999 ms -> still suppressed
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits()
                & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
            0
        );
        // Exact 5,000 ms (22_500 ms) unlocks allowable_engine_run_5s and arms per-warning Set debounce:
        let _ = eng.tick(22_500);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits()
                & (WARN_MIL | WARN_BATTERY_CHARGING | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE),
            0
        );
        // At +1,000 ms (23_500 ms): MIL, FuelCap, OilPressure, Body.oil_pressure_warn fire,
        // while WARN_BATTERY_CHARGING (5,000 ms Set debounce) is STILL suppressed!
        let out_run_1s = eng.tick(23_500);
        assert!(eng
            .vehicle_warnings()
            .has_warning(WARN_MIL | WARN_FUEL_CAP_OFF | WARN_OIL_PRESSURE));
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
            0,
            "WARN_BATTERY_CHARGING requires full 5,000 ms Set debounce"
        );
        assert!(out_run_1s.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::BodyLightingWipers(b) if b.oil_pressure_warn == 1
        )));
        let _ = eng.tick(27_499); // 4,999 ms -> charging STILL suppressed
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & WARN_BATTERY_CHARGING,
            0
        );
        let _ = eng.tick(27_500); // exact 5,000 ms -> charging fires!
        assert!(eng.vehicle_warnings().has_warning(WARN_BATTERY_CHARGING));

        // 4. Trim & equipment gates: live re-evaluation as vehicle config frames arrive.
        //    (a) Gasoline (`fuel_type = 1`) immediately (0 ms) suppresses all 4 diesel-only
        //        warnings + HEV-only `WARN_TPMS` (`0x0143`), while preserving `0x0120 tpms_display`!
        let _ = eng.on_bus_events(
            &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(1),
                ..crate::bus::EcoBusDelta::default()
            })],
            28_000,
        );
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits()
                & (WARN_GLOWPLUG | WARN_FUEL_FILTER | WARN_DPF | WARN_SEDIMENT | WARN_TPMS),
            0
        );
        assert_eq!(eng.vehicle_warnings().tpms_state_raw, 0);
        assert_eq!(eng.safety_adas.tpms_display, 2);
        assert!(eng
            .vehicle_warnings()
            .has_warning(WARN_MIL | WARN_OIL_LEVEL));

        //    (b) FWD (`drive_type = 1`), non-i-ELOOP (`regen_type = 0`), non-MRCC (`pcs_mrcc = 0`).
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF01 | VEH_CAP_BLK_BF05 | VEH_CAP_BLK_BF10,
                    drive_type: 1,
                    pcs_mrcc_type: 0,
                    regen_type: 0,
                    ..VehicleCapabilitiesEvent::default()
                }),
                HwBusEvent::WasherLevelEquipped(false),
            ],
            28_100,
        );
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & (WARN_AWD_4X4 | WARN_REGEN_BRK_FAIL),
            0
        );
        assert_eq!(
            eng.safety_adas.adas_fault_flags
                & (ADAS_FAULT_ACC_FAIL
                    | ADAS_FAULT_PCS_FAIL
                    | ADAS_FAULT_DRSS_FAIL
                    | ADAS_FAULT_RADAR_BLOCKED),
            0
        );
        assert_ne!(
            eng.safety_adas.adas_fault_flags & (ADAS_FAULT_SCBS_UNAVAIL | ADAS_FAULT_CAM_OVERTEMP),
            0
        );
        assert_eq!(eng.body_lighting_wipers.washer_fluid_level, 0);
        assert_eq!(eng.body_lighting_wipers.brake_fluid_level, 1);

        //    (c) PCS-only trim (`pcs_mrcc_type = 4`): unlocks PCS + RADAR_BLOCKED after 1 s Set debounce,
        //        keeps ACC + DRSS suppressed.
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleCapabilitiesUpdate(
                VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF05,
                    pcs_mrcc_type: 4,
                    ..VehicleCapabilitiesEvent::default()
                },
            )],
            28_150,
        );
        let _ = eng.tick(29_150);
        assert_eq!(
            eng.safety_adas.adas_fault_flags
                & (ADAS_FAULT_ACC_FAIL
                    | ADAS_FAULT_PCS_FAIL
                    | ADAS_FAULT_DRSS_FAIL
                    | ADAS_FAULT_RADAR_BLOCKED),
            ADAS_FAULT_PCS_FAIL | ADAS_FAULT_RADAR_BLOCKED
        );

        //    (d) Matching trims restore suppressed warnings after 1 s Set debounce (AWD=4,
        //        i-ELOOP=2, Diesel=3, WasherLevelEquipped=true, MRCC=7).
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                    fuel_type_primary: Some(3),
                    ..crate::bus::EcoBusDelta::default()
                }),
                HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF01 | VEH_CAP_BLK_BF05 | VEH_CAP_BLK_BF10,
                    drive_type: 4,
                    pcs_mrcc_type: 7,
                    regen_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                }),
                HwBusEvent::WasherLevelEquipped(true),
            ],
            29_200,
        );
        let _ = eng.tick(30_200);
        assert!(eng
            .vehicle_warnings()
            .has_warning(WARN_DPF | WARN_GLOWPLUG | WARN_AWD_4X4 | WARN_REGEN_BRK_FAIL));
        assert_eq!(
            eng.safety_adas.adas_fault_flags
                & (ADAS_FAULT_ACC_FAIL
                    | ADAS_FAULT_PCS_FAIL
                    | ADAS_FAULT_DRSS_FAIL
                    | ADAS_FAULT_RADAR_BLOCKED),
            ADAS_FAULT_ACC_FAIL
                | ADAS_FAULT_PCS_FAIL
                | ADAS_FAULT_DRSS_FAIL
                | ADAS_FAULT_RADAR_BLOCKED
        );
        assert_eq!(eng.body_lighting_wipers.washer_fluid_level, 1);

        //    (e) HEV (`fuel_type = 5`) immediately suppresses non-HEV 0x0157 powertrain warnings,
        //        oil level, Body.oil_pressure_warn, and 0x0120 tpms_display, while unlocking
        //        HEV-only `WARN_TPMS` (`0x0143 p[8]`) after 1 s Set debounce!
        let _ = eng.on_bus_events(
            &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(5),
                ..crate::bus::EcoBusDelta::default()
            })],
            30_250,
        );
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits()
                & (WARN_MIL
                    | WARN_BATTERY_CHARGING
                    | WARN_FUEL_CAP_OFF
                    | WARN_OIL_PRESSURE
                    | WARN_OIL_LEVEL),
            0
        );
        assert_eq!(eng.body_lighting_wipers.oil_pressure_warn, 0);
        assert_eq!(eng.safety_adas.tpms_display, 0);
        let _ = eng.tick(31_250);
        assert!(eng.vehicle_warnings().has_warning(WARN_TPMS));
        assert_eq!(eng.vehicle_warnings().tpms_state_raw, 4);
        let _ = eng.on_bus_events(
            &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(1),
                ..crate::bus::EcoBusDelta::default()
            })],
            31_260,
        );
        let _ = eng.tick(32_260); // settle MIL / oil pressure / 0x0120 tpms_display

        // 5. Immediate (0 ms) clearing on stall (`5 -> 4`) and key-off (`4 -> 2` / `0` / `AccChanged(false)`),
        //    plus stale `0x0167` rejection when Off/Acc.
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(4)], 33_000);
        assert_eq!(eng.vehicle_warnings().active_warning_bits() & WARN_MIL, 0);
        assert!(eng.vehicle_warnings().has_warning(WARN_LOW_FUEL));
        assert_eq!(eng.body_lighting_wipers.oil_pressure_warn, 0);

        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(2)], 33_100);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert_eq!(eng.safety_adas.adas_fault_flags, 0);
        assert_eq!(eng.safety_adas.tpms_display, 0);
        assert_eq!(eng.body_lighting_wipers.washer_fluid_level, 0);
        assert_eq!(eng.body_lighting_wipers.brake_fluid_level, 0);
        assert_eq!(
            eng.body_lighting_wipers.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT,
            0
        );
        // Stale 0x0167=5 while Acc(2) must be ignored!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 33_200);
        let _ = eng.tick(40_000);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

        // Immediate 0x0167=5 unlock after re-entering Running (5) + 1 s Set debounce, then
        // AccChanged(false) clears all immediately (0 ms)!
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 41_000);
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 41_100);
        let _ = eng.tick(42_100);
        assert!(eng.vehicle_warnings().has_warning(WARN_MIL | WARN_LOW_FUEL));
        let _ = eng.on_bus_events(&[HwBusEvent::AccChanged(false)], 42_200);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

        // 5b. Per-warning Set/Reset debounce edge cases:
        //     - Transient < 1 s MIL glitch and < 5 s charging dip are completely absorbed.
        //     - WARN_ACTIVE_BONNET sets in 300 ms, holds live-CAN clear through 5,999 ms, clears
        //       at 6,000 ms, and clears immediately (0 ms) on ignition drop.
        //     - Paired raw enum values (coolant_warn_raw=2 -> blue 3) stay consistent across
        //       the 1,000 ms Reset debounce hold.
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::AccChanged(true),
                HwBusEvent::IgnitionCtrlRaw(5),
                HwBusEvent::IgnitionTimer5SecRaw(5),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: 0,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0102,
                    warning_bits_lo: WARN_ACTIVE_BONNET,
                    ..VehicleWarningsEvent::default()
                }),
            ],
            50_000,
        );
        // Active bonnet: suppressed at 299 ms, active at 300 ms!
        let _ = eng.tick(50_299);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & WARN_ACTIVE_BONNET,
            0
        );
        let _ = eng.tick(50_300);
        assert!(eng.vehicle_warnings().has_warning(WARN_ACTIVE_BONNET));
        // Clear active bonnet on bus: holds through 5,999 ms, clears at 6,000 ms!
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0102,
                warning_bits_lo: 0,
                ..VehicleWarningsEvent::default()
            })],
            50_400,
        );
        let _ = eng.tick(56_399);
        assert!(eng.vehicle_warnings().has_warning(WARN_ACTIVE_BONNET));
        let _ = eng.tick(56_400);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & WARN_ACTIVE_BONNET,
            0
        );
        // Transient glitches (< 1 s MIL, < 5 s Charging) are 100% absorbed!
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING,
                ..VehicleWarningsEvent::default()
            })],
            57_000,
        );
        let _ = eng.tick(57_800); // 800 ms -> MIL clears before 1,000 ms
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_BATTERY_CHARGING,
                ..VehicleWarningsEvent::default()
            })],
            57_800,
        );
        let _ = eng.tick(61_500); // 4,500 ms -> Charging clears before 5,000 ms
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: 0,
                ..VehicleWarningsEvent::default()
            })],
            61_500,
        );
        let _ = eng.tick(65_000);
        assert_eq!(
            eng.vehicle_warnings().active_warning_bits() & (WARN_MIL | WARN_BATTERY_CHARGING),
            0
        );
        // Coolant red overheat (2) -> blue cold (3): holds red (2) during 1 s Reset debounce,
        // then cleanly exposes blue cold (3) with WARN_COOLANT_TEMP_HIGH == 0 at 1,000 ms!
        assert!(eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
        assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 2);
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0143,
                warning_bits_lo: WARN_LOW_FUEL,
                coolant_warn_raw: 3,
                ..VehicleWarningsEvent::default()
            })],
            66_000,
        );
        let _ = eng.tick(66_999);
        assert!(eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
        assert_eq!(eng.vehicle_warnings().coolant_warn_raw, 2);
        let _ = eng.tick(67_000);
        assert!(!eng.vehicle_warnings().has_warning(WARN_COOLANT_TEMP_HIGH));
        assert!(eng.vehicle_warnings().is_coolant_cold());
        // Drop ignition -> clears all remaining live-CAN warnings immediately (0 ms).
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(0)], 68_000);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

        // 6. SimInject bypasses live-CAN allowable & debounce gates deterministically (0 ms) across
        //    all 3 channels and survives subsequent IgnitionCtrlRaw(0) / tick(), while fresh
        //    HwBusEvent reclaims its source cleanly!
        let (_, sim_w) = eng.handle_command(
            HalCommand::SimInject(SimInject::VehicleWarnings(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_BATTERY_CHARGING,
                ..VehicleWarningsEvent::default()
            })),
            69_000,
        );
        assert!(sim_w.hal_events.iter().any(
            |e| matches!(e, HalEvent::VehicleWarnings(w) if w.has_warning(WARN_BATTERY_CHARGING))
        ));
        let (_, sim_s) = eng.handle_command(
            HalCommand::SimInject(SimInject::SafetyAndAdas(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_SMARTBRAKE | SAFETY_VALID_TPMS,
                tpms_display: 1,
                adas_fault_flags: ADAS_FAULT_ACC_FAIL,
                ..SafetyAdasEvent::default()
            })),
            69_010,
        );
        assert!(sim_s.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::SafetyAndAdas(s)
                if s.tpms_display == 1 && (s.adas_fault_flags & ADAS_FAULT_ACC_FAIL) != 0
        )));
        let (_, sim_b) = eng.handle_command(
            HalCommand::SimInject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_LIGHTS_WIPERS | BODY_VALID_FBCM,
                washer_fluid_level: 1,
                brake_fluid_level: 1,
                oil_pressure_warn: 1,
                exterior_lamp_mask: EXT_LAMP_HEADLIGHT_FAULT,
                ..BodyLightingWipersEvent::default()
            })),
            69_020,
        );
        assert!(sim_b.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::BodyLightingWipers(b)
                if b.washer_fluid_level == 1
                    && b.brake_fluid_level == 1
                    && b.oil_pressure_warn == 1
                    && (b.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT) != 0
        )));
        // Ignition OFF + tick must NOT wipe SimInject overrides.
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(0)], 69_030);
        let _ = eng.tick(75_000);
        assert!(eng.vehicle_warnings().has_warning(WARN_BATTERY_CHARGING));
        assert_eq!(eng.safety_adas.tpms_display, 1);
        assert_ne!(eng.safety_adas.adas_fault_flags & ADAS_FAULT_ACC_FAIL, 0);
        assert_eq!(eng.body_lighting_wipers.washer_fluid_level, 1);
        assert_eq!(eng.body_lighting_wipers.oil_pressure_warn, 1);
        // Live HwBusEvent for WARN_SRC_0157 reclaims hardware gating cleanly.
        let _ = eng.on_bus_events(
            &[HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                valid_mask: WARN_SRC_0157,
                warning_bits_lo: WARN_BATTERY_CHARGING,
                ..VehicleWarningsEvent::default()
            })],
            75_100,
        );
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
    }

    #[test]
    fn warning_allowable_recovers_from_brief_gpio106_acc_sag_prewake_and_gates_all_0120_tpms_fields(
    ) {
        // 1. Brief GPIO106 crank sag / ACC dip (< 1 s) with ZERO subsequent 0x0118 frame:
        //    - Falling edge clears active warnings immediately (0 ms) without wiping `ig_raw = 5`.
        //    - Recovery (`on_gpio106_acc(true)`) re-arms the 5 s fallback AND accepts `0x0167 [01 05]`.
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::IgnitionCtrlRaw(5),
                HwBusEvent::IgnitionTimer5SecRaw(5),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: WARN_MIL,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_TPMS,
                    tpms_lamp: 1,
                    tpms_display: 2,
                    tpms_buzzer: 1,
                    ..SafetyAdasEvent::default()
                }),
            ],
            1_000,
        );
        // Pre-1 s Set debounce: all 3 0x0120 TPMS fields + MIL must be suppressed!
        let _ = eng.tick(1_999);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert!(!eng.safety_adas.is_tpms_warning());
        assert_eq!(eng.safety_adas.tpms_lamp, 0);
        assert_eq!(eng.safety_adas.tpms_display, 0);
        assert_eq!(eng.safety_adas.tpms_buzzer, 0);

        let _ = eng.tick(2_000);
        assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
        assert!(eng.safety_adas.is_tpms_warning());
        assert_eq!(eng.safety_adas.tpms_lamp, 1);
        assert_eq!(eng.safety_adas.tpms_display, 2);
        assert_eq!(eng.safety_adas.tpms_buzzer, 1);

        // Path A: GPIO106 sag (300 ms) -> recovery with ZERO 0x0118 -> 5 s sustained fallback unlocks!
        let _ = eng.on_gpio106_acc(false, 3_000);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert!(!eng.safety_adas.is_tpms_warning());
        // Stale 0x0167 while ACC is off must be ignored.
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 3_150);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);

        let _ = eng.on_gpio106_acc(true, 3_300);
        // Still settling through 3_300 + 4_999 = 8_299 ms.
        let _ = eng.tick(8_299);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        assert!(!eng.safety_adas.is_tpms_warning());
        // Exact 5,000 ms (8_300 ms) unlocks allowable -> 1,000 ms Set debounce fires at 9_300 ms!
        let _ = eng.tick(8_300);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        let _ = eng.tick(9_300);
        assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
        assert!(eng.safety_adas.is_tpms_warning());
        assert_eq!(eng.safety_adas.tpms_lamp, 1);
        assert_eq!(eng.safety_adas.tpms_display, 2);
        assert_eq!(eng.safety_adas.tpms_buzzer, 1);

        // Path B: Second GPIO106 sag -> recovery with ZERO 0x0118 -> `0x0167 [01 05]` accepted immediately!
        let _ = eng.on_gpio106_acc(false, 10_000);
        assert_eq!(eng.vehicle_warnings().active_warning_bits(), 0);
        let _ = eng.on_gpio106_acc(true, 10_300);
        let _ = eng.on_bus_events(&[HwBusEvent::IgnitionTimer5SecRaw(5)], 10_400);
        let _ = eng.tick(11_400);
        assert!(eng.vehicle_warnings().has_warning(WARN_MIL));
        assert!(eng.safety_adas.is_tpms_warning());

        // 2. 0x0120 TPMS (`tpms_lamp`, `tpms_display`, `tpms_buzzer`): HEV (`fuel_type = 5`)
        //    clears all 3 immediately (0 ms), transient < 1 s glitches are absorbed, and SimInject
        //    bypasses all 3 instantaneously (0 ms)!
        let _ = eng.on_bus_events(
            &[HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                fuel_type_primary: Some(5),
                ..crate::bus::EcoBusDelta::default()
            })],
            12_000,
        );
        assert!(!eng.safety_adas.is_tpms_warning());
        assert_eq!(eng.safety_adas.tpms_lamp, 0);
        assert_eq!(eng.safety_adas.tpms_display, 0);
        assert_eq!(eng.safety_adas.tpms_buzzer, 0);

        // Switch back to Gasoline (`fuel_type = 1`) and verify transient 500 ms glitch is absorbed.
        let _ = eng.on_bus_events(
            &[
                HwBusEvent::EcoUpdate(crate::bus::EcoBusDelta {
                    fuel_type_primary: Some(1),
                    ..crate::bus::EcoBusDelta::default()
                }),
                HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_TPMS,
                    tpms_lamp: 1,
                    tpms_display: 0,
                    tpms_buzzer: 1,
                    ..SafetyAdasEvent::default()
                }),
            ],
            13_000,
        );
        let _ = eng.tick(13_500);
        let _ = eng.on_bus_events(
            &[HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_TPMS,
                tpms_lamp: 0,
                tpms_display: 0,
                tpms_buzzer: 0,
                ..SafetyAdasEvent::default()
            })],
            13_500,
        );
        let _ = eng.tick(15_000);
        assert!(!eng.safety_adas.is_tpms_warning());

        // SimInject::SafetyAndAdas sets all 3 0x0120 TPMS fields instantaneously even with ACC off!
        let _ = eng.on_gpio106_acc(false, 16_000);
        let (_, sim_tpms) = eng.handle_command(
            HalCommand::SimInject(SimInject::SafetyAndAdas(SafetyAdasEvent {
                valid_mask: SAFETY_VALID_TPMS,
                tpms_lamp: 1,
                tpms_display: 2,
                tpms_buzzer: 1,
                ..SafetyAdasEvent::default()
            })),
            16_010,
        );
        assert!(sim_tpms.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::SafetyAndAdas(s)
                if s.is_tpms_warning() && s.tpms_lamp == 1 && s.tpms_display == 2 && s.tpms_buzzer == 1
        )));

        // 3. Stealth Pre-Wake (`init_acc_on = false`):
        //    (a) Stale `0x0118=5` + `0x0167=5` arriving while ACC stays off for `>= ACC_OFF_DEBOUNCE_MS`
        //        MUST remain suppressed and expire so entering ACC-only 20 s later stays fail-closed.
        let mut prewake_cfg = EngineConfig::default();
        prewake_cfg.power.init_acc_on = false;
        prewake_cfg.power.prewake_enabled = true;
        let mut pw = MzdCoreEngine::new(prewake_cfg, Arc::new(DualSourceReverse::new()));
        let _ = pw.on_bus_events(
            &[
                HwBusEvent::IgnitionCtrlRaw(5),
                HwBusEvent::IgnitionTimer5SecRaw(5),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: WARN_MIL,
                    ..VehicleWarningsEvent::default()
                }),
                HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_TPMS,
                    tpms_lamp: 1,
                    tpms_display: 1,
                    tpms_buzzer: 1,
                    ..SafetyAdasEvent::default()
                }),
            ],
            100,
        );
        let _ = pw.tick(20_000);
        assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
        assert!(!pw.safety_adas.is_tpms_warning());
        let _ = pw.on_gpio106_acc(true, 21_000);
        let _ = pw.tick(30_000);
        assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
        assert!(!pw.safety_adas.is_tpms_warning());

        //    (b) Genuine pre-wake race where `0x0118=5` arrives `< ACC_OFF_DEBOUNCE_MS` (100 ms)
        //        before `GPIO106` rises stays suppressed while ACC is off, then unlocks cleanly!
        let _ = pw.on_gpio106_acc(false, 31_000);
        let _ = pw.tick(32_000);
        let _ = pw.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 33_000);
        assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
        let _ = pw.on_gpio106_acc(true, 33_100);
        let _ = pw.tick(38_100); // 5 s sustained fallback unlocks allowable
        assert_eq!(pw.vehicle_warnings().active_warning_bits(), 0);
        let _ = pw.tick(39_100); // +1 s Set debounce emits both MIL & 0x0120 TPMS!
        assert!(pw.vehicle_warnings().has_warning(WARN_MIL));
        assert!(pw.safety_adas.is_tpms_warning());

        // 4. Sustained ACC-OFF (`>= ACC_OFF_DEBOUNCE_MS`) under post-drive `CmdPowerHold` (even
        //    with a stray `0x0118=5` echoed shortly after ACC-OFF) or cancelled `Quiescing`
        //    (`EmitShutdown`) MUST expire stale `ig_raw` from the previous drive so re-entering
        //    ACC-only without a fresh `0x0118` stays fail-closed!
        let mut hold_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = hold_eng.on_bus_events(
            &[
                HwBusEvent::IgnitionCtrlRaw(5),
                HwBusEvent::IgnitionTimer5SecRaw(5),
                HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: WARN_MIL | WARN_BATTERY_CHARGING,
                    ..VehicleWarningsEvent::default()
                }),
            ],
            1_000,
        );
        let _ = hold_eng.tick(2_000);
        assert!(hold_eng.vehicle_warnings().has_warning(WARN_MIL));
        // Hold ACC-OFF for 30 s (`>> ACC_OFF_DEBOUNCE_MS`) under CmdPowerHold with a stray 0x0118:
        let _ = hold_eng.handle_command(HalCommand::PowerHold { hold: true }, 2_500);
        let _ = hold_eng.on_gpio106_acc(false, 10_000);
        assert_eq!(hold_eng.vehicle_warnings().active_warning_bits(), 0);
        let _ = hold_eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 10_100);
        let _ = hold_eng.tick(10_100 + ACC_OFF_DEBOUNCE_MS);
        // Driver returns to ACC-only at 40 s (zero 0x0118, zero 0x0167): stale `ig_raw=5` MUST
        // NOT resurrect engine-running allowable!
        let _ = hold_eng.on_gpio106_acc(true, 40_000);
        let _ = hold_eng.tick(55_000);
        assert_eq!(
            hold_eng.vehicle_warnings().active_warning_bits(),
            0,
            "stale ig_raw=5 from prior drive must expire after >= ACC_OFF_DEBOUNCE_MS ACC-OFF"
        );
        // Fresh 0x0118[9]=5 + 5 s fallback + 1 s Set debounce re-enables warnings cleanly.
        let _ = hold_eng.on_bus_events(&[HwBusEvent::IgnitionCtrlRaw(5)], 56_000);
        let _ = hold_eng.tick(61_000);
        let _ = hold_eng.tick(62_000);
        assert!(hold_eng.vehicle_warnings().has_warning(WARN_MIL));
        // PowerAction::EmitShutdown (e.g. SafeShutdown) also clears `ig_raw` & warnings at 0 ms!
        let _ = hold_eng.on_bus_events(&[HwBusEvent::SafeShutdown], 63_000);
        assert_eq!(hold_eng.vehicle_warnings().active_warning_bits(), 0);
        let _ = hold_eng.on_gpio106_acc(true, 63_100);
        let _ = hold_eng.tick(75_000);
        assert_eq!(
            hold_eng.vehicle_warnings().active_warning_bits(),
            0,
            "EmitShutdown must clear stale ig_raw so cancelled quiesce stays fail-closed"
        );

        // 5. Defense-in-depth on `0x0101` fluid signals: raw `2` (unused/not-equipped) MUST NOT
        //    raise low-fluid warnings, and an active `1 -> 2` transition MUST arm the 1 s Reset
        //    debounce and clear cleanly.
        let mut fluid_eng =
            MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
        let _ = fluid_eng.on_bus_events(
            &[
                HwBusEvent::IgnitionCtrlRaw(4),
                HwBusEvent::IgnitionTimer5SecRaw(4),
                HwBusEvent::WasherLevelEquipped(true),
                HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_LIGHTS_WIPERS,
                    washer_fluid_level: 2,
                    brake_fluid_level: 2,
                    ..BodyLightingWipersEvent::default()
                }),
            ],
            1_000,
        );
        let _ = fluid_eng.tick(3_000);
        assert_eq!(fluid_eng.body_lighting_wipers.washer_fluid_level, 0);
        assert_eq!(fluid_eng.body_lighting_wipers.brake_fluid_level, 0);
        let _ = fluid_eng.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_LIGHTS_WIPERS,
                    washer_fluid_level: 1,
                    brake_fluid_level: 1,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            3_100,
        );
        let _ = fluid_eng.tick(4_100);
        assert_eq!(fluid_eng.body_lighting_wipers.washer_fluid_level, 1);
        assert_eq!(fluid_eng.body_lighting_wipers.brake_fluid_level, 1);
        let _ = fluid_eng.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_LIGHTS_WIPERS,
                    washer_fluid_level: 2,
                    brake_fluid_level: 2,
                    ..BodyLightingWipersEvent::default()
                },
            )],
            4_200,
        );
        let _ = fluid_eng.tick(5_100); // 900 ms < 1,000 ms Reset debounce: still latched
        assert_eq!(fluid_eng.body_lighting_wipers.washer_fluid_level, 1);
        assert_eq!(fluid_eng.body_lighting_wipers.brake_fluid_level, 1);
        let _ = fluid_eng.tick(5_200); // 1,000 ms Reset debounce expires -> both clear!
        assert_eq!(fluid_eng.body_lighting_wipers.washer_fluid_level, 0);
        assert_eq!(fluid_eng.body_lighting_wipers.brake_fluid_level, 0);
    }
}
