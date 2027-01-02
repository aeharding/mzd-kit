// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use mzd_protocol::{
    AckStatus, HalCommand, HalEvent, InputKind, InputPhase, MzdFlags, VolumeEventOrigin,
};
use mzdd_core::audio::{MUTE_TYPE_EVENT, MUTE_TYPE_SOFT};
use mzdd_core::bus::{
    SoundSelectStatusSnapshot, TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_DISCONNECTED,
    TAU_CONNECT_STANDBY,
};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::power::{PowerConfig, PowerPhase, ACC_OFF_DEBOUNCE_MS, PREWAKE_DEFAULT_HOLD_MS};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

fn find_volume_ui(events: &[HalEvent]) -> Option<VolumeUiEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    })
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

fn bose_019b_msg(nav: u8, bthf: u8, ring: u8, sw_mute: u8, vol: u8) -> VipMessage {
    VipMessage::new(
        MSG_AMP_STATUS_2,
        &[
            0xff, 0x1f, 0, sw_mute, 0, 0, 0, bthf, ring, nav, 0, 0, 0, vol,
        ],
    )
}

fn assert_unmapped_and_fault_switch_tracking(link: &mut VipLinkState) {
    assert_eq!(link.unmapped_switch_seen_mask(), 0);
    let unmapped_evs = link.handle_rx(roundtrip_wire(0x00a5, &[1]), 1_300);
    assert_eq!(
        unmapped_evs,
        vec![HwBusEvent::VipSwitchRaw {
            msg_id: 0x00a5,
            key: None,
            pressed: true,
        }]
    );
    let bit_a5 = 1u64 << (0x00a5 - 0x008b);
    assert_eq!(link.unmapped_switch_seen_mask(), bit_a5);
    let rep_evs = link.handle_rx(roundtrip_wire(0x00a5, &[1]), 1_320);
    assert!(!rep_evs.iter().any(|e| matches!(e, HwBusEvent::Input(_))));
    assert_eq!(link.unmapped_switch_seen_mask(), bit_a5);

    let fault_evs = link.handle_rx(roundtrip_wire(0x0095, &[1]), 1_340);
    assert_eq!(
        fault_evs,
        vec![HwBusEvent::VipSwitchRaw {
            msg_id: 0x0095,
            key: None,
            pressed: true,
        }]
    );
    let bit_95 = 1u64 << (0x0095 - 0x008b);
    assert_eq!(link.unmapped_switch_seen_mask(), bit_a5 | bit_95);
}

fn assert_switch_msgid_map_and_faults() {
    assert_eq!(map_vip_switch_msgid(0x00a9), Some(CarKey::Favorites));
    assert_eq!(map_vip_switch_msgid(0x00b6), Some(CarKey::Favorites));
    assert_eq!(map_vip_switch_msgid(0x0094), Some(CarKey::SwcMute));
    assert_eq!(map_vip_switch_msgid(0x0090), Some(CarKey::SwcMute));
    assert_eq!(map_vip_switch_msgid(0x00a5), None);
    assert_eq!(map_vip_switch_msgid(0x0095), None);
    assert!(is_vip_switch_fault_msgid(0x0095));
    assert!(is_vip_switch_fault_msgid(0x00a2));
    assert!(is_vip_switch_fault_msgid(0x00af));
    assert!(!is_vip_switch_fault_msgid(0x00a5));
    assert!(!is_vip_switch_fault_msgid(0x00a9));
}

#[test]
fn stock_proven_favorites_0x00a9_vol_knob_mute_0x0094_and_unmapped_switch_tracking() {
    assert_switch_msgid_map_and_faults();

    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));

    let fav_down_out =
        eng.on_bus_events(&link.handle_rx(roundtrip_wire(0x00a9, &[1]), 1_000), 1_000);
    assert_eq!(fav_down_out.input_events.len(), 1);
    assert_eq!(fav_down_out.input_events[0].kind, InputKind::Button as u8);
    assert_eq!(fav_down_out.input_events[0].code, CarKey::Favorites as u8);
    assert_eq!(fav_down_out.input_events[0].phase, InputPhase::Down as u8);

    let fav_up_out = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_060),
        1_060,
    );
    assert_eq!(fav_up_out.input_events.len(), 1);
    assert_eq!(fav_up_out.input_events[0].code, CarKey::Favorites as u8);
    assert_eq!(fav_up_out.input_events[0].phase, InputPhase::Up as u8);

    let compat_out = eng.on_bus_events(&link.handle_rx(roundtrip_wire(0x00b6, &[1]), 1_100), 1_100);
    assert_eq!(compat_out.input_events.len(), 1);
    assert_eq!(compat_out.input_events[0].code, CarKey::Favorites as u8);
    assert_eq!(compat_out.input_events[0].phase, InputPhase::Down as u8);
    let _ = link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_150);

    assert!(!eng.audio.is_music_muted());
    let mute_out = eng.on_bus_events(&link.handle_rx(roundtrip_wire(0x0094, &[1]), 1_200), 1_200);
    assert!(mute_out.input_events.is_empty());
    assert!(eng.audio.is_music_muted());
    assert!(mute_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VolumeUi(u)
            if u.user_initiated
                && u.event_origin == VolumeEventOrigin::UserMute
                && u.music_muted
    )));
    let _ = link.handle_rx(roundtrip_wire(MSG_ALL_BUTTONS_RELEASED, &[]), 1_250);

    assert_unmapped_and_fault_switch_tracking(&mut link);
}

#[test]
fn replay_real_car_day_night_0x00e0_polarity_and_0x0118_fallback_no_spam() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_guest_count_changed(1, 50);
    let (ack_r, _) =
        eng.handle_command_from_peer(HalCommand::GuestReady { caps: 1 }, Some(2001), 1, 100);
    assert_eq!(ack_r.status, AckStatus::Ok);

    let day_pwm = eng.effective_lvds_pwm();
    assert!(day_pwm > 0, "GuestReady must reveal non-zero Day PWM");
    let hec_night = [
        0x1f, 0x00, 0x00, 0x01, 0x54, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
    ];
    let out_n1 = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_night),
            1_000,
        ),
        1_000,
    );
    assert!(eng.backlight.effective_night_mode());
    assert!(eng.snapshot(1_000).has_flag(MzdFlags::NIGHT_MODE));
    let night_pwm = out_n1.desired_pwm.expect("night transition updates PWM");
    assert!(night_pwm < day_pwm);

    let out_n2 = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_night),
            2_000,
        ),
        2_000,
    );
    assert_eq!(out_n2.desired_pwm, None);
    assert!(out_n2.hal_events.is_empty());

    assert_eq!(encode_can_day_mode(false), 0x01);
    assert_eq!(encode_can_day_mode(true), 0x00);
    assert!(!decode_can_day_mode(encode_can_day_mode(false)));
    assert!(decode_can_day_mode(encode_can_day_mode(true)));
    let out_day = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_CAN_DAY_MODE, &[encode_can_day_mode(false)]),
            3_000,
        ),
        3_000,
    );
    assert!(!eng.backlight.effective_night_mode());
    assert!(!eng.snapshot(3_000).has_flag(MzdFlags::NIGHT_MODE));
    assert_eq!(out_day.desired_pwm, Some(day_pwm));

    let out_night = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_CAN_DAY_MODE, &[encode_can_day_mode(true)]),
            4_000,
        ),
        4_000,
    );
    assert!(eng.backlight.effective_night_mode());
    assert_eq!(out_night.desired_pwm, Some(night_pwm));

    let hec_cancel = [
        0x1f, 0x00, 0x01, 0x01, 0x64, 0x01, 0x01, 0x00, 0x00, 0x04, 0x00,
    ];
    let out_cancel = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_cancel),
            5_000,
        ),
        5_000,
    );
    assert!(!eng.backlight.effective_night_mode());
    assert_eq!(out_cancel.desired_pwm, Some(day_pwm));

    let log = dump_flight_log(&mut eng, 5_100);
    let illum_count = log
        .lines()
        .filter(|l| l.contains("illumination night="))
        .count();
    assert_eq!(
        illum_count, 4,
        "expected 4 illumination transitions:\n{log}"
    );
}

