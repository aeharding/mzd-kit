// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::lvds_uart::{encode_brightness_cmd, LVDS_COLD_WAKE_FRAMES};
use mzd_protocol::{
    AckStatus, HalCommand, HalEvent, IgnitionState, InterlockBlock, MzdFlags, ReverseSource,
    ShutdownReason, VolumeEventOrigin, GUEST_CAP_REVERSE_RENDER,
};
use mzdd_core::engine::{DrmFailoverMode, EngineConfig, MzdCoreEngine};
use mzdd_core::power::{PowerPhase, ACC_OFF_DEBOUNCE_MS};
use mzdd_core::reverse::DualSourceReverse;
use std::sync::Arc;

fn find_volume_ui(events: &[HalEvent]) -> Option<VolumeUiEvent> {
    events.iter().find_map(|e| match e {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    })
}

fn roundtrip_msg(msg: VipMessage) -> VipMessage {
    let raw = msg.encode();
    match VipFrame::decode(&raw) {
        VipFrame::Data(m) => m,
        other => panic!("expected valid 20B VIP frame, got {other:?}"),
    }
}

#[test]
fn vip_frame_codec_command_encoder_and_switch_map() {
    let msg = encode_hw_command(HwBusCommand::CameraPower(true));
    assert_eq!(msg.msg_id, MSG_CAM_PWR_EN);
    assert_eq!(msg.payload_slice(), b"1");
    let wire = msg.encode();
    assert_eq!(VipFrame::decode(&wire), VipFrame::Data(msg));
    let mut bad = wire;
    bad[19] ^= 0x01;
    assert_eq!(VipFrame::decode(&bad), VipFrame::InvalidChecksum);

    let eq = encode_hw_command(HwBusCommand::TauEq {
        param: AudioEqParam::Bass,
        value: 2,
    });
    assert_eq!(eq.msg_id, MSG_AM_AUDIO_SETTINGS);
    assert_eq!(eq.payload_slice(), &[0xa0, 0x2c, 2]);

    assert_eq!(map_vip_switch_msgid(0x00b3), Some(CarKey::Back));
    assert_eq!(map_vip_switch_msgid(0x00a8), Some(CarKey::Nav));
    assert_eq!(map_vip_switch_msgid(0x0095), None);
}

#[test]
fn vip_startup_handshake_atod_channel3_poll_and_framer_ack_cycle() {
    let mut framer = VipSpiFramer::new();
    framer.enqueue_startup_handshake();
    assert_eq!(framer.tx_queue_len(), 6);
    assert!(!framer.is_link_ready());

    let expected: [(u16, &[u8]); 6] = [
        (MSG_HB_RESP, &[]),
        (MSG_POWER_HOLD, b"1"),
        (MSG_MAP_NORMAL_MODE, b"1"),
        (MSG_MAP_POWERDOWN_READY, b"0"),
        (MSG_SYS_HELLO, &[]),
        (MSG_SPI_COMM_READY, &[]),
    ];
    for (exp_id, exp_payload) in expected {
        let (tx, sent_data) = framer.next_tx_frame();
        assert!(sent_data);
        assert_eq!(
            VipFrame::decode(&tx),
            VipFrame::Data(VipMessage::new(exp_id, exp_payload))
        );
        assert_eq!(framer.on_rx_frame(&FRAME_IDLE, sent_data), VipFrame::Idle);

        let (tx2, sent2) = framer.next_tx_frame();
        assert!(!sent2);
        assert_eq!(tx2, FRAME_IDLE);
        assert_eq!(framer.on_rx_frame(&FRAME_ACK, sent2), VipFrame::Ack);
        assert!(framer.is_link_ready());
    }
    assert_eq!(framer.tx_queue_len(), 0);

    let atod_req = VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]);
    assert_eq!(atod_req.payload_slice(), &[ATOD_BATTERY_CHANNEL]);
    framer.enqueue(atod_req);
    let (tx_atod, sent_atod) = framer.next_tx_frame();
    assert!(sent_atod);
    assert_eq!(VipFrame::decode(&tx_atod), VipFrame::Data(atod_req));

    let rx_atod_msg = VipMessage::new(MSG_ATOD_RESPONSE_1, &741u16.to_le_bytes());
    let decoded = framer.on_rx_frame(&rx_atod_msg.encode(), sent_atod);
    assert_eq!(decoded, VipFrame::Data(rx_atod_msg));
    let (ack_wire, ack_sent_data) = framer.next_tx_frame();
    assert!(!ack_sent_data);
    assert_eq!(ack_wire, FRAME_ACK);

    let mut link = VipLinkState::new();
    let evs = link.handle_rx(rx_atod_msg, 5_000);
    assert_eq!(evs, vec![HwBusEvent::BatteryMv(13_796)]);

    let ign_off = VipMessage::new(MSG_CAN_IGNITION, &[0x00]);
    assert_eq!(
        link.handle_rx(ign_off, 5_100),
        vec![HwBusEvent::IgnitionChanged(IgnitionState::Off)]
    );
}

fn assert_cold_boot_handshake_and_acc_only(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let mut framer = VipSpiFramer::new();
    framer.enqueue_startup_handshake();
    for _ in 0..6 {
        let (_tx, sent) = framer.next_tx_frame();
        assert!(sent);
        let _ = framer.on_rx_frame(&FRAME_IDLE, true);
        let (_tx2, sent2) = framer.next_tx_frame();
        assert!(!sent2);
        assert_eq!(framer.on_rx_frame(&FRAME_ACK, false), VipFrame::Ack);
    }
    assert!(framer.is_link_ready());

    let trace_boot = [
        (50u64, VipMessage::empty(MSG_SYS_HELLO).encode()),
        (60u64, VipMessage::empty(MSG_VBS_READY).encode()),
        (
            80u64,
            VipMessage::new(MSG_ATOD_RESPONSE_1, &741u16.to_le_bytes()).encode(),
        ),
        (90u64, VipMessage::new(MSG_CAN_IGNITION, &[0x00]).encode()),
    ];
    let mut last_lc = None;
    for (ts, wire) in trace_boot {
        let VipFrame::Data(msg) = VipFrame::decode(&wire) else {
            panic!("expected valid VIP wire frame");
        };
        let evs = link.handle_rx(msg, ts);
        let out = eng.on_bus_events(&evs, ts);
        for e in out.hal_events {
            if matches!(e, HalEvent::Lifecycle { .. }) {
                last_lc = Some(e);
            }
        }
    }
    assert!(eng.snapshot(95).is_hal_ready());
    assert!(eng.snapshot(95).is_acc_on());
    assert!(!eng.power.is_quiescing());
    assert!(matches!(
        last_lc,
        Some(HalEvent::Lifecycle {
            can_reboot_stock: true,
            can_uninstall: true,
            interlock_block: InterlockBlock::None,
            ..
        })
    ));
}

