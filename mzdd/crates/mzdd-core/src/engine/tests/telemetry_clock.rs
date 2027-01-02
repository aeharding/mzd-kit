// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::HwBusEvent;
use crate::power::ACC_OFF_DEBOUNCE_MS;
use crate::reverse::DualSourceReverse;
use mzd_protocol::*;
use std::sync::Arc;

#[test]
fn keyless_body_safety_change_only_dedup_rear_fog_coalescing_and_opt_in_replay() {
    use mzd_protocol::{
        BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD, DOOR_AJAR_PASSENGER,
        EXT_LAMP_HIGH_BEAM, EXT_LAMP_REAR_FOG, EXT_LAMP_STOP, KEYLESS_VALID_START_KEY,
        KEYLESS_VALID_STATUS, KEY_FLAG_GREEN,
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
    assert_keyless_body_safety_dedup_and_replay(&mut eng, k1);
    assert_rear_fog_coalescing_across_bus_and_sim();
}

fn assert_keyless_body_safety_dedup_and_replay(eng: &mut MzdCoreEngine, k1: KeylessDriverEvent) {
    use mzd_protocol::{
        ADAS_FAULT_CAM_OVERTEMP, OCCUPANT_BUCKLE_DRIVER, SAFETY_VALID_RCM, SAFETY_VALID_SCBS,
    };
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
    assert_keyless_sim_inject_lifecycle(eng, k1);
}

fn assert_keyless_sim_inject_lifecycle(eng: &mut MzdCoreEngine, k1: KeylessDriverEvent) {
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
}

fn assert_rear_fog_coalescing_across_bus_and_sim() {
    use mzd_protocol::{BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS, EXT_LAMP_REAR_FOG};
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

    assert_rear_fog_sim_inject_clear_no_resurrect(&mut eng2);
}

fn assert_rear_fog_sim_inject_clear_no_resurrect(eng2: &mut MzdCoreEngine) {
    use mzd_protocol::{BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS, EXT_LAMP_REAR_FOG};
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
        eng.safety_adas().adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP,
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
        eng.safety_adas().adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP,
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
        .expect(
            "clearing cam_overtemp_raw must clear ADAS_FAULT_CAM_OVERTEMP after 1 s Reset debounce",
        );
    assert_eq!(clr_ev.adas_fault_flags & ADAS_FAULT_CAM_OVERTEMP, 0);

    // 3. Corroboration Path B: 0x010E HBC_Status_Lamp == 3.
    assert_scbs_cam_overtemp_hbc_ica_and_sim(&mut eng);
}

fn assert_scbs_cam_overtemp_hbc_ica_and_sim(eng: &mut MzdCoreEngine) {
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
    assert_vehicle_clock_cadence_jumps_and_flush(&mut eng, base_grt);

    // 7. CmdGuestReady gating: legacy client gets 0; GUEST_CAP_EXTENDED_TELEMETRY gets latched snapshot!
    assert_vehicle_clock_replay_sna_and_reset(&mut eng, base_grt);
}

fn assert_vehicle_clock_cadence_jumps_and_flush(eng: &mut MzdCoreEngine, base_grt: u32) {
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
}

fn assert_vehicle_clock_replay_sna_and_reset(eng: &mut MzdCoreEngine, base_grt: u32) {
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
        PARKING_STATUS_ACTIVE, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, VEH_CAP_BLK_BF01,
        VEH_CAP_BLK_BF10, VEH_CAP_BLK_BF11_P1, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_CARPLAY_OEM,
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
    assert_tier2_vehicle_dynamics_cadence_and_sna(&mut eng);

    // 4. CmdGuestReady gating: legacy client gets 0; opt-in client gets all 3 snapshots.
    assert_tier2_replay_and_sim_inject(&mut eng);
}

fn assert_tier2_vehicle_dynamics_cadence_and_sna(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{
        DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL,
        DYNAMICS_VALID_YAW,
    };
    let src_0116 = DYNAMICS_VALID_YAW | DYNAMICS_VALID_LONG_ACCEL | DYNAMICS_VALID_BRAKE_PRESSURE;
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
    assert_tier2_dynamics_sna_flap_throttle(eng, d_0169_a);
}

fn assert_tier2_dynamics_sna_flap_throttle(
    eng: &mut MzdCoreEngine,
    d_0169_a: VehicleDynamicsEvent,
) {
    use mzd_protocol::{DYNAMICS_INVALID_I16, DYNAMICS_VALID_LAT_ACCEL};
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
}

fn assert_tier2_replay_and_sim_inject(eng: &mut MzdCoreEngine) {
    use mzd_protocol::{DYNAMICS_INVALID_I16, DYNAMICS_VALID_YAW, VEH_CAP_BLK_C104};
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
fn flight_recorder_captures_edge_only_power_warnings_caps_and_gnss_entries() {
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

    // 1. Power / crank ride-through + genuine park + powerdown logs (mirrored in power_logs & flight!)
    let _ = eng.on_bus_events(&[HwBusEvent::BatteryMv(11_463)], 500);
    let acc_off = eng.on_gpio106_acc(false, 1_000);
    assert!(acc_off
        .power_logs
        .iter()
        .any(|l| l.contains("acc_off_debounce_start")));
    let ss_arm = eng.on_bus_events(&[HwBusEvent::SafeShutdown], 1_100);
    assert!(ss_arm
        .power_logs
        .iter()
        .any(|l| l.contains("safe_shutdown_armed")));
    let acc_on = eng.on_gpio106_acc(true, 2_200);
    assert!(acc_on
        .power_logs
        .iter()
        .any(|l| l.contains("acc_off_debounce_cancel")));
    assert!(acc_on
        .power_logs
        .iter()
        .any(|l| l.contains("safe_shutdown_cancelled")));

    // 2. [caps] logged once on first decode / change, NOT on duplicate frames!
    let cap_delta = VehicleCapabilitiesEvent {
        observed_blocks_mask: VEH_CAP_BLK_BF01 | VEH_CAP_BLK_BF10 | mzd_protocol::VEH_CAP_BLK_C104,
        feature_flags: VEH_CAP_FEAT_BOSE,
        drive_type: 1,
        fuel_capability: 1,
        regen_type: 2,
        amp_type: 2,
        tire_circumference_mm: 1981,
        ..VehicleCapabilitiesEvent::default()
    };
    let _ = eng.on_bus_events(&[HwBusEvent::VehicleCapabilitiesUpdate(cap_delta)], 3_000);
    let _ = eng.on_bus_events(&[HwBusEvent::VehicleCapabilitiesUpdate(cap_delta)], 3_500);
    let dump_caps = eng.flight.dump_text();
    assert_eq!(
        dump_caps.matches(" [caps] ").count(),
        1,
        "duplicate caps frame must not spam FlightRecorder:\n{dump_caps}"
    );
    assert!(dump_caps.contains("blocks=0x") && dump_caps.contains("tire_mm=1981"));

    // 3. [warnings] logs allowable gate flips + emitted 0x0022 / 0x001B / 0x001A fault changes,
    //    and NEVER spams on non-fault door/turn toggles or steady ticks!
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
                tpms_display: 1,
                tpms_lamp: 1,
                tpms_buzzer: 1,
                ..SafetyAdasEvent::default()
            }),
            HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                valid_mask: BODY_VALID_FBCM,
                exterior_lamp_mask: EXT_LAMP_HEADLIGHT_FAULT,
                oil_pressure_warn: 1,
                ..BodyLightingWipersEvent::default()
            }),
        ],
        4_000,
    );
    let _ = eng.tick(5_000);
    // Repeat identical non-fault door toggle & steady ticks -> 0 extra warnings lines!
    let before_spam = eng.flight.dump_text().matches(" [warnings] ").count();
    for t in [5_100u64, 5_200, 5_300] {
        let _ = eng.on_bus_events(
            &[HwBusEvent::BodyLightingWipersUpdate(
                BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    doors_ajar_mask: u8::from(t % 200 == 0),
                    ..BodyLightingWipersEvent::default()
                },
            )],
            t,
        );
        let _ = eng.tick(t);
    }
    let after_spam = eng.flight.dump_text();
    assert_eq!(
        after_spam.matches(" [warnings] ").count(),
        before_spam,
        "non-fault door toggles / steady ticks must not spam [warnings]:\n{after_spam}"
    );
    assert!(after_spam.contains("[warnings] allow ig_raw=Some(5) ig_on_5s=true eng_run_5s=true"));
    assert!(after_spam.contains("[warnings] 0x0022 bits=0x00000001"));
    assert!(after_spam.contains("[warnings] 0x001b adas=0x00 tpms=1/1/1"));
    assert!(after_spam.contains("[warnings] 0x001a hl_fault=1 washer=0 brake_fluid=0 oil=1"));

    // 4. [gnss] logs strictly on first epoch & (locked, quality) transitions, NOT sats-only jitter!
    assert_flight_recorder_gnss_and_park_powerdown(&mut eng);
}

