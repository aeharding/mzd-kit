// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual CMU simulator profile (`mzd-vm`) seeded onto [`MzdCoreEngine`] with realistic parked
//! US Mazda3 Grand Touring baseline snapshots and simulator loopback helpers.

use super::state::MzdCoreEngine;
use super::types::{BootLifecycleConfig, EngineConfig, EngineHardwareCaps, EngineStepOutput};
use crate::power::{PowerConfig, PREWAKE_DEFAULT_HOLD_MS};
use crate::reverse::DualSourceReverse;
use crate::tuner::OemBusTxPolicy;
use mzd_protocol::{
    BodyLightingWipersEvent, CapabilitySupport, EnergyEconomyEvent, GuestStorageBacking, HalEvent,
    HudStatusEvent, IgnitionState, KeylessDriverEvent, MaintenanceActionKind, MaintenanceEvent,
    ParkingSensorsEvent, SafetyAdasEvent, VehicleCapabilitiesEvent, VehicleClockEvent,
    VehicleDynamicsEvent, VehicleRegion, VehicleWarningsEvent, BODY_VALID_DOORS, BODY_VALID_FBCM,
    BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD, DCDC_FLAG_CTL_START,
    DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL,
    DYNAMICS_VALID_YAW, EEM_VALID_BATT_SOC, EEM_VALID_CLUSTER_AVG, EEM_VALID_DCDC,
    EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_FLOW,
    EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN, EEM_VALID_REGEN_EQUIP, EEM_VALID_UNITS,
    HUD_OWNER_NONE, HUD_TYPE_MONO_COMBINER, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER,
    HUD_VALID_TYPE, ISTOP_FLAG_HEC_AVG_RESET, KEYLESS_START_KEY_UNSEEN, KEYLESS_VALID_STATUS,
    MAINT_VALID_FUEL_TYPE, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
    MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OLS_VARIANT,
    PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, SAFETY_VALID_BSM, SAFETY_VALID_CCM,
    SAFETY_VALID_DSC, SAFETY_VALID_RCM, SAFETY_VALID_SCBS, SAFETY_VALID_SMARTBRAKE,
    SAFETY_VALID_TPMS, VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
    VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF10,
    VEH_CAP_BLK_C103, VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101,
    VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_HUD_ACTIVE,
    VEH_CAP_FEAT_IELOOP, VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS, WARN_SRC_0102, WARN_SRC_0106,
    WARN_SRC_0143, WARN_SRC_0157, WARN_SRC_0158,
};
use std::path::Path;
use std::sync::Arc;