fn assert_bose_019b_boot_burst_and_nav_latch(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let amp1 = VipMessage::new(MSG_AMP_STATUS_1, &[0x04, 0x01]);
    let _ = eng.on_bus_events(&link.handle_rx(amp1, 95), 95);
    assert!(eng.audio.is_bose());

    let burst1 = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x10, 24]);
    let burst2 = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x10, 26]);
    let out_b1 = eng.on_bus_events(&link.handle_rx(burst1, 100), 100);
    let out_b2 = eng.on_bus_events(&link.handle_rx(burst2, 240), 240);
    for out in [&out_b1, &out_b2] {
        let ui = find_volume_ui(&out.hal_events).expect("VolumeUiEvent emitted");
        assert!(!ui.user_initiated);
        assert_eq!(ui.event_origin, VolumeEventOrigin::HardwareSync);
    }
    assert_eq!(eng.audio.media_volume(), 26);

    let nav_echo = VipMessage::new(MSG_AMP_STATUS_2, &[0x80, 0x11, 0x01, 28]);
    let out_nav = eng.on_bus_events(&link.handle_rx(nav_echo, 2_000), 2_000);
    let nav_ui = find_volume_ui(&out_nav.hal_events).expect("nav echo VolumeUi");
    assert!(!nav_ui.user_initiated);
    assert_eq!(nav_ui.display_stream, AudioStream::Nav);

    let knob_cw = VipMessage::new(MSG_VOLUME_ROTARY_CW, &[2]);
    let out_knob = eng.on_bus_events(&link.handle_rx(knob_cw, 2_055), 2_055);
    assert!(out_knob.input_events.is_empty());
    let knob_ui = find_volume_ui(&out_knob.hal_events).expect("knob VolumeUi");
    assert!(knob_ui.user_initiated);
    assert_eq!(knob_ui.event_origin, VolumeEventOrigin::UserKnob);
    assert_eq!(knob_ui.display_stream, AudioStream::Nav);
    assert_eq!(knob_ui.latched_stream, AudioStream::Nav);
    assert_eq!(knob_ui.level, 30);

    let swc_mute = VipMessage::new(0x0090, &[1]);
    let out_mute = eng.on_bus_events(&link.handle_rx(swc_mute, 2_100), 2_100);
    assert!(out_mute.input_events.is_empty());
    let mute_ui = find_volume_ui(&out_mute.hal_events).expect("mute VolumeUi");
    assert!(mute_ui.user_initiated);
    assert_eq!(mute_ui.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(mute_ui.display_stream, AudioStream::Media);
    assert_eq!(mute_ui.latched_stream, AudioStream::Nav);
    assert!(mute_ui.music_muted);
}

#[test]
fn replay_cold_boot_handshake_acc_only_0x00e2_and_bose_0x019b_boot_burst_deglitching() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            stock_backup_verified: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_cold_boot_handshake_and_acc_only(&mut link, &mut eng);
    assert_bose_019b_boot_burst_and_nav_latch(&mut link, &mut eng);

    let gpio_rev = VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 1]);
    let _ = eng.on_bus_events(&link.handle_rx(gpio_rev, 3_000), 3_000);
    assert!(!eng.snapshot(3_100).is_reverse());
    let out_rev = eng.tick(3_180);
    assert!(eng.snapshot(3_180).is_reverse());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    assert!(out_rev.bus_tx.contains(&HwBusCommand::CameraPower(true)));

    let gpio_fwd = VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 0]);
    let _ = eng.on_bus_events(&link.handle_rx(gpio_fwd, 3_500), 3_500);
    assert!(!eng.snapshot(3_500).is_reverse());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    assert!(link
        .handle_rx(VipMessage::new(MSG_SYS_POWER_STATE, &[0x02]), 3_900)
        .is_empty());
    assert!(link
        .handle_rx(VipMessage::new(MSG_POWER_MODE, &[0x02]), 3_950)
        .is_empty());
    assert!(eng.snapshot(3_950).is_acc_on());
    let _ = eng.on_gpio106_acc(false, 4_000);
    assert!(!eng.snapshot(4_000).is_acc_on());
    assert!(!eng.power.is_quiescing());
    let _ = eng.tick(4_000 + ACC_OFF_DEBOUNCE_MS - 1);
    assert!(!eng.power.is_quiescing());
    let out_acc = eng.tick(4_000 + ACC_OFF_DEBOUNCE_MS);
    assert!(eng.power.is_quiescing());
    assert!(out_acc
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));
}

fn assert_golden_handshake_and_lvds_wake(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    link.enqueue_startup_handshake();
    let expected_tx = [
        "3000000000000000000000000000000000000030",
        "4300013100000000000000000000000000000075",
        "5000013100000000000000000000000000000082",
        "5100013000000000000000000000000000000082",
        "0200000000000000000000000000000000000002",
        "6001000000000000000000000000000000000061",
    ];
    for exp in expected_tx {
        let msg = link.next_tx_frame().expect("handshake frame");
        assert_eq!(encode_hex(&msg.encode()), exp);
    }

    for (ts, hex) in [
        (930u64, "0200000000000000000000000000000000000002"),
        (940, "c0000801000100010001000000000000000000cc"),
        (945, "e2000100000000000000000000000000000000e3"),
        (1_010, "750104020fffff00000000000000000000000089"),
    ] {
        let _ = eng.on_bus_events(&link.handle_rx(parse_vip_hex(hex), ts), ts);
    }
    assert!(eng.snapshot(1_010).is_acc_on());
    assert_eq!(eng.power.ignition, IgnitionState::Off);
    assert!(!eng.power.is_quiescing());

    assert_eq!(eng.effective_lvds_pwm(), 0);
    assert!(!eng.is_display_modeset_ready());
    let _ = eng.on_guest_count_changed(1, 1_600);
    let (_, ready_out) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(1001),
        1,
        1_605,
    );
    assert!(eng.is_guest_ready());
    assert!(eng.is_display_modeset_ready());
    assert_eq!(ready_out.healthy_file_state, Some(true));
    assert!(ready_out.lvds_wake_requested);
    assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[0]), "7980950100");
    assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[1]), "7990950100");
    assert_eq!(encode_hex(LVDS_COLD_WAKE_FRAMES[2]), "799006014f");
    assert_eq!(
        encode_hex(LVDS_COLD_WAKE_FRAMES[3]),
        "7904000601010102000088"
    );
    assert_eq!(
        encode_hex(&encode_brightness_cmd(5000)),
        "7904000601010200881322"
    );
}

fn assert_golden_bose_boot_and_atod(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let b1 = eng.on_bus_events(
        &link.handle_rx(
            parse_vip_hex("9b0104821000090000000000000000000000003b"),
            1_728,
        ),
        1_728,
    );
    let ui1 = find_volume_ui(&b1.hal_events).unwrap();
    assert!(!ui1.user_initiated);
    assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(ui1.level, 9);
    assert!(!ui1.music_muted);

    let b2 = eng.on_bus_events(
        &link.handle_rx(
            parse_vip_hex("9b0104821001090000000000000000000000003c"),
            1_776,
        ),
        1_776,
    );
    let ui2 = find_volume_ui(&b2.hal_events).unwrap();
    assert!(!ui2.user_initiated);
    assert_eq!(ui2.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(ui2.level, 9);
    // `0x019b` `sw_mute=1` (boot/crank flag) must NEVER flip UI mute (#52); `0x01aa` drives mute!
    assert!(!ui2.music_muted);

    let atod_req = VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]);
    assert_eq!(
        encode_hex(&atod_req.encode()),
        "8000010300000000000000000000000000000084"
    );
    let atod_out = eng.on_bus_events(
        &link.handle_rx(
            parse_vip_hex("8100028302000000000000000000000000000008"),
            2_015,
        ),
        2_015,
    );
    assert_eq!(eng.snapshot(2_015).battery_mv, 11_996);
    assert!(atod_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Lifecycle {
            interlock_block: InterlockBlock::None,
            ..
        }
    )));

    let _ = eng.on_bus_events(
        &link.handle_rx(
            parse_vip_hex("39000475e5000000000000000000000000000097"),
            3_530,
        ),
        3_530,
    );
    let t10 = eng.tick(10_000);
    assert!(eng.snapshot(10_000).is_acc_on());
    assert!(!eng.power.is_quiescing());
    assert!(t10.bus_tx.contains(&HwBusCommand::CameraPower(true)));
}

