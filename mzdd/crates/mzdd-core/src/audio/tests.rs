// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for typed [`TauRoutePhase`], [`TauRouteGate`], [`TauAudioStreamRouter`],
//! and [`AudioController`].

use super::*;
use crate::bus::{
    AmpStatus1Snapshot, AmpStatus2Snapshot, HwBusCommand, SoundSelectStatusSnapshot,
    TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_STANDBY,
};
use mzd_protocol::{
    AckStatus, AudioEqParam, AudioStream, CapabilitySupport, VolumeEventOrigin,
    AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
};

fn default_last_mode(ent_muted: bool) -> CachedLastMode {
    CachedLastMode {
        ent_muted,
        active_src: 0x23,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x00,
    }
}

fn amp2_frame(stream: AudioStream, sw_mute: bool, vol: u8) -> AmpStatus2Snapshot {
    AmpStatus2Snapshot {
        event_mute: Some(false),
        sw_mute: Some(sw_mute),
        system_mute: Some(false),
        bthf_vol_active: Some(stream == AudioStream::Call),
        ringtone_vol_active: Some(stream == AudioStream::Voice),
        navi_vol_active: Some(stream == AudioStream::Nav),
        volume: Some(vol),
        ..AmpStatus2Snapshot::default()
    }
}

fn drain_spaced_route(gate: &mut TauRouteGate, t0: u64) -> Vec<(u64, HwBusCommand)> {
    let mut out = Vec::new();
    let mut t = t0;
    for _ in 0..8 {
        let cmds = gate.poll_route(t, true);
        for c in cmds {
            out.push((t, c));
        }
        if !gate.has_pending_tx() {
            break;
        }
        t = gate
            .next_deadline_ms(true)
            .unwrap_or(t + TAU_ROUTE_CMD_SPACING_MS);
    }
    out
}

#[test]
fn tau_route_gate_stays_observe_only_during_stealth_and_routes_on_acc_on() {
    let mut gate = TauRouteGate::default();
    assert_eq!(*gate.phase(), TauRoutePhase::AwaitingReady);
    gate.on_vbs_ready(1_000);
    gate.on_last_mode(CachedLastMode {
        ent_muted: false,
        active_src: 0x03,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x03,
    });
    assert!(gate.poll_route(1_500, false).is_empty());
    assert!(!gate.is_routed());

    let step0 = gate.poll_route(1_505, true);
    assert_eq!(
        step0,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::TransmittingSequence(_)
    ));
    assert!(!gate.is_routed());
    assert!(gate.poll_route(1_564, true).is_empty());

    let step1 = gate.poll_route(1_565, true);
    assert_eq!(
        step1,
        vec![HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: 0x03,
        }]
    );
    assert!(gate.poll_route(1_624, true).is_empty());

    let step2 = gate.poll_route(1_625, true);
    assert!(gate.is_routed());
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck {
            routed_at_ms: 1_625,
            ..
        }
    ));
    assert_eq!(
        step2,
        vec![
            HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_EVENT,
            },
            HwBusCommand::TauSetLastMode {
                active: LAST_MODE_SRC_CARPLAY,
                prev: 0x03,
                broadcast: 0x03,
            },
        ]
    );
}

#[test]
fn audio_controller_enforces_bose_eq_music_mute_and_mic_bias() {
    let mut std_audio = AudioController::new(false, false);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 100),
        Err(AckStatus::Unsupported)
    );
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Bass, 2, true, 100),
        Err(AckStatus::InhibitedByReverse)
    );
    assert!(std_audio.set_eq(AudioEqParam::Bass, 2, false, 100).is_ok());

    let mute_tx = std_audio.set_mute(true);
    assert_eq!(
        mute_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_SOFT,
        }]
    );
    assert!(std_audio.is_muted_for_state());
    let tx = std_audio.set_focus(AudioStream::Voice, true, 100);
    assert!(!std_audio.is_muted_for_state());
    assert_eq!(tx, vec![HwBusCommand::MicPower(true)]);
    let tx_off = std_audio.set_focus(AudioStream::Voice, false, 500);
    assert_eq!(tx_off, vec![HwBusCommand::MicPower(false)]);

    // TLV320 Line Playback Switch tracks stealth mute uniformly on both non-Bose and Bose;
    // TAU owns entertainment soft-mute and master volume on both trims (#52).
    assert!(!std_audio.hw_target().muted);
    std_audio.set_stealth_muted(true);
    assert!(std_audio.hw_target().muted);
    std_audio.set_stealth_muted(false);
    assert!(!std_audio.hw_target().muted);

    let mut bose_audio = AudioController::new(true, false);
    let _ = bose_audio.set_mute(true);
    assert!(bose_audio.is_muted_for_state());
    assert!(!bose_audio.hw_target().muted);
    bose_audio.set_stealth_muted(true);
    assert!(bose_audio.hw_target().muted);
    bose_audio.set_stealth_muted(false);
    assert!(!bose_audio.hw_target().muted);
}

#[test]
fn non_bose_audio_emits_tau_volume_mute_and_stream_routing() {
    let mut audio = AudioController::new(false, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    assert!(audio.tau_gate.is_routed());

    assert_eq!(
        audio.set_volume(22, None, 200),
        vec![HwBusCommand::TauVolume(22)]
    );
    assert_eq!(
        audio.set_mute(true),
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_SOFT,
        }]
    );
    assert!(!audio.hw_target().muted);

    // Routed non-Bose TAU switches prompt streams and flushes deferred soft-mute identically to Bose.
    assert_eq!(
        audio.set_focus(AudioStream::Voice, true, 300),
        vec![
            HwBusCommand::MicPower(true),
            HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_RINGTONE_PROMPT,
                old_src: AUDIO_SRC_CMUMEDIA,
            },
        ]
    );
    assert!(audio.set_mute(false).is_empty());
    assert_eq!(
        audio.set_focus(AudioStream::Voice, false, 600),
        vec![
            HwBusCommand::MicPower(false),
            HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: AUDIO_SRC_RINGTONE_PROMPT,
            },
            HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_SOFT,
            },
        ]
    );
}