fn assert_drive8_vbs_probe_and_tau_route(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let hello_evs = link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 706);
    assert_eq!(hello_evs, vec![HwBusEvent::BusHello]);
    let mut hello_tx = Vec::new();
    while let Some(m) = link.next_tx_frame() {
        hello_tx.push((m.msg_id, m.payload_slice().to_vec()));
    }
    assert_eq!(
        hello_tx,
        vec![
            (MSG_SPI_COMM_READY, vec![]),
            (MSG_MIC_PWR_EN, b"1".to_vec()),
            (MSG_VBS_READY, vec![0x01]),
            (MSG_GENERIC_VIP_POLL_REQ, vec![0x95, 0x01]),
            (MSG_AM_GET_LAST_MODE, vec![0xff]),
            (MSG_AM_GET_VOL_MGR, vec![0xff]),
        ]
    );
    let _ = eng.on_bus_events(&hello_evs, 706);

    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_VBS_READY, &[0x01]), 830),
        830,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(
                MSG_LAST_MODE_STATUS,
                &[0x02, 0x03, 0x03, 0x03, 0x03, 0x00, 0x00, 0x00],
            ),
            832,
        ),
        832,
    );

    let mut encoded_route: Vec<(u64, u16, Vec<u8>)> = Vec::new();
    for t in [833u64, 893, 953, 1_013] {
        let route_out = eng.tick(t);
        for c in &route_out.bus_tx {
            let m = encode_hw_command(*c);
            if m.msg_id != MSG_CAM_PWR_EN {
                encoded_route.push((t, m.msg_id, m.payload_slice().to_vec()));
            }
        }
    }
    assert_eq!(
        encoded_route,
        vec![
            (833, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x02, 0x02]),
            (893, MSG_AM_SOURCE_SELECT, vec![0xa0, 0x68, 0x10, 0x03]),
            (953, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x01, 0x02]),
            (1_013, MSG_AM_VOLUME_MUTE, vec![0xa0, 0x24, 0x01, 0x01]),
            (1_013, MSG_AM_SET_LAST_MODE, vec![0x23, 0x03, 0x03]),
        ]
    );
    assert!(eng.audio.tau_gate.is_routed());
}

#[test]
fn replay_real_car_drive8_bose_vbs_tau_handshake_routing_mute_sync_and_flight_log() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_drive8_vbs_probe_and_tau_route(&mut link, &mut eng);

    let bose_vol_unmuted = [
        0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
    ];
    let bose_vol_muted = [
        0xff, 0x1f, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
    ];
    let bose_trim = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];

    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_unmuted), 964),
        964,
    );
    assert_eq!(eng.audio.media_volume(), 9);
    assert!(!eng.audio.is_music_muted());

    for t in [965u64, 1_015, 74_454] {
        let _ = eng.on_bus_events(
            &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &bose_trim), t),
            t,
        );
    }
    assert!(eng.audio.is_bose());

    // `0x019b` `sw_mute=1` (transient crank/boot flag) MUST NOT flip UI mute (#52).
    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_muted), 1_012),
        1_012,
    );
    assert!(!eng.audio.is_music_muted());

    // Authoritative `0x01aa` (`EntertainmentMuteStatus`) drives music mute & unmute.
    let out_m = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_ENTERTAINMENT_MUTE_STATUS, &[0x02]),
            74_000,
        ),
        74_000,
    );
    assert!(eng.audio.is_music_muted());
    assert!(eng.snapshot(74_000).has_flag(MzdFlags::MUTED));
    let hw_m = out_m
        .audio_hw
        .expect("mute transition must emit audio_hw sync");
    assert!(hw_m.bose_amp && !hw_m.muted);

    let out_ent_unmute = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_ENTERTAINMENT_MUTE_STATUS, &[0x01]),
            74_419,
        ),
        74_419,
    );
    assert!(!eng.audio.is_music_muted());
    assert!(!eng.snapshot(74_419).has_flag(MzdFlags::MUTED));
    assert_eq!(out_ent_unmute.audio_hw.map(|h| h.muted), Some(false));
    let ent_unmute_ui =
        find_volume_ui(&out_ent_unmute.hal_events).expect("0x01aa unmute must emit VolumeUi");
    assert!(ent_unmute_ui.user_initiated);
    assert_eq!(ent_unmute_ui.event_origin, VolumeEventOrigin::UserMute);

    let (_, nav_on) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        75_000,
    );
    assert_eq!(nav_on.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);

    let log = dump_flight_log(&mut eng, 75_100);
    assert!(
        log.contains("vbs_tau_probe_tx 0x0144+0x01d5+0x0241+0x0244"),
        "{log}"
    );
    assert!(
        log.contains("last_mode ent_muted=true active=0x03"),
        "{log}"
    );
    assert!(
        log.contains("tau_routed cmumedia off_src=0x03 timeout=false"),
        "{log}"
    );
    assert!(log.contains("amp_vol stream=Media vol=9"), "{log}");
    assert!(log.contains("ent_mute muted=false"), "{log}");
    assert!(log.contains("tau_stream nav_int=true"), "{log}");
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("amp_trim bose=true"))
            .count(),
        1
    );
}

fn assert_stealth_dark_holds_tau_routing(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    assert!(eng.power.is_stealth_dark());
    assert!(eng.audio.hw_target().muted);

    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 700),
        700,
    );
    let mut tx_ids = Vec::new();
    while let Some(m) = link.next_tx_frame() {
        tx_ids.push(m.msg_id);
    }
    assert!(tx_ids.contains(&MSG_VBS_READY));
    assert!(tx_ids.contains(&MSG_GENERIC_VIP_POLL_REQ));
    assert!(tx_ids.contains(&MSG_AM_GET_LAST_MODE));
    assert!(tx_ids.contains(&MSG_AM_GET_VOL_MGR));

    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_VBS_READY, &[0x01]), 820),
        820,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(
                MSG_LAST_MODE_STATUS,
                &[0x02, 0x03, 0x03, 0x03, 0x03, 0x00, 0x00, 0x00],
            ),
            825,
        ),
        825,
    );
    let bose_vol_muted = [
        0xff, 0x1f, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09,
    ];
    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bose_vol_muted), 900),
        900,
    );
    let dark_tick = eng.tick(1_500);
    assert!(dark_tick.bus_tx.iter().all(|c| !matches!(
        c,
        HwBusCommand::TauSourceSelect { .. }
            | HwBusCommand::TauMute { .. }
            | HwBusCommand::TauSetLastMode { .. }
    )));
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(eng.audio.hw_target().muted);
}

#[test]
fn replay_stealth_prewake_probes_vbs_safely_holds_tau_routing_and_unmutes_tlv_on_acc_on() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            power: PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_stealth_dark_holds_tau_routing(&mut link, &mut eng);

    let acc_out = eng.on_gpio106_acc(true, 2_000);
    assert!(!eng.power.is_stealth_dark());
    let hw_acc = acc_out
        .audio_hw
        .expect("ACC ON SyncStealth must emit audio_hw");
    assert!(hw_acc.bose_amp && !hw_acc.muted);

    let early_tick = eng.tick(2_010);
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(early_tick.bus_tx.iter().all(|c| !matches!(
        c,
        HwBusCommand::TauSourceSelect { .. }
            | HwBusCommand::TauMute { .. }
            | HwBusCommand::TauSetLastMode { .. }
    )));

    let trim_false = [0xff, 0x01, 0x01, 0x01, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00];
    let trim_true = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];
    let false_out = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &trim_false), 2_225),
        2_225,
    );
    assert!(eng.audio.is_bose());
    assert!(false_out
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::Audio { .. })));

    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_1, &trim_true), 2_825),
        2_825,
    );
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(eng.tick(2_924).bus_tx.is_empty());

    assert!(eng.tick(2_925).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(eng
        .tick(2_985)
        .bus_tx
        .contains(&HwBusCommand::TauSourceSelect {
            new_src: 0x10,
            old_src: 0x03,
        }));
    assert!(eng.tick(3_045).bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(eng.tick(3_105).bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_SOFT,
    }));
    assert!(eng.audio.tau_gate.is_routed());
}

