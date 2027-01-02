// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `EcoMaintenanceState`.

use super::*;
use mzd_protocol::{EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_WARN};

#[test]
fn mod255_pulse_unwrap_handles_wraparound_and_sna() {
    let mut last = None;
    // SNA before seed is ignored
    assert_eq!(unwrap_mod255_pulse(&mut last, 0xFF), None);
    assert_eq!(last, None);
    // Seed at 250 -> delta 0
    assert_eq!(unwrap_mod255_pulse(&mut last, 250), Some(0));
    assert_eq!(last, Some(250));
    // Advance 250 -> 254 (+4)
    assert_eq!(unwrap_mod255_pulse(&mut last, 254), Some(4));
    // SNA mid-stream does not clobber `last`
    assert_eq!(unwrap_mod255_pulse(&mut last, 0xFF), None);
    assert_eq!(last, Some(254));
    // Wraparound 254 -> 0 (+1, mod 255, NOT mod 256!)
    assert_eq!(unwrap_mod255_pulse(&mut last, 0), Some(1));
    // Advance 0 -> 5 (+5)
    assert_eq!(unwrap_mod255_pulse(&mut last, 5), Some(5));
    // Unchanged sample (+0)
    assert_eq!(unwrap_mod255_pulse(&mut last, 5), Some(0));
}

#[test]
fn oil_deterioration_pct_matches_factory_formula() {
    assert_eq!(decode_oil_deterioration_pct(0), None);
    assert_eq!(decode_oil_deterioration_pct(1), Some(0));
    assert_eq!(decode_oil_deterioration_pct(2), Some(10));
    assert_eq!(decode_oil_deterioration_pct(6), Some(50));
    assert_eq!(decode_oil_deterioration_pct(11), Some(100));
    assert_eq!(decode_oil_deterioration_pct(12), None);
    assert_eq!(decode_oil_deterioration_pct(0x0F), None);
    assert_eq!(decode_oil_deterioration_pct(0xFF), None);
}

#[test]
fn continuous_rate_limit_and_discrete_immediate_emit_plus_cap_soc_sentinel() {
    let mut st = EcoMaintenanceState::new();

    // First pulse seeds totals at 0 and emits immediately.
    let s0 = st.on_pulses(253, 10, 1_000);
    let e0 = s0.emit_eco.expect("first pulse must emit immediately");
    assert_eq!(e0.valid_mask, EEM_VALID_PULSES);
    assert_eq!(e0.odo_pulse_total, 0);
    assert_eq!(e0.fuel_pulse_total, 0);
    assert!(s0.eco_flight_log.is_some());

    // Continuous pulse 50 ms later is throttled (< 200 ms).
    let s1 = st.on_pulses(1, 15, 1_050);
    assert!(s1.emit_eco.is_none());
    assert_eq!(st.eco_snapshot().unwrap().odo_pulse_total, 3); // 253 -> 254 -> 0 -> 1 = +3 mod 255
    assert_eq!(st.eco_snapshot().unwrap().fuel_pulse_total, 5);

    // Tick at +150 ms still throttled; tick at +200 ms flushes!
    assert!(st.tick(1_150).emit_eco.is_none());
    let s2 = st.tick(1_200);
    let e2 = s2.emit_eco.expect("deferred pulse must flush at +200 ms");
    assert_eq!(e2.odo_pulse_total, 3);
    assert_eq!(e2.fuel_pulse_total, 5);

    // Discrete i-ELOOP flow change emits immediately even 20 ms after last emit!
    let s3 = st.on_eco_delta(
        &EcoBusDelta {
            energy_flow_state: Some(2),
            cap_soc_level: Some(4),
            ..EcoBusDelta::default()
        },
        1_220,
    );
    let e3 = s3.emit_eco.expect("discrete flow must emit immediately");
    assert_eq!(e3.energy_flow_state, 2);
    assert_eq!(e3.cap_soc_level, 4);
    assert!(s3.eco_flight_log.is_some(), "flow change logs immediately");

    // CAP_SocLevel == 8 (keep-prior sentinel) MUST preserve prior level 4!
    let s4 = st.on_eco_delta(
        &EcoBusDelta {
            energy_flow_state: Some(3),
            cap_soc_level: Some(8),
            ..EcoBusDelta::default()
        },
        1_240,
    );
    let e4 = s4.emit_eco.expect("flow change emits");
    assert_eq!(e4.energy_flow_state, 3);
    assert_eq!(e4.cap_soc_level, 4, "sentinel 8 must preserve prior level");
}