fn assert_golden_bose_nav_and_mute(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let n1 = eng.on_bus_events(
        &link.handle_rx(
            VipMessage::new(
                MSG_AMP_STATUS_2,
                &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 22],
            ),
            11_000,
        ),
        11_000,
    );
    let n1_ui = find_volume_ui(&n1.hal_events).unwrap();
    assert!(!n1_ui.user_initiated);
    assert_eq!(n1_ui.latched_stream, AudioStream::Nav);

    let n2 = eng.on_bus_events(
        &link.handle_rx(
            VipMessage::new(
                MSG_AMP_STATUS_2,
                &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 25],
            ),
            11_060,
        ),
        11_060,
    );
    let n2_ui = find_volume_ui(&n2.hal_events).unwrap();
    assert!(n2_ui.user_initiated);
    assert_eq!(n2_ui.display_stream, AudioStream::Nav);
    assert_eq!(n2_ui.latched_stream, AudioStream::Nav);
    assert_eq!(n2_ui.level, 25);

    let pe = eng.on_bus_events(
        &link.handle_rx(
            VipMessage::new(
                MSG_AMP_STATUS_2,
                &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 14],
            ),
            12_240,
        ),
        12_240,
    );
    let pe_ui = find_volume_ui(&pe.hal_events).unwrap();
    assert!(!pe_ui.user_initiated);
    assert_eq!(pe_ui.display_stream, AudioStream::Nav);
    assert_eq!(pe_ui.latched_stream, AudioStream::Nav);
    assert_eq!(eng.audio.media_volume(), 14);

    let mu = eng.on_bus_events(
        &link.handle_rx(
            parse_vip_hex("aa010102000000000000000000000000000000ae"),
            12_400,
        ),
        12_400,
    );
    let mu_ui = find_volume_ui(&mu.hal_events).unwrap();
    assert!(mu_ui.music_muted);
    assert_eq!(mu_ui.latched_stream, AudioStream::Nav);
    assert_eq!(mu_ui.display_stream, AudioStream::Media);
}

fn assert_golden_reverse_and_acc_quiesce(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let rev_in = eng.on_gpio43_edge(true, 15_000);
    assert!(eng.snapshot(15_000).is_reverse());
    assert!(rev_in.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Reverse {
            engaged: true,
            source: ReverseSource::Gpio
        }
    )));
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    let crash_out = eng.on_peer_disconnected(1, true, false, 0, 16_000);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    assert_eq!(crash_out.healthy_file_state, Some(false));

    let _ = eng.on_guest_count_changed(1, 17_490);
    let _ = eng.tick(17_755);
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
    let (_, respawn_out) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(1002),
        2,
        17_760,
    );
    assert_eq!(respawn_out.healthy_file_state, Some(true));
    assert!(eng.snapshot(17_760).is_reverse());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    let _ = eng.on_gpio43_edge(false, 19_000);
    assert!(!eng.snapshot(19_000).is_reverse());
    assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

    let priv_can_evs = link.handle_rx(
        parse_vip_hex("4400020200000000000000000000000000000048"),
        19_980,
    );
    assert_eq!(
        priv_can_evs,
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PrivateCanStatus {
                state: 0x02,
                aux: 0x00,
            }
        )]
    );
    let _ = eng.on_bus_events(&priv_can_evs, 19_980);
    let pub_can_evs = link.handle_rx(
        parse_vip_hex("4100020200000000000000000000000000000045"),
        19_990,
    );
    assert_eq!(
        pub_can_evs,
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PublicCanStatus {
                state: 0x02,
                aux: 0x00,
            }
        )]
    );
    let _ = eng.on_bus_events(&pub_can_evs, 19_990);
    assert!(eng.snapshot(19_990).is_acc_on());
    assert!(!eng.power.is_quiescing());

    let _ = eng.on_gpio106_acc(false, 20_000);
    assert!(!eng.snapshot(20_020).is_acc_on());
    let q_out = eng.tick(26_000);
    assert!(eng.power.is_quiescing());
    assert!(q_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::ShutdownRequested { .. })));

    let _ = eng.on_gpio106_acc(true, 26_100);
    assert!(eng.snapshot(26_100).is_acc_on());
    assert!(!eng.power.is_quiescing());
}

#[test]
fn replay_sanitized_mazda3_gen1_golden_silicon_trace() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            stock_backup_verified: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert_golden_handshake_and_lvds_wake(&mut link, &mut eng);
    assert_golden_bose_boot_and_atod(&mut link, &mut eng);
    assert_golden_bose_nav_and_mute(&mut link, &mut eng);
    assert_golden_reverse_and_acc_quiesce(&mut link, &mut eng);
}

fn assert_post_drive_tau_and_mute_sequence(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_msg(VipMessage::empty(MSG_VBS_READY)), 200),
        200,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(
                MSG_LAST_MODE_STATUS,
                &[0x01, 0x03, 0x03, 0x03, 0x03],
            )),
            220,
        ),
        220,
    );
    let mut tx_ids = Vec::new();
    for t in [250u64, 310, 370] {
        let route_out = eng.tick(t);
        tx_ids.extend(
            route_out
                .bus_tx
                .iter()
                .map(|c| encode_hw_command(*c).msg_id),
        );
    }
    assert!(tx_ids.contains(&MSG_AM_SOURCE_SELECT));
    assert!(tx_ids.contains(&MSG_AM_SET_LAST_MODE));
    assert!(eng.audio.tau_gate.is_routed());

    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(MSG_AMP_STATUS_2, &[0x82, 0x10, 0x00, 18])),
            300,
        ),
        300,
    );
    let _ = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        1_000,
    );
    let _ = eng.handle_command(HalCommand::SetVolumeHudHold { active: true }, 1_020);
    let _ = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: false,
        },
        1_050,
    );
    let mute_out = eng.on_bus_events(
        &link.handle_rx(roundtrip_msg(VipMessage::new(0x0090, &[1])), 1_100),
        1_100,
    );
    let mute_ui = find_volume_ui(&mute_out.hal_events).expect("SwcMute VolumeUi");
    assert_eq!(mute_ui.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(mute_ui.display_stream, AudioStream::Media);
    assert_eq!(mute_ui.latched_stream, AudioStream::Nav);
    assert!(mute_ui.music_muted);

    let (_, hold_rel) = eng.handle_command(HalCommand::SetVolumeHudHold { active: false }, 1_200);
    let nav_off_frames: Vec<VipMessage> = hold_rel
        .bus_tx
        .iter()
        .map(|c| encode_hw_command(*c))
        .collect();
    assert!(nav_off_frames.contains(&VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[VBS_CMD_PREFIX, 0x4d, 0x01, 0x01],
    )));

    let cw_out = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(MSG_VOLUME_ROTARY_CW, &[1])),
            4_000,
        ),
        4_000,
    );
    let cw_frames: Vec<VipMessage> = cw_out
        .bus_tx
        .iter()
        .map(|c| encode_hw_command(*c))
        .collect();
    assert!(cw_frames.contains(&VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[VBS_CMD_PREFIX, 0x24, 0x01, 0x01],
    )));
    assert!(cw_frames.contains(&VipMessage::new(
        MSG_AM_VOLUME_MUTE,
        &[VBS_CMD_PREFIX, 0x25, 19],
    )));
    assert!(!eng.audio.is_music_muted());
}