#[test]
fn cached_last_mode_ent_muted_clears_on_confirm_explicit_mute_and_post_route_acc_wake() {
    // 1. Confirming initial boot route clears ent_muted so LateBoseReroute never unmutes user.
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(100);
    gate.on_last_mode(default_last_mode(true));
    let boot_trace = drain_spaced_route(&mut gate, 110);
    assert!(boot_trace.iter().any(|(_, c)| matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));
    assert!(
        gate.on_sound_select_status_at(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            400,
            true,
        )
        .1
    );
    assert!(!gate.cached_last_mode().unwrap().ent_muted);
    let _ = gate.on_amp_trim(true, false, true, 500);
    let reroute = drain_spaced_route(&mut gate, 600);
    assert!(!reroute.is_empty());
    assert!(reroute.iter().all(|(_, c)| !matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));

    // 2. Explicit set_mute / on_entertainment_mute clears ent_muted before ClosedLoopRetry fires.
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(true));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    let _ = audio.set_mute(true);
    assert!(!audio.tau_gate.cached_last_mode().unwrap().ent_muted);
    let retry = drain_spaced_route(&mut audio.tau_gate, 110 + TAU_ROUTE_RETRY_OFFSETS_MS[0]);
    assert!(!retry.is_empty());
    assert!(retry.iter().all(|(_, c)| !matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));

    // 3. Door-Open Pre-Wake (still AwaitingReady) preserves ent_muted across on_acc_wake,
    //    whereas a post-route ACC wake clears stale ent_muted.
    let mut prewake = TauRouteGate::default();
    prewake.on_vbs_ready(100);
    prewake.on_last_mode(default_last_mode(true));
    prewake.on_acc_wake(500, false);
    assert!(prewake.cached_last_mode().unwrap().ent_muted);
    let _ = drain_spaced_route(&mut prewake, 500 + TAU_PREWAKE_NONBOSE_SETTLE_MS);
    prewake.on_acc_wake(5_000, false);
    assert!(!prewake.cached_last_mode().unwrap().ent_muted);
}

#[test]
fn pre_route_entertainment_mute_preserves_boot_soft_unmute_while_post_route_clears_it() {
    // 1. Cold-boot / Pre-Wake `0x01aa` muted=true status echo arriving while `TauRouteGate`
    //    is still `AwaitingReady` MUST NOT wipe `cached_last_mode.ent_muted` before Attempt #1.
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(true));
    let _ = audio.on_entertainment_mute(true, 110);
    assert!(audio.tau_gate.cached_last_mode().unwrap().ent_muted);
    let boot_trace = drain_spaced_route(&mut audio.tau_gate, 120);
    assert!(boot_trace.iter().any(|(_, c)| matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));

    // 2. Post-route `0x01aa` muted=true (explicit user mute) DOES clear `ent_muted`, so
    //    neither ClosedLoopRetry nor LateBoseReroute silently unmutes the user!
    let _ = audio.on_entertainment_mute(true, 400);
    assert!(!audio.tau_gate.cached_last_mode().unwrap().ent_muted);
    let retry = drain_spaced_route(&mut audio.tau_gate, 120 + TAU_ROUTE_RETRY_OFFSETS_MS[0]);
    assert!(!retry.is_empty());
    assert!(retry.iter().all(|(_, c)| !matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));

    let mut late = AudioController::new(false, false);
    late.tau_gate.on_vbs_ready(100);
    late.tau_gate.on_last_mode(default_last_mode(true));
    let _ = drain_spaced_route(&mut late.tau_gate, 110);
    let _ = late.on_entertainment_mute(true, 350);
    assert!(!late.tau_gate.cached_last_mode().unwrap().ent_muted);
    let _ = late.tau_gate.on_amp_trim(true, false, true, 400);
    let reroute = drain_spaced_route(&mut late.tau_gate, 500);
    assert!(!reroute.is_empty());
    assert!(reroute.iter().all(|(_, c)| !matches!(
        c,
        HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }
    )));
}

#[test]
fn tau_route_gate_soft_unmutes_when_last_mode_ent_muted() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(800);
    gate.on_last_mode(CachedLastMode {
        ent_muted: true,
        active_src: 0x03,
        prev_src: 0x03,
        broadcast_src: 0x03,
        current_src: 0x03,
    });
    let trace = drain_spaced_route(&mut gate, 810);
    assert!(gate.is_routed());
    assert_eq!(
        trace,
        vec![
            (
                810,
                HwBusCommand::TauMute {
                    muted: true,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ),
            (
                870,
                HwBusCommand::TauSourceSelect {
                    new_src: AUDIO_SRC_CMUMEDIA,
                    old_src: 0x03,
                },
            ),
            (
                930,
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ),
            (
                990,
                HwBusCommand::TauMute {
                    muted: false,
                    mute_type: MUTE_TYPE_SOFT,
                },
            ),
            (
                990,
                HwBusCommand::TauSetLastMode {
                    active: LAST_MODE_SRC_CARPLAY,
                    prev: 0x03,
                    broadcast: 0x03,
                },
            ),
        ]
    );
}

#[test]
fn siri_focus_switch_amp_status_suppresses_volume_hud() {
    let mut audio = AudioController::new(true, false);
    let boot_ui = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 18), 1_000)
        .expect("boot outcome")
        .ui_event;
    assert!(!boot_ui.user_initiated);

    let _ = audio.set_focus(AudioStream::Voice, true, 5_000);
    let ui1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 15), 5_150)
        .expect("siri sync 1")
        .ui_event;
    assert!(!ui1.user_initiated);
    assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(audio.media_volume(), 18);

    let ui2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 16), 5_300)
        .expect("siri sync 2")
        .ui_event;
    assert!(!ui2.user_initiated);

    let ui3 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 17), 5_700)
        .expect("siri knob")
        .ui_event;
    assert!(ui3.user_initiated);
    assert_eq!(ui3.display_stream, AudioStream::Voice);
    assert_eq!(ui3.level, 17);
    assert_eq!(audio.media_volume(), 18);

    let _ = audio.set_focus(AudioStream::Voice, false, 8_000);
    let ui4 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 19), 8_200)
        .expect("return to media")
        .ui_event;
    assert!(!ui4.user_initiated);
    assert_eq!(audio.media_volume(), 19);
}

#[test]
fn entertainment_mute_emits_user_mute_without_double_pop() {
    let mut audio = AudioController::new(true, false);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 19), 1_000);

    let (ch_on, mute_on) = audio.on_entertainment_mute(true, 10_000);
    assert!(ch_on);
    assert!(mute_on.user_initiated);
    assert_eq!(mute_on.event_origin, VolumeEventOrigin::UserMute);
    assert!(mute_on.music_muted);

    let trailing_mute = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, true, 19), 10_020)
        .expect("trailing 0x019b mute")
        .ui_event;
    assert!(!trailing_mute.user_initiated);

    let (ch_dup, mute_dup) = audio.on_entertainment_mute(true, 10_100);
    assert!(!ch_dup);
    assert!(!mute_dup.user_initiated);
    assert_eq!(mute_dup.event_origin, VolumeEventOrigin::HardwareSync);

    let (ch_off, mute_off) = audio.on_entertainment_mute(false, 10_500);
    assert!(ch_off);
    assert!(mute_off.user_initiated);
    assert_eq!(mute_off.event_origin, VolumeEventOrigin::UserMute);
    assert!(!mute_off.music_muted);
}

