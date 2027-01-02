// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests verifying unified `mzd-vm` (`MzdCoreEngine::new_virtual_cmu` + `SimServerHandle`)
//! behavior across `camera.shm` warm coast, ACC display wake, vehicle settings, HUD, eco/maint,
//! extended telemetry gating/merge/reset, and dynamic Bose profile switching.

use super::{CAM_SHM_POST_REVERSE_COAST_MS, CamShmDriverState, SimServerHandle, SimServerOptions};
use crate::cam_shm::CameraShmPublisher;
use crate::inject::{SimAction, parse_command};
use mzd_protocol::{
    AckStatus, AudioEqParam, BluetoothDevice, CAM_SHM_FILE, CAM_SHM_SIGNAL_LOCKED,
    CAM_SHM_SIGNAL_UNKNOWN, CAM_SHM_SIGNAL_WARMING, CameraSignalState, CapabilitySupport, CarKey,
    DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY, DYNAMICS_VALID_YAW, EEM_VALID_DCDC,
    EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_REGEN_EQUIP, EnergyEconomyEvent,
    GUEST_CAP_EXTENDED_TELEMETRY, HAL_SOCK_FILE, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER,
    HUD_TYPE_J78_WINDSHIELD, HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE, HUD_VALID_EQUIPPED,
    HUD_VALID_TYPE, HalAck, HalClient, HalCommand, HalEvent, HalFrame, HudGuidanceSource,
    HudStatusEvent, IgnitionState, MAINT_ACTION_POLL_ENGINE_CONF,
    MAINT_ACTION_RESET_OIL_DETERIORATION, MAINT_VALID_OIL_DTR_PCT, MaintenanceAction,
    MaintenanceEvent, MzdFlags, MzdInputEvent, ParkingSensorsEvent, ReverseSource, STATE_SHM_FILE,
    SimInject, StateShmReader, VEH_CAP_BLK_C104, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEHICLE_CLOCK_GRT_SNA,
    VEHICLE_CLOCK_IG_TIMER_SNA, VEHICLE_CLOCK_POWER_MODE_SNA, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleGear, VehicleSettingKey, VehicleSettingValue,
    VideoStandard, WARN_MIL, endpoint_path,
};
use mzdd_core::engine::MzdCoreEngine;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

const SIM_HUD_BASE_KEYS: [VehicleSettingKey; 5] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
];

const SIM_HUD_ALL_KEYS: [VehicleSettingKey; 6] = [
    VehicleSettingKey::HudHeight,
    VehicleSettingKey::HudBrightness,
    VehicleSettingKey::HudActive,
    VehicleSettingKey::HudAutoBrightness,
    VehicleSettingKey::HudCalibration,
    VehicleSettingKey::HudTilt,
];

fn new_vm_engine(tag: &str) -> MzdCoreEngine {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-sim-{tag}-{}-{seq}", std::process::id()));
    MzdCoreEngine::new_virtual_cmu(&dir.join("guest"), true)
}

fn parse_inject(argv: &[&str]) -> SimInject {
    match parse_command(argv).expect("parse inject command") {
        SimAction::Inject(inj) => inj,
        other => panic!("unexpected action: {other:?}"),
    }
}

fn test_cam_fixture(
    tag: &str,
) -> (
    PathBuf,
    MzdCoreEngine,
    CameraShmPublisher,
    CamShmDriverState,
) {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-sim-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir test dir");
    let eng = MzdCoreEngine::new_virtual_cmu(&dir.join("guest"), true);
    let cam_shm =
        CameraShmPublisher::create(&endpoint_path(&dir, CAM_SHM_FILE)).expect("create camera.shm");
    let driver = CamShmDriverState::new(&eng);
    (dir, eng, cam_shm, driver)
}

fn set_reverse(eng: &mut MzdCoreEngine, engaged: bool, now_ms: u64) {
    let (ack, _) = eng.handle_command_from_peer(
        HalCommand::SimInject(SimInject::Reverse {
            engaged,
            source: ReverseSource::Sim,
        }),
        None,
        1,
        now_ms,
    );
    assert_eq!(ack.status, AckStatus::Ok);
}

fn set_cam_signal(eng: &mut MzdCoreEngine, signal: CameraSignalState, now_ms: u64) {
    let (ack, _) = eng.handle_command_from_peer(
        HalCommand::SimInject(SimInject::CameraSignal {
            signal,
            standard: VideoStandard::Ntsc,
            power_good: signal != CameraSignalState::NoSignal,
        }),
        None,
        1,
        now_ms,
    );
    assert_eq!(ack.status, AckStatus::Ok);
}

fn set_nav_cmd(source: HudGuidanceSource) -> HalCommand {
    HalCommand::SetHudNav {
        source,
        maneuver: "Left".into(),
        distance_m: 100,
        road: None,
        speed_limit_kph: None,
    }
}