#[test]
fn dcdc_smart_throttle_and_discrete_edge_emit() {
    let mut st = EcoMaintenanceState::new();

    // 1. First 0x0153 sets EEM_VALID_DCDC -> emits immediately + logs + promotes i-ELOOP.
    let s0 = st.on_eco_delta(
        &EcoBusDelta {
            dcdc_forced_term: Some(false),
            dcdc_ctl_start: Some(false),
            dcdc_dir_cnnct_rly: Some(false),
            dcdc_rstrt_swtch: Some(false),
            dcdc_out_u_rq: Some(107),
            dcdc_capa_dchrg: Some(false),
            dcdc_soc_chrg_over_u_rq: Some(31),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_000,
    );
    let e0 = s0.emit_eco.expect("first 0x0153 must emit immediately");
    assert!(e0.dcdc_valid());
    assert_eq!(e0.dcdc_ctl_start(), Some(false));
    assert_eq!(e0.dcdc_direct_connect_relay(), Some(false));
    assert_eq!(e0.dcdc_out_u_rq, 107);
    assert_eq!(e0.dcdc_soc_chrg_over_u_rq, 31);
    assert!(!e0.dcdc_charging_12v_recovery());
    assert_eq!(e0.ieloop_equipped(), Some(true));
    assert_eq!(s0.persist_ieloop_equipped, Some(true));
    assert!(s0.eco_flight_log.is_some());

    // 2. dcdc_out_u_rq-only toggle 50 ms later MUST throttle (< 200 ms) with zero repeat persist.
    let s1 = st.on_eco_delta(
        &EcoBusDelta {
            dcdc_forced_term: Some(false),
            dcdc_ctl_start: Some(false),
            dcdc_dir_cnnct_rly: Some(false),
            dcdc_rstrt_swtch: Some(false),
            dcdc_out_u_rq: Some(108),
            dcdc_capa_dchrg: Some(false),
            dcdc_soc_chrg_over_u_rq: Some(31),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_050,
    );
    assert!(s1.emit_eco.is_none(), "dcdc_out_u_rq-only must throttle");
    assert!(s1.eco_flight_log.is_none());
    assert_eq!(s1.persist_ieloop_equipped, None);

    // Flushes at +200 ms.
    let s2 = st.tick(1_200);
    assert_eq!(s2.emit_eco.expect("flush at +200 ms").dcdc_out_u_rq, 108);

    // 3. Discrete dcdc_flags transition (CTL_START + DIR_CNNCT_RLY) 30 ms later emits & logs immediately!
    let s3 = st.on_eco_delta(
        &EcoBusDelta {
            dcdc_forced_term: Some(false),
            dcdc_ctl_start: Some(true),
            dcdc_dir_cnnct_rly: Some(true),
            dcdc_rstrt_swtch: Some(false),
            dcdc_out_u_rq: Some(170),
            dcdc_capa_dchrg: Some(false),
            dcdc_soc_chrg_over_u_rq: Some(31),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_230,
    );
    let e3 = s3.emit_eco.expect("dcdc_flags edge must emit immediately");
    assert_eq!(e3.dcdc_ctl_start(), Some(true));
    assert_eq!(e3.dcdc_direct_connect_relay(), Some(true));
    assert_eq!(e3.dcdc_out_u_rq, 170);
    assert!(
        s3.eco_flight_log
            .as_deref()
            .unwrap_or("")
            .contains("dcdc=0x06/u170/o31"),
        "flight log must summarize discrete DC-DC edge: {:?}",
        s3.eco_flight_log
    );

    // 4. Discrete dcdc_soc_chrg_over_u_rq transition (31 -> 17 12V recovery) 20 ms later emits immediately!
    let s4 = st.on_eco_delta(
        &EcoBusDelta {
            dcdc_soc_chrg_over_u_rq: Some(17),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_250,
    );
    let e4 = s4.emit_eco.expect("over_u edge must emit immediately");
    assert!(e4.dcdc_charging_12v_recovery());
    assert!(s4.eco_flight_log.is_some());

    // 5. 0x0112 regen_ctl_stat promoted onto wire under EEM_VALID_IELOOP_WARN.
    let s5 = st.on_eco_delta(
        &EcoBusDelta {
            regen_ctl_stat: Some(2),
            cap_soc_pct_warn: Some(74),
            ..EcoBusDelta::default()
        },
        1_260,
    );
    let e5 = s5.emit_eco.expect("0x0112 must emit immediately");
    assert_ne!(e5.valid_mask & EEM_VALID_IELOOP_WARN, 0);
    assert_eq!(e5.regen_ctl_stat, 2);
    assert_eq!(e5.cap_soc_pct_warn, 74);
}

#[test]
fn passive_ieloop_multi_evidence_promotion_and_zero_frame_gating() {
    // Each of the 6 live i-ELOOP proofs independently promotes regen_type=2 + persist Some(true) once.
    let proof_deltas = [
        EcoBusDelta {
            regen_type: Some(2),
            ..EcoBusDelta::default()
        },
        EcoBusDelta {
            dcdc_out_u_rq: Some(107),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        EcoBusDelta {
            cap_soc_pct_warn: Some(64),
            ..EcoBusDelta::default()
        },
        EcoBusDelta {
            cap_charge_bar_lvl: Some(3),
            ..EcoBusDelta::default()
        },
        EcoBusDelta {
            elec_load_iel_raw: Some(412),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        EcoBusDelta {
            regen_power_iel_raw: Some(850),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
    ];
    for (i, d) in proof_deltas.iter().enumerate() {
        let mut st = EcoMaintenanceState::new();
        let s = st.on_eco_delta(d, 1_000);
        let e = s.emit_eco.expect("proof delta must emit immediately");
        assert_eq!(
            e.ieloop_equipped(),
            Some(true),
            "proof #{i} must promote i-ELOOP"
        );
        assert_ne!(e.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
        assert_ne!(e.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
        assert_eq!(s.persist_ieloop_equipped, Some(true));
        // Second proof does NOT trigger a redundant persist.
        let s2 = st.on_eco_delta(d, 1_500);
        assert_eq!(s2.persist_ieloop_equipped, None);
    }

    // All-zero / SNA frames MUST NOT falsely trigger i-ELOOP or i-stop!
    let mut st = EcoMaintenanceState::new();
    let s_zero = st.on_eco_delta(
        &EcoBusDelta {
            dcdc_out_u_rq: Some(0),
            cap_soc_pct_warn: Some(0),
            cap_charge_bar_lvl: Some(0),
            elec_load_iel_raw: Some(0),
            regen_power_iel_raw: Some(0),
            siss_status: Some(0),
            siss_engine_state: Some(0),
            istop_ready: Some(false),
            istop_pt_ready: Some(false),
            istop_deny_batt: Some(false),
            istop_deny_ac: Some(false),
            ..EcoBusDelta::default()
        },
        1_000,
    );
    let ez = s_zero.emit_eco.expect("zero state emits");
    assert_eq!(ez.ieloop_equipped(), None);
    assert_eq!(ez.istop_equipped(), None);
    assert_eq!(ez.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
    assert_eq!(ez.valid_mask & EEM_VALID_FUEL_EQUIP, 0);
    assert_eq!(s_zero.persist_ieloop_equipped, None);
}

#[test]
fn ieloop_negative_proof_live_override_and_eu_jp_istop_gating() {
    let mut st = EcoMaintenanceState::new();

    // 0x0121 (fuel_type=1, US gasoline) sets FUEL_EQUIP without setting REGEN_EQUIP (no race!).
    let s_fuel = st.on_eco_delta(
        &EcoBusDelta {
            fuel_type_primary: Some(1),
            ..EcoBusDelta::default()
        },
        1_100,
    );
    let ef = s_fuel.emit_eco.expect("fuel_type emits");
    assert_eq!(ef.istop_equipped(), Some(false));
    assert_eq!(ef.ieloop_equipped(), None);
    assert_ne!(ef.valid_mask & EEM_VALID_FUEL_EQUIP, 0);
    assert_ne!(ef.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
    assert_eq!(ef.valid_mask & EEM_VALID_REGEN_EQUIP, 0);

    // Negative 0x0123 BF10 (regen_type=0) persists Some(false), but later live hardware proof wins!
    let s_neg = st.on_eco_delta(
        &EcoBusDelta {
            regen_type: Some(0),
            ..EcoBusDelta::default()
        },
        1_200,
    );
    let en = s_neg.emit_eco.expect("regen_type=0 emits");
    assert_eq!(en.ieloop_equipped(), Some(false));
    assert_eq!(s_neg.persist_ieloop_equipped, Some(false));

    // Live 0x0149 i-ELOOP telemetry overrides negative proof and promotes to true immediately!
    let s_win = st.on_eco_delta(
        &EcoBusDelta {
            elec_load_iel_raw: Some(500),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_220,
    );
    let ew = s_win
        .emit_eco
        .expect("live i-ELOOP override must emit immediately");
    assert_eq!(ew.ieloop_equipped(), Some(true));
    assert_eq!(s_win.persist_ieloop_equipped, Some(true));

    // Once live hardware proof occurred this boot, a later regen_type=0 cannot demote it!
    let s_late0 = st.on_eco_delta(
        &EcoBusDelta {
            regen_type: Some(0),
            ..EcoBusDelta::default()
        },
        1_300,
    );
    assert_eq!(s_late0.persist_ieloop_equipped, None);
    assert_eq!(st.eco_snapshot().unwrap().ieloop_equipped(), Some(true));

    // EU/JP i-stop fuel_type in {10, 11} -> istop_equipped() == Some(true).
    let mut st_eu = EcoMaintenanceState::new();
    let s_eu = st_eu.on_eco_delta(
        &EcoBusDelta {
            fuel_type_primary: Some(10),
            ..EcoBusDelta::default()
        },
        1_000,
    );
    assert_eq!(s_eu.emit_eco.unwrap().istop_equipped(), Some(true));
}

#[test]
fn regen_ctl_only_uses_sna_soc_and_bisg_only_does_not_assert_regen_equip() {
    // `0x0112` with `regen_ctl_stat=Some(1)` and `cap_soc_pct_warn=None` (SNA 0xFF)
    // before any valid SOC MUST emit `cap_soc_pct_warn == 0xFF` (never fabricate `0%`),
    // then accept valid `Some(68)` and preserve `68` across a later `cap_soc_pct_warn=None`.
    let mut st = EcoMaintenanceState::new();
    let s1 = st.on_eco_delta(
        &EcoBusDelta {
            regen_ctl_stat: Some(1),
            cap_soc_pct_warn: None,
            ..EcoBusDelta::default()
        },
        1_000,
    );
    let e1 = s1.emit_eco.expect("regen_ctl_stat-only frame emits");
    assert_ne!(e1.valid_mask & EEM_VALID_IELOOP_WARN, 0);
    assert_eq!(e1.regen_ctl_stat, 1);
    assert_eq!(e1.cap_soc_pct_warn, 0xFF);
    assert!(
        s1.eco_flight_log
            .as_deref()
            .unwrap_or("")
            .contains("soc=SNA ctl=1"),
        "flight log should show soc=SNA when cap_soc_pct_warn is 0xFF: {:?}",
        s1.eco_flight_log
    );

    // Second ctl-only update before SOC arrives keeps 0xFF SNA.
    let s2 = st.on_eco_delta(
        &EcoBusDelta {
            regen_ctl_stat: Some(2),
            cap_soc_pct_warn: None,
            ..EcoBusDelta::default()
        },
        1_100,
    );
    let e2 = s2.emit_eco.expect("second ctl-only update emits");
    assert_eq!(e2.regen_ctl_stat, 2);
    assert_eq!(e2.cap_soc_pct_warn, 0xFF);

    // Valid SOC arrives -> updates to 68%.
    let s3 = st.on_eco_delta(
        &EcoBusDelta {
            regen_ctl_stat: Some(1),
            cap_soc_pct_warn: Some(68),
            ..EcoBusDelta::default()
        },
        1_200,
    );
    let e3 = s3.emit_eco.expect("valid SOC emits");
    assert_eq!(e3.regen_ctl_stat, 1);
    assert_eq!(e3.cap_soc_pct_warn, 68);

    // Subsequent ctl-only update with SOC SNA preserves previously valid 68%!
    let s4 = st.on_eco_delta(
        &EcoBusDelta {
            regen_ctl_stat: Some(2),
            cap_soc_pct_warn: None,
            ..EcoBusDelta::default()
        },
        1_300,
    );
    let e4 = s4.emit_eco.expect("later ctl-only update emits");
    assert_eq!(e4.regen_ctl_stat, 2);
    assert_eq!(e4.cap_soc_pct_warn, 68);

    // `0x0123 BF10` with `bisg_type=Some(0)` and `regen_type=None` (0xFF SNA) sets
    // legacy `EEM_VALID_EQUIP_FLAGS` without setting `EEM_VALID_REGEN_EQUIP`, keeping
    // `ieloop_equipped() == None` (never falsely reporting `Some(false)`).
    let mut st_bisg = EcoMaintenanceState::new();
    let sb = st_bisg.on_eco_delta(
        &EcoBusDelta {
            regen_type: None,
            bisg_type: Some(0),
            ..EcoBusDelta::default()
        },
        2_000,
    );
    let eb = sb.emit_eco.expect("bisg_type-only delta emits");
    assert_ne!(eb.valid_mask & EEM_VALID_EQUIP_FLAGS, 0);
    assert_eq!(eb.valid_mask & EEM_VALID_REGEN_EQUIP, 0);
    assert_eq!(eb.ieloop_equipped(), None);
    assert_eq!(sb.persist_ieloop_equipped, None);
}

#[test]
fn battery_soc_hires_015e_precedence_and_bf00_fallback() {
    use mzd_protocol::EEM_VALID_BATT_SOC;

    let mut st = EcoMaintenanceState::new();

    // 1. Out-of-range (>1000) is ignored fail-closed.
    let bad = st.on_eco_delta(
        &EcoBusDelta {
            batt_soc_hires_pct_x10: Some(1_001),
            ..EcoBusDelta::default()
        },
        100,
    );
    assert!(bad.emit_eco.is_none());

    // 2. Coarse 0x0123 BF00 (0.5% * 5 -> 65.5%) seeds EEM_VALID_BATT_SOC when 0x015E absent.
    let s1 = st.on_eco_delta(
        &EcoBusDelta {
            batt_soc_coarse_pct_x10: Some(655),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_000,
    );
    let e1 = s1.emit_eco.expect("first batt_soc emits immediately");
    assert_ne!(e1.valid_mask & EEM_VALID_BATT_SOC, 0);
    assert_eq!(e1.battery_soc_pct_x10(), Some(655));

    // 3. High-res 0x015E (65.3%) overrides coarse immediately after continuous throttle window.
    let s2 = st.on_eco_delta(
        &EcoBusDelta {
            batt_soc_hires_pct_x10: Some(653),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_500,
    );
    assert_eq!(s2.emit_eco.unwrap().battery_soc_pct_x10(), Some(653));

    // 4. Subsequent quantized 0xBF00 (65.5%) within 15 s hold window MUST NOT jitter 65.3% -> 65.5%!
    let s3 = st.on_eco_delta(
        &EcoBusDelta {
            batt_soc_coarse_pct_x10: Some(655),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        16_000,
    );
    assert!(s3.emit_eco.is_none());
    assert_eq!(st.eco_snapshot().unwrap().battery_soc_pct_x10(), Some(653));

    // 5. After 15 s without 0x015E, coarse 0xBF00 seamlessly resumes fallback updates!
    let s4 = st.on_eco_delta(
        &EcoBusDelta {
            batt_soc_coarse_pct_x10: Some(660),
            is_continuous_tick: true,
            ..EcoBusDelta::default()
        },
        1_500 + BATT_SOC_HIRES_HOLD_MS,
    );
    let e4 = s4.emit_eco.expect("coarse fallback resumes after hold");
    assert_eq!(e4.battery_soc_pct_x10(), Some(660));
    assert!(
        s4.eco_flight_log
            .as_deref()
            .unwrap_or("")
            .contains("batt_soc=66.0%"),
        "flight log should report batt_soc: {:?}",
        s4.eco_flight_log
    );
}

#[test]
fn maintenance_release_pulses_fire_at_exact_monotonic_deadlines_and_flush_on_shutdown() {
    use crate::bus::MaintenanceReleaseKind;
    use mzd_protocol::{MaintenanceActionKind, MAINT_VALID_FIXED_SCHED_INHIBIT};

    let mut st = EcoMaintenanceState::new();
    assert_eq!(st.next_release_deadline_ms(), None);

    // 1. Oil reset (`0x0131 [DD 4A 03]`) schedules exact +2,000 ms release pulse (`0x00`),
    //    even while `self.eco` is completely empty!
    st.arm_maint_release(MaintenanceActionKind::ResetOilDeterioration, 0, 10_000);
    assert_eq!(
        st.next_release_deadline_ms(),
        Some(10_000 + MAINT_OIL_RELEASE_PULSE_MS)
    );
    assert!(st
        .tick(10_000 + MAINT_OIL_RELEASE_PULSE_MS - 1)
        .maint_releases
        .is_empty());
    let oil_rel = st.tick(10_000 + MAINT_OIL_RELEASE_PULSE_MS);
    assert_eq!(
        oil_rel.maint_releases,
        vec![MaintenanceReleaseKind::OilMonitor]
    );
    assert_eq!(st.next_release_deadline_ms(), None);

    // 2. Oil monitor mode (`0x0131 [DD 4A 01|02]`) also schedules +2,000 ms release, while
    //    AvgFuel (`0x0131 [DD 4F 01]`) schedules +1,000 ms release (earliest deadline wins).
    st.arm_maint_release(MaintenanceActionKind::SetOilMonitorMode, 2, 20_000);
    st.arm_maint_release(MaintenanceActionKind::ResetAvgFuel, 1, 20_200);
    assert_eq!(
        st.next_release_deadline_ms(),
        Some(20_200 + MAINT_FUEL_RELEASE_PULSE_MS)
    );
    assert!(st
        .tick(20_200 + MAINT_FUEL_RELEASE_PULSE_MS - 1)
        .maint_releases
        .is_empty());
    assert_eq!(
        st.tick(20_200 + MAINT_FUEL_RELEASE_PULSE_MS).maint_releases,
        vec![MaintenanceReleaseKind::AvgFuel]
    );
    assert_eq!(
        st.next_release_deadline_ms(),
        Some(20_000 + MAINT_OIL_RELEASE_PULSE_MS)
    );
    assert_eq!(
        st.tick(20_000 + MAINT_OIL_RELEASE_PULSE_MS).maint_releases,
        vec![MaintenanceReleaseKind::OilMonitor]
    );

    // 3. Explicit `ResetAvgFuel(0)` cancels a pending AvgFuel release; shutdown flushes both.
    st.arm_maint_release(MaintenanceActionKind::ResetAvgFuel, 1, 30_000);
    st.arm_maint_release(MaintenanceActionKind::ResetAvgFuel, 0, 30_100);
    assert_eq!(st.next_release_deadline_ms(), None);

    st.arm_maint_release(MaintenanceActionKind::ResetOilDeterioration, 0, 40_000);
    st.arm_maint_release(MaintenanceActionKind::ResetAvgFuel, 1, 40_000);
    assert_eq!(
        st.flush_pending_releases(),
        vec![
            MaintenanceReleaseKind::OilMonitor,
            MaintenanceReleaseKind::AvgFuel
        ]
    );
    assert_eq!(st.next_release_deadline_ms(), None);

    // 4. `0x0143` slot 1 (`MntSwtch_B_Actl`) populates `MAINT_VALID_FIXED_SCHED_INHIBIT` /
    //    `is_fixed_schedule_inhibit()` accurately while preserving wire-compatible `is_wrench_active()`.
    let m = st
        .on_maint_delta(&MaintBusDelta {
            maint_wrench_active: Some(1),
            ..MaintBusDelta::default()
        })
        .emit_maint
        .expect("0x0143 slot 1 emits EvtMaintenance");
    assert_ne!(m.valid_mask & MAINT_VALID_FIXED_SCHED_INHIBIT, 0);
    assert!(m.is_fixed_schedule_inhibit());
    assert!(m.is_wrench_active());
}