fn assert_post_drive_power_hold_and_reverse_defer(
    link: &mut VipLinkState,
    eng: &mut MzdCoreEngine,
) {
    let (ack_h, _) = eng.handle_command(HalCommand::PowerHold { hold: true }, 5_000);
    assert_eq!(ack_h.status, AckStatus::Ok);
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(MSG_ATOD_RESPONSE_1, &680u16.to_le_bytes())),
            6_000,
        ),
        6_000,
    );
    assert!(eng.tick(80_000).hal_events.is_empty());
    assert_eq!(eng.power.power_phase(), PowerPhase::Running);
    assert_eq!(eng.snapshot(80_000).power_phase, PowerPhase::Running as u8);

    let _ = eng.on_gpio106_acc(false, 85_000);
    assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);
    let _ = eng.tick(88_000);
    assert_eq!(eng.power.power_phase(), PowerPhase::PowerHold);
    assert_eq!(
        eng.snapshot(88_000).power_phase,
        PowerPhase::PowerHold as u8
    );

    for (ts, raw) in [(89_000u64, 634u16), (90_000, 0xffff), (91_000, 643)] {
        let _ = eng.on_bus_events(
            &link.handle_rx(
                roundtrip_msg(VipMessage::new(MSG_ATOD_RESPONSE_1, &raw.to_le_bytes())),
                ts,
            ),
            ts,
        );
    }
    assert_eq!(eng.power.power_phase(), PowerPhase::PowerHold);
    assert!(eng.snapshot(89_000).is_battery_fresh());
    assert_eq!(eng.power.low_voltage_streak(), 1);

    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 1])),
            91_500,
        ),
        91_500,
    );
    let _ = eng.tick(91_680);
    assert!(eng.snapshot(91_680).is_reverse());

    let ss_out = eng.on_bus_events(
        &link.handle_rx(roundtrip_msg(VipMessage::empty(MSG_SAFE_SHUTDOWN)), 91_800),
        91_800,
    );
    assert!(ss_out
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::ShutdownRequested { .. })));
    let (ack_deny, _) = eng.handle_command(HalCommand::PowerHold { hold: false }, 91_850);
    assert_eq!(ack_deny.status, AckStatus::InhibitedByReverse);

    let rev_exit = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_msg(VipMessage::new(MSG_GPIO_STATUS, &[0, 1, 0, 0])),
            92_000,
        ),
        92_000,
    );
    assert!(rev_exit.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::ShutdownRequested {
            reason: ShutdownReason::LowVoltage,
            ..
        }
    )));
    assert_eq!(eng.power.power_phase(), PowerPhase::Quiescing);
    assert_eq!(
        eng.snapshot(92_000).power_phase,
        PowerPhase::Quiescing as u8
    );

    let (ack_pd, pd_out) = eng.handle_command(HalCommand::PowerdownReady, 92_050);
    assert_eq!(ack_pd.status, AckStatus::Ok);
    let pd_frames: Vec<VipMessage> = pd_out
        .bus_tx
        .iter()
        .map(|c| encode_hw_command(*c))
        .collect();
    assert!(pd_frames.contains(&VipMessage::ascii_bool(MSG_MAP_POWERDOWN_READY, true)));
    assert!(pd_frames.contains(&VipMessage::ascii_bool(MSG_POWER_HOLD, false)));
    assert_eq!(eng.power.power_phase(), PowerPhase::PoweringDown);
    assert_eq!(
        eng.snapshot(92_050).power_phase,
        PowerPhase::PoweringDown as u8
    );
    assert!(!eng.snapshot(92_050).is_power_hold_active());
}

#[test]
fn replay_real_car_vip_post_drive_battery_reverse_and_bose_mute_unmute_trace() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            bose_amp: true,
            stock_backup_verified: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_guest_count_changed(1, 50);
    let (ack_r, _) = eng.handle_command_from_peer(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        Some(2001),
        1,
        100,
    );
    assert_eq!(ack_r.status, AckStatus::Ok);
    assert_post_drive_tau_and_mute_sequence(&mut link, &mut eng);
    assert_post_drive_power_hold_and_reverse_defer(&mut link, &mut eng);
}

#[test]
fn vip_0x0100_wheel_speed_decodes_real_car_standstill_moving_and_rejects_sna() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            stock_backup_verified: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_SYS_HELLO, &[]), 100),
        100,
    );
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_ATOD_RESPONSE_1, &700u16.to_le_bytes()),
            120,
        ),
        120,
    );

    let standstill = [0x0f, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27, 0x10, 0x27];
    let ws0 = WheelSpeedFrame::decode(&standstill).expect("standstill 0x0100");
    assert_eq!(
        (
            ws0.front_left_kph_x100,
            ws0.front_right_kph_x100,
            ws0.rear_left_kph_x100,
            ws0.rear_right_kph_x100,
            ws0.speed_kph_x10(),
        ),
        (Some(0), Some(0), Some(0), Some(0), 0)
    );
    let ev0 = link.handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &standstill), 200);
    assert_eq!(
        ev0,
        vec![HwBusEvent::WheelSpeed {
            speed_kph_x10: 0,
            gear: VehicleGear::Unknown,
        }]
    );
    let _ = eng.on_bus_events(&ev0, 200);
    assert_eq!(eng.snapshot(200).speed_kph_x10, 0);
    assert_eq!(
        eng.handle_command(HalCommand::RebootStock, 200).0.status,
        AckStatus::Ok
    );

    let slow = [0x0f, 0xc3, 0x29, 0xb6, 0x29, 0xc6, 0x29, 0xb4, 0x29];
    let ws_slow = WheelSpeedFrame::decode(&slow).expect("slow 0x0100");
    assert_eq!(
        (
            ws_slow.front_left_kph_x100,
            ws_slow.front_right_kph_x100,
            ws_slow.rear_left_kph_x100,
            ws_slow.rear_right_kph_x100,
            ws_slow.speed_kph_x10(),
        ),
        (Some(691), Some(678), Some(694), Some(676), 69)
    );

    let fast = [0x0f, 0xab, 0x32, 0xaa, 0x32, 0x8a, 0x32, 0x9b, 0x32];
    let ws_fast = WheelSpeedFrame::decode(&fast).expect("fast 0x0100");
    assert_eq!(
        (ws_fast.front_left_kph_x100, ws_fast.speed_kph_x10()),
        (Some(2_971), 296)
    );
    let out_fast = eng.on_bus_events(
        &link.handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &fast), 300),
        300,
    );
    assert_eq!(eng.snapshot(300).speed_kph_x10, 296);
    assert!(out_fast.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Lifecycle {
            can_reboot_stock: false,
            interlock_block: InterlockBlock::NotParked,
            ..
        }
    )));
    assert_eq!(
        eng.handle_command(HalCommand::RebootStock, 300).0.status,
        AckStatus::BlockedByInterlock
    );

    let all_sna = [0x0f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    assert_eq!(WheelSpeedFrame::decode(&all_sna), None);
    assert!(link
        .handle_rx(roundtrip_wire(MSG_WHEEL_SPEED, &all_sna), 400)
        .is_empty());
    assert_eq!(WheelSpeedFrame::decode(&[0x01, 0x0f, 0x27]), None);
    assert_eq!(WheelSpeedFrame::decode(&[0x0f, 0x10, 0x27]), None);

    let partial = [0x03, 0xff, 0xff, 0x64, 0x2b];
    let ws_part = WheelSpeedFrame::decode(&partial).expect("partial 0x0100");
    assert_eq!(
        (
            ws_part.front_left_kph_x100,
            ws_part.front_right_kph_x100,
            ws_part.speed_kph_x10()
        ),
        (None, Some(1_108), 111)
    );
}