#[test]
fn acc_on_clears_screen_off_and_scrim_set_during_sleep_animation() {
    let mut eng = new_vm_engine("acc-wake");

    let (ack_off, _) =
        eng.handle_command_from_peer(HalCommand::SetScreenOff { off: true }, None, 1, 100);
    assert_eq!(ack_off.status, AckStatus::Ok);
    let _ = eng.tick(1_200);
    let _ = eng.handle_command_from_peer(
        HalCommand::SimInject(SimInject::Acc {
            on: false,
            ignition: IgnitionState::Off,
        }),
        None,
        2,
        1_220,
    );
    let snap_off = eng.snapshot(1_220);
    assert!(!snap_off.is_acc_on());
    assert!(snap_off.has_flag(MzdFlags::SCREEN_OFF));
    assert_eq!(snap_off.scrim_alpha, 255);

    let (_, step_on) = eng.handle_command_from_peer(
        HalCommand::SimInject(SimInject::Acc {
            on: true,
            ignition: IgnitionState::Run,
        }),
        None,
        2,
        1_300,
    );
    let snap_immediate = eng.snapshot(1_300);
    assert!(snap_immediate.is_acc_on());
    assert!(!snap_immediate.has_flag(MzdFlags::SCREEN_OFF));
    assert!(step_on.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::Display {
            screen_off: false,
            ..
        }
    )));

    // Real mzdd-core BacklightController runs the 300 ms smooth easeOutCubic wake ramp (`WAKE_RAMP_MS`)
    // from scrim_alpha=255 -> 0 so the LCD wakes smoothly without a sudden flash.
    let step_wake = eng.tick(1_300 + mzdd_core::backlight::WAKE_RAMP_MS);
    let snap_on = eng.snapshot(1_300 + mzdd_core::backlight::WAKE_RAMP_MS);
    assert!(snap_on.is_acc_on());
    assert!(!snap_on.has_flag(MzdFlags::SCREEN_OFF));
    assert_eq!(snap_on.scrim_alpha, 0);
    assert!(step_wake.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::Display {
            screen_off: false,
            scrim_alpha: 0,
            ..
        }
    )));
}

