// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-neutral hardware bus event & command contracts between [`crate::engine::MzdCoreEngine`]
//! and board-specific HAL adapters (such as `mzd-hal-mazda-gen1`).

mod snapshots;

pub use snapshots::{
    format_hex_bytes, AmpStatus1Snapshot, AmpStatus2Snapshot, EcoBusDelta, MaintBusDelta,
    SafetyTrimBusDelta, SoundSelectStatusSnapshot, TauStatusSnapshot, VehicleSettingsBusDelta,
    VipGpioStatusSnapshot, VipPowerDiagEvent, TAU_CONNECT_CONNECTED, TAU_CONNECT_DISCONNECTED,
    TAU_CONNECT_STANDBY,
};

use mzd_protocol::{
    AudioEqParam, BodyLightingWipersEvent, CarKey, IgnitionState, KeylessDriverEvent,
    MaintenanceAction, MzdInputEvent, ParkingSensorsEvent, PowertrainTelemetry, RadioBand,
    SafetyAdasEvent, TimeObservation, VehicleCapabilitiesEvent, VehicleClockEvent,
    VehicleDynamicsEvent, VehicleGear, VehicleWarningsEvent,
};

/// A tuner observation, including unusable frames so a request can distinguish
/// rejected replies from a silent tuner. Never carry station text into the recorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FmChannelSnapshot {
    pub status: FmChannelStatus,
    pub raw_len: u8,
    pub header: [u8; 5],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FmChannelStatus {
    StableStep(u16),
    InvalidLength,
    InvalidMask,
    OtherBand,
    OtherMode,
    ZeroStep,
}