#[test]
fn bose_nav_prompt_sequence_never_corrupts_media_volume() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(877);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 879);
    assert!(audio.tau_gate.is_routed());

    let b0 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 8), 980)
        .unwrap();
    assert!(!b0.ui_event.user_initiated);

    let m1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 6), 31_073)
        .unwrap();
    assert!(m1.ui_event.user_initiated);
    assert_eq!(audio.media_volume(), 6);

    let nav_tx = audio.set_focus(AudioStream::Nav, true, 47_546);
    assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
    let n_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 30), 47_715)
        .unwrap();
    assert_eq!(n_sync.resolved_stream, AudioStream::Nav);
    assert!(!n_sync.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 30);
    assert_eq!(audio.media_volume(), 6);

    for (ts, vol) in [
        (53_573u64, 27u8),
        (53_709, 25),
        (54_870, 23),
        (55_448, 21),
        (55_613, 19),
        (55_829, 18),
        (55_930, 17),
    ] {
        let out = audio
            .on_amp_status2(amp2_frame(AudioStream::Nav, false, vol), ts)
            .unwrap();
        assert_eq!(out.resolved_stream, AudioStream::Nav);
        assert!(out.ui_event.user_initiated);
        assert_eq!(out.ui_event.level, vol);
        assert_eq!(audio.media_volume(), 6);
    }
    assert_eq!(audio.nav_volume(), 17);

    let nav_end = audio.set_focus(AudioStream::Nav, false, 58_400);
    assert_eq!(nav_end, vec![HwBusCommand::TauNaviInterrupt(false)]);
    let m_ret = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 6), 58_508)
        .unwrap();
    assert!(!m_ret.ui_event.user_initiated);
    assert_eq!(audio.media_volume(), 6);
}

#[test]
fn bose_siri_prompt_sequence_preserves_media_and_call_volumes() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(877);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 879);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 980);

    let siri_on = audio.set_focus(AudioStream::Voice, true, 63_777);
    assert!(siri_on.contains(&HwBusCommand::MicPower(true)));
    assert!(siri_on.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_RINGTONE_PROMPT,
        old_src: AUDIO_SRC_CMUMEDIA,
    }));
    let s_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 16), 63_889)
        .unwrap();
    assert_eq!(s_sync.resolved_stream, AudioStream::Voice);
    assert!(!s_sync.ui_event.user_initiated);
    assert_eq!(audio.ringtone_volume(), 16);
    assert_eq!(audio.call_volume(), 30);
    assert_eq!(audio.media_volume(), 7);

    let s_turn = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 14), 69_819)
        .unwrap();
    assert!(s_turn.ui_event.user_initiated);
    assert_eq!(s_turn.ui_event.display_stream, AudioStream::Voice);
    assert_eq!(audio.ringtone_volume(), 14);
    assert_eq!(audio.call_volume(), 30);
    assert_eq!(audio.media_volume(), 7);

    let _ = audio.set_focus(AudioStream::Voice, false, 72_241);
    let m_ret2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 72_352)
        .unwrap();
    assert_eq!(m_ret2.resolved_stream, AudioStream::Media);
    assert!(!m_ret2.ui_event.user_initiated);
}

#[test]
fn partial_mask_sticky_flags_and_sw_mute_during_nav_preserve_latch_and_flush_pending_mute() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    assert!(audio.tau_gate.is_routed());

    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 12), 200);
    let _ = audio.set_focus(AudioStream::Nav, true, 2_000);
    let sync_nav = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 24), 2_150)
        .unwrap();
    assert_eq!(sync_nav.resolved_stream, AudioStream::Nav);
    assert!(!sync_nav.ui_event.user_initiated);

    let partial = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                volume: Some(22),
                ..AmpStatus2Snapshot::default()
            },
            3_000,
        )
        .unwrap();
    assert_eq!(partial.resolved_stream, AudioStream::Nav);
    assert!(partial.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 22);
    assert_eq!(audio.media_volume(), 12);

    // Real Bose hardware reports entertainment mute during Nav on `0x01aa` (while `0x019b`
    // continues reporting active-prompt `sw_mute=false` and must not wipe `music_muted`).
    let (ent_changed, ent_ui) = audio.on_entertainment_mute(true, 3_200);
    assert!(ent_changed);
    assert!(ent_ui.user_initiated);
    assert_eq!(ent_ui.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(ent_ui.display_stream, AudioStream::Media);
    assert_eq!(ent_ui.latched_stream, AudioStream::Nav);
    assert!(audio.is_music_muted());

    let nav_echo = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(false),
                volume: Some(22),
                ..AmpStatus2Snapshot::default()
            },
            3_220,
        )
        .unwrap();
    assert!(!nav_echo.vol_changed);
    assert!(!nav_echo.ui_event.user_initiated);
    assert_eq!(
        nav_echo.ui_event.event_origin,
        VolumeEventOrigin::HardwareSync
    );
    assert!(audio.is_music_muted());

    assert!(audio.set_volume_hud_hold(true, 3_250).is_empty());
    assert!(audio.set_mute(false).is_empty());
    assert!(audio.set_focus(AudioStream::Nav, false, 3_300).is_empty());
    assert_eq!(
        audio.set_volume_hud_hold(false, 4_000),
        vec![
            HwBusCommand::TauNaviInterrupt(false),
            HwBusCommand::TauMute {
                muted: false,
                mute_type: MUTE_TYPE_SOFT,
            },
        ]
    );
}

#[test]
fn first_nav_knob_click_after_sync_pops_nav_hud_cleanly_without_touching_media() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    assert!(audio.tau_gate.is_routed());

    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 7), 200)
        .unwrap();
    let nav_tx = audio.set_focus(AudioStream::Nav, true, 121_655);
    assert_eq!(nav_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);
    let sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 17), 121_817)
        .unwrap();
    assert!(!sync.ui_event.user_initiated);
    assert_eq!(audio.nav_volume(), 17);
    assert_eq!(audio.media_volume(), 7);

    let dup = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 17), 122_400)
        .unwrap();
    assert!(!dup.ui_event.user_initiated);

    let click1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 16), 122_450)
        .unwrap();
    assert!(click1.ui_event.user_initiated);
    assert_eq!(click1.ui_event.display_stream, AudioStream::Nav);
    assert_eq!(click1.ui_event.latched_stream, AudioStream::Nav);
    assert_eq!(click1.ui_event.level, 16);
    assert_eq!(audio.media_volume(), 7);
}