#[test]
fn cam_shm_post_reverse_coast_stays_warm_for_500ms_then_idles() {
    let (dir, mut eng, mut cam_shm, mut driver) = test_cam_fixture("coast-expire");

    driver.sync(&eng, &mut cam_shm, 0);
    let h0 = cam_shm.read_header();
    assert_eq!((h0.active, h0.demand, h0.frame_seq), (0, 0, 0));

    set_reverse(&mut eng, true, 100);
    driver.sync(&eng, &mut cam_shm, 100);
    let h_rev = cam_shm.read_header();
    assert_eq!(
        (
            h_rev.active,
            h_rev.demand,
            h_rev.camera_signal_state,
            h_rev.frame_seq
        ),
        (1, 1, CAM_SHM_SIGNAL_LOCKED, 1)
    );

    set_reverse(&mut eng, false, 200);
    driver.sync(&eng, &mut cam_shm, 200);
    let h_exit = cam_shm.read_header();
    assert_eq!(
        (h_exit.demand, h_exit.active, h_exit.camera_signal_state),
        (0, 1, CAM_SHM_SIGNAL_LOCKED)
    );

    driver.sync(&eng, &mut cam_shm, 450);
    let h_mid = cam_shm.read_header();
    assert_eq!((h_mid.active, h_mid.demand), (1, 0));
    assert!(h_mid.frame_seq > h_exit.frame_seq);

    driver.sync(&eng, &mut cam_shm, 200 + CAM_SHM_POST_REVERSE_COAST_MS - 1);
    let h_edge = cam_shm.read_header();
    assert_eq!(h_edge.active, 1);
    assert!(h_edge.frame_seq > h_mid.frame_seq);

    driver.sync(&eng, &mut cam_shm, 200 + CAM_SHM_POST_REVERSE_COAST_MS);
    let h_idle = cam_shm.read_header();
    assert_eq!(
        (
            h_idle.active,
            h_idle.demand,
            h_idle.camera_signal_state,
            h_idle.frame_seq
        ),
        (0, 0, CAM_SHM_SIGNAL_UNKNOWN, h_edge.frame_seq)
    );

    driver.sync(
        &eng,
        &mut cam_shm,
        200 + CAM_SHM_POST_REVERSE_COAST_MS + 100,
    );
    assert_eq!(cam_shm.read_header().active, 0);
    assert_eq!(cam_shm.read_header().frame_seq, h_edge.frame_seq);

    drop(cam_shm);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cam_shm_post_reverse_coast_aborts_immediately_on_no_signal() {
    let (dir, mut eng, mut cam_shm, mut driver) = test_cam_fixture("coast-nosig");

    set_reverse(&mut eng, true, 100);
    driver.sync(&eng, &mut cam_shm, 100);
    set_reverse(&mut eng, false, 200);
    driver.sync(&eng, &mut cam_shm, 200);
    assert_eq!(cam_shm.read_header().active, 1);

    set_cam_signal(&mut eng, CameraSignalState::NoSignal, 300);
    driver.sync(&eng, &mut cam_shm, 300);
    let h_ns = cam_shm.read_header();
    assert_eq!(
        (h_ns.active, h_ns.camera_signal_state),
        (0, CAM_SHM_SIGNAL_WARMING)
    );

    set_cam_signal(&mut eng, CameraSignalState::Locked, 400);
    driver.sync(&eng, &mut cam_shm, 400);
    let h_rec = cam_shm.read_header();
    assert_eq!(
        (h_rec.active, h_rec.camera_signal_state, h_rec.frame_seq),
        (0, CAM_SHM_SIGNAL_UNKNOWN, h_ns.frame_seq)
    );

    drop(cam_shm);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cam_shm_reverse_reentry_during_coast_cancels_coast_cleanly() {
    let (dir, mut eng, mut cam_shm, mut driver) = test_cam_fixture("coast-reenter");

    set_reverse(&mut eng, true, 100);
    driver.sync(&eng, &mut cam_shm, 100);
    set_reverse(&mut eng, false, 200);
    driver.sync(&eng, &mut cam_shm, 200);
    assert_eq!(
        (cam_shm.read_header().active, cam_shm.read_header().demand),
        (1, 0)
    );

    set_reverse(&mut eng, true, 400);
    driver.sync(&eng, &mut cam_shm, 400);
    let h_re = cam_shm.read_header();
    assert_eq!(
        (h_re.active, h_re.demand, h_re.camera_signal_state),
        (1, 1, CAM_SHM_SIGNAL_LOCKED)
    );

    driver.sync(&eng, &mut cam_shm, 750);
    let h_past = cam_shm.read_header();
    assert_eq!((h_past.active, h_past.demand), (1, 1));
    assert!(h_past.frame_seq > h_re.frame_seq);

    set_reverse(&mut eng, false, 1000);
    driver.sync(&eng, &mut cam_shm, 1000);
    driver.sync(&eng, &mut cam_shm, 1000 + CAM_SHM_POST_REVERSE_COAST_MS - 1);
    assert_eq!(cam_shm.read_header().active, 1);
    driver.sync(&eng, &mut cam_shm, 1000 + CAM_SHM_POST_REVERSE_COAST_MS);
    assert_eq!(
        (
            cam_shm.read_header().active,
            cam_shm.read_header().camera_signal_state
        ),
        (0, CAM_SHM_SIGNAL_UNKNOWN)
    );

    drop(cam_shm);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cam_shm_exiting_reverse_while_no_signal_does_not_start_coast() {
    let (dir, mut eng, mut cam_shm, mut driver) = test_cam_fixture("coast-rev-nosig");

    set_reverse(&mut eng, true, 100);
    driver.sync(&eng, &mut cam_shm, 100);
    set_cam_signal(&mut eng, CameraSignalState::NoSignal, 150);
    driver.sync(&eng, &mut cam_shm, 150);
    assert_eq!(cam_shm.read_header().active, 0);

    set_reverse(&mut eng, false, 200);
    driver.sync(&eng, &mut cam_shm, 200);
    assert_eq!(
        (cam_shm.read_header().active, cam_shm.read_header().demand),
        (0, 0)
    );

    set_cam_signal(&mut eng, CameraSignalState::Locked, 300);
    driver.sync(&eng, &mut cam_shm, 300);
    assert_eq!(
        (
            cam_shm.read_header().active,
            cam_shm.read_header().camera_signal_state
        ),
        (0, CAM_SHM_SIGNAL_UNKNOWN)
    );

    drop(cam_shm);
    let _ = fs::remove_dir_all(&dir);
}

fn write_setting(
    eng: &mut MzdCoreEngine,
    key_id: VehicleSettingKey,
    key: &str,
    value: VehicleSettingValue,
    t: u64,
) -> (HalAck, mzdd_core::engine::EngineStepOutput) {
    eng.handle_command_from_peer(
        HalCommand::SetVehicleSetting {
            key_id,
            key: key.to_string(),
            value,
        },
        None,
        1,
        t,
    )
}

#[test]
fn virtual_cmu_vehicle_settings_defaults_and_bounds() {
    let mut eng = new_vm_engine("veh-settings-bounds");
    let hello = eng.build_hello();
    assert!(hello.has_hud);
    assert_eq!(hello.hud_support, CapabilitySupport::Verified);
    assert_eq!(hello.vehicle_settings.len(), 33);
    assert!(hello.is_setting_live(VehicleSettingKey::SbsEnabled));
    assert!(hello.is_setting_live(VehicleSettingKey::ScbsEnabled));
    assert!(hello.is_setting_live(VehicleSettingKey::DrssWarningDistance));
    assert!(hello.is_setting_live(VehicleSettingKey::LdwsWarningSensitivity));
    assert_eq!(
        hello.setting_bounds(VehicleSettingKey::SbsWarningDistance),
        Some((0, 1))
    );
    assert_eq!(
        hello.setting_bounds(VehicleSettingKey::LdwsTiming),
        Some((1, 2))
    );
    assert_eq!(
        hello.setting_bounds(VehicleSettingKey::LdwsWarningSensitivity),
        Some((0, 2))
    );
    assert_ne!(
        hello.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
        0
    );
    assert_eq!(
        hello.verified_bcm_mask & VehicleSettingKey::HudTilt.mask_bit(),
        0
    );
    assert!(eng.initial_events(0).iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::InteriorLightTimeoutSec,
            value: VehicleSettingValue::Int(15),
            ..
        }
    )));

    let (ack_ok, step_ok) = write_setting(
        &mut eng,
        VehicleSettingKey::InteriorLightTimeoutSec,
        "",
        VehicleSettingValue::Int(7),
        100,
    );
    assert_eq!(ack_ok.status, AckStatus::Ok);
    assert!(step_ok.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::InteriorLightTimeoutSec,
            value: VehicleSettingValue::Int(7),
            ..
        }
    )));
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::InteriorLightTimeoutSec,
            "",
            VehicleSettingValue::Int(12),
            110
        )
        .0
        .status,
        AckStatus::InvalidValue
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::DoorLockMode,
            "",
            VehicleSettingValue::Int(5),
            118
        )
        .0
        .status,
        AckStatus::Ok
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::DoorLockMode,
            "",
            VehicleSettingValue::Int(6),
            120
        )
        .0
        .status,
        AckStatus::InvalidValue
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::HudTilt,
            "",
            VehicleSettingValue::Int(0),
            160
        )
        .0
        .status,
        AckStatus::Unsupported
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::HudHeight,
            "walk_away_lock",
            VehicleSettingValue::Int(0),
            170,
        )
        .0
        .status,
        AckStatus::BadRequest
    );
}

