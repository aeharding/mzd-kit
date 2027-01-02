// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-neutral hardware bus snapshot and partial-delta types for [`crate::bus`].

/// Decoded external-amp status frame (`0x019b` `AMP_Status_2` on Mazda Gen-1 TAU/Bose).
///
/// Bits 5/6/7 (`bthf_vol_active`, `ringtone_vol_active`, `navi_vol_active`) are 1-byte
/// boolean active-group flags (`0 = inactive`, `1 = active`), while `volume` carries the
/// single shared `0..=63` level of whichever group is active (`Nav > Call > Voice > Media`)
/// — decoded from bit 11 on standard 12-PID (`FF 1F`) firmware or auto-detected from bit 10
/// on pre-v70 11-PID (`13 B`, `FF 0F`) firmware until bit 11 is observed.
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

    /// Returns `true` if any volume or active-group flag is present (`0x019b` `sw_mute` /
    /// `system_mute` / `event_mute` never drive UI entertainment mute, which comes strictly
    /// from `0x01aa` / `0x0242`).
    pub const fn has_audio_state(&self) -> bool {
        self.bthf_vol_active.is_some()
            || self.ringtone_vol_active.is_some()
            || self.navi_vol_active.is_some()
            || self.volume.is_some()
    }
}

/// Decoded external-amp status frame #1 (`0x019c` `AMP_Status_1` on Mazda Gen-1 TAU/Bose).
///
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

/// `0x0195` (`TAU_Status`, PID `0xA08A`) `CONNECT_STANDBY` state constants.
pub const TAU_CONNECT_STANDBY: u8 = 0x00;
pub const TAU_CONNECT_CONNECTED: u8 = 0x01;
pub const TAU_CONNECT_DISCONNECTED: u8 = 0x02;

/// Decoded Mazda Gen-1 `0x0195` (`TAU_Status`, CAN0 `0x411[4..5]`, 1-byte mask `0x7f`).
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

/// Decoded Mazda Gen-1 `0x019D` (`SoundSelect_Status`, CAN0 `0x419`, 3 B
/// `[0x01, active_src, interrupt_idx]` on pre-v70 VIP firmware or 4 B
/// `[0x01, active_src, interrupt_idx, ducking_state]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SoundSelectStatusSnapshot {
    pub active_src: u8,
    pub interrupt_idx: u8,
    pub ducking_state: Option<u8>,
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
    /// High-res `0x015E` (`mask=0x01`, `CAN 0x4D5`, `p[5..=6]` `u16 LE`) 12 V battery SOC (`0..=1000`, `0.1%/LSB`).
    pub batt_soc_hires_pct_x10: Option<u16>,
    /// Coarse `0x0123 0xBF00` (`CAN 0x40A`, `p[6]`, `0.5%/LSB * 5`) 12 V battery SOC (`0..=1000`).
    pub batt_soc_coarse_pct_x10: Option<u16>,
    /// `true` for high-rate continuous frames (`0x0149`, `0x0153`, `0x015E`) that should be rate-limited (`<= 5 Hz`)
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
            && self.batt_soc_hires_pct_x10.is_none()
            && self.batt_soc_coarse_pct_x10.is_none()
    }
}

/// Normalized partial delta for Mazda Maintenance / Oil Life / HEC Fixed-Schedule Inhibit
/// telemetry (`EvtMaintenance`, `0x0021`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintBusDelta {
    /// Raw `0x011E b1+5` `EEM_OIL_DETERIORATE_LEVEL` (`1..=11 -> 10*(raw-1)%`, else SNA `0xFF`).
    pub oil_deteriorate_raw: Option<u8>,
    pub oil_deterioration_warn: Option<u8>,
    pub oil_deterioration_active: Option<u8>,
    pub oil_deterioration_reset_echo: Option<u8>,
    pub oil_level_monitor: Option<u8>,
    pub oil_level_sens_warn: Option<u8>,
    /// `0x0143` slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule / Canada flexible-oil inhibit flag
    /// (NOT a live dash wrench telltale; wire field name retained for `v0.6.0` ABI compatibility).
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

/// As-built `0x0123` GCC safety-trim configuration bytes governing multi-year, multi-trim, and
/// multi-region vehicle safety settings discovery and wire transport selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SafetyTrimBusDelta {
    /// `0x0123 BF01 p[2]` factory destination region (`2/10/12` = NA, `3` = EU, `1/8/9/...` = other).
    pub destination_region: Option<u8>,
    /// `0x0123 BF05 p[2]` `PCS_MRCC_Types` (`0..=12`: exact SBS / FOW / DRSS / MRCC configuration).
    pub pcs_mrcc_type: Option<u8>,
    /// `0x0123 BF06 p[2]` `FSC_Types` (`2|4|5|7|9|10` = LDW; `11..=13` = LAS).
    pub fsc_type: Option<u8>,
    /// `0x0123 BF09 p[7]` `ICA_Types` (`0|1` = none; `2|3` = legacy laser SCBS; `4|5` = camera SCBS).
    pub ica_type: Option<u8>,
}

impl SafetyTrimBusDelta {
    pub const fn is_empty(&self) -> bool {
        self.destination_region.is_none()
            && self.pcs_mrcc_type.is_none()
            && self.fsc_type.is_none()
            && self.ica_type.is_none()
    }
}