fn assert_flight_recorder_gnss_and_park_powerdown(eng: &mut MzdCoreEngine) {
    let fix_unlocked = GnssFixObservation {
        observed_mono_ms: 6_000,
        utc_ms: None,
        fix_quality: mzd_protocol::GnssFixQuality::Invalid,
        satellites: 0,
        lat_e7: None,
        lon_e7: None,
        alt_mm: None,
        geoid_sep_mm: None,
        speed_cm_s: None,
        heading_mdeg: None,
        hdop_e2: None,
        nmea_sentences: Vec::new(),
    };
    let _ = eng.on_gnss_epoch(fix_unlocked, None);
    let fix_lock_8 = GnssFixObservation {
        observed_mono_ms: 7_000,
        utc_ms: Some(1_766_880_000_000),
        fix_quality: mzd_protocol::GnssFixQuality::Gps,
        satellites: 8,
        lat_e7: Some(374_220_000),
        lon_e7: Some(-1_220_840_000),
        alt_mm: None,
        geoid_sep_mm: None,
        speed_cm_s: None,
        heading_mdeg: None,
        hdop_e2: None,
        nmea_sentences: Vec::new(),
    };
    let _ = eng.on_gnss_epoch(fix_lock_8.clone(), None);
    // Sats-only fluctuation (8 -> 10 -> 9) with steady locked=true, quality=Gps -> 0 new lines!
    for (ts, sats) in [(8_000u64, 10u8), (9_000, 9)] {
        let mut next_fix = fix_lock_8.clone();
        next_fix.observed_mono_ms = ts;
        next_fix.satellites = sats;
        let _ = eng.on_gnss_epoch(next_fix, None);
    }
    let dump_gnss = eng.flight.dump_text();
    assert_eq!(
        dump_gnss.matches(" [gnss] ").count(),
        2,
        "sats-only jitter must not spam [gnss]:\n{dump_gnss}"
    );
    assert!(dump_gnss.contains("[gnss] locked=false quality=Invalid sats=0"));
    assert!(dump_gnss.contains("[gnss] locked=true quality=Gps sats=8"));

    // 5. Genuine park -> ShutdownRequested, AwaitingCanSleep, PowerdownReady (0x0051='1'), and
    //    PowerHold release (0x0043='0', stop_hb=true) logged in BOTH power_logs & flight!
    let _ = eng.on_bus_events(&[HwBusEvent::BatteryMv(12_600)], 9_500);
    let _ = eng.on_gpio106_acc(false, 10_000);
    let shut = eng.tick(10_000 + ACC_OFF_DEBOUNCE_MS);
    assert!(shut
        .power_logs
        .iter()
        .any(|l| l.contains("acc_off_debounce_expire")));
    assert!(shut
        .power_logs
        .iter()
        .any(|l| l.contains("shutdown_requested")));
    let wait = eng.tick(10_000 + ACC_OFF_DEBOUNCE_MS + 300);
    assert!(wait
        .power_logs
        .iter()
        .any(|l| l.contains("awaiting_can_sleep")));
    let pd = eng.on_bus_events(
        &[HwBusEvent::VipPowerDiag(
            crate::bus::VipPowerDiagEvent::PublicCanStatus {
                state: crate::power::PUBLIC_CAN_STATE_SLEEP,
                aux: 0,
            },
        )],
        10_000 + ACC_OFF_DEBOUNCE_MS + 350,
    );
    assert!(pd
        .power_logs
        .iter()
        .any(|l| l.contains("powerdown_ready vip_tx=0x0051:1,0x0043:0 stop_hb=true")));
}