#[test]
fn virtual_cmu_vehicle_settings_speed_ignition_and_reverse_interlocks() {
    let mut eng = new_vm_engine("veh-settings-interlocks");
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 400,
            steering_deg_x10: 0,
            gear: VehicleGear::Drive,
            parking_brake: false,
        }),
        125,
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::WalkAwayLock,
            "",
            VehicleSettingValue::Bool(false),
            130
        )
        .0
        .status,
        AckStatus::BlockedByInterlock
    );
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::HudHeight,
            "",
            VehicleSettingValue::Int(4),
            140
        )
        .0
        .status,
        AckStatus::Ok
    );

    let (ack_hb, step_hb) = eng.handle_command(HalCommand::SetHudBrightness { percent: 100 }, 150);
    assert_eq!(ack_hb.status, AckStatus::Ok);
    assert!(step_hb.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::HudBrightness,
            value: VehicleSettingValue::Int(20),
            ..
        }
    )));

    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Vehicle {
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Park,
            parking_brake: true,
        }),
        171,
    );
    for blocked_ign in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start] {
        eng.power.ignition = blocked_ign;
        assert_eq!(
            write_setting(
                &mut eng,
                VehicleSettingKey::HudHeight,
                "",
                VehicleSettingValue::Int(0),
                172
            )
            .0
            .status,
            AckStatus::BlockedByInterlock
        );
        assert_eq!(
            eng.handle_command(HalCommand::SetHudBrightness { percent: 50 }, 174)
                .0
                .status,
            AckStatus::BlockedByInterlock
        );
    }
    eng.power.ignition = IgnitionState::Run;
    set_reverse(&mut eng, true, 180);
    assert_eq!(
        write_setting(
            &mut eng,
            VehicleSettingKey::HudHeight,
            "",
            VehicleSettingValue::Int(0),
            190
        )
        .0
        .status,
        AckStatus::InhibitedByReverse
    );
}

#[test]
fn virtual_cmu_energy_economy_gating_and_merge() {
    let mut eng = new_vm_engine("eco-gating");

    let (ack_legacy, step_legacy) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0x0003 }, None, 1, 100);
    assert_eq!(ack_legacy.status, AckStatus::Ok);
    assert!(
        !step_legacy
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_)))
    );

    let (ack_ext, step_ext) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        None,
        2,
        110,
    );
    assert_eq!(ack_ext.status, AckStatus::Ok);
    let eem = step_ext
        .unicast_events
        .iter()
        .find_map(|e| match e {
            HalEvent::EnergyEconomy(v) => Some(*v),
            _ => None,
        })
        .expect("opt-in guest receives default EvtEnergyEconomy");
    assert_eq!(eem.ieloop_equipped(), Some(true));
    assert_eq!(eem.istop_equipped(), Some(false));
    assert_eq!(eem.dcdc_ctl_start(), Some(true));
    assert_eq!(eem.dcdc_direct_connect_relay(), Some(false));
    assert!(
        step_ext
            .unicast_events
            .iter()
            .any(|e| matches!(e, HalEvent::Maintenance(_)))
    );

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
    let (_, step_inj) = eng.handle_command(
        HalCommand::SimInject(SimInject::EnergyEconomy(injected)),
        120,
    );
    let merged = step_inj
        .hal_events
        .iter()
        .find_map(|e| match e {
            HalEvent::EnergyEconomy(v) => Some(*v),
            _ => None,
        })
        .expect("merged EvtEnergyEconomy");
    assert_eq!(merged.cluster_avg_fuel_raw, 793);
    assert!(merged.dcdc_charging_12v_recovery());
}

