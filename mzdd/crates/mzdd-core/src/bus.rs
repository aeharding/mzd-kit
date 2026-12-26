// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-neutral hardware bus event & command contracts between [`crate::engine::MzdCoreEngine`]
//! and board-specific HAL adapters (such as `mzd-hal-mazda-gen1`).

use mzd_protocol::{
    AudioEqParam, BodyLightingWipersEvent, CarKey, IgnitionState, KeylessDriverEvent,
    MaintenanceAction, MzdInputEvent, ParkingSensorsEvent, PowertrainTelemetry, RadioBand,
    SafetyAdasEvent, TimeObservation, VehicleCapabilitiesEvent, VehicleClockEvent,
    VehicleDynamicsEvent, VehicleGear, VehicleWarningsEvent,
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

/// `0x0195` (`TAU_Status`, PID `0xA08A`) `CONNECT_STANDBY` state constants (`vip.bin @ 0x0efef8`).
pub const TAU_CONNECT_STANDBY: u8 = 0x00;
pub const TAU_CONNECT_CONNECTED: u8 = 0x01;
pub const TAU_CONNECT_DISCONNECTED: u8 = 0x02;

/// Decoded Mazda Gen-1 `0x0195` (`TAU_Status`, CAN0 `0x411[4..5]`, 1-byte mask `0x7f`).
///
/// Verified against Renesas `vip.bin @ 0x0efef8`, `libjcimod_can @ 0x147e0`, and 49/49 real-car
/// frames (`7f 00 01 01 01 00 00 00`):
/// - bit 0 (`0xA0BE`): `tau_type`
/// - bit 1 (`0xA088`): `dest_code`
/// - bit 2 (`0xA089`): `xm_config`
/// - bit 3 (`0xA08A`): `connect_standby` (`0 = Standby`, `1 = Connected`, `2 = Disconnected`)
/// - bit 4 (`0xA08B`): `rses_connect`
/// - bit 5 (`0xA08C`): `aux_connect`
/// - bit 6 (`0xA06B`): `dab_config`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TauStatusSnapshot {
    pub tau_type: Option<u8>,
    pub dest_code: Option<u8>,
    pub xm_config: Option<u8>,
    pub connect_standby: Option<u8>,
    pub rses_connect: Option<u8>,
    pub aux_connect: Option<u8>,
    pub dab_config: Option<u8>,
    pub raw_len: u8,
    pub raw_payload: [u8; 8],
}

impl TauStatusSnapshot {
    pub fn with_raw(mut self, raw: &[u8]) -> Self {
        let n = raw.len().min(self.raw_payload.len());
        self.raw_len = n as u8;
        self.raw_payload[..n].copy_from_slice(&raw[..n]);
        self
    }

    pub fn raw_slice(&self) -> &[u8] {
        let n = usize::from(self.raw_len).min(self.raw_payload.len());
        &self.raw_payload[..n]
    }

    pub const fn has_any_field(&self) -> bool {
        self.tau_type.is_some()
            || self.dest_code.is_some()
            || self.xm_config.is_some()
            || self.connect_standby.is_some()
            || self.rses_connect.is_some()
            || self.aux_connect.is_some()
            || self.dab_config.is_some()
    }

    pub const fn is_connected(&self) -> bool {
        matches!(self.connect_standby, Some(TAU_CONNECT_CONNECTED))
    }

    pub const fn is_not_ready(&self) -> bool {
        matches!(
            self.connect_standby,
            Some(TAU_CONNECT_STANDBY | TAU_CONNECT_DISCONNECTED)
        )
    }
}

/// Decoded Mazda Gen-1 `0x019D` (`SoundSelect_Status`, CAN0 `0x419`, 4 B `[0x01, active_src, interrupt_idx, ducking_state]`).
///
/// Verified against Renesas `vip.bin @ 0x0f27a4` & `0x0f6168`, `libjcimod_can @ 0x135ec`, and
/// 51/51 real-car frames (`01 10 00 00` = `CMUMEDIA`): VIP's volume/mute handlers (`0x0f5ef4` /
/// `0x0f5f60`) unlock only once `CAN0 0x419` confirms `active_src != 0x00` (`0x10 = CMUMEDIA`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SoundSelectStatusSnapshot {
    pub active_src: u8,
    pub interrupt_idx: u8,
    pub ducking_state: u8,
    pub raw_len: u8,
    pub raw_payload: [u8; 4],
}

impl SoundSelectStatusSnapshot {
    pub fn with_raw(mut self, raw: &[u8]) -> Self {
        let n = raw.len().min(self.raw_payload.len());
        self.raw_len = n as u8;
        self.raw_payload[..n].copy_from_slice(&raw[..n]);
        self
    }