#[test]
fn expired_sticky_nav_latch_never_resurrects_on_later_music_mute_hud_hold() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(100);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 110);
    let _ = audio.on_amp_status2(amp2_frame(AudioStream::Media, false, 9), 200);

    let _ = audio.set_focus(AudioStream::Nav, true, 121_655);
    let _ = audio.set_focus(AudioStream::Nav, false, 130_000);
    assert_eq!(audio.latched_stream(131_000), AudioStream::Nav);
    assert_eq!(audio.latched_stream(132_500), AudioStream::Media);

    let (changed, mute_ui) = audio.on_entertainment_mute(true, 138_933);
    assert!(changed);
    assert_eq!(mute_ui.display_stream, AudioStream::Media);
    assert_eq!(mute_ui.latched_stream, AudioStream::Media);

    assert!(audio.set_volume_hud_hold(true, 139_000).is_empty());
    assert_eq!(audio.latched_stream(139_500), AudioStream::Media);
    audio.touch_sticky_latch(139_500);
    assert_eq!(audio.latched_stream(139_600), AudioStream::Media);

    let _ = audio.set_volume_hud_hold(false, 140_000);
    let _ = audio.set_focus(AudioStream::Nav, true, 150_000);
    let _ = audio.set_focus(AudioStream::Nav, false, 155_000);
    let _ = audio.set_volume_hud_hold(true, 156_000);
    assert_eq!(audio.latched_stream(160_000), AudioStream::Nav);
    let _ = audio.set_volume_hud_hold(false, 160_000);
    assert_eq!(audio.latched_stream(160_001), AudioStream::Media);
}

#[test]
fn tau_route_gate_ignores_stale_early_bose_true_and_preserves_monotonic_settle() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(737);
    gate.on_last_mode(default_last_mode(false));
    gate.on_acc_wake(10_000, true);

    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_050),
        AmpTrimDecision::Apply
    );
    assert_eq!(
        gate.next_deadline_ms(true),
        Some(10_000 + TAU_PREWAKE_BOSE_FALLBACK_MS)
    );
    assert!(gate.poll_route_detailed(10_200, true).is_none());

    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_400),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(10_500));
    assert_eq!(
        gate.on_amp_trim(true, true, true, 10_450),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(10_500));
    assert!(gate.poll_route_detailed(10_499, true).is_none());
    let em = gate.poll_route_detailed(10_500, true).unwrap();
    assert_eq!(
        em.reason,
        TauRouteReason::PrewakeAccWake {
            bose_confirmed: true
        }
    );
    assert!(em.seq_started && !em.seq_completed);
    let _ = gate.poll_route_detailed(10_560, true).unwrap();
    let end = gate.poll_route_detailed(10_620, true).unwrap();
    assert!(end.seq_completed);
    assert!(gate.is_routed());
    assert_eq!(
        gate.on_sound_select_status(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            true,
        ),
        (true, true)
    );
    assert_eq!(
        *gate.phase(),
        TauRoutePhase::Confirmed {
            routed_at_ms: 10_620,
            late_bose_reroute_at_ms: None,
        }
    );
    assert_eq!(gate.next_deadline_ms(true), None);

    gate.on_acc_wake(20_000, true);
    assert_eq!(
        gate.on_amp_trim(false, true, true, 20_225),
        AmpTrimDecision::DeferredPrewakeBoot {
            first_deferred: true
        }
    );
    assert_eq!(
        gate.on_amp_trim(false, true, true, 20_260),
        AmpTrimDecision::DeferredPrewakeBoot {
            first_deferred: false
        }
    );
    assert_eq!(
        gate.on_amp_trim(true, true, true, 20_350),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(20_450));
    assert!(gate.poll_route_detailed(20_449, true).is_none());
    let em2 = gate.poll_route_detailed(20_450, true).unwrap();
    assert_eq!(
        em2.reason,
        TauRouteReason::PrewakeAccWake {
            bose_confirmed: true
        }
    );
}

#[test]
fn tau_route_gate_normal_boot_false_to_true_bose_flip_self_heals_once() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(800);
    gate.on_last_mode(default_last_mode(false));
    let initial = gate.poll_route_detailed(810, true).unwrap();
    assert_eq!(initial.reason, TauRouteReason::ColdBoot);
    let _ = gate.poll_route_detailed(870, true).unwrap();
    let _ = gate.poll_route_detailed(930, true).unwrap();
    assert!(gate.is_routed());
    assert_eq!(
        gate.on_sound_select_status(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            true,
        ),
        (true, true)
    );

    assert_eq!(
        gate.on_amp_trim(true, false, true, 1_500),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), Some(1_600));
    let reroute = gate.poll_route_detailed(1_600, true).unwrap();
    assert_eq!(reroute.reason, TauRouteReason::LateBoseReroute);
    let _ = gate.poll_route_detailed(1_660, true).unwrap();
    let _ = gate.poll_route_detailed(1_720, true).unwrap();
    assert_eq!(
        gate.on_sound_select_status(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            true,
        ),
        (false, true)
    );
    assert_eq!(gate.next_deadline_ms(true), None);

    assert_eq!(
        gate.on_amp_trim(true, false, true, 2_000),
        AmpTrimDecision::Apply
    );
    assert_eq!(gate.next_deadline_ms(true), None);
    assert!(gate.poll_route_detailed(2_500, true).is_none());
}

#[test]
fn spaced_60ms_sequence_mid_sequence_019d_confirm_completes_event_unmute() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(500);
    gate.on_last_mode(default_last_mode(false));
    let s0 = gate.poll_route_detailed(500, true).unwrap();
    assert_eq!(
        s0.cmds,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(
        gate.on_sound_select_status(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            true,
        ),
        (true, false)
    );
    assert!(!gate.is_route_confirmed());

    let s1 = gate.poll_route_detailed(560, true).unwrap();
    assert_eq!(
        s1.cmds,
        vec![HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: AUDIO_SRC_NONE,
        }]
    );
    assert_eq!(
        gate.on_sound_select_status(
            SoundSelectStatusSnapshot {
                active_src: AUDIO_SRC_CMUMEDIA,
                ..SoundSelectStatusSnapshot::default()
            },
            true,
        ),
        (false, true)
    );
    assert!(gate.is_route_confirmed());
    assert_eq!(gate.next_deadline_ms(true), Some(620));
    let s2 = gate.poll_route_detailed(620, true).unwrap();
    assert!(s2.seq_completed);
    assert_eq!(
        s2.cmds,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(
        *gate.phase(),
        TauRoutePhase::Confirmed {
            routed_at_ms: 620,
            late_bose_reroute_at_ms: None,
        }
    );
    assert_eq!(gate.next_deadline_ms(true), None);
}