/// Normalized hardware event emitted upward by a board HAL into [`crate::engine::MzdCoreEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HwBusEvent {
    BusHello,
    VbsReady,
    HeartbeatRequest,
    Input(MzdInputEvent),
    /// Raw VIP switch press/release (`0x008b..=0x00bb`, both mapped and unmapped) for the
    /// flight recorder (`vip_sw 0x{:04x} key={:?} pressed={}`).
    VipSwitchRaw {
        msg_id: u16,
        key: Option<CarKey>,
        pressed: bool,
    },
    ReverseRaw(bool),
    /// Strictly read-only VIP reset/CAN/power-hold/GPIO telemetry (`0x0037`/`0x0041`/`0x0044`/`0x0047`/`0x00C0`).
    VipPowerDiag(VipPowerDiagEvent),
    AccChanged(bool),
    IgnitionChanged(IgnitionState),
    SafeShutdown,
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    WheelSpeed {
        speed_kph_x10: u16,
        gear: VehicleGear,
    },
    GearChanged(VehicleGear),
    ParkingBrake(bool),
    DimmerLevel(u8),
    /// Signed steering wheel angle in `0.1°` units (`state.shm.steering_deg_x10` & `EvtVehicle`).
    SteeringAngle(i16),
    /// Normalized partial or full powertrain/environmental/EPAS telemetry delta (`EvtPowertrain`).
    Powertrain(PowertrainTelemetry),
    BatteryMv(u16),
    DoorUnlockWake,
    AmpStatus2(AmpStatus2Snapshot),
    AmpStatus1(AmpStatus1Snapshot),
    /// Decoded `0x0195` (`TAU_Status`, CAN0 `0x411`) readiness & configuration snapshot.
    TauStatus(TauStatusSnapshot),
    /// Decoded `0x019D` (`SoundSelect_Status`, CAN0 `0x419`) active source confirmation.
    SoundSelectStatus(SoundSelectStatusSnapshot),
    /// Only stable one-based steps can establish a station on the configured regional grid.
    FmChannel(FmChannelSnapshot),
    RadioStereo(bool),
    AmpTrim {
        bose_amp: bool,
    },
    EntertainmentMute(bool),
    LastMode {
        ent_muted: bool,
        active_src: u8,
        prev_src: u8,
        broadcast_src: u8,
        current_src: u8,
    },
    /// VIP VolMgr persisted prompt volumes (`0x0245`: `[bthf_vol, ringtone_vol, navi_vol]`, `0..=63`).
    PromptVolumes {
        bthf_vol: u8,
        ringtone_vol: u8,
        navi_vol: u8,
    },
    /// Continuous BCM/ECU `GlobalRealTime` clock (`0x0123 0xC000`, PID `0xDF51`) in deciseconds
    /// (`0.1 s/LSB`; SNA `0xFFFF_FFFF` already filtered out by board HAL).
    GlobalRealTimeDs(u32),
    /// Mazda Active Driving Display (ADD HUD) equipment, active state, type, lane-table version,
    /// and cluster distance-unit configuration observed passively from HEC `0x0124` / `0x0134`.
    HudEquipment {
        equipped: Option<bool>,
        active: Option<bool>,
        hud_type: Option<u8>,
        version_status: Option<u8>,
        dist_unit_cfg: Option<u8>,
    },
    /// Independent normalized time observation (RTC, GNSS, or vehicle bus).
    TimeObservation(TimeObservation),
    /// Raw mod-255 rolling odometer & fuel injection pulse counters (`0x0107` `p[2]`, `p[3]`; `0xFF` SNA).
    EcoPulses {
        odo_roll_count: u8,
        fuel_pulse: u8,
    },
    /// Normalized partial delta for `EvtEnergyEconomy` (`0x001E`).
    EcoUpdate(EcoBusDelta),
    /// Normalized partial delta for `EvtMaintenance` (`0x0021`).
    MaintUpdate(MaintBusDelta),
    /// Normalized partial delta for `EvtKeylessAndDriver` (`0x0019`).
    KeylessDriverUpdate(KeylessDriverEvent),
    /// Normalized partial delta for `EvtBodyLightingWipers` (`0x001A`).
    BodyLightingWipersUpdate(BodyLightingWipersEvent),
    /// Normalized partial delta for `EvtSafetyAndAdas` (`0x001B`).
    SafetyAdasUpdate(SafetyAdasEvent),
    /// Normalized `0x010C` (`SCBS_Control`) update carrying raw `p[10]` (`Camera_high_temperature`)
    /// separately so `MzdCoreEngine` gates `ADAS_FAULT_CAM_OVERTEMP` on Stock VWM corroboration.
    ScbsControlUpdate {
        safety: SafetyAdasEvent,
        cam_overtemp_raw: bool,
    },
    /// `0x0118 p[6]` (`LowSpeedCMbBOnOff` / `SCBS_OnOff`) state for `0x010C p[10]` corroboration.
    ScbsOnOff(bool),
    /// `0x0123 0xBF09 p[7]` (`ICA_Types`) as-built trim byte (`4 | 5` = Gen-2 camera-based SCBS).
    IcaType(u8),
    /// Normalized partial delta for `EvtVehicleClock` (`0x0025`: `0x0123 0xC000` / `0xBF00`).
    VehicleClockUpdate(VehicleClockEvent),
    /// Normalized partial delta for `EvtVehicleCapabilities` (`0x0018`: `0x0123` / `0x0134` / `0x0101`).
    VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent),
    /// Normalized partial delta for `EvtParkingSensors` (`0x001C`: `0x0114` / `0x0102`).
    ParkingSensorsUpdate(ParkingSensorsEvent),
    /// Normalized live IMU/brake update for `EvtVehicleDynamics` (`0x001D`: `0x0116` / `0x0169`).
    /// `source_mask` identifies all sensors owned by this source frame so SNA drops clear stale
    /// validity bits without disturbing sensors owned by sibling frames.
    VehicleDynamicsUpdate {
        delta: VehicleDynamicsEvent,
        source_mask: u32,
    },
    /// Traffic Sign Recognition status (`0x014F` `MSG_TSR_CONTROL`: `p[1]` mode, `p[2]` status)
    /// feeding `EvtHudStatus` (`0x0020`).
    TsrStatus {
        tsr_mode: u8,
        tsr_status: u8,
    },
    /// Raw multi-state cluster ignition control byte (`0x0118[9]`): `0=Off`, `2=Acc`,
    /// `4=IG_ON (KOEO)`, `5=Engine Running`, `6=Start/Cranking`.
    ///
    /// Drives warning allowable gating independently of the 1-bit `0x00E2` ignition line so
    /// KOEO (`4`) suppresses engine-running warnings (`MIL`, charging, oil pressure, fuel cap).
    IgnitionCtrlRaw(u8),
    /// Settled 5-second ignition timer status (`0x0167` slot 0, `mask & 0x01`): `0/2/4/5/6`.
    IgnitionTimer5SecRaw(u8),
    /// Vehicle washer-fluid level sensor equipment flag (`0x0143` slot 5: `0=unequipped`, `1=equipped`).
    WasherLevelEquipped(bool),
    /// Normalized per-source vehicle warning delta for `EvtVehicleWarnings` (`0x0022`:
    /// `0x0157` / `0x0106` / `0x0143` / `0x0102` / `0x0158`).
    VehicleWarningsUpdate(VehicleWarningsEvent),
    /// Vehicle customization / cluster-unit / HUD setting status observed from RBCM/SSU/HEC/FSC2/HUD.
    VehicleSettingsRx(VehicleSettingsBusDelta),
}