    pub fn raw_slice(&self) -> &[u8] {
        let n = usize::from(self.raw_len).min(self.raw_payload.len());
        &self.raw_payload[..n]
    }
}

/// Normalized partial delta for Mazda i-ELOOP / Fuel Economy / i-stop / Cylinder Deactivation
/// telemetry (`EvtEnergyEconomy`, `0x001E`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EcoBusDelta {
    pub cluster_avg_fuel_raw: Option<u16>,
    pub avg_fuel_rst_hec: Option<bool>,
    pub dist_unit_cfg: Option<u8>,
    pub fuel_unit_cfg: Option<u8>,
    pub regen_bar_lvl: Option<u8>,
    pub cap_charge_bar_lvl: Option<u8>,
    pub cap_to_elec_active: Option<u8>,
    pub svd_fuel_rate_raw: Option<u16>,
    pub svd_fuel_ieloop_raw: Option<u16>,
    pub regen_power_iel_raw: Option<u16>,
    pub elec_load_iel_raw: Option<u16>,
    pub energy_flow_state: Option<u8>,
    pub cap_soc_level: Option<u8>,
    pub regen_ctl_stat: Option<u8>,
    pub cap_soc_pct_warn: Option<u8>,
    pub siss_status: Option<u8>,
    pub siss_engine_state: Option<u8>,
    pub istop_lamp_green: Option<bool>,
    pub istop_lamp_amber: Option<bool>,
    pub istop_deny_dpf: Option<bool>,
    pub istop_deny_nrange: Option<bool>,
    pub istop_ready: Option<bool>,
    pub istop_pt_ready: Option<bool>,
    pub istop_deny_batt: Option<bool>,
    pub istop_deny_ac: Option<bool>,
    pub istop_deny_key_cabin: Option<bool>,
    pub istop_deny_steer: Option<bool>,
    pub istop_deny_brake: Option<bool>,
    pub cyl_state: Option<u8>,
    pub regen_type: Option<u8>,
    pub bisg_type: Option<u8>,
    pub fuel_type_primary: Option<u8>,
    pub fuel_type_fallback: Option<u8>,
    pub oil_deteriorate_lvl: Option<u8>,
    pub trip_reset_sync_mode: Option<u8>,
    /// `0x0153` (`CAN 0x20A`) bit 0 `p[2]` `DcdcForcedTermination_B_Rq`.
    pub dcdc_forced_term: Option<bool>,
    /// `0x0153` (`CAN 0x20A`) bit 1 `p[3]` `DcdcCtlStrt_B_Rq`.
    pub dcdc_ctl_start: Option<bool>,
    /// `0x0153` (`CAN 0x20A`) bit 2 `p[4]` `DirCnnctRlyCtl_B_Rq`.
    pub dcdc_dir_cnnct_rly: Option<bool>,
    /// `0x0153` (`CAN 0x20A`) bit 3 `p[5]` `RstrtSwtchCtl_B_Rq`.
    pub dcdc_rstrt_swtch: Option<bool>,
    /// `0x0153` (`CAN 0x20A`) bit 4 `p[6]` `DcdcOut_U_Rq` (`100..=180` observed on live car).
    pub dcdc_out_u_rq: Option<u8>,
    /// `0x0153` (`CAN 0x20A`) bit 5 `p[7]` `CapaDchrg_B_RqSoc`.
    pub dcdc_capa_dchrg: Option<bool>,
    /// `0x0153` (`CAN 0x20A`) bit 10 `p[12]` `DcdcSocChrgOver_U_Rq` (`17` = 12 V cap, `31` = 25 V).
    pub dcdc_soc_chrg_over_u_rq: Option<u8>,
    /// `true` for high-rate continuous frames (`0x0149`, `0x0153`) that should be rate-limited (`<= 5 Hz`)
    /// unless a discrete state transition or new `valid_mask` bit occurs.
    pub is_continuous_tick: bool,
}

