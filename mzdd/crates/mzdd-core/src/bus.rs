// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-neutral hardware bus event & command contracts between [`crate::engine::MzdCoreEngine`]
//! and board-specific HAL adapters (such as `mzd-hal-mazda-gen1`).

use mzd_protocol::{
    AudioEqParam, AudioStream, CarKey, IgnitionState, MzdInputEvent, PowertrainTelemetry,
    RadioBand, TimeObservation, VehicleGear,
};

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
    AmpVolumeStatus {
        stream: AudioStream,
        volume: Option<u8>,
        sw_mute: Option<bool>,
    },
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
    /// Independent normalized time observation (RTC, GNSS, or vehicle bus).
    TimeObservation(TimeObservation),
}

/// Board-neutral outbound hardware bus command translated by the board HAL into wire frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwBusCommand {
    PowerHold(bool),
    MicPower(bool),
    CameraPower(bool),
    NormalMode,
    PowerdownReady,
    TauMute { muted: bool, mute_type: u8 },
    TauVolume(u8),
    TauSourceSelect { new_src: u8, old_src: u8 },
    TauNaviInterrupt(bool),
    TauSetLastMode { active: u8, prev: u8, broadcast: u8 },
    TauEq { param: AudioEqParam, value: i8 },
    RadioDirectTune { band: RadioBand, freq_khz: u32 },
    RadioSeek { up: bool },
}