#[test]
fn virtual_cmu_maintenance_amp_and_bt_loopback() {
    let mut eng = new_vm_engine("maint-loopback");

    for blocked_ign in [IgnitionState::Off, IgnitionState::Acc, IgnitionState::Start] {
        eng.power.ignition = blocked_ign;
        assert_eq!(
            eng.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_RESET_OIL_DETERIORATION,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                130,
            )
            .0
            .status,
            AckStatus::BlockedByInterlock
        );
        assert_eq!(
            eng.handle_command(
                HalCommand::MaintenanceAction(MaintenanceAction {
                    action: MAINT_ACTION_POLL_ENGINE_CONF,
                    value_u8: 0,
                    distance_u32: 0,
                }),
                135,
            )
            .0
            .status,
            AckStatus::Ok
        );
    }

    eng.power.ignition = IgnitionState::Run;
    let (_, step_reset) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }),
        140,
    );
    assert!(step_reset.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Maintenance(m)
            if m.oil_life_pct() == Some(100)
                && !m.is_oil_warning_active()
                && m.oil_deterioration_reset_echo == 1
    )));

    let (ack_due, step_due) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction::set_scheduled_maint_due()),
        145,
    );
    assert_eq!(ack_due.status, AckStatus::Ok);
    assert!(
        !step_due
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::Maintenance(m) if m.is_fixed_schedule_inhibit())),
        "0x0131 [DD 52] must not falsely mutate 0x0143 slot 1 MntSwtch_B_Actl (fixed-schedule inhibit)"
    );

    let (_, step_avg) = eng.handle_command(
        HalCommand::MaintenanceAction(MaintenanceAction::reset_avg_fuel()),
        150,
    );
    assert!(step_avg.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::EnergyEconomy(ev) if ev.cluster_avg_fuel_l_per_100km_x100().is_none()
    )));

    let (_, step_km) = write_setting(
        &mut eng,
        VehicleSettingKey::DistanceUnitMiles,
        "",
        VehicleSettingValue::Bool(false),
        155,
    );
    assert!(
        step_km
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::EnergyEconomy(ev) if ev.dist_unit_cfg == 1))
    );
}

#[test]
fn virtual_cmu_amp_maint_inject_and_bt_loopback() {
    let mut eng = new_vm_engine("amp-bt-loopback");

    let (_, step_bose) = eng.handle_command(
        HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
        160,
    );
    assert!(step_bose.broadcast_hello);
    let updated_hello = eng.build_hello();
    assert!(!updated_hello.bose_amp && updated_hello.is_eq_live(AudioEqParam::SpeedVolume));
    assert!(!updated_hello.is_eq_live(AudioEqParam::Centerpoint));

    let (_, step_m) = eng.handle_command(
        HalCommand::SimInject(SimInject::Maintenance(MaintenanceEvent {
            valid_mask: MAINT_VALID_OIL_DTR_PCT,
            oil_deterioration_pct: 50,
            ..MaintenanceEvent::default()
        })),
        165,
    );
    assert!(
        step_m
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::Maintenance(m) if m.oil_life_pct() == Some(50)))
    );

    let (_, step_ssp) = eng.handle_command(
        HalCommand::SimInject(SimInject::BtSsp {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Test Phone".to_string(),
            passkey: 123_456,
            clear: false,
        }),
        170,
    );
    assert!(step_ssp.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::BtSspRequest {
            passkey: 123_456,
            ..
        }
    )));

    let (_, step_dev) = eng.handle_command(
        HalCommand::SimInject(SimInject::BtDevices(vec![BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: "Test Phone".to_string(),
            connected: true,
            connecting: false,
        }])),
        175,
    );
    assert!(step_dev.hal_events.iter().any(|e| matches!(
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
        SimServerOptions {
            bose_amp: false,
            ..SimServerOptions::default()
        },
    )
    .expect("start standard-amp sim server");

    let mut cli = HalClient::connect(&endpoint_path(&dir, HAL_SOCK_FILE)).unwrap();
    match cli.recv().unwrap() {
        HalFrame::Hello(h) => {
            assert!(!h.bose_amp);
            assert!(h.is_eq_live(AudioEqParam::SpeedVolume));
            assert!(!h.is_eq_live(AudioEqParam::Centerpoint));
        }
        other => panic!("expected initial Hello, got {other:?}"),
    }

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
        "EvtAudio must follow HalFrame::Hello"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sparse_eco_and_dist_unit_sync_preserve_defaults() {
    let mut eng = new_vm_engine("eco-dcdc");
    let eem0 = eng.eco.eco_snapshot().expect("initial eco");
    assert_eq!(
        (
            eem0.dcdc_flags,
            eem0.dcdc_out_u_rq,
            eem0.dcdc_soc_chrg_over_u_rq
        ),
        (DCDC_FLAG_CTL_START, 160, 31)
    );

    let (ack1, _) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&["eco", "--over-u", "17"])),
        100,
    );
    assert_eq!(ack1.status, AckStatus::Ok);
    let eem1 = eng.eco.eco_snapshot().unwrap();
    assert_eq!(
        (
            eem1.dcdc_flags,
            eem1.dcdc_out_u_rq,
            eem1.dcdc_soc_chrg_over_u_rq
        ),
        (DCDC_FLAG_CTL_START, 160, 17)
    );

    let (ack2, _) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&["eco", "--ctl-start", "off"])),
        110,
    );
    assert_eq!(ack2.status, AckStatus::Ok);
    let eem2 = eng.eco.eco_snapshot().unwrap();
    assert_eq!(
        (
            eem2.dcdc_flags,
            eem2.dcdc_out_u_rq,
            eem2.dcdc_soc_chrg_over_u_rq
        ),
        (0, 160, 17)
    );

    let (_, step_km) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&["eco", "--dist-unit", "km"])),
        120,
    );
    assert_eq!(
        eng.oem
            .settings
            .cached_value(VehicleSettingKey::DistanceUnitMiles),
        Some(VehicleSettingValue::Bool(false))
    );
    assert!(step_km.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::DistanceUnitMiles,
            value: VehicleSettingValue::Bool(false),
            ..
        }
    )));

    let (_, step_kml) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&["eco", "--fuel-unit", "kml"])),
        130,
    );
    assert!(!step_kml.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::DistanceUnitMiles,
            ..
        }
    )));

    let (_, step_mi) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&["eco", "--dist-unit", "mi"])),
        140,
    );
    assert_eq!(
        eng.oem
            .settings
            .cached_value(VehicleSettingKey::DistanceUnitMiles),
        Some(VehicleSettingValue::Bool(true))
    );
    assert!(step_mi.hal_events.iter().any(|ev| matches!(
        ev,
        HalEvent::VehicleSetting {
            key_id: VehicleSettingKey::DistanceUnitMiles,
            value: VehicleSettingValue::Bool(true),
            ..
        }
    )));
}