impl EcoBusDelta {
    pub const fn is_empty(&self) -> bool {
        self.cluster_avg_fuel_raw.is_none()
            && self.avg_fuel_rst_hec.is_none()
            && self.dist_unit_cfg.is_none()
            && self.fuel_unit_cfg.is_none()
            && self.regen_bar_lvl.is_none()
            && self.cap_charge_bar_lvl.is_none()
            && self.cap_to_elec_active.is_none()
            && self.svd_fuel_rate_raw.is_none()
            && self.svd_fuel_ieloop_raw.is_none()
            && self.regen_power_iel_raw.is_none()
            && self.elec_load_iel_raw.is_none()
            && self.energy_flow_state.is_none()
            && self.cap_soc_level.is_none()
            && self.regen_ctl_stat.is_none()
            && self.cap_soc_pct_warn.is_none()
            && self.siss_status.is_none()
            && self.siss_engine_state.is_none()
            && self.istop_lamp_green.is_none()
            && self.istop_lamp_amber.is_none()
            && self.istop_deny_dpf.is_none()
            && self.istop_deny_nrange.is_none()
            && self.istop_ready.is_none()
            && self.istop_pt_ready.is_none()
            && self.istop_deny_batt.is_none()
            && self.istop_deny_ac.is_none()
            && self.istop_deny_key_cabin.is_none()
            && self.istop_deny_steer.is_none()
            && self.istop_deny_brake.is_none()
            && self.cyl_state.is_none()
            && self.regen_type.is_none()
            && self.bisg_type.is_none()
            && self.fuel_type_primary.is_none()
            && self.fuel_type_fallback.is_none()
            && self.oil_deteriorate_lvl.is_none()
            && self.trip_reset_sync_mode.is_none()
            && self.dcdc_forced_term.is_none()
            && self.dcdc_ctl_start.is_none()
            && self.dcdc_dir_cnnct_rly.is_none()
            && self.dcdc_rstrt_swtch.is_none()
            && self.dcdc_out_u_rq.is_none()
            && self.dcdc_capa_dchrg.is_none()
            && self.dcdc_soc_chrg_over_u_rq.is_none()
    }
}

/// Normalized partial delta for Mazda Maintenance / Oil Life / Wrench telemetry
/// (`EvtMaintenance`, `0x0021`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintBusDelta {
    /// Raw `0x011E b1+5` `EEM_OIL_DETERIORATE_LEVEL` (`1..=11 -> 10*(raw-1)%`, else SNA `0xFF`).
    pub oil_deteriorate_raw: Option<u8>,
    pub oil_deterioration_warn: Option<u8>,
    pub oil_deterioration_active: Option<u8>,
    pub oil_deterioration_reset_echo: Option<u8>,
    pub oil_level_monitor: Option<u8>,
    pub oil_level_sens_warn: Option<u8>,
    pub maint_wrench_active: Option<u8>,
    pub fuel_type: Option<u8>,
    pub ols_variant: Option<u8>,
}

impl MaintBusDelta {
    pub fn is_empty(&self) -> bool {
        self.oil_deteriorate_raw.is_none()
            && self.oil_deterioration_warn.is_none()
            && self.oil_deterioration_active.is_none()
            && self.oil_deterioration_reset_echo.is_none()
            && self.oil_level_monitor.is_none()
            && self.oil_level_sens_warn.is_none()
            && self.maint_wrench_active.is_none()
            && self.fuel_type.is_none()
            && self.ols_variant.is_none()
    }
}

