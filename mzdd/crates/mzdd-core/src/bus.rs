// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-neutral hardware bus event & command contracts between [`crate::engine::MzdCoreEngine`]
//! and board-specific HAL adapters (such as `mzd-hal-mazda-gen1`).

use mzd_protocol::{
    AudioEqParam, CarKey, IgnitionState, MzdInputEvent, PowertrainTelemetry, RadioBand,
    TimeObservation, VehicleGear,
};

/// Decoded external-amp status frame (`0x019b` `AMP_Status_2` on Mazda Gen-1 Bose).
///
/// Verified against 411/411 real-car Bose frames across Drives 7/8/9a & Wave 18A:
/// bits 5/6/7 (`bthf_vol_active`, `ringtone_vol_active`, `navi_vol_active`) are 1-byte
/// boolean active-group flags (`0 = inactive`, `1 = active`), while bit 11 (`volume`)
/// carries the single shared `0..=63` volume of whichever group is active
/// (`Nav > Call > Voice > Media`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus2Snapshot {
    pub event_mute: Option<bool>,
    pub sw_mute: Option<bool>,
    pub system_mute: Option<bool>,
    pub bthf_vol_active: Option<bool>,
    pub ringtone_vol_active: Option<bool>,
    pub navi_vol_active: Option<bool>,
    pub volume: Option<u8>,
    /// Raw wire payload byte length (`0..=16`) captured for flight-recorder observability.
    pub raw_len: u8,
    /// Raw wire payload bytes (`raw_payload[..raw_len]`) from the board HAL frame.
    pub raw_payload: [u8; 16],
}

impl AmpStatus2Snapshot {
    /// Attach up to 16 bytes of raw wire payload for flight-recorder hex telemetry.
    pub fn with_raw(mut self, raw: &[u8]) -> Self {
        let n = raw.len().min(self.raw_payload.len());
        self.raw_len = n as u8;
        self.raw_payload[..n].copy_from_slice(&raw[..n]);
        self
    }

    /// Borrow the valid raw wire payload slice (empty when constructed synthetically).
    pub fn raw_slice(&self) -> &[u8] {
        let n = usize::from(self.raw_len).min(self.raw_payload.len());
        &self.raw_payload[..n]
    }

    /// Returns `true` if at least one recognized non-SNA field was decoded.
    pub const fn has_any_field(&self) -> bool {
        self.event_mute.is_some()
            || self.sw_mute.is_some()
            || self.system_mute.is_some()
            || self.bthf_vol_active.is_some()
            || self.ringtone_vol_active.is_some()
            || self.navi_vol_active.is_some()
            || self.volume.is_some()
    }

    /// Returns `true` if any volume, `sw_mute`, or active-group flag is present.
    pub const fn has_audio_state(&self) -> bool {
        self.sw_mute.is_some()
            || self.bthf_vol_active.is_some()
            || self.ringtone_vol_active.is_some()
            || self.navi_vol_active.is_some()
            || self.volume.is_some()
    }
}

/// Decoded external-amp status frame #1 (`0x019c` `AMP_Status_1` on Mazda Gen-1 TAU/Bose).
///
/// Verified against Stock `74.00.324A` (`libjcimod_can @ 0x1646c`, `libjcimod_am @ 0x9960..0xaca4`)
/// and live Bose Mazda3 captures (`ff 01 01 01 01 00 ff 00 00 00`):
/// 2-byte continuation PID mask (`0..8`) carrying AudioPilot (`b0`), Centerpoint (`b1`),
/// Bose amp flag (`b2`), Bass (`b3`, signed `i8 -6..=+6`), Treble (`b4`, signed `i8 -6..=+6`),
/// Balance (`b5`, signed `i8 -8..=+8`), Fade (`b6`, signed `i8 -8..=+8`), and Non-Bose
/// SpeedVolume/ALC (`b7`, unsigned `0..=7`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AmpStatus1Snapshot {
    pub audiopilot: Option<bool>,
    pub centerpoint: Option<bool>,
    pub bose_amp: Option<bool>,
    pub bass: Option<i8>,
    pub treble: Option<i8>,
    pub balance: Option<i8>,
    pub fade: Option<i8>,
    pub speed_volume: Option<u8>,
}

impl AmpStatus1Snapshot {
    /// Returns `true` if at least one recognized valid field was decoded.
    pub const fn has_any_field(&self) -> bool {
        self.audiopilot.is_some()
            || self.centerpoint.is_some()
            || self.bose_amp.is_some()
            || self.bass.is_some()
            || self.treble.is_some()
            || self.balance.is_some()
            || self.fade.is_some()
            || self.speed_volume.is_some()
    }
}

/// Format raw wire bytes as compact lowercase hex (e.g. `a04d0201`) for flight-recorder logs.
pub fn format_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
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
}