#[test]
fn bounded_closed_loop_retries_fire_four_times_then_stop_and_acc_off_aborts() {
    let mut retry_gate = TauRouteGate::default();
    retry_gate.on_vbs_ready(1_000);
    retry_gate.on_last_mode(default_last_mode(false));
    let a1 = drain_spaced_route(&mut retry_gate, 1_000);
    assert_eq!(a1.len(), 3);
    assert_eq!(a1[1].0 - a1[0].0, TAU_ROUTE_CMD_SPACING_MS);
    assert_eq!(a1[2].0 - a1[1].0, TAU_ROUTE_CMD_SPACING_MS);

    let mut retry_starts = Vec::new();
    for &offset in &TAU_ROUTE_RETRY_OFFSETS_MS {
        let expected_start = 1_000 + offset;
        assert_eq!(retry_gate.next_deadline_ms(true), Some(expected_start));
        assert!(retry_gate
            .poll_route_detailed(expected_start - 1, true)
            .is_none());
        let r_start = retry_gate
            .poll_route_detailed(expected_start, true)
            .unwrap();
        assert!(matches!(
            r_start.reason,
            TauRouteReason::ClosedLoopRetry { .. }
        ));
        assert_eq!(
            r_start.cmds,
            vec![
                HwBusCommand::TauQueryStatus,
                HwBusCommand::TauMute {
                    muted: true,
                    mute_type: MUTE_TYPE_EVENT,
                },
            ]
        );
        retry_starts.push(expected_start);
        let r_src = retry_gate
            .poll_route_detailed(expected_start + 60, true)
            .unwrap();
        assert_eq!(
            r_src.cmds,
            vec![HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: AUDIO_SRC_NONE,
            }]
        );
        let r_unm = retry_gate
            .poll_route_detailed(expected_start + 120, true)
            .unwrap();
        assert!(r_unm.seq_completed);
    }
    assert_eq!(retry_starts, vec![1_600, 2_400, 3_600, 5_200]);
    assert_eq!(retry_gate.next_deadline_ms(true), None);
    assert!(retry_gate.poll_route_detailed(10_000, true).is_none());

    let mut abort_gate = TauRouteGate::default();
    abort_gate.on_vbs_ready(2_000);
    abort_gate.on_last_mode(default_last_mode(false));
    assert!(abort_gate.poll_route_detailed(2_000, true).is_some());
    assert!(abort_gate.has_pending_tx());
    abort_gate.on_acc_off();
    assert_eq!(*abort_gate.phase(), TauRoutePhase::AwaitingReady);
    assert!(!abort_gate.has_pending_tx());
    assert_eq!(abort_gate.next_deadline_ms(true), None);
}

#[test]
fn tau_route_phase_acc_off_preserves_prior_routed_state_and_019b_ack_confirms() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(1_000);
    gate.on_last_mode(default_last_mode(false));
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_STANDBY),
            ..TauStatusSnapshot::default()
        },
        1_010,
        true,
    );
    assert!(gate.poll_route_detailed(1_100, true).is_none());
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
        1_120,
        true,
    );
    let _ = drain_spaced_route(&mut gate, 1_120);
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck { .. }
    ));

    // Start Retry #1 at 1_720, then abort via ACC OFF mid-sequence: prior routed state stays intact
    // while pending TX & retry deadlines clear cleanly!
    assert!(gate.poll_route_detailed(1_720, true).is_some());
    assert!(gate.has_pending_tx());
    assert!(gate.is_routed());
    gate.on_acc_off();
    assert!(!gate.has_pending_tx());
    assert!(gate.is_routed());
    assert!(matches!(
        gate.phase(),
        TauRoutePhase::RoutedAwaitingAck {
            next_retry_at_ms: None,
            late_bose_reroute_at_ms: None,
            ..
        }
    ));

    // Non-zero 0x019B ACK transitions RoutedAwaitingAck -> Confirmed.
    assert!(gate.on_amp_status2_ack(amp2_frame(AudioStream::Media, false, 14), true));
    assert!(matches!(gate.phase(), TauRoutePhase::Confirmed { .. }));
    assert!(gate.is_route_confirmed());
}

#[test]
fn bose_vs_standard_speed_volume_alc_and_max_volume_63() {
    assert_eq!(AMP_MAX_VOLUME_BOSE, 63);
    assert_eq!(AMP_MAX_VOLUME_STANDARD, 63);

    let mut bose = AudioController::new(true, false);
    assert_eq!(bose.max_volume(), 63);
    assert_eq!(bose.verified_eq_mask(), 0x6F);
    assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Audiopilot));
    assert_eq!(
        bose.set_eq(AudioEqParam::SpeedVolume, 3, false, 100),
        Err(AckStatus::Unsupported)
    );
    assert!(bose
        .set_eq(AudioEqParam::Centerpoint, 1, false, 100)
        .is_ok());
    assert!(bose.set_eq(AudioEqParam::Audiopilot, 1, false, 100).is_ok());
    assert_eq!(
        bose.eq_descriptors()
            .iter()
            .find(|d| d.param == AudioEqParam::SpeedVolume)
            .unwrap()
            .support,
        CapabilitySupport::Unsupported
    );

    let mut std_audio = AudioController::new(false, false);
    assert_eq!(std_audio.verified_eq_mask(), 0x1F);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::SpeedVolume, 5, false, 100),
        Ok(Some(HwBusCommand::TauEq {
            param: AudioEqParam::SpeedVolume,
            value: 5,
        }))
    );
    std_audio.set_stealth_muted(true);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::SpeedVolume, 4, false, 200),
        Ok(None)
    );
    std_audio.set_stealth_muted(false);
    assert_eq!(
        std_audio.set_eq(AudioEqParam::Centerpoint, 1, false, 200),
        Err(AckStatus::Unsupported)
    );

    bose.set_bose_amp(false);
    assert!(bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(!bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
    bose.set_bose_amp(true);
    assert!(!bose.eq_values().contains_key(&AudioEqParam::SpeedVolume));
    assert!(bose.eq_values().contains_key(&AudioEqParam::Centerpoint));
}

#[test]
fn eq_pending_tx_settle_guard_ignores_stale_echo_and_accepts_confirm_or_expiry() {
    let mut audio = AudioController::new(true, false);
    assert_eq!(
        audio.set_eq(AudioEqParam::Bass, 3, false, 1_000),
        Ok(Some(HwBusCommand::TauEq {
            param: AudioEqParam::Bass,
            value: 3,
        }))
    );

    let stale = AmpStatus1Snapshot {
        bass: Some(0),
        treble: Some(-2),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&stale, 1_100));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Treble), Some(&-2));

    let stale_bass_only = AmpStatus1Snapshot {
        bass: Some(0),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&stale_bass_only, 1_449));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&3));

    let confirm = AmpStatus1Snapshot {
        bass: Some(3),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&confirm, 1_200));
    let hw_override = AmpStatus1Snapshot {
        bass: Some(2),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&hw_override, 1_210));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&2));

    assert!(audio.set_eq(AudioEqParam::Bass, 4, false, 2_000).is_ok());
    assert!(audio.set_eq(AudioEqParam::Bass, 5, false, 2_050).is_ok());
    let delayed_prev = AmpStatus1Snapshot {
        bass: Some(4),
        ..AmpStatus1Snapshot::default()
    };
    assert!(!audio.apply_amp_status1_eq(&delayed_prev, 2_080));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&5));

    let authoritative = AmpStatus1Snapshot {
        bass: Some(1),
        ..AmpStatus1Snapshot::default()
    };
    assert!(audio.apply_amp_status1_eq(&authoritative, 2_500));
    assert_eq!(audio.eq_values().get(&AudioEqParam::Bass), Some(&1));
}