/// Raw/decoded vehicle customization & cluster/HUD setting fields observed from VIP SPI CAN frames
/// (`0x013A`, `0x013B`, `0x0139`, `0x016E`, `0x013F`, `0x0124`, `0x0134`, `0x0115`, `0x0161`,
/// `0x0177`, `0x0178`).
///
/// Customization status bytes (`rbcm_*`, `ssu_*`, `hec_*`, `fsc_*`) preserve the exact raw ECU
/// wire byte (`0x00`/`0xFF` = unsupported/SNA, `1..=254` = equipped per Stock VBS
/// `VBS_SETTINGS_GetVehicleSetting_svc @ 0x16a88`) so [`crate::settings::VehicleSettingsController`]
/// is the single source of truth for `1..=254` availability gating and non-monotonic LUT decoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleSettingsBusDelta {
    // 0x013A RBCM (`payload[1..=14]`)
    pub rbcm_at5_door_lock: Option<u8>,
    pub rbcm_int_light_timeout: Option<u8>,
    pub rbcm_int_light_door_open: Option<u8>,
    pub rbcm_headlight_off_timer: Option<u8>,
    pub rbcm_three_blink: Option<u8>,
    pub rbcm_rain_wipers: Option<u8>,
    pub rbcm_auto_headlight_sens: Option<u8>,
    pub rbcm_drl_enabled: Option<u8>,
    pub rbcm_mt_door_lock: Option<u8>,
    pub rbcm_coming_home_light: Option<u8>,
    pub rbcm_leaving_home_light: Option<u8>,
    pub rbcm_at6_door_lock: Option<u8>,
    // 0x013B SSU (`payload[1..=4]`)
    pub ssu_walk_away_lock: Option<u8>,
    pub ssu_auto_relock_time: Option<u8>,
    pub ssu_keyless_unlock_mode: Option<u8>,
    pub ssu_keyless_beep_vol: Option<u8>,
    // 0x0139 HEC1 (`payload[2..=15]`)
    pub hec_headlight_on_warn_vol: Option<u8>,
    pub hec_ldws_alert_sound: Option<u8>,
    pub hec_turn_signal_vol: Option<u8>,
    pub hec_ldws_vol: Option<u8>,
    pub hec_bsm_vol: Option<u8>,
    pub hec_fuel_trip_a_sync: Option<u8>,
    pub hec_afs_enabled: Option<u8>,
    // 0x016E HEC2 (`b1:0xD919` `p[6]`)
    pub hec_bsm_enabled: Option<u8>,
    // 0x013F FSC2 (`p[1]`)
    pub fsc_hbc_enabled: Option<u8>,
    // 0x0124 Cluster units & HUD height/rotation
    pub dist_unit_cfg: Option<u8>,
    pub dist_unit_actl: Option<u8>,
    pub temp_unit_cfg: Option<u8>,
    pub temp_unit_actl: Option<u8>,
    pub hud_height_raw: Option<u8>,
    pub hud_rotation_raw: Option<u8>,
    // 0x0134 HUD active/type & 1-byte raw HUD readbacks (`0x0115`/`0x0161`/`0x0177`/`0x0178`)
    pub hud_active: Option<bool>,
    pub hud_type: Option<u8>,
    pub hud_brightness_raw: Option<u8>,
    pub hud_calibration_raw: Option<u8>,
    pub hud_auto_brightness_raw: Option<u8>,
}

impl VehicleSettingsBusDelta {
    pub const fn is_empty(&self) -> bool {
        self.rbcm_at5_door_lock.is_none()
            && self.rbcm_int_light_timeout.is_none()
            && self.rbcm_int_light_door_open.is_none()
            && self.rbcm_headlight_off_timer.is_none()
            && self.rbcm_three_blink.is_none()
            && self.rbcm_rain_wipers.is_none()
            && self.rbcm_auto_headlight_sens.is_none()
            && self.rbcm_drl_enabled.is_none()
            && self.rbcm_mt_door_lock.is_none()
            && self.rbcm_coming_home_light.is_none()
            && self.rbcm_leaving_home_light.is_none()
            && self.rbcm_at6_door_lock.is_none()
            && self.ssu_walk_away_lock.is_none()
            && self.ssu_auto_relock_time.is_none()
            && self.ssu_keyless_unlock_mode.is_none()
            && self.ssu_keyless_beep_vol.is_none()
            && self.hec_headlight_on_warn_vol.is_none()
            && self.hec_ldws_alert_sound.is_none()
            && self.hec_turn_signal_vol.is_none()
            && self.hec_ldws_vol.is_none()
            && self.hec_bsm_vol.is_none()
            && self.hec_fuel_trip_a_sync.is_none()
            && self.hec_afs_enabled.is_none()
            && self.hec_bsm_enabled.is_none()
            && self.fsc_hbc_enabled.is_none()
            && self.dist_unit_cfg.is_none()
            && self.dist_unit_actl.is_none()
            && self.temp_unit_cfg.is_none()
            && self.temp_unit_actl.is_none()
            && self.hud_height_raw.is_none()
            && self.hud_rotation_raw.is_none()
            && self.hud_active.is_none()
            && self.hud_type.is_none()
            && self.hud_brightness_raw.is_none()
            && self.hud_calibration_raw.is_none()
            && self.hud_auto_brightness_raw.is_none()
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
    /// Decoded `0x0195` (`TAU_Status`, CAN0 `0x411`) readiness & configuration snapshot.
    TauStatus(TauStatusSnapshot),
    /// Decoded `0x019D` (`SoundSelect_Status`, CAN0 `0x419`) active source confirmation.
    SoundSelectStatus(SoundSelectStatusSnapshot),
    /// Active source only, on boards whose short report omits full interrupt/ducking data.
    SoundSource(u8),
    /// Stable FM tuner channel (one-based step, interpreted on the configured regional grid).
    FmChannel(u16),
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
    /// Verbatim VIP vehicle-customization / HUD / cluster-unit write command
    /// (`0x0129` RBCM, `0x0135` SSU, `0x012F` HEC, `0x0127` FSC2, `0x0133` HUD, `0x0131` Units).
    SetVehicleSetting {
        msg_id: u16,
        len: u8,
        payload: [u8; 8],
    },
}