fn assert_0118_day_night_and_reverse_latch(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let e0_day_evs = link.handle_rx(roundtrip_wire(MSG_CAN_DAY_MODE, &[0x01]), 1_600);
    assert_eq!(
        e0_day_evs,
        vec![HwBusEvent::Illumination {
            night_mode: false,
            dimmer_level: 84,
        }]
    );
    let _ = eng.on_bus_events(&e0_day_evs, 1_600);
    assert!(!eng.backlight.effective_night_mode());
    assert_eq!(eng.backlight.dimmer_level(), 84);

    let e0_night_evs = link.handle_rx(roundtrip_wire(MSG_CAN_DAY_MODE, &[0x00]), 1_700);
    assert_eq!(
        e0_night_evs,
        vec![HwBusEvent::Illumination {
            night_mode: true,
            dimmer_level: 84,
        }]
    );
    let _ = eng.on_bus_events(&e0_night_evs, 1_700);
    assert!(eng.backlight.effective_night_mode());
    assert_eq!(eng.backlight.dimmer_level(), 84);

    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_GPIO_STATUS, &[1, 1, 1, 1, 1, 1, 1, 0]),
            2_000,
        ),
        2_000,
    );
    let _ = eng.tick(2_200);
    assert!(eng.snapshot(2_200).is_reverse());

    let hec_parked = [
        0x1f, 0x00, 0x01, 0x01, 0x64, 0x01, 0x01, 0x00, 0x00, 0x04, 0x00,
    ];
    let _ = eng.on_bus_events(
        &link.handle_rx(
            roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_parked),
            2_300,
        ),
        2_300,
    );
    assert!(eng.snapshot(2_300).is_reverse());
    assert!(eng.snapshot(2_300).has_flag(MzdFlags::PARKING_BRAKE));
    assert_eq!(eng.backlight.dimmer_level(), 100);
    assert!(!eng.backlight.effective_night_mode());

    assert_eq!(HecIlluminationStatus::decode(&[0x1f]), None);
    assert!(link
        .handle_rx(roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &[0x1f]), 2_400)
        .is_empty());
}

#[test]
fn vip_0x0118_hec_illumination_never_emits_reverse_and_decodes_parking_brake_and_dimmer() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    let hec_sweep = [
        0x1f, 0x01, 0x00, 0x01, 0x54, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00,
    ];
    let parsed = HecIlluminationStatus::decode(&hec_sweep).expect("valid 0x0118");
    assert!(parsed.reverse_lamp());
    assert!(!parsed.parking_brake());
    assert!(parsed.headlights_active());
    assert_eq!(parsed.dimmer_pct, 84);
    assert!(!parsed.dimmer_cancel());
    assert!(parsed.scbs_enabled());
    assert!(!parsed.oil_dtr_flag());
    assert_eq!(parsed.ignition_ctrl_raw, 5);
    assert!(!parsed.cs_denied_by_monitor());

    let evs = link.handle_rx(
        roundtrip_wire(MSG_HEC_ILLUMINATION_STATUS, &hec_sweep),
        1_000,
    );
    assert!(evs.iter().all(|e| !matches!(e, HwBusEvent::ReverseRaw(_))));
    assert!(evs.contains(&HwBusEvent::ParkingBrake(false)));
    assert!(evs.contains(&HwBusEvent::DimmerLevel(84)));
    assert!(evs.contains(&HwBusEvent::Illumination {
        night_mode: true,
        dimmer_level: 84,
    }));

    let out = eng.on_bus_events(&evs, 1_000);
    let _ = eng.tick(1_500);
    assert!(!eng.snapshot(1_500).is_reverse());
    assert!(!eng.snapshot(1_500).has_flag(MzdFlags::PARKING_BRAKE));
    assert!(eng.snapshot(1_500).has_flag(MzdFlags::NIGHT_MODE));
    assert!(out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Vehicle {
            parking_brake: false,
            dimmer_level: 84,
            night_mode: true,
            ..
        }
    )));

    assert_0118_day_night_and_reverse_latch(&mut link, &mut eng);
}

#[test]
fn vip_0x011a_trans_gear_decodes_at_lever_and_combined_pid_mask() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );

    let samples: [(&[u8], VehicleGear, u8); 6] = [
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x01],
            VehicleGear::Park,
            0x00,
        ),
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x0e, 0x00, 0x01, 0x02],
            VehicleGear::Reverse,
            0x0e,
        ),
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x03],
            VehicleGear::Neutral,
            0x00,
        ),
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x01, 0x04],
            VehicleGear::Drive,
            0x01,
        ),
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x01, 0x04],
            VehicleGear::Drive,
            0x02,
        ),
        (
            &[0x02, 0x00, 0x00, 0x01, 0x00, 0x03, 0x00, 0x02, 0x04],
            VehicleGear::Drive,
            0x03,
        ),
    ];
    for (i, (raw, exp_gear, exp_trg)) in samples.iter().enumerate() {
        let parsed = TransGearFrame::decode(raw).expect("valid 0x011a");
        assert_eq!(parsed.lever_gear, *exp_gear);
        assert_eq!(parsed.gear_pos_trg, Some(*exp_trg));
        let ts = 1_000 + (i as u64) * 100;
        let evs = link.handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, raw), ts);
        assert_eq!(evs, vec![HwBusEvent::GearChanged(*exp_gear)]);
        let _ = eng.on_bus_events(&evs, ts);
        assert_eq!(eng.snapshot(ts).gear, *exp_gear as u8);
    }

    let trans = [0x02, 0x00, 0x00, 0x01, 0x00, 0x0f, 0x00, 0x00, 0x00];
    assert_eq!(
        TransGearFrame::decode(&trans).unwrap().lever_gear,
        VehicleGear::Unknown
    );
    assert!(link
        .handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &trans), 2_000)
        .is_empty());
    assert_eq!(eng.snapshot(2_000).gear, VehicleGear::Drive as u8);

    let eng_only = [0x01, 0x2a, 0x00, 0x01, 0x00];
    let parsed_eng = TransGearFrame::decode(&eng_only).expect("mask=0x01");
    assert_eq!(parsed_eng.engine_load, Some(0x2a));
    assert_eq!(parsed_eng.neutral_switch, Some(true));
    assert_eq!(parsed_eng.clutch_switch, Some(false));
    assert_eq!(parsed_eng.lever_gear, VehicleGear::Unknown);
    assert!(link
        .handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &eng_only), 2_100)
        .is_empty());

    let combined = [
        0x03, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x02, 0x00, 0x02, 0x05,
    ];
    let parsed_both = TransGearFrame::decode(&combined).expect("mask=0x03");
    assert_eq!(parsed_both.engine_load, Some(0x10));
    assert_eq!(parsed_both.gear_pos_trg, Some(2));
    assert_eq!(parsed_both.lever_gear, VehicleGear::Low);
    let ev_low = link.handle_rx(roundtrip_wire(MSG_TRANS_GEAR_ENGINE_INFO, &combined), 2_200);
    assert_eq!(ev_low, vec![HwBusEvent::GearChanged(VehicleGear::Low)]);
    let _ = eng.on_bus_events(&ev_low, 2_200);
    assert_eq!(eng.snapshot(2_200).gear, VehicleGear::Low as u8);

    assert_eq!(
        TransGearFrame::decode(&[0x03, 0x01, 0x02, 0x03, 0x04]),
        None
    );
    assert_eq!(TransGearFrame::decode(&[0x00]), None);
}