/// Raw/decoded vehicle customization & cluster/HUD setting fields observed from VIP SPI CAN frames
/// (`0x013A`, `0x013B`, `0x0139`, `0x016E`, `0x013E`, `0x013F`, `0x0142`, `0x0118`, `0x0124`,
/// `0x0134`, `0x0115`, `0x0161`, `0x0177`, `0x0178`, plus `0x0123` safety-trim blocks).
///
/// Customization status bytes (`rbcm_*`, `ssu_*`, `hec_*`, `fsc_*`, `ccm_*`) preserve the exact raw
/// ECU wire byte (`0x00`/`0xFF` = unsupported/SNA, `1..=254` = equipped; except 0-based `0x0118`
/// `hec_scbs_enabled_raw` which is strictly trim-gated) so [`crate::settings::VehicleSettingsController`]
/// is the single source of truth for availability gating and non-monotonic LUT decoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleSettingsBusDelta {
    // 0x0123 GCC safety-trim configuration (`BF01`, `BF05`, `BF06`, `BF09`)
    pub safety_trim: SafetyTrimBusDelta,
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
    pub hec_sbs_vol: Option<u8>,
    pub hec_ldws_vol: Option<u8>,
    pub hec_bsm_vol: Option<u8>,
    pub hec_fuel_trip_a_sync: Option<u8>,
    pub hec_afs_enabled: Option<u8>,
    // 0x016E HEC2 (`b1:0xD919` `p[6]`)
    pub hec_bsm_enabled: Option<u8>,
    // 0x0118 HEC Illumination (`p[6]` 0-based SCBS On/Off: `0=Off, 1=On`, trim-gated)
    pub hec_scbs_enabled_raw: Option<u8>,
    // 0x013E FSC1 (`p[1..=2]` LDWS, `p[7..=8]` camera SCBS) & 0x013F FSC2 (`p[1]`)
    pub fsc_ldws_timing: Option<u8>,
    pub fsc_ldws_warning_sensitivity: Option<u8>,
    pub fsc_scbs_camera_mode: Option<u8>,
    pub fsc_scbs_camera_distance: Option<u8>,
    pub fsc_hbc_enabled: Option<u8>,
    // 0x0142 CCM (`p[1..=4]`)
    pub ccm_sbs_enabled: Option<u8>,
    pub ccm_sbs_warning_distance: Option<u8>,
    pub ccm_drss_enabled: Option<u8>,
    pub ccm_drss_warning_distance: Option<u8>,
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
        self.safety_trim.is_empty()
            && self.rbcm_at5_door_lock.is_none()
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
            && self.hec_sbs_vol.is_none()
            && self.hec_ldws_vol.is_none()
            && self.hec_bsm_vol.is_none()
            && self.hec_fuel_trip_a_sync.is_none()
            && self.hec_afs_enabled.is_none()
            && self.hec_bsm_enabled.is_none()
            && self.hec_scbs_enabled_raw.is_none()
            && self.fsc_ldws_timing.is_none()
            && self.fsc_ldws_warning_sensitivity.is_none()
            && self.fsc_scbs_camera_mode.is_none()
            && self.fsc_scbs_camera_distance.is_none()
            && self.fsc_hbc_enabled.is_none()
            && self.ccm_sbs_enabled.is_none()
            && self.ccm_sbs_warning_distance.is_none()
            && self.ccm_drss_enabled.is_none()
            && self.ccm_drss_warning_distance.is_none()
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

/// Decoded Mazda Gen-1 `0x00C0` (`MSG_GPIO_STATUS`, `8 B`) discrete GPIO snapshot.
///
/// Byte map: `raw[0]` mic PG, `raw[1]` cam PG, `raw[2]` USB PG, `raw[3]` debounced Reverse,
/// `raw[6]` USB enable feedback, `raw[7]` CAN inhibit sense (`1` when Public CAN sleeps).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VipGpioStatusSnapshot {
    pub raw: [u8; 8],
}

impl VipGpioStatusSnapshot {
    #[inline]
    pub const fn mic_pg(&self) -> u8 {
        self.raw[0]
    }

    #[inline]
    pub const fn cam_pg(&self) -> u8 {
        self.raw[1]
    }

    #[inline]
    pub const fn usb_pg(&self) -> u8 {
        self.raw[2]
    }

    #[inline]
    pub const fn reverse(&self) -> u8 {
        self.raw[3]
    }

    #[inline]
    pub const fn usb_en(&self) -> u8 {
        self.raw[6]
    }

    #[inline]
    pub const fn can_inhibit(&self) -> u8 {
        self.raw[7]
    }
}

/// Strictly read-only VIP power, reset, CAN bus, and discrete GPIO telemetry events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipPowerDiagEvent {
    /// `0x0037` (`VipSelfResetReason`, `1-2 B` `u8`/`u16 LE`): VIP self-imposed reset / watchdog reason.
    SelfResetReason(u16),
    /// `0x0041` (`PublicCanStatus`, `[state, aux]`): Public HS-CAN bus state
    /// (`0=Idle, 1=Active, 2=Sleep, 3=Error`; NEVER drops `acc_on` or initiates shutdown;
    /// `2=Sleep` gates final `0x0051='1'` -> `0x0043='0'` powerdown release after ACC-OFF quiesce).
    PublicCanStatus { state: u8, aux: u8 },
    /// `0x0044` (`PrivateCanStatus`, `[state, aux]`): Private MS-CAN bus state
    /// (`0=Idle, 1=Active, 2=Sleep, 3=Error`; NEVER drives `acc_on` or shutdown).
    PrivateCanStatus { state: u8, aux: u8 },
    /// `0x0047` (`PowerHoldAck`, `1 B`): VIP power-manager state acknowledgement / wake notify.
    PowerHoldAck(u8),
    /// `0x00C0` (`MSG_GPIO_STATUS`, `8 B`): full discrete GPIO power/CAN snapshot.
    GpioStatus(VipGpioStatusSnapshot),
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