fn assert_navi_eq_and_radio_wire_parity() {
    let nav_on = encode_hw_command(HwBusCommand::TauNaviInterrupt(true));
    assert_eq!(
        (nav_on.msg_id, nav_on.payload_slice()),
        (MSG_AM_VOLUME_MUTE, &[0xa0, 0x4d, 0x02, 0x01][..])
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::TauNaviInterrupt(true)),
        "0187:a04d0201"
    );
    let nav_off = encode_hw_command(HwBusCommand::TauNaviInterrupt(false));
    assert_eq!(
        (nav_off.msg_id, nav_off.payload_slice()),
        (MSG_AM_VOLUME_MUTE, &[0xa0, 0x4d, 0x01, 0x01][..])
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::TauNaviInterrupt(false)),
        "0187:a04d0101"
    );

    let eq_cases: &[(AudioEqParam, i8, u8, u8)] = &[
        (AudioEqParam::Bass, -6, 0x2c, (-6i8) as u8),
        (AudioEqParam::Bass, -1, 0x2c, (-1i8) as u8),
        (AudioEqParam::Bass, 0, 0x2c, 0x00),
        (AudioEqParam::Bass, 6, 0x2c, 0x06),
        (AudioEqParam::Bass, 20, 0x2c, 0x06),
        (AudioEqParam::Treble, -6, 0x2e, 0xfa),
        (AudioEqParam::Treble, 0, 0x2e, 0x00),
        (AudioEqParam::Treble, 5, 0x2e, 0x05),
        (AudioEqParam::Fade, -8, 0x30, (-8i8) as u8),
        (AudioEqParam::Fade, -1, 0x30, 0xff),
        (AudioEqParam::Fade, 0, 0x30, 0x00),
        (AudioEqParam::Fade, 8, 0x30, 0x08),
        (AudioEqParam::Balance, -8, 0x32, 0xf8),
        (AudioEqParam::Balance, 0, 0x32, 0x00),
        (AudioEqParam::Balance, 8, 0x32, 0x08),
        (AudioEqParam::SpeedVolume, 0, 0x34, 0x00),
        (AudioEqParam::SpeedVolume, 7, 0x34, 0x07),
        (AudioEqParam::SpeedVolume, 99, 0x34, 0x07),
        (AudioEqParam::Centerpoint, 0, 0x83, 0x01),
        (AudioEqParam::Centerpoint, 1, 0x83, 0x02),
        (AudioEqParam::Audiopilot, 0, 0x84, 0x01),
        (AudioEqParam::Audiopilot, 1, 0x84, 0x02),
    ];
    for &(param, val, exp_pid, exp_wire) in eq_cases {
        let msg = encode_hw_command(HwBusCommand::TauEq { param, value: val });
        assert_eq!(msg.msg_id, MSG_AM_AUDIO_SETTINGS);
        assert_eq!(msg.payload_slice(), &[0xa0, exp_pid, exp_wire]);
    }

    // Channel replies use Mode at byte 1 and Band at byte 2. Only an
    // actively tuned FM report confirms the one-based station step.
    use mzdd_core::bus::{FmChannelSnapshot, FmChannelStatus};
    let mut link = VipLinkState::new();
    for (mode, band, expected) in [
        (1, 0, FmChannelStatus::StableStep(2)),
        (0, 0, FmChannelStatus::OtherMode),
        (0, 0xff, FmChannelStatus::OtherMode),
        (1, 1, FmChannelStatus::OtherBand),
    ] {
        let mut report = [0; 13];
        report[..4].copy_from_slice(&[0x07, mode, band, 2]);
        let events = link.handle_rx(VipMessage::new(MSG_RADIO_CHANNEL, &report), 1_000);
        assert!(
            matches!(events.as_slice(), [HwBusEvent::FmChannel(FmChannelSnapshot { status, .. })] if *status == expected)
        );
    }

    let fm_lo = encode_hw_command(HwBusCommand::RadioDirectTune {
        band: RadioBand::Fm,
        freq_khz: 87_700,
    });
    assert_eq!(fm_lo.msg_id, MSG_RADIO_DIRECT_CONTROL);
    assert_eq!(fm_lo.payload_slice(), &[0xa0, 0x09, 1, 0, 0, 0, 0, 0x00]);
    let fm_hi = encode_hw_command(HwBusCommand::RadioDirectTune {
        band: RadioBand::Fm,
        freq_khz: 107_900,
    });
    assert_eq!(fm_hi.payload_slice(), &[0xa0, 0x09, 102, 0, 0, 0, 0, 0x00]);
    let am_lo = encode_hw_command(HwBusCommand::RadioDirectTune {
        band: RadioBand::Am,
        freq_khz: 530,
    });
    assert_eq!(am_lo.payload_slice(), &[0xa0, 0x09, 1, 0, 0, 0, 0, 0x00]);
    let am_hi = encode_hw_command(HwBusCommand::RadioDirectTune {
        band: RadioBand::Am,
        freq_khz: 1_710,
    });
    assert_eq!(am_hi.payload_slice(), &[0xa0, 0x09, 119, 0, 0, 0, 0, 0x00]);
    let seek_up = encode_hw_command(HwBusCommand::RadioSeek { up: true });
    assert_eq!(seek_up.msg_id, MSG_RADIO_TUNE_SEEK);
    assert_eq!(seek_up.payload_slice(), &[0xa0, 0x03, 0x02]);
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::RadioSeek { up: true }),
        "0192:a00302"
    );
    let seek_down = encode_hw_command(HwBusCommand::RadioSeek { up: false });
    assert_eq!(seek_down.msg_id, MSG_RADIO_TUNE_SEEK);
    assert_eq!(seek_down.payload_slice(), &[0xa0, 0x03, 0x03]);
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::RadioSeek { up: false }),
        "0192:a00303"
    );
}

#[test]
fn radio_seek_encodes_tau_direction() {
    for (up, direction) in [(true, 0x02), (false, 0x03)] {
        let msg = encode_hw_command(HwBusCommand::RadioSeek { up });
        assert_eq!(msg.msg_id, MSG_RADIO_TUNE_SEEK);
        assert_eq!(msg.payload_slice(), &[VBS_CMD_PREFIX, 0x03, direction]);
    }
}

fn assert_can_status_and_ignition_decoders(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    for &id in &[MSG_SYS_POWER_STATE, MSG_POWER_MODE] {
        for &b0 in &[0x00u8, 0x01, 0x02, 0xff] {
            assert!(link.handle_rx(VipMessage::new(id, &[b0]), 1_000).is_empty());
        }
    }

    assert_eq!(decode_can_ignition(0x00), IgnitionState::Off);
    assert_eq!(decode_can_ignition(0x01), IgnitionState::Run);
    assert_eq!(
        link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x01]), 1_100),
        vec![HwBusEvent::IgnitionChanged(IgnitionState::Run)]
    );
    assert_eq!(
        link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x00]), 1_200),
        vec![HwBusEvent::IgnitionChanged(IgnitionState::Off)]
    );
    assert_eq!(decode_hec_ignition_ctrl(0), Some(IgnitionState::Off));
    assert_eq!(decode_hec_ignition_ctrl(2), Some(IgnitionState::Acc));
    assert_eq!(decode_hec_ignition_ctrl(4), Some(IgnitionState::Run));
    assert_eq!(decode_hec_ignition_ctrl(5), Some(IgnitionState::Run));
    assert_eq!(decode_hec_ignition_ctrl(6), Some(IgnitionState::Start));
    assert_eq!(decode_hec_ignition_ctrl(7), None);
    assert_eq!(decode_hec_ignition_ctrl(0xff), None);

    let hec_start = [
        0x1f, 0x00, 0x01, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, 0x06, 0x00,
    ];
    let evs_start = link.handle_rx(
        VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec_start),
        2_000,
    );
    assert!(evs_start.contains(&HwBusEvent::IgnitionChanged(IgnitionState::Start)));
    let _ = eng.on_bus_events(&evs_start, 2_000);
    assert_eq!(eng.power.ignition, IgnitionState::Start);

    let hec_run = [
        0x1f, 0x00, 0x00, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
    ];
    let evs_run = link.handle_rx(
        VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec_run),
        2_100,
    );
    assert!(evs_run.contains(&HwBusEvent::IgnitionChanged(IgnitionState::Run)));
    let _ = eng.on_bus_events(&evs_run, 2_100);
    assert_eq!(eng.power.ignition, IgnitionState::Run);
}