fn assert_tier1_015b_0107_and_0123(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let raw_15b_idle = [
        0x2f, 0x00, 0x00, 0xfe, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03,
    ];
    let f_idle = EngineVehicleThrottleFrame::decode(&raw_15b_idle).expect("valid 0x015b idle");
    assert_eq!(f_idle.pcm_speed_kph_x100, Some(0));
    assert_eq!(f_idle.rpm, Some(1_020));
    assert_eq!(f_idle.accel_pedal_raw, Some(0));
    assert_eq!((f_idle.accel_pedal_qf, f_idle.speed_qf), (3, 3));

    let raw_15b_drive = [
        0x2f, 0xca, 0x09, 0xe3, 0x02, 0x91, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03,
    ];
    let evs = link.handle_rx(
        roundtrip_wire(MSG_ENGINE_VEHICLE_THROTTLE, &raw_15b_drive),
        1_000,
    );
    let step = eng.on_bus_events(&evs, 1_000);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt)
            if pt.engine_rpm == Some(1_478)
                && pt.pcm_speed_kph_x100 == Some(2_506)
                && pt.accel_pedal_raw == Some(145)
    )));
    assert_eq!(
        EngineVehicleThrottleFrame::decode(&[
            0x2f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00
        ]),
        None
    );
    assert_eq!(
        EngineVehicleThrottleFrame::decode(&[0x2f, 0x00, 0x00, 0x00]),
        None
    );

    let raw_107 = [0x0f, 0x7d, 0x29, 0xb4, 0x31];
    let f_107 = PowerTrainDataFrame::decode(&raw_107).expect("valid 0x0107");
    assert_eq!(
        (
            f_107.coolant_temp_c,
            f_107.odo_roll_count,
            f_107.fuel_pulse,
            f_107.baro_kpa
        ),
        (Some(85), 0x29, 0xb4, Some(98))
    );
    let evs = link.handle_rx(roundtrip_wire(MSG_POWERTRAIN_DATA, &raw_107), 1_100);
    let step = eng.on_bus_events(&evs, 1_100);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt)
            if pt.coolant_temp_c == Some(85)
                && pt.baro_kpa == Some(98)
                && pt.engine_rpm == Some(1_478)
    )));
    assert!(link
        .handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0xff, 0x00, 0x00, 0xff]),
            1_150
        )
        .iter()
        .all(|e| !matches!(e, HwBusEvent::Powertrain(_))));
    assert!(link
        .handle_rx(
            roundtrip_wire(MSG_POWERTRAIN_DATA, &[0x0f, 0xff, 0xff, 0xff, 0xff]),
            1_160
        )
        .is_empty());

    assert_tier1_0123(link, eng);
}

fn assert_tier1_0123(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let raw_123_c000 = [0x00, 0xc0, 0x3b, 0xbc, 0x60, 0xc0, 0x07, 0x3a];
    assert_eq!(
        GccTelemetryFrame::decode(&raw_123_c000),
        Some(GccTelemetryFrame::RuntimeVoltage {
            global_real_time_ds: Some(0xc060_bc3b),
            power_mode_raw: 0x07,
            supply_voltage_mv: Some(14_500),
        })
    );
    let evs = link.handle_rx(roundtrip_wire(MSG_GCC_TELEMETRY, &raw_123_c000), 1_200);
    assert!(evs.contains(&HwBusEvent::GlobalRealTimeDs(0xc060_bc3b)));
    let step = eng.on_bus_events(&evs, 1_200);
    assert_eq!(eng.last_global_real_time_ds(), Some((0xc060_bc3b, 1_200)));
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt) if pt.can_battery_mv == Some(14_500)
    )));
    assert_eq!(eng.snapshot(1_200).battery_mv, 0);

    let raw_123_c001 = [0x01, 0xc0, 0x40, 0xe2, 0x01, 0x00, 0x29];
    assert_eq!(
        GccTelemetryFrame::decode(&raw_123_c001),
        Some(GccTelemetryFrame::OdometerAmbient {
            odometer_km: Some(123_456),
            ambient_temp_c: Some(1),
        })
    );
    let evs = link.handle_rx(roundtrip_wire(MSG_GCC_TELEMETRY, &raw_123_c001), 1_250);
    let step = eng.on_bus_events(&evs, 1_250);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt)
            if pt.odometer_km == Some(123_456) && pt.ambient_temp_c == Some(1)
    )));
    assert_eq!(
        GccTelemetryFrame::decode(&[0xc0, 0x01, 0x40, 0xe2, 0x01, 0x00, 0x29]),
        None
    );
    assert_eq!(
        GccTelemetryFrame::decode(&[0x00, 0xbf, 0x04, 0x3d, 0x75, 0x00, 0x85]),
        Some(GccTelemetryFrame::DiagIgTimer {
            ig_on_timer_s: Some(0x0075),
            battery_soc_pct_x10: Some(665),
        })
    );
    assert_eq!(
        GccTelemetryFrame::decode(&[0x00, 0xbf, 0x04, 0x3d, 0xff, 0xff, 0x85]),
        Some(GccTelemetryFrame::DiagIgTimer {
            ig_on_timer_s: None,
            battery_soc_pct_x10: Some(665),
        })
    );
    assert_eq!(
        GccTelemetryFrame::decode(&[0x00, 0xbf, 0x04, 0x3d, 0xff, 0xff, 0xfe]),
        None
    );
    assert_eq!(
        GccTelemetryFrame::decode(&[0x02, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00]),
        None
    );
}

fn assert_tier1_011b_and_0119(link: &mut VipLinkState, eng: &mut MzdCoreEngine) {
    let evs = link.handle_rx(
        roundtrip_wire(MSG_HEC_MULTI_SWITCH_FUEL, &[0x04, 0x3c]),
        1_300,
    );
    let step = eng.on_bus_events(&evs, 1_300);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt) if pt.fuel_level_raw == Some(60)
    )));
    assert_eq!(FuelLevelFrame::decode(&[0x01, 0x82, 0x35, 0x09]), None);
    assert_eq!(FuelLevelFrame::decode(&[0x04, 0xff]), None);

    let raw_119_car = [0x7e, 0x0a, 0x5e, 0x00, 0x00, 0x00, 0x00, 0x98, 0x00, 0x03];
    let epas_car = EpasControlFrame::decode(&raw_119_car).expect("valid 0x0119 car frame");
    assert_eq!(epas_car.steering_deg_x10, None);
    assert_eq!(epas_car.epas_assist_power, Some(10));
    assert_eq!(epas_car.steering_torque, Some(-34));
    assert_eq!(epas_car.epas_angle_status, Some(0));
    assert_eq!(epas_car.epas_cont_status, Some(0));
    let evs = link.handle_rx(roundtrip_wire(MSG_EPAS_CONTROL, &raw_119_car), 1_400);
    assert!(!evs
        .iter()
        .any(|e| matches!(e, HwBusEvent::SteeringAngle(_))));
    let step = eng.on_bus_events(&evs, 1_400);
    assert_eq!(eng.snapshot(1_400).steering_deg_x10, 0);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Powertrain(pt)
            if pt.steering_torque == Some(-34) && pt.epas_assist_power == Some(10)
    )));

    let raw_119_with_angle = [0x07, 0x8b, 0x3d, 0x06, 0xa0];
    let epas_ang = EpasControlFrame::decode(&raw_119_with_angle).expect("valid 0x0119 bit0");
    assert_eq!(epas_ang.steering_deg_x10, Some(-245));
    assert_eq!(epas_ang.epas_assist_power, Some(6));
    assert_eq!(epas_ang.steering_torque, Some(32));
    let evs = link.handle_rx(roundtrip_wire(MSG_EPAS_CONTROL, &raw_119_with_angle), 1_450);
    assert!(evs.contains(&HwBusEvent::SteeringAngle(-245)));
    let step = eng.on_bus_events(&evs, 1_450);
    assert_eq!(eng.snapshot(1_450).steering_deg_x10, -245);
    assert!(step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Vehicle {
            steering_deg_x10: -245,
            ..
        }
    )));

    assert_eq!(
        EpasControlFrame::decode(&[0x01, 0xfe, 0x7f])
            .unwrap()
            .steering_deg_x10,
        None
    );
    assert_eq!(
        EpasControlFrame::decode(&[0x01, 0x00, 0x00])
            .unwrap()
            .steering_deg_x10,
        None
    );
}