#[test]
fn tau_wake_clears_stale_status_probes_sleeping_tau_and_extends_post_acc_settle() {
    let mut gate = TauRouteGate::default();
    gate.on_vbs_ready(500);
    gate.on_last_mode(default_last_mode(false));

    // Pre-shutdown Connected + 0x019D CMUMEDIA must be wiped cleanly by on_acc_wake().
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
        1_000,
        true,
    );
    let _ = gate.on_sound_select_status(
        SoundSelectStatusSnapshot {
            active_src: AUDIO_SRC_CMUMEDIA,
            ..SoundSelectStatusSnapshot::default()
        },
        true,
    );
    assert!(gate.last_tau_status().is_some());
    assert!(gate.last_sound_select().is_some());

    gate.on_acc_wake(10_000, true);
    assert!(gate.last_tau_status().is_none());
    assert!(gate.last_sound_select().is_none());

    // Early Connected followed by explicit Standby clears tau_ready_at_ms and postpones routing
    // up to fallback (11_200) + 1_400 = 12_600, with read-only probe at 11_200 + 600 = 11_800.
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_CONNECTED),
            ..TauStatusSnapshot::default()
        },
        10_250,
        true,
    );
    let _ = gate.on_tau_status(
        TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_STANDBY),
            ..TauStatusSnapshot::default()
        },
        10_300,
        true,
    );
    assert_eq!(gate.next_deadline_ms(true), Some(11_800));
    assert_eq!(gate.wake_status_probe(11_799), None);
    assert_eq!(
        gate.wake_status_probe(11_800),
        Some(HwBusCommand::TauQueryStatus)
    );
    assert_eq!(gate.wake_status_probe(11_850), None);
    assert_eq!(gate.next_deadline_ms(true), Some(12_600));

    // Post-ACC settle MUST stay true across the 12_000..12_599 gap so no unsolicited Volume HUD
    // pops up while waiting for the sleeping TAU!
    assert!(gate.in_post_acc_settle(12_000));
    assert!(gate.in_post_acc_settle(12_599));
    assert!(gate.poll_route_detailed(12_599, true).is_none());

    // At 12_600 fallback cap Attempt #1 starts; Attempt #2 skips duplicating TauQueryStatus since
    // wake_status_probe already queried while waking.
    let _ = drain_spaced_route(&mut gate, 12_600);
    let retry2 = gate.poll_route_detailed(12_600 + 600, true).unwrap();
    assert_eq!(
        retry2.cmds,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: MUTE_TYPE_EVENT,
        }],
        "attempt 2 must not duplicate TauQueryStatus after wake status probe"
    );
}

fn routed_bose_audio(init_vol: u8, init_ms: u64) -> AudioController {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(766);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 12_270);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, init_vol), init_ms)
        .unwrap();
    audio
}

struct MutedVoiceCycle {
    t_mute: u64,
    t_voice: u64,
    t_voice_rx: u64,
    t_end: u64,
    t_f1: u64,
    t_f2: u64,
}

fn assert_muted_voice_cycle_double_frame_silent(audio: &mut AudioController, c: MutedVoiceCycle) {
    let (ch_m, ui_m) = audio.on_entertainment_mute(true, c.t_mute);
    assert!(ch_m && ui_m.user_initiated);
    assert_eq!(ui_m.event_origin, VolumeEventOrigin::UserMute);
    assert!(audio.is_music_muted());

    // Bose reports sw_mute=false on Voice (0x18), which MUST NOT wipe `music_muted`.
    let _ = audio.set_focus(AudioStream::Voice, true, c.t_voice);
    let voice_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 31), c.t_voice_rx)
        .unwrap();
    assert_eq!(voice_sync.resolved_stream, AudioStream::Voice);
    assert!(!voice_sync.ui_event.user_initiated);
    assert!(audio.is_music_muted());

    // Returning Voice -> Media sends +113 ms sw_mute=false then +144 ms sw_mute=true.
    // Neither frame may pop a Mute HUD!
    let ret_tx = audio.set_focus(AudioStream::Voice, false, c.t_end);
    assert!(ret_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_CMUMEDIA,
        old_src: AUDIO_SRC_RINGTONE_PROMPT,
    }));
    let f1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 4), c.t_f1)
        .unwrap();
    assert!(f1.stream_switched && !f1.ui_event.user_initiated);
    assert_eq!(f1.ui_event.event_origin, VolumeEventOrigin::HardwareSync);

    let f2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, true, 4), c.t_f2)
        .unwrap();
    assert!(!f2.stream_switched && !f2.vol_changed);
    assert!(!f2.ui_event.user_initiated);
    assert_eq!(f2.ui_event.event_origin, VolumeEventOrigin::HardwareSync);
    assert!(f2.ui_event.music_muted && audio.is_music_muted());
}