fn assert_amp2_stream_and_sna_decoders(link: &mut VipLinkState) {
    let full_bose_nav = [
        0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 30,
    ];
    let st_nav = AmpStatus2::decode(&full_bose_nav).expect("valid 12-bit Nav 0x019b");
    assert_eq!(st_nav.sw_mute, Some(false));
    assert_eq!(st_nav.bthf_vol_active, Some(false));
    assert_eq!(st_nav.ringtone_vol_active, Some(false));
    assert_eq!(st_nav.navi_vol_active, Some(true));
    assert_eq!(st_nav.volume, Some(30));
    assert_eq!(st_nav.resolve_stream(), AudioStream::Nav);
    assert_eq!(
        link.handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &full_bose_nav), 3_000),
        vec![HwBusEvent::AmpStatus2(
            AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(false),
                navi_vol_active: Some(true),
                volume: Some(30),
                ..AmpStatus2Snapshot::default()
            }
            .with_raw(&full_bose_nav)
        )]
    );

    let st_siri = AmpStatus2::decode(&[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 16]).unwrap();
    assert_eq!(
        (
            st_siri.ringtone_vol_active,
            st_siri.resolve_stream(),
            st_siri.volume
        ),
        (Some(true), AudioStream::Voice, Some(16))
    );
    let st_call = AmpStatus2::decode(&[0xff, 0x1f, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 22]).unwrap();
    assert_eq!(
        (
            st_call.bthf_vol_active,
            st_call.resolve_stream(),
            st_call.volume
        ),
        (Some(true), AudioStream::Call, Some(22))
    );

    let st_sna = AmpStatus2::decode(&[0x82, 0x10, 0xff, 19]).unwrap();
    assert_eq!((st_sna.sw_mute, st_sna.volume), (None, Some(19)));
    assert!(link
        .handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &[0x02, 0xff]), 3_100)
        .is_empty());
    assert_eq!(
        link.handle_rx(VipMessage::new(MSG_AMP_STATUS_2, &[0x02, 0x01]), 3_480),
        vec![HwBusEvent::AmpStatus2(
            AmpStatus2Snapshot {
                sw_mute: Some(true),
                ..AmpStatus2Snapshot::default()
            }
            .with_raw(&[0x02, 0x01])
        )]
    );
    assert_eq!(
        link.handle_rx(
            VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x11, 0x01, 29]),
            3_490
        ),
        vec![HwBusEvent::AmpStatus2(
            AmpStatus2Snapshot {
                navi_vol_active: Some(true),
                volume: Some(29),
                ..AmpStatus2Snapshot::default()
            }
            .with_raw(&[0x80, 0x11, 0x01, 29])
        )]
    );
}

fn assert_lagging_can_never_cancels_acc_off_or_stealth(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
) {
    let _ = eng.on_gpio106_acc(false, 10_000);
    assert!(!eng.snapshot(10_000).is_acc_on());
    assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);

    for (ts, b9) in [(10_100u64, 5u8), (10_250, 4), (10_400, 2)] {
        let lagging_hec = [
            0x1f, 0x00, 0x00, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, b9, 0x00,
        ];
        let evs = link.handle_rx(
            VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &lagging_hec),
            ts,
        );
        let _ = eng.on_bus_events(&evs, ts);
        assert!(!eng.snapshot(ts).is_acc_on());
        assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);
    }
    let lagging_e2 = link.handle_rx(VipMessage::new(MSG_CAN_IGNITION, &[0x01]), 10_450);
    let _ = eng.on_bus_events(&lagging_e2, 10_450);
    assert!(!eng.snapshot(10_450).is_acc_on());
    let shut = eng.tick(10_000 + ACC_OFF_DEBOUNCE_MS);
    assert!(eng.power.is_quiescing());
    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert!(shut.bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(shut
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));

    let mut pw_eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            power: PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(pw_eng.power.is_stealth_dark());
    for (ts, b9) in [(500u64, 4u8), (1_000, 5), (1_500, 2)] {
        let hec = [
            0x1f, 0x00, 0x01, 0x00, 0x64, 0x00, 0x01, 0x00, 0x00, b9, 0x00,
        ];
        let evs = link.handle_rx(VipMessage::new(MSG_HEC_ILLUMINATION_STATUS, &hec), ts);
        let _ = pw_eng.on_bus_events(&evs, ts);
        assert!(pw_eng.power.is_stealth_dark());
        assert!(!pw_eng.power.acc_on());
        assert_eq!(pw_eng.effective_lvds_pwm(), 0);
    }
}

fn live_fm_trial_fixture() -> (MzdCoreEngine, VipLinkState) {
    let mut trial = MzdCoreEngine::new(
        EngineConfig {
            region: mzd_protocol::VehicleRegion::NorthAmerica,
            boot: mzdd_core::engine::BootLifecycleConfig {
                live_usb: true,
                ..Default::default()
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let mut radio = VipLinkState::new();
    trial.set_hal_ready(true);
    assert!(trial.enable_live_fm());
    assert_drive8_vbs_probe_and_tau_route(&mut radio, &mut trial);
    let tau = decode_tau_status(&[0x7f, 0, 1, 1, 1, 0, 0, 0]).unwrap();
    let _ = trial.on_bus_events(&[HwBusEvent::TauStatus(tau)], 1_100);
    (trial, radio)
}

#[test]
fn stock_74_00_324a_vip_parity_navi_duck_eq_radio_can_status_ignition_and_amp2() {
    assert_navi_eq_and_radio_wire_parity();
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_can_status_and_ignition_decoders(&mut link, &mut eng);
    assert_amp2_stream_and_sna_decoders(&mut link);
    assert_lagging_can_never_cancels_acc_off_or_stealth(&mut link, &mut eng);

    // Exercise the same tune and 0x0198 wire cases through the real scheduler.
    // The trigger is opt-in and requires observed Bose trim, not the boot default.
    let (mut trial, mut radio) = live_fm_trial_fixture();
    let tune = HalCommand::TuneRadio {
        band: RadioBand::Fm,
        freq_khz: 87_900,
    };
    assert_eq!(
        trial.handle_command(tune.clone(), 1_120).0.status,
        AckStatus::BlockedByInterlock
    );
    let _ = trial.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 1_150);
    assert_eq!(trial.handle_command(tune, 1_200).0.status, AckStatus::Ok);
    assert!(trial.tick(1_200).bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: MUTE_TYPE_EVENT,
    }));
    let channel = radio.handle_rx(
        VipMessage::new(MSG_RADIO_CHANNEL, &[7, 1, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        1_220,
    );
    assert!(!trial
        .on_bus_events(&channel, 1_220)
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::TunerState { .. })));
    assert!(trial
        .tick(1_260)
        .bus_tx
        .contains(&HwBusCommand::TauSourceSelect {
            new_src: 3,
            old_src: 0x10
        }));
    let _ = trial.on_bus_events(
        &radio.handle_rx(VipMessage::new(MSG_SOUND_SELECT_STATUS, &[1, 3, 0]), 1_260),
        1_260,
    );
    assert!(trial.tick(1_320).bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_EVENT,
    }));
    assert!(trial
        .tick(1_321)
        .bus_tx
        .contains(&HwBusCommand::RadioDirectTune {
            band: RadioBand::Fm,
            freq_khz: 87_900
        }));
    assert!(trial
        .on_bus_events(&channel, 1_321)
        .hal_events
        .contains(&HalEvent::TunerState {
            state: mzd_protocol::TunerState::Tuned,
            freq_khz: 87_900
        }));
    let focus = |stream, active| HalCommand::SetAudioFocus { stream, active };
    assert!(!trial
        .handle_command(focus(AudioStream::Media, true), 1_340)
        .1
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::TunerState { .. } | HalEvent::Tuner { .. })));
    assert_eq!(
        trial
            .handle_command(focus(AudioStream::Call, true), 1_400)
            .0
            .status,
        AckStatus::Ok
    );
    let (ack, release) = trial.handle_command(HalCommand::ReleaseTuner, 1_500);
    assert_eq!(ack.status, AckStatus::Ok);
    assert!(release.hal_events.contains(&HalEvent::TunerState {
        state: mzd_protocol::TunerState::Releasing,
        freq_khz: 0
    }));
    let _ = trial.on_bus_alive(8_500);
    assert!(!trial
        .tick(8_500)
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::TunerState { .. })));
    let (_, after_call) = trial.handle_command(focus(AudioStream::Call, false), 8_510);
    assert!(after_call.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: 0x10,
        old_src: 0x13
    }));
    let _ = trial.on_bus_events(
        &radio.handle_rx(
            VipMessage::new(MSG_SOUND_SELECT_STATUS, &[1, 0x10, 0]),
            8_510,
        ),
        8_510,
    );
    assert!(trial
        .tick(8_511)
        .hal_events
        .contains(&HalEvent::TunerState {
            state: mzd_protocol::TunerState::Released,
            freq_khz: 0
        }));
}