fn has_any_extended_event(events: &[HalEvent]) -> bool {
    events.iter().any(|e| {
        matches!(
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
        )
    })
}

#[test]
fn extended_telemetry_defaults_merge_and_reset() {
    let mut eng = new_vm_engine("ext-telem");

    let (_, step_leg) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0x0003 }, None, 1, 10);
    assert!(!has_any_extended_event(&step_leg.unicast_events));

    let (_, step_opt) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        None,
        2,
        20,
    );
    assert!(step_opt.unicast_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleCapabilities(c)
            if c.has_bose_amp() == Some(true) && c.tire_circumference_mm() == Some(1981)
    )));
    assert!(step_opt.unicast_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.is_equipped() == Some(true)
                && h.hud_type() == Some(HUD_TYPE_MONO_COMBINER)
                && h.owner == HUD_OWNER_NONE
    )));
    assert!(step_opt.unicast_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleClock(vc)
            if vc.global_real_time_ds() == Some(0xc060_bc3b) && vc.ig_on_timer_s() == Some(20)
    )));

    for argv in [
        &["keyless", "--driver", "3"][..],
        &["keyless", "--key-green", "on"][..],
        &["body", "--door-drv", "on"][..],
        &["body", "--high-beam", "on"][..],
        &["safety", "--belt-drv", "on"][..],
        &["safety", "--bsm-left", "1"][..],
        &["safety", "--tpms-lamp", "1"][..],
        &["capabilities", "--psm", "on", "--tire-mm", "2050"][..],
        &["parking", "--active", "on", "--zones", "1,2,3,4,5,6"][..],
        &["dynamics", "--yaw", "-1.2", "--brake-kpa", "2400"][..],
        &[
            "vehicle-clock",
            "--grt-ds",
            "3227565200",
            "--power-mode",
            "7",
        ][..],
    ] {
        assert_eq!(
            eng.handle_command(HalCommand::SimInject(parse_inject(argv)), 50)
                .0
                .status,
            AckStatus::Ok
        );
    }
    assert_eq!(
        eng.vehicle_capabilities().tire_circumference_mm(),
        Some(2050)
    );
    assert_eq!(eng.parking_sensors().zones, [1, 2, 3, 4, 5, 6]);
    assert_eq!(eng.vehicle_dynamics().yaw_rate_deg_s_x10(), Some(-12));
    assert!(eng.body_lighting_wipers().driver_door_ajar());
    assert!(eng.safety_adas().is_bsm_left_alert());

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
        let (ack, step) = eng.handle_command(HalCommand::SimInject(parse_inject(argv)), 80);
        assert_eq!(ack.status, AckStatus::Ok);
        assert!(step.hal_events.is_empty());
    }
    let (_, after_rst) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
        None,
        3,
        90,
    );
    assert!(!has_any_extended_event(&after_rst.unicast_events));
}

#[test]
fn extended_telemetry_sna_noops_emit_zero_broadcasts() {
    let mut eng = new_vm_engine("ext-sna");
    let sna_cases = [
        SimInject::VehicleClock(VehicleClockEvent {
            observed_mono_ms: 0,
            global_real_time_ds: VEHICLE_CLOCK_GRT_SNA,
            ig_on_timer_s: VEHICLE_CLOCK_IG_TIMER_SNA,
            flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
            power_mode_raw: VEHICLE_CLOCK_POWER_MODE_SNA,
        }),
        SimInject::VehicleCapabilities(VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_C104,
            tire_circumference_mm: u16::MAX,
            ..VehicleCapabilitiesEvent::default()
        }),
        SimInject::ParkingSensors(ParkingSensorsEvent {
            valid_mask: 0x80,
            ..ParkingSensorsEvent::default()
        }),
        SimInject::VehicleDynamics(VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_YAW,
            yaw_rate_deg_s_x10: mzd_protocol::DYNAMICS_INVALID_I16,
            ..VehicleDynamicsEvent::default()
        }),
    ];
    for (idx, inj) in sna_cases.into_iter().enumerate() {
        let (_, step) = eng.handle_command(HalCommand::SimInject(inj), 60 + idx as u64);
        assert!(step.hal_events.is_empty());
    }
}