#[test]
fn bose_voice_to_media_muted_double_frame_preserves_mute_without_hud_pop() {
    let mut audio = routed_bose_audio(4, 14_622);

    // Real-car cycle 1 (27,078 -> 37,237 ms).
    assert_muted_voice_cycle_double_frame_silent(
        &mut audio,
        MutedVoiceCycle {
            t_mute: 27_078,
            t_voice: 28_445,
            t_voice_rx: 28_508,
            t_end: 37_093,
            t_f1: 37_206,
            t_f2: 37_237,
        },
    );
    let (ch_u1, ui_u1) = audio.on_entertainment_mute(false, 39_857);
    assert!(ch_u1 && ui_u1.user_initiated && !audio.is_music_muted());
    assert_eq!(ui_u1.event_origin, VolumeEventOrigin::UserMute);

    // Real-car cycle 2 (40,964 -> 48,570 ms): second double-frame muted return stays silent.
    assert_muted_voice_cycle_double_frame_silent(
        &mut audio,
        MutedVoiceCycle {
            t_mute: 40_964,
            t_voice: 41_476,
            t_voice_rx: 41_528,
            t_end: 48_425,
            t_f1: 48_538,
            t_f2: 48_570,
        },
    );
}

#[test]
fn bose_voice_volume_turns_preserve_media_mute_and_unmuted_media_return_syncs_silently() {
    let mut audio = routed_bose_audio(5, 58_217);
    let _ = audio.on_entertainment_mute(true, 70_329);
    let _ = audio.set_focus(AudioStream::Voice, true, 73_491);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 31), 73_550)
        .unwrap();
    assert!(audio.is_music_muted());

    // Voice volume turns with sw_mute=false keep `music_muted == true` untouched.
    for (ts, vol) in [(80_937u64, 30u8), (82_501, 25), (82_616, 24)] {
        let out = audio
            .on_amp_status2(amp2_frame(AudioStream::Voice, false, vol), ts)
            .unwrap();
        assert!(out.ui_event.user_initiated);
        assert_eq!(out.ui_event.display_stream, AudioStream::Voice);
        assert!(audio.is_music_muted());
    }

    // Returning to Media with `0x019b` `sw_mute=false` preserves authoritative `music_muted == true`
    // until `0x01aa` (`EntertainmentMuteStatus`) reports unmute (#52)!
    let _ = audio.set_focus(AudioStream::Voice, false, 84_752);
    let ret = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 5), 84_842)
        .unwrap();
    assert!(!ret.ui_event.user_initiated);
    assert!(audio.is_music_muted());

    // Authoritative `0x01aa` unmute clears `music_muted` cleanly.
    let (ch_unmute, ui_unmute) = audio.on_entertainment_mute(false, 84_900);
    assert!(ch_unmute);
    assert!(ui_unmute.user_initiated);
    assert_eq!(ui_unmute.event_origin, VolumeEventOrigin::UserMute);
    assert!(!audio.is_music_muted());
}

#[test]
fn bose_nav_to_voice_intermediate_flags_preserves_media_mute_without_hud_pop() {
    let mut audio = routed_bose_audio(9, 88_567);

    // Real-car sequence (100,306 -> 114,305 ms):
    // Nav prompt starts, user mutes Media via 0x01aa during Nav, then PTT switches Nav -> Voice.
    assert_eq!(
        audio.set_focus(AudioStream::Nav, true, 100_306),
        vec![HwBusCommand::TauNaviInterrupt(true)]
    );
    let nav_sync = audio
        .on_amp_status2(amp2_frame(AudioStream::Nav, false, 25), 100_476)
        .unwrap();
    assert!(!nav_sync.ui_event.user_initiated);

    let (ch, mute_ui) = audio.on_entertainment_mute(true, 100_946);
    assert!(ch && mute_ui.user_initiated);
    assert_eq!(
        (
            mute_ui.event_origin,
            mute_ui.display_stream,
            mute_ui.latched_stream
        ),
        (
            VolumeEventOrigin::UserMute,
            AudioStream::Media,
            AudioStream::Nav
        )
    );
    assert!(audio.is_music_muted());

    // PTT fires: Voice active while Nav clears -> TauNaviInterrupt(false) + SourceSelect(0x18<-0x10).
    let tx_voice = audio.set_focus(AudioStream::Voice, true, 103_366);
    assert_eq!(
        tx_voice,
        vec![
            HwBusCommand::MicPower(true),
            HwBusCommand::TauNaviInterrupt(false),
            HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_RINGTONE_PROMPT,
                old_src: AUDIO_SRC_CMUMEDIA,
            },
        ]
    );
    assert!(audio.set_focus(AudioStream::Nav, false, 103_366).is_empty());

    // Intermediate Bose 0x019b frame at 103,483 ms has BOTH navi=1 and ringtone=1 (`n1/b0/r1`,
    // vol=25, sw_mute=Some(false)), resolving to Nav (`stream_switched=false`).
    // Must preserve `music_muted == true` and emit ZERO UI pop!
    let inter = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                event_mute: Some(false),
                sw_mute: Some(false),
                system_mute: Some(false),
                bthf_vol_active: Some(false),
                ringtone_vol_active: Some(true),
                navi_vol_active: Some(true),
                volume: Some(25),
                ..AmpStatus2Snapshot::default()
            },
            103_483,
        )
        .unwrap();
    assert_eq!(
        (
            inter.resolved_stream,
            inter.stream_switched,
            inter.vol_changed,
            inter.ui_event.user_initiated,
            inter.ui_event.event_origin,
        ),
        (
            AudioStream::Nav,
            false,
            false,
            false,
            VolumeEventOrigin::HardwareSync,
        )
    );
    assert!(audio.is_music_muted());

    // Settled Voice frame at 103,574 ms (`n0/b0/r1`) also preserves `music_muted == true`.
    let settled = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 24), 103_574)
        .unwrap();
    assert_eq!(
        (settled.resolved_stream, settled.ui_event.user_initiated),
        (AudioStream::Voice, false)
    );
    assert!(audio.is_music_muted());

    // Voice ends at 114,188 ms -> `0x019b` `sw_mute=false` preserves `music_muted == true`
    // silently; authoritative `0x0242` (`on_last_mode_mute`) or `0x01aa` reconciles unmute.
    let _ = audio.set_focus(AudioStream::Voice, false, 114_188);
    let ret = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 9), 114_305)
        .unwrap();
    assert_eq!(
        (ret.resolved_stream, ret.ui_event.user_initiated),
        (AudioStream::Media, false)
    );
    assert!(audio.is_music_muted());
    assert!(audio.on_last_mode_mute(false));
    assert!(!audio.is_music_muted());
}