#[test]
fn wave17c_stock_swc_0091_0093_and_vip_switch_flight_recorder_logging() {
    assert_eq!(map_vip_switch_msgid(0x008b), Some(CarKey::SwcVolDown));
    assert_eq!(map_vip_switch_msgid(0x008c), Some(CarKey::SwcVolUp));
    assert_eq!(map_vip_switch_msgid(0x008d), Some(CarKey::SwcTrackNext));
    assert_eq!(map_vip_switch_msgid(0x008e), Some(CarKey::SwcTrackPrev));
    assert_eq!(map_vip_switch_msgid(0x008f), Some(CarKey::Music));
    assert_eq!(map_vip_switch_msgid(0x0090), Some(CarKey::SwcMute));
    assert_eq!(map_vip_switch_msgid(0x0091), Some(CarKey::SwcVolDown));
    assert_eq!(map_vip_switch_msgid(0x0092), Some(CarKey::SwcTrackNext));
    assert_eq!(map_vip_switch_msgid(0x0093), Some(CarKey::SwcTrackPrev));

    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    for (ts, id, val) in [
        (1_000u64, 0x0092u16, 1u8),
        (1_050, 0x0092, 0),
        (1_100, 0x009c, 1),
        (1_150, 0x009c, 0),
    ] {
        let evs = link.handle_rx(VipMessage::new(id, &[val]), ts);
        let _ = eng.on_bus_events(&evs, ts);
    }
    let log = dump_flight_log(&mut eng, 1_200);
    assert!(
        log.contains("vip_sw 0x0092 key=Some(SwcTrackNext) pressed=true"),
        "{log}"
    );
    assert!(
        log.contains("vip_sw 0x0092 key=Some(SwcTrackNext) pressed=false"),
        "{log}"
    );
    assert!(log.contains("vip_sw 0x009c key=None pressed=true"), "{log}");
    assert!(
        log.contains("vip_sw 0x009c key=None pressed=false"),
        "{log}"
    );
}

fn assert_boot002_nav_and_voice_replay(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let b0 = eng.on_bus_events(&link.handle_rx(bose_019b_msg(0, 0, 0, 0, 8), 980), 980);
    assert!(!find_volume_ui(&b0.hal_events).unwrap().user_initiated);
    assert_eq!(eng.audio.media_volume(), 8);

    let _ = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(0, 0, 0, 0, 6), 31_073),
        31_073,
    );
    assert_eq!(eng.audio.media_volume(), 6);

    let (_, nav_on) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        47_546,
    );
    assert_eq!(nav_on.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
    assert_eq!(
        encode_hw_command(nav_on.bus_tx[0]).payload_slice(),
        &[0xa0, 0x4d, 0x02, 0x01]
    );

    let n_sync = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(1, 0, 0, 0, 30), 47_715),
        47_715,
    );
    let n_sync_ui = find_volume_ui(&n_sync.hal_events).unwrap();
    assert!(!n_sync_ui.user_initiated);
    assert_eq!(n_sync_ui.display_stream, AudioStream::Nav);
    assert_eq!((eng.audio.nav_volume(), eng.audio.media_volume()), (30, 6));

    let n_knob = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(1, 0, 0, 0, 17), 55_930),
        55_930,
    );
    let n_knob_ui = find_volume_ui(&n_knob.hal_events).unwrap();
    assert!(n_knob_ui.user_initiated);
    assert_eq!(
        (n_knob_ui.display_stream, n_knob_ui.level),
        (AudioStream::Nav, 17)
    );
    assert_eq!((eng.audio.nav_volume(), eng.audio.media_volume()), (17, 6));

    let (_, nav_off) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: false,
        },
        58_400,
    );
    assert_eq!(
        encode_hw_command(nav_off.bus_tx[0]).payload_slice(),
        &[0xa0, 0x4d, 0x01, 0x01]
    );
    let m_back = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(0, 0, 0, 0, 6), 58_508),
        58_508,
    );
    assert!(!find_volume_ui(&m_back.hal_events).unwrap().user_initiated);
    assert_eq!(eng.audio.media_volume(), 6);

    let _ = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Voice,
            active: true,
        },
        63_777,
    );
    let s_sync = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(0, 0, 1, 0, 16), 63_889),
        63_889,
    );
    assert!(!find_volume_ui(&s_sync.hal_events).unwrap().user_initiated);
    assert_eq!(
        (
            eng.audio.ringtone_volume(),
            eng.audio.call_volume(),
            eng.audio.media_volume()
        ),
        (16, 30, 6)
    );

    let s_knob = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(0, 0, 1, 0, 14), 69_819),
        69_819,
    );
    let s_knob_ui = find_volume_ui(&s_knob.hal_events).unwrap();
    assert!(s_knob_ui.user_initiated);
    assert_eq!(
        (s_knob_ui.display_stream, s_knob_ui.level),
        (AudioStream::Voice, 14)
    );
    assert_eq!(
        (
            eng.audio.ringtone_volume(),
            eng.audio.call_volume(),
            eng.audio.media_volume()
        ),
        (14, 30, 6)
    );
}