fn default_vm_vehicle_clock() -> VehicleClockEvent {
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

fn default_vm_vehicle_capabilities(bose_amp: bool) -> VehicleCapabilitiesEvent {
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

fn default_vm_parking_sensors() -> ParkingSensorsEvent {
    ParkingSensorsEvent {
        valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
        ..ParkingSensorsEvent::default()
    }
}

fn default_vm_vehicle_dynamics() -> VehicleDynamicsEvent {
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

fn default_vm_hud_status() -> HudStatusEvent {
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

fn default_vm_vehicle_warnings() -> VehicleWarningsEvent {
    VehicleWarningsEvent {
        valid_mask: WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158,
        ..VehicleWarningsEvent::default()
    }
}

fn default_vm_energy_economy() -> EnergyEconomyEvent {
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
            | EEM_VALID_FUEL_EQUIP
            | EEM_VALID_BATT_SOC,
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
        battery_soc_pct_x10: 785,
        ..EnergyEconomyEvent::default()
    }
}

fn default_vm_maintenance() -> MaintenanceEvent {
    MaintenanceEvent {
        valid_mask: MAINT_VALID_OIL_DTR_PCT | MAINT_VALID_FUEL_TYPE | MAINT_VALID_OLS_VARIANT,
        oil_deterioration_pct: 80,
        fuel_type: 1,
        ols_variant: 1,
        ..MaintenanceEvent::default()
    }
}

fn default_vm_keyless_driver() -> KeylessDriverEvent {
    KeylessDriverEvent {
        valid_mask: KEYLESS_VALID_STATUS,
        engine_start_key: KEYLESS_START_KEY_UNSEEN,
        ..KeylessDriverEvent::default()
    }
}

fn default_vm_body_lighting_wipers() -> BodyLightingWipersEvent {
    BodyLightingWipersEvent {
        valid_mask: BODY_VALID_DOORS
            | BODY_VALID_LIGHTS_WIPERS
            | BODY_VALID_STOP_HAZARD
            | BODY_VALID_FBCM,
        ..BodyLightingWipersEvent::default()
    }
}

fn default_vm_safety_adas() -> SafetyAdasEvent {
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

impl EngineConfig {
    /// Construct the normalized virtual CMU simulator configuration used by `mzd-vm`.
    pub fn virtual_cmu(guest_dir: &Path, bose_amp: bool) -> Self {
        Self {
            board_id: "mazda-gen1-vm".to_string(),
            bt_adapter_name: "Mazda mzd-vm".to_string(),
            bose_amp,
            hw: EngineHardwareCaps {
                has_backup_camera: true,
                has_hud: true,
                hud_live_tx_forced: false,
            },
            region: VehicleRegion::NorthAmerica,
            boot1_bytes: 16 * 1024 * 1024,
            allow_sim_inject: true,
            virtual_cmu_profile: true,
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            guest_storage_backing: GuestStorageBacking::Removable,
            guest_storage_quota_bytes: 256 * 1024 * 1024,
            hw_prefs_path: None,
            power: PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            oem_policy: OemBusTxPolicy {
                hud_support: CapabilitySupport::Verified,
                hud_live_tx: true,
                bcm_live_tx: true,
            },
            stock_backup_verified: true,
            boot: BootLifecycleConfig {
                can_reboot_stock: true,
                live_usb: false,
                two_stage_installed: Some(true),
                // `mzd-vm` does not host `/bin/mzd-boot menu`, so leave the 0..4 s early-boot
                // Back-hold boot-menu escape disarmed (otherwise holding Back early would evict
                // the Guest and latch permanent `DRM_FAILOVER = 1`).
                boot_menu_already_ran: true,
            },
            bus_tx_wire_fmt: None,
        }
    }
}

impl MzdCoreEngine {
    /// Construct a ready virtual CMU [`MzdCoreEngine`] for `mzd-vm`, seeded with realistic parked
    /// North America Mazda3 Grand Touring baseline telemetry and vehicle settings.
    pub fn new_virtual_cmu(guest_dir: &Path, bose_amp: bool) -> Self {
        let mut cfg = EngineConfig::virtual_cmu(guest_dir, bose_amp);
        cfg.hw_prefs_path = Some(guest_dir.join(".mzd-vm-hw-prefs.cfg"));
        let mut engine = Self::new(cfg, Arc::new(DualSourceReverse::new()));
        engine.set_hal_ready(true);
        engine.audio_sync.set_sim_tau_present(true);
        engine.audio.tau_gate.set_session_ready_for_sim(true);
        engine.audio_sync.set_last_emitted_output_ready(true);
        let _ = engine.power.on_battery_mv(12_600, 0);
        engine.power.ignition = IgnitionState::Run;
        engine.tuner.station = Some("MZD-FM".to_string());
        engine.tuner.signal = 85;
        engine.oem.settings.seed_virtual_cmu_defaults();
        let _ = engine.eco.set_sim_eco(default_vm_energy_economy());
        let _ = engine.eco.set_sim_maint(default_vm_maintenance());
        engine.telem.seed_virtual_cmu_baseline(
            default_vm_vehicle_capabilities(bose_amp),
            default_vm_keyless_driver(),
            default_vm_parking_sensors(),
            default_vm_vehicle_dynamics(),
            default_vm_vehicle_clock(),
        );
        engine.warnings.seed_virtual_cmu_baseline(
            default_vm_body_lighting_wipers(),
            default_vm_safety_adas(),
            default_vm_vehicle_warnings(),
        );
        engine
            .hud
            .seed_virtual_cmu_baseline(default_vm_hud_status());
        engine
            .flight
            .record(0, "boot", "mzd-vm virtual CMU ready (mzdd-core)");
        engine
    }

    pub(super) fn sim_sync_dist_unit_from_setting(
        &mut self,
        miles: bool,
        out: &mut EngineStepOutput,
    ) {
        let fuel_unit_cfg = self.eco.eco_snapshot().map_or(0, |e| e.fuel_unit_cfg);
        let merged = self.eco.set_sim_eco(EnergyEconomyEvent {
            valid_mask: EEM_VALID_UNITS,
            dist_unit_cfg: if miles { 2 } else { 1 },
            fuel_unit_cfg,
            ..EnergyEconomyEvent::default()
        });
        out.hal_events.push(HalEvent::EnergyEconomy(merged));
    }

    pub(super) fn apply_virtual_cmu_maintenance_action(
        &mut self,
        kind: MaintenanceActionKind,
        value_u8: u8,
        out: &mut EngineStepOutput,
    ) {
        match kind {
            MaintenanceActionKind::PollEngineConf => {
                if let Some(maint) = self.eco.maint_snapshot() {
                    out.hal_events.push(HalEvent::Maintenance(maint));
                }
            }
            MaintenanceActionKind::ResetOilDeterioration => {
                let merged = self.eco.set_sim_maint(MaintenanceEvent {
                    valid_mask: MAINT_VALID_OIL_DTR_PCT
                        | MAINT_VALID_OIL_DTR_WARN
                        | MAINT_VALID_OIL_DTR_RESET_ECHO,
                    oil_deterioration_pct: 100,
                    oil_deterioration_warn: 0,
                    oil_deterioration_reset_echo: 1,
                    ..MaintenanceEvent::default()
                });
                out.hal_events.push(HalEvent::Maintenance(merged));
            }
            MaintenanceActionKind::ResetScheduledMaint
            | MaintenanceActionKind::ResetTireRotation
            | MaintenanceActionKind::ResetOilChange
            | MaintenanceActionKind::SetScheduledDist
            | MaintenanceActionKind::SetScheduledPeriod => {
                // One-way cluster TX (`0x0131 [DD 52/53/54]` and `0x0145 [D9 30/31]`):
                // `0x0143` slot 1 (`MntSwtch_B_Actl`) is the HEC fixed-schedule / Canada
                // flexible-oil inhibit flag, NOT a live dash wrench readback.
            }
            MaintenanceActionKind::ResetAvgFuel => {
                if value_u8 == 1 {
                    let merged = self.eco.set_sim_eco(EnergyEconomyEvent {
                        valid_mask: EEM_VALID_CLUSTER_AVG,
                        cluster_avg_fuel_raw: 0xFFFF,
                        istop_flags: ISTOP_FLAG_HEC_AVG_RESET,
                        ..EnergyEconomyEvent::default()
                    });
                    out.hal_events.push(HalEvent::EnergyEconomy(merged));
                }
            }
            MaintenanceActionKind::SetOilMonitorMode => {
                let merged = self.eco.set_sim_maint(MaintenanceEvent {
                    valid_mask: MAINT_VALID_OIL_DTR_ACTIVE,
                    oil_deterioration_active: u8::from(value_u8 == 2),
                    ..MaintenanceEvent::default()
                });
                out.hal_events.push(HalEvent::Maintenance(merged));
            }
        }
    }
}