#[test]
fn decode_real_car_tier1_powertrain_telemetry_frames() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(!eng
        .initial_events(100)
        .iter()
        .any(|e| matches!(e, HalEvent::Powertrain(_))));

    assert_tier1_015b_0107_and_0123(&mut link, &mut eng);
    assert_tier1_011b_and_0119(&mut link, &mut eng);

    let init = eng.initial_events(1_500);
    let replayed = init.iter().find_map(|e| match e {
        HalEvent::Powertrain(pt) => Some(*pt),
        _ => None,
    });
    assert_eq!(
        replayed,
        Some(PowertrainTelemetry {
            engine_rpm: Some(1_478),
            pcm_speed_kph_x100: Some(2_506),
            accel_pedal_raw: Some(145),
            coolant_temp_c: Some(85),
            baro_kpa: Some(98),
            odometer_km: Some(123_456),
            ambient_temp_c: Some(1),
            can_battery_mv: Some(14_500),
            fuel_level_raw: Some(60),
            steering_torque: Some(32),
            epas_assist_power: Some(6),
        })
    );
}

#[test]
fn vip_reset_can_power_hold_and_gpio_wire_decode_fails_closed() {
    let mut link = VipLinkState::new();

    // Short/truncated payloads fail closed without fabricating events.
    for msg in [
        roundtrip_wire(MSG_VIP_SELF_RESET, &[]),
        roundtrip_wire(MSG_SYS_POWER_STATE, &[]),
        roundtrip_wire(MSG_SYS_POWER_STATE, &[0x02]),
        roundtrip_wire(MSG_POWER_MODE, &[]),
        roundtrip_wire(MSG_POWER_MODE, &[0x02]),
        roundtrip_wire(MSG_POWER_HOLD_ACK, &[]),
        roundtrip_wire(MSG_GPIO_STATUS, &[1, 0, 1]),
    ] {
        assert!(
            link.handle_rx(msg, 200).is_empty(),
            "short payload must fail closed"
        );
    }

    // 4-byte and 7-byte 0x00C0 preserve ReverseRaw without fabricating 8-byte VipGpioStatus.
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_GPIO_STATUS, &[0, 1, 0, 1]), 210),
        vec![HwBusEvent::ReverseRaw(true)]
    );
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_GPIO_STATUS, &[1, 0, 1, 0, 1, 0, 1]), 220),
        vec![HwBusEvent::ReverseRaw(false)]
    );

    // Valid wire payloads decode cleanly into read-only bus telemetry events (including 1-byte
    // 0x0037 alongside 2-byte u16 LE, #59).
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_VIP_SELF_RESET, &[0x05]), 295),
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::SelfResetReason(0x0005)
        )]
    );
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_VIP_SELF_RESET, &[0x34, 0x12]), 300),
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::SelfResetReason(0x1234)
        )]
    );
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_SYS_POWER_STATE, &[0x02, 0x00]), 310),
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PublicCanStatus {
                state: 0x02,
                aux: 0x00
            }
        )]
    );
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_POWER_MODE, &[0x01, 0x05]), 320),
        vec![HwBusEvent::VipPowerDiag(
            VipPowerDiagEvent::PrivateCanStatus {
                state: 0x01,
                aux: 0x05
            }
        )]
    );
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_POWER_HOLD_ACK, &[0x01]), 330),
        vec![HwBusEvent::VipPowerDiag(VipPowerDiagEvent::PowerHoldAck(
            0x01
        ))]
    );
    let gpio_raw = [1, 0, 1, 0, 1, 0, 1, 1];
    assert_eq!(
        link.handle_rx(roundtrip_wire(MSG_GPIO_STATUS, &gpio_raw), 340),
        vec![
            HwBusEvent::ReverseRaw(false),
            HwBusEvent::VipPowerDiag(VipPowerDiagEvent::GpioStatus(VipGpioStatusSnapshot {
                raw: gpio_raw
            })),
        ]
    );
}

#[test]
fn vip_reset_can_power_hold_and_gpio_engine_replay_dedups_without_mutating_power() {
    let mut link = VipLinkState::new();
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            allow_sim_inject: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_alive(100);

    let mut batch = Vec::new();
    batch.extend(link.handle_rx(roundtrip_wire(MSG_VIP_SELF_RESET, &[0x34, 0x12]), 300));
    batch.extend(link.handle_rx(roundtrip_wire(MSG_SYS_POWER_STATE, &[0x02, 0x00]), 310));
    batch.extend(link.handle_rx(roundtrip_wire(MSG_POWER_MODE, &[0x01, 0x05]), 320));
    batch.extend(link.handle_rx(roundtrip_wire(MSG_POWER_HOLD_ACK, &[0x01]), 330));
    batch.extend(link.handle_rx(
        roundtrip_wire(MSG_GPIO_STATUS, &[1, 0, 1, 0, 1, 0, 1, 1]),
        340,
    ));

    let out1 = eng.on_bus_events(&batch, 400);
    assert!(out1.bus_tx.is_empty());
    assert!(out1.hal_events.is_empty());
    assert!(eng.power.acc_on());
    assert!(!eng.power.is_quiescing());
    assert_eq!(
        out1.power_logs,
        vec![
            "VIP_RESET_REASON raw=0x1234",
            "VIP_CAN_STATUS bus=public state=2(sleep) aux=0x00",
            "VIP_CAN_STATUS bus=private state=1(active) aux=0x05",
            "VIP_POWER_HOLD_ACK raw=0x01",
            "VIP_GPIO_STATUS mic_pg=1 cam_pg=0 usb_pg=1 rev=0 usb_en=1 can_inhibit=1 raw=0100010001000101",
        ]
    );

    // Repeating identical wire frames produces zero duplicate power_logs.
    let out_dup = eng.on_bus_events(&batch, 500);
    assert!(out_dup.power_logs.is_empty());
    assert!(out_dup.bus_tx.is_empty());
    assert!(out_dup.hal_events.is_empty());

    // Value-change edge on CAN sleep / can_inhibit logs a fresh transition.
    let mut changed = Vec::new();
    changed.extend(link.handle_rx(roundtrip_wire(MSG_SYS_POWER_STATE, &[0x01, 0x00]), 600));
    changed.extend(link.handle_rx(
        roundtrip_wire(MSG_GPIO_STATUS, &[1, 0, 1, 0, 1, 0, 1, 0]),
        610,
    ));
    let out2 = eng.on_bus_events(&changed, 610);
    assert_eq!(
        out2.power_logs,
        vec![
            "VIP_CAN_STATUS bus=public state=1(active) aux=0x00",
            "VIP_GPIO_STATUS mic_pg=1 cam_pg=0 usb_pg=1 rev=0 usb_en=1 can_inhibit=0 raw=0100010001000100",
        ]
    );
    let flight = eng.flight.dump_text();
    assert!(flight.contains("VIP_RESET_REASON raw=0x1234"));
    assert!(flight.contains("VIP_CAN_STATUS bus=public state=2(sleep) aux=0x00"));
    assert!(flight.contains("VIP_CAN_STATUS bus=public state=1(active) aux=0x00"));
    assert!(flight.contains("VIP_POWER_HOLD_ACK raw=0x01"));
    assert!(flight.contains("can_inhibit=1 raw=0100010001000101"));
    assert!(flight.contains("can_inhibit=0 raw=0100010001000100"));
}