#[test]
fn wave19a_boot002_full_wire_replay_019b_and_0187_no_duck() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    let _ = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_VBS_READY, &[1]), 877),
        877,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            VipMessage::new(MSG_LAST_MODE_STATUS, &[0x00, 0x23, 0x03, 0x03, 0x00]),
            879,
        ),
        879,
    );
    for t in [879u64, 939, 999] {
        let _ = eng.tick(t);
    }
    assert!(eng.audio.tau_gate.is_routed());

    assert_boot002_nav_and_voice_replay(&mut link, &mut eng);

    let log = dump_flight_log(&mut eng, 70_000);
    for needle in [
        "tau_stream nav_int=true tx=0187:a04d0201",
        "tau_stream nav_int=false tx=0187:a04d0101",
        "tau_stream src=0x18<-0x10 tx=01b4:a0681810",
        "amp_vol stream=Nav vol=30 sw_mute=Some(false) flags=n1/b0/r0 ui=0 raw=ff1f00000000000000010000001e",
        "amp_vol stream=Nav vol=17 sw_mute=Some(false) flags=n1/b0/r0 ui=1 raw=ff1f000000000000000100000011",
        "amp_vol stream=Voice vol=16 sw_mute=Some(false) flags=n0/b0/r1 ui=0 raw=ff1f000000000000010000000010",
        "amp_vol stream=Voice vol=14 sw_mute=Some(false) flags=n0/b0/r1 ui=1 raw=ff1f00000000000001000000000e",
    ] {
        assert!(log.contains(needle), "missing `{needle}` in:\n{log}");
    }

    // Entertainment mute during active Voice arrives on 0x01aa (MSG_ENTERTAINMENT_MUTE_STATUS),
    // while Voice 0x019b frames continue reporting sw_mute=0 for the active prompt channel and
    // must preserve `music_muted == true` without popping a spurious HUD.
    let s_mute = eng.on_bus_events(
        &link.handle_rx(
            VipMessage::new(MSG_ENTERTAINMENT_MUTE_STATUS, &[0x02]),
            70_200,
        ),
        70_200,
    );
    let s_mute_ui = find_volume_ui(&s_mute.hal_events).unwrap();
    assert!(s_mute_ui.user_initiated && s_mute_ui.music_muted);
    assert_eq!(s_mute_ui.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(s_mute_ui.display_stream, AudioStream::Media);
    assert_eq!(s_mute_ui.latched_stream, AudioStream::Voice);

    let voice_echo = eng.on_bus_events(
        &link.handle_rx(bose_019b_msg(0, 0, 1, 0, 14), 70_240),
        70_240,
    );
    let voice_echo_ui = find_volume_ui(&voice_echo.hal_events).unwrap();
    assert!(!voice_echo_ui.user_initiated && voice_echo_ui.music_muted);
    assert!(eng.audio.is_music_muted());
}

fn assert_amp_status1_decode_cases() -> [u8; 10] {
    let live_bose = [0xff, 0x01, 0x01, 0x01, 0x01, 0x00, 0xff, 0x00, 0x00, 0x00];
    let decoded = AmpStatus1::decode(&live_bose).expect("live Bose 0x019C");
    assert_eq!(decoded.audiopilot, Some(true));
    assert_eq!(decoded.centerpoint, Some(true));
    assert_eq!(decoded.bose_amp, Some(true));
    assert_eq!(decoded.bass, Some(0));
    assert_eq!(decoded.treble, Some(-1));
    assert_eq!(decoded.balance, Some(0));
    assert_eq!(decoded.fade, Some(0));
    assert_eq!(decoded.speed_volume, Some(0));
    assert_eq!(decode_amp_status_1_bose(&live_bose), Some(true));

    let extremes = [
        0xff,
        0x01,
        0x00,
        0x01,
        0x00,
        (-6i8) as u8,
        6u8,
        (-8i8) as u8,
        8u8,
        7u8,
    ];
    let dec_ext = AmpStatus1::decode(&extremes).expect("extremes");
    assert_eq!(
        (
            dec_ext.bass,
            dec_ext.treble,
            dec_ext.balance,
            dec_ext.fade,
            dec_ext.speed_volume
        ),
        (Some(-6), Some(6), Some(-8), Some(8), Some(7))
    );

    let sna = [0xff, 0x01, 0xff, 0x02, 0xff, 0x7f, 0x80, 0x09, 0xf7, 0x08];
    assert!(!AmpStatus1::decode(&sna)
        .unwrap()
        .to_snapshot()
        .has_any_field());
    assert_eq!(AmpStatus1::decode(&[0xff, 0x01, 0x01]), None);
    live_bose
}

#[test]
fn wave24a_amp_status1_full_8field_bose_and_standard_decode_and_boot_eq_hydration() {
    let live_bose = assert_amp_status1_decode_cases();

    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let out1 = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &live_bose), 900),
        900,
    );
    assert!(out1.persistence.hw_prefs);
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
    assert!(out1.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Audio { bose_amp: true, eq, .. }
            if eq.get(&AudioEqParam::Treble) == Some(&-1)
                && eq.get(&AudioEqParam::Audiopilot) == Some(&1)
    )));

    let out2 = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &live_bose), 1_200),
        1_200,
    );
    assert!(!out2.persistence.hw_prefs);

    let std_frame = [
        0xff,
        0x01,
        0x00,
        0x00,
        0x00,
        2u8,
        (-2i8) as u8,
        3u8,
        (-3i8) as u8,
        5u8,
    ];
    let out3 = eng.on_bus_events(
        &link.handle_rx(VipMessage::new(MSG_AMP_STATUS_1, &std_frame), 1_500),
        1_500,
    );
    assert!(!eng.audio.is_bose());
    assert!(out3.persistence.hw_prefs);
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&2));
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

    let (alc_ack, alc_out) = eng.handle_command(
        HalCommand::SetEq {
            param: AudioEqParam::SpeedVolume,
            value: 5,
        },
        1_600,
    );
    assert_eq!(alc_ack.status, AckStatus::Ok);
    assert_eq!(
        alc_out.bus_tx,
        vec![HwBusCommand::TauEq {
            param: AudioEqParam::SpeedVolume,
            value: 5,
        }]
    );
    assert_eq!(
        encode_hw_command(alc_out.bus_tx[0]),
        VipMessage::new(MSG_AM_AUDIO_SETTINGS, &[0xa0, 0x34, 0x05])
    );
}

fn assert_volmgr_hydration_and_boot_burst(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    assert_eq!(
        encode_hw_command(HwBusCommand::TauGetPromptVolumes),
        VipMessage::new(MSG_AM_GET_VOL_MGR, &[0xff])
    );
    assert_eq!(
        encode_hw_command(HwBusCommand::TauSetPromptVolumes {
            bthf_vol: 25,
            ringtone_vol: 14,
            navi_vol: 99,
        }),
        VipMessage::new(MSG_AM_SET_VOL_MGR, &[25, 14, 63])
    );
    assert_eq!(decode_vol_mgr_status(&[22, 16]), None);
    assert_eq!(decode_vol_mgr_status(&[64, 16, 17]), None);
    assert_eq!(decode_vol_mgr_status(&[22, 0xff, 17]), None);
    assert_eq!(decode_vol_mgr_status(&[22, 16, 17]), Some((22, 16, 17)));

    assert!(!eng.audio.is_vol_mgr_hydrated());
    let (_, pre_cmd) = eng.handle_command(
        HalCommand::SetVolume {
            level: 21,
            stream: Some(AudioStream::Nav),
        },
        500,
    );
    assert!(pre_cmd
        .bus_tx
        .iter()
        .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })));

    let rx_245 = link.handle_rx(VipMessage::new(MSG_AM_VOL_MGR_STATUS, &[22, 16, 17]), 800);
    assert_eq!(
        rx_245,
        vec![HwBusEvent::PromptVolumes {
            bthf_vol: 22,
            ringtone_vol: 16,
            navi_vol: 17,
        }]
    );
    let hyd = eng.on_bus_events(&rx_245, 800);
    assert!(eng.audio.is_vol_mgr_hydrated());
    assert_eq!(
        (
            eng.audio.call_volume(),
            eng.audio.ringtone_volume(),
            eng.audio.nav_volume()
        ),
        (22, 16, 17)
    );
    assert!(hyd.bus_tx.is_empty());
    assert!(hyd.persistence.hw_prefs);
    assert!(hyd.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Audio {
            nav_volume: 17,
            call_volume: 22,
            ..
        }
    )));
    assert!(hyd.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VolumeUi(u)
            if !u.user_initiated && u.event_origin == VolumeEventOrigin::HardwareSync
    )));

    let hyd_dup = eng.on_bus_events(&rx_245, 900);
    assert!(!hyd_dup.persistence.hw_prefs && hyd_dup.bus_tx.is_empty());

    let boot_step = eng.on_bus_events(&link.handle_rx(bose_019b_msg(0, 0, 0, 0, 12), 950), 950);
    assert!(boot_step.bus_tx.is_empty());
    let boot_nav_step =
        eng.on_bus_events(&link.handle_rx(bose_019b_msg(1, 0, 0, 0, 0), 1_050), 1_050);
    assert!(boot_nav_step.bus_tx.is_empty());
    assert_eq!(eng.audio.nav_volume(), 17);
}