#[test]
fn bose_mute_authority_uses_01aa_and_0242_never_019b_sw_mute_even_outside_grace() {
    let mut audio = AudioController::new(true, false);
    audio.tau_gate.on_vbs_ready(500);
    audio.tau_gate.on_last_mode(default_last_mode(false));
    let _ = drain_spaced_route(&mut audio.tau_gate, 510);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 10), 1_000)
        .unwrap();

    // Return from Voice to Media at 10,000 ms (grace window runs through 10,600 ms inclusive).
    let _ = audio.set_focus(AudioStream::Voice, true, 5_000);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 24), 5_120)
        .unwrap();
    let _ = audio.set_focus(AudioStream::Voice, false, 10_000);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 10), 10_110)
        .unwrap();

    // 1. Intentional physical 0x01aa mute INSIDE the 600 ms grace window STILL pops UserMute!
    let (ch, ui_01aa) = audio.on_entertainment_mute(true, 10_250);
    assert!(ch);
    assert!(ui_01aa.user_initiated);
    assert_eq!(ui_01aa.event_origin, VolumeEventOrigin::UserMute);
    assert!(audio.is_music_muted());

    // Trailing 0x019b echo inside grace does NOT double-pop or change mute.
    let echo = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, true, 10), 10_280)
        .unwrap();
    assert!(!echo.ui_event.user_initiated);

    // 2. Both at +600 ms AND past grace (10,601 ms, e.g. engine cranking `0x019b` `sw_mute`
    //    flash), `0x019b` MUST NEVER flip `music_muted` or pop `UserMute` (#52)!
    let at_boundary = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 10), 10_600)
        .unwrap();
    assert!(!at_boundary.ui_event.user_initiated);
    assert!(audio.is_music_muted());

    let (ch_u, ui_u) = audio.on_entertainment_mute(false, 10_650);
    assert!(ch_u && ui_u.user_initiated && !audio.is_music_muted());

    let crank_flash = audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(true),
                system_mute: Some(true),
                volume: Some(10),
                ..AmpStatus2Snapshot::default()
            },
            15_000,
        )
        .unwrap();
    assert!(!crank_flash.ui_event.user_initiated);
    assert!(!audio.is_music_muted());

    // 3. `sw_mute`-only `0x019b` frame (no volume/group state) is completely ignored.
    assert!(audio
        .on_amp_status2(
            AmpStatus2Snapshot {
                sw_mute: Some(true),
                ..AmpStatus2Snapshot::default()
            },
            15_100,
        )
        .is_none());
    assert!(!audio.is_music_muted());
}

#[test]
fn bose_volume_hud_hold_preserves_voice_knob_ui_and_arms_grace_on_hold_release() {
    let mut audio = routed_bose_audio(5, 58_217);
    let _ = audio.on_entertainment_mute(true, 70_329);
    let _ = audio.set_focus(AudioStream::Voice, true, 73_491);
    let _ = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 31), 73_550)
        .unwrap();

    // User opens Volume HUD on Voice (`80,937 ms` knob turn) and Guest asserts `volume_hud_hold`.
    let k0 = audio
        .on_amp_status2(amp2_frame(AudioStream::Voice, false, 30), 80_937)
        .unwrap();
    assert!(k0.ui_event.user_initiated);
    assert!(audio.set_volume_hud_hold(true, 80_950).is_empty());

    // Siri focus ends at 81,500 ms while `volume_hud_hold` keeps Bose pinned on Voice (`0` TX).
    // Must NOT arm a spurious 600 ms grace window, so subsequent Voice knob clicks within
    // +600 ms (`81,576` and `81,820 ms`) stay `user_initiated = true`!
    assert_eq!(
        audio.set_focus(AudioStream::Voice, false, 81_500),
        vec![HwBusCommand::MicPower(false)]
    );
    for (ts, vol) in [(81_576u64, 29u8), (81_820, 28)] {
        let out = audio
            .on_amp_status2(amp2_frame(AudioStream::Voice, false, vol), ts)
            .unwrap();
        assert_eq!(out.resolved_stream, AudioStream::Voice);
        assert!(out.ui_event.user_initiated);
        assert_eq!(out.ui_event.display_stream, AudioStream::Voice);
        assert_eq!(out.ui_event.level, vol);
        assert!(audio.is_music_muted());
    }

    // Releasing `volume_hud_hold` at 84,752 ms actually emits `0x10<-0x18` AND arms the 600 ms
    // grace window, keeping Bose's two-frame muted Media return (`+113 ms`, `+144 ms`) silent!
    let rel_tx = audio.set_volume_hud_hold(false, 84_752);
    assert_eq!(
        rel_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: AUDIO_SRC_CMUMEDIA,
            old_src: AUDIO_SRC_RINGTONE_PROMPT,
        }]
    );
    // Background off-bus SetVolume (on Nav while Media is on bus) must not disarm grace.
    assert!(audio
        .set_volume(20, Some(AudioStream::Nav), 84_800)
        .is_empty());

    let f1 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 5), 84_865)
        .unwrap();
    assert!(!f1.ui_event.user_initiated);
    let f2 = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, true, 5), 84_896)
        .unwrap();
    assert!(!f2.ui_event.user_initiated);
    assert_eq!(f2.ui_event.event_origin, VolumeEventOrigin::HardwareSync);
    assert!(audio.is_music_muted());
}

#[test]
fn stale_inflight_media_019b_during_voice_preserves_deferred_bose_soft_mute() {
    let mut audio = routed_bose_audio(8, 1_000);
    let _ = audio.set_focus(AudioStream::Voice, true, 5_000);

    // User presses SwcMute while tau_router is already switched to Voice -> deferred soft mute.
    assert!(audio.set_mute(true).is_empty());
    assert!(audio.is_music_muted());

    // Stale in-flight Media 0x019b (sw_mute=false) arrives before Bose emits Voice 0x019b:
    // must neither wipe `music_muted` nor drop `bose_soft_mute_pending`!
    let stale = audio
        .on_amp_status2(amp2_frame(AudioStream::Media, false, 8), 5_020)
        .unwrap();
    assert!(!stale.vol_changed);
    assert!(audio.is_music_muted());

    // Exiting Voice back to Media still flushes the deferred TauMute(true, SOFT).
    let end_tx = audio.set_focus(AudioStream::Voice, false, 8_000);
    assert_eq!(
        end_tx,
        vec![
            HwBusCommand::MicPower(false),
            HwBusCommand::TauSourceSelect {
                new_src: AUDIO_SRC_CMUMEDIA,
                old_src: AUDIO_SRC_RINGTONE_PROMPT,
            },
            HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_SOFT,
            },
        ]
    );
}