#[test]
fn vip_spi_framer_suppresses_heartbeats_after_power_hold_release_and_encodes_v061_cmds() {
    use mzdd_core::bus::MaintenanceReleaseKind;

    // 1. Wire encoders for ClearPowerdownReady (`0x0051 = '0'`) and momentary `0x0131` releases (#59/#25).
    let clr = encode_hw_command(HwBusCommand::ClearPowerdownReady);
    assert_eq!(
        (clr.msg_id, clr.payload_slice()),
        (MSG_MAP_POWERDOWN_READY, &b"0"[..])
    );
    let oil_rel = encode_hw_command(HwBusCommand::MaintenanceRelease(
        MaintenanceReleaseKind::OilMonitor,
    ));
    assert_eq!(
        (oil_rel.msg_id, oil_rel.payload_slice()),
        (MSG_CMU_CONTROL, &[0xdd, 0x4a, 0x00][..])
    );
    let fuel_rel = encode_hw_command(HwBusCommand::MaintenanceRelease(
        MaintenanceReleaseKind::AvgFuel,
    ));
    assert_eq!(
        (fuel_rel.msg_id, fuel_rel.payload_slice()),
        (MSG_CMU_CONTROL, &[0xdd, 0x4f, 0x00][..])
    );

    // 2. VipSpiFramer ceases `0x0030` heartbeats and `0x0080` ATOD polls immediately upon
    //    `0x0043 = '0'` (`PowerHold(false)`) and resumes cleanly upon `0x0043 = '1'` (#59).
    let drain_one = |framer: &mut VipSpiFramer| -> VipFrame {
        let (tx, sent_data) = framer.next_tx_frame();
        let _ = framer.on_rx_frame(&FRAME_IDLE, sent_data);
        if sent_data {
            let (tx2, sent2) = framer.next_tx_frame();
            assert!(!sent2);
            assert_eq!(tx2, FRAME_IDLE);
            let _ = framer.on_rx_frame(&FRAME_ACK, false);
        }
        VipFrame::decode(&tx)
    };

    let mut framer = VipSpiFramer::new();
    assert!(!framer.heartbeats_suppressed());
    framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    assert_eq!(framer.tx_queue_len(), 1);
    assert_eq!(
        drain_one(&mut framer),
        VipFrame::Data(VipMessage::empty(MSG_HB_RESP))
    );

    // Pre-queued heartbeat gets purged AND subsequent 0x0030 / 0x0080 are dropped on 0x0043='0'.
    framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    framer.enqueue(encode_hw_command(HwBusCommand::PowerHold(false)));
    assert!(framer.heartbeats_suppressed());
    framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    framer.enqueue(VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]));
    assert_eq!(
        drain_one(&mut framer),
        VipFrame::Data(VipMessage::new(MSG_POWER_HOLD, b"0"))
    );
    assert_eq!(
        framer.tx_queue_len(),
        0,
        "0x0030 and 0x0080 must stay dropped after 0x0043='0'"
    );

    // ACC-ON / Reverse re-asserting `0x0043 = '1'` resumes heartbeats cleanly.
    framer.enqueue(encode_hw_command(HwBusCommand::PowerHold(true)));
    assert!(!framer.heartbeats_suppressed());
    framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    assert_eq!(
        drain_one(&mut framer),
        VipFrame::Data(VipMessage::new(MSG_POWER_HOLD, b"1"))
    );
    assert_eq!(
        drain_one(&mut framer),
        VipFrame::Data(VipMessage::empty(MSG_HB_RESP))
    );
}

#[test]
fn vip_spi_framer_spaces_0051_to_0043_100ms_on_wire_and_cancels_on_acc_or_reverse() {
    let drain_at = |framer: &mut VipSpiFramer, now_ms: u64| -> VipFrame {
        let (tx, sent_data) = framer.next_tx_frame_at(now_ms);
        let _ = framer.on_rx_frame(&FRAME_IDLE, sent_data);
        if sent_data {
            let (tx2, sent2) = framer.next_tx_frame_at(now_ms + 5);
            assert!(!sent2);
            assert_eq!(tx2, FRAME_IDLE);
            let _ = framer.on_rx_frame(&FRAME_ACK, false);
        }
        VipFrame::decode(&tx)
    };

    // 1. Atomic [PowerdownReady, PowerHold(false)] transmits 0x0051='1' at t=1_000, holds
    //    0x0043='0' across t=1_050..1_099 (FRAME_IDLE), and transmits 0x0043='0' at t=1_100
    //    with zero 0x0030 heartbeats / 0x0080 ATOD polls emitted after request.
    let mut framer = VipSpiFramer::new();
    framer.enqueue(encode_hw_command(HwBusCommand::PowerdownReady));
    framer.enqueue(encode_hw_command(HwBusCommand::PowerHold(false)));
    assert!(framer.heartbeats_suppressed());
    assert!(framer.has_pending_power_hold_release());
    assert_eq!(
        drain_at(&mut framer, 1_000),
        VipFrame::Data(VipMessage::new(MSG_MAP_POWERDOWN_READY, b"1"))
    );
    assert_eq!(drain_at(&mut framer, 1_050), VipFrame::Idle);
    assert_eq!(
        drain_at(&mut framer, 1_000 + VIP_POWERDOWN_HOLD_RELEASE_DELAY_MS - 1),
        VipFrame::Idle
    );
    assert_eq!(
        drain_at(&mut framer, 1_000 + VIP_POWERDOWN_HOLD_RELEASE_DELAY_MS),
        VipFrame::Data(VipMessage::new(MSG_POWER_HOLD, b"0"))
    );
    assert!(!framer.has_pending_power_hold_release());
    assert!(framer.heartbeats_suppressed());

    // 2. ACC-ON / Reverse cancelling during the 100 ms wire gap (0x0051='0' + 0x0043='1')
    //    aborts the held 0x0043='0' so VIP never sees PowerHold=0, and resumes heartbeats!
    let mut cancel = VipSpiFramer::new();
    cancel.enqueue(encode_hw_command(HwBusCommand::PowerdownReady));
    cancel.enqueue(encode_hw_command(HwBusCommand::PowerHold(false)));
    assert_eq!(
        drain_at(&mut cancel, 2_000),
        VipFrame::Data(VipMessage::new(MSG_MAP_POWERDOWN_READY, b"1"))
    );
    assert_eq!(drain_at(&mut cancel, 2_040), VipFrame::Idle);
    cancel.enqueue(encode_hw_command(HwBusCommand::ClearPowerdownReady));
    cancel.enqueue(encode_hw_command(HwBusCommand::PowerHold(true)));
    cancel.enqueue(VipMessage::empty(MSG_HB_RESP));
    assert!(!cancel.has_pending_power_hold_release());
    assert!(!cancel.heartbeats_suppressed());
    assert_eq!(
        drain_at(&mut cancel, 2_050),
        VipFrame::Data(VipMessage::new(MSG_MAP_POWERDOWN_READY, b"0"))
    );
    assert_eq!(
        drain_at(&mut cancel, 2_120),
        VipFrame::Data(VipMessage::new(MSG_POWER_HOLD, b"1"))
    );
    assert_eq!(
        drain_at(&mut cancel, 2_140),
        VipFrame::Data(VipMessage::empty(MSG_HB_RESP))
    );
    assert_eq!(drain_at(&mut cancel, 2_200), VipFrame::Idle);
}