#[test]
fn wave24a_volmgr_0244_0245_0243_end_to_end_tau_source_of_truth() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_volmgr_hydration_and_boot_burst(&mut link, &mut eng);

    let nav_step = eng.on_bus_events(&link.handle_rx(bose_019b_msg(1, 0, 0, 0, 19), 2_000), 2_000);
    assert_eq!(
        nav_step.bus_tx,
        vec![HwBusCommand::TauSetPromptVolumes {
            bthf_vol: 22,
            ringtone_vol: 16,
            navi_vol: 19,
        }]
    );

    let voice_step =
        eng.on_bus_events(&link.handle_rx(bose_019b_msg(0, 0, 1, 0, 14), 3_000), 3_000);
    assert_eq!(
        voice_step.bus_tx,
        vec![HwBusCommand::TauSetPromptVolumes {
            bthf_vol: 22,
            ringtone_vol: 14,
            navi_vol: 19,
        }]
    );

    let (_, call_step) = eng.handle_command(
        HalCommand::SetVolume {
            level: 25,
            stream: Some(AudioStream::Call),
        },
        4_000,
    );
    assert!(call_step
        .bus_tx
        .contains(&HwBusCommand::TauSetPromptVolumes {
            bthf_vol: 25,
            ringtone_vol: 14,
            navi_vol: 19,
        }));

    let (_, media_step) = eng.handle_command(
        HalCommand::SetVolume {
            level: 12,
            stream: Some(AudioStream::Media),
        },
        5_000,
    );
    assert!(media_step
        .bus_tx
        .iter()
        .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })));

    let low_245 = link.handle_rx(VipMessage::new(MSG_AM_VOL_MGR_STATUS, &[2, 3, 1]), 6_000);
    let low_out = eng.on_bus_events(&low_245, 6_000);
    assert_eq!(
        (
            eng.audio.call_volume(),
            eng.audio.ringtone_volume(),
            eng.audio.nav_volume()
        ),
        (2, 3, 1)
    );
    assert!(low_out.bus_tx.is_empty());
}

#[test]
fn wave24a_gcc_c000_global_real_time_ds_deciseconds_and_sna_filter() {
    let ds1: u32 = 3_227_565_115;
    let ds2: u32 = 3_227_565_125;
    let mut p1 = [0x00, 0xc0, 0, 0, 0, 0, 0x07, 0x3a];
    p1[2..6].copy_from_slice(&ds1.to_le_bytes());
    let mut p2 = [0x00, 0xc0, 0, 0, 0, 0, 0x07, 0x3a];
    p2[2..6].copy_from_slice(&ds2.to_le_bytes());

    assert_eq!(
        GccTelemetryFrame::decode(&p1),
        Some(GccTelemetryFrame::RuntimeVoltage {
            global_real_time_ds: Some(ds1),
            power_mode_raw: 0x07,
            supply_voltage_mv: Some(14_500),
        })
    );

    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    assert_eq!(eng.last_global_real_time_ds(), None);

    let evs1 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &p1), 96_417);
    assert!(evs1.contains(&HwBusEvent::GlobalRealTimeDs(ds1)));
    let _ = eng.on_bus_events(&evs1, 96_417);
    assert_eq!(eng.last_global_real_time_ds(), Some((ds1, 96_417)));

    let evs2 = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &p2), 97_422);
    assert!(evs2.contains(&HwBusEvent::GlobalRealTimeDs(ds2)));
    let _ = eng.on_bus_events(&evs2, 97_422);
    assert_eq!(eng.last_global_real_time_ds(), Some((ds2, 97_422)));

    // SNA `0xFFFF_FFFF` decodes to `None` and NEVER overwrites prior valid timestamp.
    let sna_p = [0x00, 0xc0, 0xff, 0xff, 0xff, 0xff, 0x07, 0x3a];
    assert_eq!(
        GccTelemetryFrame::decode(&sna_p),
        Some(GccTelemetryFrame::RuntimeVoltage {
            global_real_time_ds: None,
            power_mode_raw: 0x07,
            supply_voltage_mv: Some(14_500),
        })
    );
    let evs_sna = link.handle_rx(VipMessage::new(MSG_GCC_TELEMETRY, &sna_p), 98_425);
    assert!(evs_sna
        .iter()
        .all(|e| !matches!(e, HwBusEvent::GlobalRealTimeDs(_))));
    let _ = eng.on_bus_events(&evs_sna, 98_425);
    assert_eq!(eng.last_global_real_time_ds(), Some((ds2, 97_422)));
}

#[test]
fn wave25b_tau_status_0195_sound_select_019d_and_query_01d5_wire_codec() {
    let q = encode_hw_command(HwBusCommand::TauQueryStatus);
    assert_eq!(
        (q.msg_id, q.payload_slice()),
        (MSG_GENERIC_VIP_POLL_REQ, &[0x95, 0x01][..])
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::TauQueryStatus),
        "01d5:9501"
    );

    let live_connected = [0x7f, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00];
    let snap = decode_tau_status(&live_connected).expect("live 0x0195");
    assert_eq!(
        snap,
        TauStatusSnapshot {
            tau_type: Some(0x00),
            dest_code: Some(0x01),
            xm_config: Some(0x01),
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            rses_connect: Some(0x00),
            aux_connect: Some(0x00),
            dab_config: Some(0x00),
            raw_len: 8,
            raw_payload: live_connected,
        }
    );
    assert!(snap.is_connected() && !snap.is_not_ready());

    let disc = decode_tau_status(&[0x7f, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00]).unwrap();
    assert_eq!(disc.connect_standby, Some(TAU_CONNECT_DISCONNECTED));
    assert!(disc.is_not_ready());
    let stby = decode_tau_status(&[0x08, TAU_CONNECT_STANDBY]).unwrap();
    assert_eq!(
        (stby.connect_standby, stby.tau_type),
        (Some(TAU_CONNECT_STANDBY), None)
    );
    assert!(stby.is_not_ready());

    assert_eq!(decode_tau_status(&[]), None);
    assert_eq!(decode_tau_status(&[0x00, 0x01]), None);
    assert_eq!(decode_tau_status(&[0x81, 0x01, 0x01]), None);
    assert_eq!(decode_tau_status(&[0x7f, 0x00, 0x01, 0x01]), None);

    let cmumedia = decode_sound_select_status(&[0x01, 0x10, 0x00, 0x00]).unwrap();
    assert_eq!(
        cmumedia,
        SoundSelectStatusSnapshot {
            active_src: 0x10,
            interrupt_idx: 0x00,
            ducking_state: Some(0x00),
            raw_len: 4,
            raw_payload: [0x01, 0x10, 0x00, 0x00],
        }
    );
    let navi_duck = decode_sound_select_status(&[0x01, 0x10, 0x01, 0x03]).unwrap();
    assert_eq!(
        (
            navi_duck.active_src,
            navi_duck.interrupt_idx,
            navi_duck.ducking_state
        ),
        (0x10, 0x01, Some(0x03))
    );
    // Pre-v70 3-byte 0x019D omits `ducking_state` while preserving `interrupt_idx` (incl. NAVI 0x01).
    let pre_v70_cmu = decode_sound_select_status(&[0x01, 0x10, 0x00]).unwrap();
    assert_eq!(
        pre_v70_cmu,
        SoundSelectStatusSnapshot {
            active_src: 0x10,
            interrupt_idx: 0x00,
            ducking_state: None,
            raw_len: 3,
            raw_payload: [0x01, 0x10, 0x00, 0x00],
        }
    );
    let pre_v70_navi = decode_sound_select_status(&[0x01, 0x10, 0x01]).unwrap();
    assert_eq!(
        (
            pre_v70_navi.active_src,
            pre_v70_navi.interrupt_idx,
            pre_v70_navi.ducking_state,
            pre_v70_navi.raw_len
        ),
        (0x10, 0x01, None, 3)
    );
    assert_eq!(decode_sound_select_status(&[0x01, 0x10]), None);
    assert_eq!(decode_sound_select_status(&[0x00, 0x10, 0x00, 0x00]), None);
    assert_eq!(decode_sound_select_status(&[0x81, 0x10, 0x00, 0x00]), None);

    let mut link = VipLinkState::new();
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_TAU_STATUS, &live_connected), 100),
        vec![HwBusEvent::TauStatus(snap)]
    );
    assert_eq!(
        link.handle_rx(
            roundtrip_wire(MSG_SOUND_SELECT_STATUS, &[0x01, 0x10, 0x00, 0x00]),
            120
        ),
        vec![HwBusEvent::SoundSelectStatus(cmumedia)]
    );
}