#[test]
fn hud_owner_clears_on_reverse_acc_off_and_disconnect() {
    let mut eng = new_vm_engine("hud-owner");

    let (_, step_hud) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&[
            "hud-status",
            "--type",
            "color",
            "--tsr-mode",
            "2",
            "--tsr-status",
            "1",
        ])),
        50,
    );
    assert!(step_hud.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::HudStatus(h)
            if h.hud_type() == Some(HUD_TYPE_COLOR_COMBINER) && h.tsr() == Some((2, 1))
    )));

    let (_, step_warn) = eng.handle_command(
        HalCommand::SimInject(parse_inject(&[
            "warnings",
            "--mil",
            "on",
            "--coolant-raw",
            "3",
        ])),
        55,
    );
    assert!(step_warn.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VehicleWarnings(w)
            if w.has_warning(WARN_MIL) && w.is_coolant_cold() && !w.is_coolant_overheat()
    )));

    assert_eq!(
        eng.handle_command_from_peer(set_nav_cmd(HudGuidanceSource::Carplay), None, 10, 60)
            .0
            .status,
        AckStatus::Ok
    );
    let (_, rev_on) = eng.handle_command(
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        }),
        61,
    );
    assert_eq!(eng.oem.hud_owner(), None);
    assert!(
        rev_on
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE))
    );
    set_reverse(&mut eng, false, 62);

    assert_eq!(
        eng.handle_command_from_peer(set_nav_cmd(HudGuidanceSource::Guest), None, 10, 63)
            .0
            .status,
        AckStatus::Ok
    );
    let (_, acc_off) = eng.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: false,
            ignition: IgnitionState::Off,
        }),
        64,
    );
    assert_eq!(eng.oem.hud_owner(), None);
    assert!(
        acc_off
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE))
    );
    let _ = eng.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: true,
            ignition: IgnitionState::Run,
        }),
        65,
    );

    assert_eq!(
        eng.handle_command_from_peer(set_nav_cmd(HudGuidanceSource::Carplay), None, 42, 66)
            .0
            .status,
        AckStatus::Ok
    );
    let disc = eng.on_peer_disconnected(42, false, false, 1, 67);
    assert_eq!(eng.oem.hud_owner(), None);
    assert!(
        disc.hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE))
    );
}

#[test]
fn hud_equipment_toggle_reset_hydration_and_j78_tilt() {
    let mut eng = new_vm_engine("hud-equip");

    let (_, hud_off) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_EQUIPPED,
            equipped: 0,
            ..HudStatusEvent::default()
        })),
        70,
    );
    assert!(hud_off.broadcast_hello && !eng.build_hello().has_hud);
    for key in SIM_HUD_ALL_KEYS {
        assert_eq!(eng.oem.settings.cached_value(key), None);
    }
    for (idx, cmd) in [
        set_nav_cmd(HudGuidanceSource::Guest),
        HalCommand::SetHudBrightness { percent: 50 },
        HalCommand::ClearHud {
            source: HudGuidanceSource::Guest,
        },
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            eng.handle_command(cmd, 71 + idx as u64).0.status,
            AckStatus::Unsupported
        );
    }

    let (_, hud_rst) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent::default())),
        75,
    );
    assert!(hud_rst.broadcast_hello && eng.build_hello().has_hud);
    assert!(
        !hud_rst
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(_)))
    );
    for key in SIM_HUD_BASE_KEYS {
        assert!(
            hud_rst
                .hal_events
                .iter()
                .any(|e| matches!(e, HalEvent::VehicleSetting { key_id, .. } if *key_id == key)),
            "--equipped off -> --reset must re-hydrate {key:?}"
        );
    }

    let (_, j78) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: HUD_TYPE_J78_WINDSHIELD,
            ..HudStatusEvent::default()
        })),
        80,
    );
    assert!(j78.broadcast_hello);
    assert!(
        eng.oem
            .settings
            .cached_value(VehicleSettingKey::HudTilt)
            .is_some()
    );

    let (_, none_step) = eng.handle_command(
        HalCommand::SimInject(SimInject::HudStatus(HudStatusEvent {
            valid_mask: HUD_VALID_TYPE,
            hud_type: HUD_TYPE_NONE,
            ..HudStatusEvent::default()
        })),
        85,
    );
    assert!(none_step.broadcast_hello);
    assert!(
        eng.oem
            .settings
            .cached_value(VehicleSettingKey::HudTilt)
            .is_none()
    );
}

fn recv_ack_for(cli: &mut HalClient, expected_id: u32) -> HalAck {
    for _ in 0..64 {
        if let HalFrame::Ack { id, ack } = cli.recv().expect("recv frame waiting for Ack")
            && id == expected_id
        {
            return ack;
        }
    }
    panic!("timed out waiting for Ack id={expected_id}");
}