/// Momentary `0x00` release-pulse target for Mazda maintenance / fuel-reset latches (`0x0131`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceReleaseKind {
    /// Release `0x0131 [0xDD, 0x4A, 0x00]` after `2,000 ms` hold for oil mode / flexible reset.
    OilMonitor,
    /// Release `0x0131 [0xDD, 0x4F, 0x00]` after `1,000 ms` hold for average fuel economy reset.
    AvgFuel,
}

/// Board-neutral outbound hardware bus command translated by the board HAL into wire frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwBusCommand {
    PowerHold(bool),
    MicPower(bool),
    CameraPower(bool),
    NormalMode,
    PowerdownReady,
    /// Clear `MAP_Powerdown_Ready` (`0x0051 = '0'`) when ACC-ON or Reverse cancels a pending
    /// post-`0x0051:'1'` shutdown before VIP drops power.
    ClearPowerdownReady,
    TauMute {
        muted: bool,
        mute_type: u8,
    },
    TauVolume(u8),
    TauSourceSelect {
        new_src: u8,
        old_src: u8,
    },
    TauNaviInterrupt(bool),
    TauSetLastMode {
        active: u8,
        prev: u8,
        broadcast: u8,
    },
    /// Query VIP snapshot of `0x0195` (`TAU_Status`) via `0x01D5 [0x95, 0x01]` (`GenericMessage_Request`).
    TauQueryStatus,
    /// Query VIP VolMgr persisted prompt volumes (`0x0244 [0xFF]` -> RX `0x0245`).
    TauGetPromptVolumes,
    /// Persist independent prompt volumes to VIP VolMgr (`0x0243 [bthf_vol, ringtone_vol, navi_vol]`).
    TauSetPromptVolumes {
        bthf_vol: u8,
        ringtone_vol: u8,
        navi_vol: u8,
    },
    TauEq {
        param: AudioEqParam,
        value: i8,
    },
    RadioDirectTune {
        band: RadioBand,
        freq_khz: u32,
    },
    RadioSeek {
        up: bool,
    },
    /// Mazda ADD HUD navigation availability handshake (`0x0132 [0xDD, 0x58, state]`, `0x01` = available).
    HudNaviSignal {
        state: u8,
    },
    /// Mazda ADD HUD primary turn-by-turn maneuver, distance (`×10`), speed limit, and `syncBit`
    /// (`0x0145 [0xDE, 0x5E, ...]`, `10 B`).
    HudNavPrimary {
        dir_icon: u8,
        dist_x10: u16,
        dist_unit: u8,
        speed_limit: u16,
        speed_unit: u8,
        sync_bit: u8,
    },
    /// Mazda ADD HUD paginated UCS-2 street-name frame (`0x0145 [0xDE, 0x5F, ...]`, `14 B`, 1..=5 pages).
    HudNavStreetPage {
        page_info: u8,
        sync_bit: u8,
        chars: [u16; 5],
    },
    /// Mazda ADD HUD clear lane guidance frame (`0x0156 [0xFE, 0x62, 0, 0, 0, 0, 0, 0, 0, 0]`, `10 B`).
    HudClearLanes,
    /// Interlock-guarded maintenance poll or write action (`CmdMaintenanceAction`, `0x0142` ->
    /// `0x01D5` / `0x0131` / `0x0145`).
    MaintenanceAction(MaintenanceAction),
    /// Event-driven `CLOCK_MONOTONIC` momentary release pulse (`0x00`) following `0x0131 [DD 4A]`
    /// (`2,000 ms`) or `0x0131 [DD 4F]` (`1,000 ms`) so Guests never manage Mazda's latch quirk.
    MaintenanceRelease(MaintenanceReleaseKind),
    /// Verbatim VIP vehicle-customization / HUD / cluster-unit write command
    /// (`0x0129` RBCM, `0x0135` SSU, `0x012F` HEC, `0x0127` FSC2, `0x0133` HUD, `0x0131` Units).
    SetVehicleSetting {
        msg_id: u16,
        len: u8,
        payload: [u8; 8],
    },
}