fn assert_hud_0124_0134_decode_cases() -> ([u8; 16], [u8; 14]) {
    let golden_0124: [u8; 16] = [
        0xff, 0x3f, 0x04, 0x02, 0x00, 0x02, 0x00, 0x00, 0x0e, 0x01, 0x01, 0x19, 0x03, 0x00, 0x01,
        0x00,
    ];
    let cfg = HecDispConfigFrame::decode(&golden_0124).expect("golden 0x0124");
    assert_eq!(
        (cfg.dist_unit_cfg, cfg.hud_equipped, cfg.hud_version_status),
        (Some(2), Some(true), Some(1))
    );

    let mut non_hud_0124 = golden_0124;
    non_hud_0124[3] = 0x01;
    non_hud_0124[9] = 0x00;
    non_hud_0124[14] = 0x00;
    let non_hud = HecDispConfigFrame::decode(&non_hud_0124).expect("non-HUD 0x0124");
    assert_eq!(
        (
            non_hud.dist_unit_cfg,
            non_hud.hud_equipped,
            non_hud.hud_version_status
        ),
        (Some(1), Some(false), Some(0))
    );

    let sparse_0124 = HecDispConfigFrame::decode(&[0x80, 0x01, 0x01]).expect("sparse 0x0124");
    assert_eq!(
        (
            sparse_0124.hud_equipped,
            sparse_0124.dist_unit_cfg,
            sparse_0124.hud_version_status
        ),
        (Some(true), None, None)
    );
    assert_eq!(HecDispConfigFrame::decode(&[0xff, 0x3f, 0x04, 0x02]), None);
    assert_eq!(HecDispConfigFrame::decode(&[0x80, 0x01, 0xff]), None);

    let golden_0134: [u8; 14] = [
        0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    ];
    let st = HecDispStatusFrame::decode(&golden_0134).expect("golden 0x0134");
    assert_eq!((st.hud_active, st.hud_type), (Some(true), Some(0)));

    let sparse_0134 = HecDispStatusFrame::decode(&[0x80, 0x06, 0x01, 0x02]).expect("sparse 0x0134");
    assert_eq!(
        (sparse_0134.hud_active, sparse_0134.hud_type),
        (Some(true), Some(2))
    );
    assert_eq!(HecDispStatusFrame::decode(&[0x01, 0x00]), None);
    assert_eq!(HecDispStatusFrame::decode(&[0xff, 0x1f, 0x00, 0x00]), None);
    (golden_0124, golden_0134)
}

#[test]
fn wave27_hud_0124_0134_rx_and_0132_0145_0156_tx_wire_codecs() {
    let (golden_0124, golden_0134) = assert_hud_0124_0134_decode_cases();

    let mut link = VipLinkState::new();
    let rx_124 = link.handle_rx(roundtrip_wire(MSG_HEC_DISP_CONFIG, &golden_0124), 500);
    assert_eq!(
        rx_124[0],
        HwBusEvent::HudEquipment {
            equipped: Some(true),
            active: None,
            hud_type: None,
            version_status: Some(1),
            dist_unit_cfg: Some(2),
        }
    );
    assert!(matches!(
        rx_124[1],
        HwBusEvent::EcoUpdate(d)
            if d.dist_unit_cfg == Some(2)
                && d.avg_fuel_rst_hec == Some(false)
                && d.cluster_avg_fuel_raw == Some(0x0319)
    ));
    let rx_134 = link.handle_rx(roundtrip_wire(MSG_HEC_DISP_STATUS, &golden_0134), 510);
    assert_eq!(
        rx_134[0],
        HwBusEvent::HudEquipment {
            equipped: None,
            active: Some(true),
            hud_type: Some(0),
            version_status: None,
            dist_unit_cfg: None,
        }
    );
    assert!(matches!(
        rx_134[1],
        HwBusEvent::EcoUpdate(d) if d.fuel_unit_cfg == Some(0)
    ));

    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::HudNaviSignal { state: 0x01 }),
        "0132:dd5801"
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::HudNavPrimary {
            dir_icon: 3,
            dist_x10: 0x0138,
            dist_unit: 2,
            speed_limit: 55,
            speed_unit: 1,
            sync_bit: 1,
        }),
        "0145:de5e0338010237000101"
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::HudNavStreetPage {
            page_info: 0x39,
            sync_bit: 1,
            chars: [
                b'M' as u16,
                b'a' as u16,
                b'i' as u16,
                b'n' as u16,
                b' ' as u16
            ],
        }),
        "0145:de5f39014d00610069006e002000"
    );
    assert_eq!(
        format_hw_command_wire_hex(HwBusCommand::HudClearLanes),
        "0156:fe620000000000000000"
    );
}

#[test]
fn pre_v70_short_019b_auto_detect_and_slot11_permanent_lockout() {
    let mut link = VipLinkState::new();

    // 1. Pre-v70 13-byte `FF 0F` (`mask=0x07FF`): 10 valid `0/1` flags + slot 10 active volume.
    let short_media = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5];
    let evs = link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &short_media), 100);
    assert_eq!(evs.len(), 1);
    let HwBusEvent::AmpStatus2(snap) = evs[0] else {
        panic!("expected AmpStatus2, got {evs:?}");
    };
    assert_eq!(snap.volume, Some(5));
    assert_eq!(snap.bthf_vol_active, Some(false));
    assert_eq!(snap.raw_slice(), &short_media);

    // 2. Active-group switch (`Media 2 -> BTHF 30 -> Media 2`) tracks slot 10 cleanly.
    let short_call = [0xff, 0x0f, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 30];
    let call_evs = link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &short_call), 200);
    let HwBusEvent::AmpStatus2(call_snap) = call_evs[0] else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(call_snap.bthf_vol_active, Some(true));
    assert_eq!(call_snap.volume, Some(30));

    // 3. Fail closed when any of the 10 flag slots is SNA (`> 1`), volume > 63, or len != 13.
    let bad_flag = [0xff, 0x0f, 0, 0, 0, 0xff, 0, 0, 0, 0, 0, 0, 12];
    let HwBusEvent::AmpStatus2(bad_flag_snap) =
        link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bad_flag), 250)[0]
    else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(bad_flag_snap.volume, None);

    let bad_vol = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 64];
    let HwBusEvent::AmpStatus2(bad_vol_snap) =
        link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &bad_vol), 260)[0]
    else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(bad_vol_snap.volume, None);

    let wrong_len = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12, 0];
    let HwBusEvent::AmpStatus2(wrong_len_snap) =
        link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &wrong_len), 270)[0]
    else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(wrong_len_snap.volume, None);

    // 4. Observing ANY frame with bit 11 set (even sparse `[0x80, 0x10, 0xff]` SNA) permanently
    //    locks out slot-10 volume decode for the rest of the session!
    let _ = link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &[0x80, 0x10, 0xff]), 300);
    let after_lockout = link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &short_media), 400);
    let HwBusEvent::AmpStatus2(locked_snap) = after_lockout[0] else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(locked_snap.volume, None);
    assert_eq!(locked_snap.sw_mute, Some(false));

    // Standard 14-byte `FF 1F` continues decoding slot 11 volume normally after lockout.
    let full_v74 = [0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 21];
    let HwBusEvent::AmpStatus2(v74_snap) =
        link.handle_rx(roundtrip_wire(MSG_AMP_STATUS_2, &full_v74), 500)[0]
    else {
        panic!("expected AmpStatus2");
    };
    assert_eq!(v74_snap.volume, Some(21));
}