#[test]
fn early_boot_back_hold_does_not_trap_virtual_cmu_in_drm_failover() {
    let mut eng = new_vm_engine("early-back");
    let (ack_ready, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, Some(4321), 1, 100);
    assert_eq!(ack_ready.status, AckStatus::Ok);

    // Hold CarKey::Back pressed inside the 0..4000 ms boot window for >1.2 s without release.
    let (ack_back, press_step) = eng.handle_command(
        HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(
            0,
            CarKey::Back,
            true,
            0,
        ))),
        500,
    );
    assert_eq!(ack_back.status, AckStatus::Ok);
    assert_eq!(
        press_step.input_events.len(),
        1,
        "Back key must still forward normally to the Guest"
    );

    for t in [1_700u64, 1_850, 2_000, 4_500] {
        let tick = eng.tick(t);
        assert!(
            tick.evict_guest_pid.is_none(),
            "virtual CMU must never evict Guest on early Back hold at t={t}"
        );
        assert!(
            !eng.is_drm_failover_active(),
            "virtual CMU must not latch permanent DRM_FAILOVER at t={t}"
        );
        assert!(
            !eng.snapshot(t).is_drm_failover(),
            "state.shm snapshot must keep DRM_FAILOVER=0 at t={t}"
        );
    }
}

#[test]
fn boot_prompt_back_dismissal_is_linearizable_before_ack_and_avoids_double_shm_bump() {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-sim-bplin-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let clock = Arc::new(AtomicU64::new(0));
    let mut srv =
        SimServerHandle::start_with_options(&dir, Arc::clone(&clock), SimServerOptions::default())
            .expect("start sim server");

    let mut cli = HalClient::connect(&endpoint_path(&dir, HAL_SOCK_FILE)).expect("connect HAL");
    let _hello = cli.recv().expect("hello");
    let shm = StateShmReader::open(&endpoint_path(&dir, STATE_SHM_FILE)).expect("shm");

    // Trigger BootPrompt via UsbBundle (no GUEST_CAP_BOOT_UI Guest connected).
    let usb_inj = parse_inject(&[
        "usb-bundle",
        "insert",
        "--name",
        "TestOS",
        "--version",
        "1.0",
    ]);
    cli.send_cmd(101, true, HalCommand::SimInject(usb_inj))
        .expect("send usb-bundle");
    assert_eq!(recv_ack_for(&mut cli, 101).status, AckStatus::Ok);
    let snap_prompt = shm.try_read().expect("shm during boot prompt");
    assert!(
        snap_prompt.is_drm_failover(),
        "BootPrompt must set DRM_FAILOVER=1 strictly before Ack"
    );

    // Dismiss via Back press: state.shm must reflect DRM_FAILOVER=0 immediately upon Ack(Ok).
    cli.send_cmd(
        102,
        true,
        HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(
            0,
            CarKey::Back,
            true,
            0,
        ))),
    )
    .expect("send Back dismiss");
    assert_eq!(recv_ack_for(&mut cli, 102).status, AckStatus::Ok);
    let snap_after_ack = shm.try_read().expect("shm immediately after Ack");
    assert!(
        !snap_after_ack.is_drm_failover(),
        "BootPrompt Back dismissal must clear DRM_FAILOVER=0 strictly before Ack(Ok)"
    );

    // Drain the EvtDisplay(drm_failover=false) broadcast emitted at the end of
    // `poll_sockets_with_hooks`, then verify idle poll ticks neither re-dispatch the failover
    // transition nor churn state.shm.
    let mut saw_failover_off = false;
    for _ in 0..64 {
        if let HalFrame::Event(HalEvent::Display {
            drm_failover: false,
            ..
        }) = cli.recv().expect("recv EvtDisplay(drm_failover=false)")
        {
            saw_failover_off = true;
            break;
        }
    }
    assert!(
        saw_failover_off,
        "Back dismissal must broadcast EvtDisplay(drm_failover=false)"
    );
    let seq_after_dispatch = shm.try_read().expect("shm after dispatch").seq;
    std::thread::sleep(Duration::from_millis(30));
    let snap_settled = shm.try_read().expect("shm after idle settle");
    assert_eq!(
        snap_settled.seq, seq_after_dispatch,
        "idle tick following socket failover transition must not re-dispatch or bump state.shm seq"
    );
    srv.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sim_server_options_guest_dir_override_advertised_in_hal_hello() {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzd-sim-gdir-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let custom_dir = dir.join("custom-guest-data");
    fs::create_dir_all(&custom_dir).expect("mkdir custom guest dir");

    let mut srv = SimServerHandle::start_with_options(
        &dir,
        Arc::new(AtomicU64::new(0)),
        SimServerOptions {
            bose_amp: true,
            guest_dir: Some(custom_dir.clone()),
        },
    )
    .expect("start sim server with custom guest_dir");

    let mut cli = HalClient::connect(&endpoint_path(&dir, HAL_SOCK_FILE)).expect("connect HAL");
    match cli.recv().expect("hello") {
        HalFrame::Hello(h) => {
            assert_eq!(h.guest_storage.path, custom_dir.to_string_lossy().as_ref());
        }
        other => panic!("expected HalFrame::Hello, got {other:?}"),
    }
    srv.stop();
    let _ = fs::remove_dir_all(&dir);
}
