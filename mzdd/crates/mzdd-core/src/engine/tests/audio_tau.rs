// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::{AmpStatus1Snapshot, HwBusCommand, HwBusEvent};
use crate::power::{ACC_OFF_DEBOUNCE_MS, SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS};
use crate::reverse::DualSourceReverse;
use mzd_protocol::*;
use std::sync::Arc;

fn amp_vol_frame(vol: u8) -> HwBusEvent {
    HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
        event_mute: Some(false),
        sw_mute: Some(false),
        system_mute: Some(false),
        bthf_vol_active: Some(false),
        ringtone_vol_active: Some(false),
        navi_vol_active: Some(false),
        volume: Some(vol),
        ..crate::bus::AmpStatus2Snapshot::default()
    })
}

fn find_volume_ui(out: &EngineStepOutput) -> VolumeUiEvent {
    out.hal_events
        .iter()
        .find_map(|e| match e {
            HalEvent::VolumeUi(u) => Some(*u),
            _ => None,
        })
        .expect("expected VolumeUi")
}

fn assert_prewake_bose_route_and_sync(eng: &mut MzdCoreEngine) {
    // T_acc + 924 ms (24,420 ms = +100 ms settle): emits exact 3-frame CMUMEDIA sequence
    // spaced 60 ms apart (`24,420` EventMute ON -> `24,480` SourceSelect -> `24,540` EventMute OFF)!
    let step0 = eng.tick(24_420);
    assert_eq!(
        step0.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    assert!(!eng.audio.tau_gate.is_routed());
    assert_eq!(eng.next_poll_timeout_ms(24_475), 5);
    assert!(!has_tau_route_cmd(&eng.tick(24_479).bus_tx));
    let step1 = eng.tick(24_480);
    assert_eq!(
        step1.bus_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }]
    );
    assert_eq!(eng.next_poll_timeout_ms(24_535), 5);
    let step2 = eng.tick(24_540);
    assert!(eng.audio.tau_gate.is_routed());
    assert_eq!(
        step2.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );

    // T_route + 53 ms (24,593 ms): Bose replies with real Media vol=11 -> updates silently
    // (`ui=0`), confirms routing, and cancels remaining retries -> reactor returns to 100 ms idle!
    let real_vol = eng.on_bus_events(&[amp_vol_frame(11)], 24_593);
    assert!(eng.audio.tau_gate.is_route_confirmed());
    assert_eq!(
        eng.next_poll_timeout_ms(24_594),
        100,
        "once routed, confirmed, and bose_false refuted, reactor returns to 100 ms idle"
    );
    assert_eq!(eng.audio.media_volume(), 11);
    assert!(
        !find_volume_ui(&real_vol).user_initiated,
        "post-route Bose vol=11 sync must NOT flash an unsolicited Volume HUD"
    );

    // Post-settle user knob turn (`25,100 ms`, `> 500 ms` after `24,540`, `11 -> 12`) pops Volume HUD cleanly!
    let user_turn = eng.on_bus_events(&[amp_vol_frame(12)], 25_100);
    let turn_ui = find_volume_ui(&user_turn);
    assert!(turn_ui.user_initiated);
    assert_eq!(turn_ui.level, 12);

    let log = dump_flight_log(eng, 25_100);
    assert!(
        log.contains("amp_trim bose=false deferred_prewake_boot"),
        "{log}"
    );
    assert!(log.contains("amp_trim bose=true"), "{log}");
    assert!(
        log.contains(
            "tau_routed cmumedia off_src=0x00 timeout=false soft_unmute=false prewake_acc_wake=true bose_confirmed=true"
        ),
        "{log}"
    );
}

#[test]
fn door_open_prewake_acc_on_waits_for_bose_amp_wake_and_routes_cleanly() {
    // Exact real-car door-open pre-wake replay (`acc=false, prewake=true, bose=true`):
    // - t=737ms: MSG_VBS_READY + t=739ms: LastMode(active=0x23 prev=0x03 current=0x00) -> 0 bus_tx
    // - t=23,496ms: GPIO106 ACC ON -> MUST emit 0 TAU bus_tx at T_acc + 0 ms!
    // - t=23,724ms: TAU placeholder 0x019b(vol=0) + 23,725ms: 0x019c(bose=false) -> suppressed!
    // - t=24,320ms: Bose amp wakes (0x019c bose=true) -> +100 ms settle routes at 24,420ms!
    // - t=24,473ms: Bose real 0x019b(vol=11) -> hydrates silently (ui=0, NO Volume HUD flash)!
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(eng.power.is_stealth_dark());
    assert!(eng.audio.is_bose());

    // Pre-Wake: VBS Ready + LastMode arrive at 737/739 ms while TAU & Bose amp are powered off.
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 737);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        739,
    );
    assert_eq!(eng.next_poll_timeout_ms(1_500), 100);
    let dark_tick = eng.tick(1_500);
    assert!(!has_tau_route_cmd(&dark_tick.bus_tx));
    assert!(!eng.audio.tau_gate.is_routed());

    // T_acc + 0 ms (23,496 ms): Driver turns ACC ON -> exits stealth_dark, arms wake gate,
    // emits ZERO TAU commands at T+0!
    let acc_out = eng.on_gpio106_acc(true, 23_496);
    assert!(!eng.power.is_stealth_dark());
    assert!(!has_tau_route_cmd(&acc_out.bus_tx));
    let t0_tick = eng.tick(23_496);
    assert!(!has_tau_route_cmd(&t0_tick.bus_tx));
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(
        eng.next_poll_timeout_ms(23_496) <= 20,
        "tau_gate fallback deadline must wake reactor promptly"
    );

    // T_acc + 228 ms (23,724 ms): TAU booting placeholder `0x019b vol=0` + `0x019c bose=false`.
    let _ = eng.on_bus_events(&[amp_vol_frame(0)], 23_724);
    let blip_out = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 23_725);
    assert!(
        eng.audio.is_bose(),
        "transient T_acc + 225 ms bose=false must NOT flip bose_amp=false"
    );
    assert!(
        blip_out
            .hal_events
            .iter()
            .all(|e| !matches!(e, HalEvent::Audio { .. })),
        "deferred bose=false blip must NOT emit spurious EvtAudio"
    );
    assert!(!has_tau_route_cmd(&eng.tick(23_725).bus_tx));

    // T_acc + 824 ms (24,320 ms): Bose external amp finishes cold boot -> `AmpTrim(bose=true)`.
    let bose_up = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 24_320);
    assert!(eng.audio.is_bose());
    assert!(!has_tau_route_cmd(&bose_up.bus_tx));
    assert!(!has_tau_route_cmd(&eng.tick(24_320).bus_tx));
    assert!(!has_tau_route_cmd(&eng.tick(24_419).bus_tx));
    assert!(!eng.audio.tau_gate.is_routed());
    assert_eq!(
        eng.next_poll_timeout_ms(24_415),
        5,
        "next_poll_timeout_ms must wake on exact +100 ms Bose settle deadline"
    );

    assert_prewake_bose_route_and_sync(&mut eng);
}

#[test]
fn normal_acc_on_cold_boot_routes_immediately_without_delay() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 862);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        863,
    );
    // Starts spaced sequence immediately on the very same millisecond (`0 ms` added delay!):
    // `863` EventMute ON -> `923` SourceSelect -> `983` EventMute OFF.
    let step0 = eng.tick(863);
    assert!(step0.bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: crate::audio::MUTE_TYPE_EVENT,
    }));
    let step1 = eng.tick(923);
    assert!(step1.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
        old_src: crate::audio::AUDIO_SRC_NONE,
    }));
    let _ = eng.tick(983);
    assert!(eng.audio.tau_gate.is_routed());

    // Confirmation `AmpTrim(bose=true)` + `SoundSelectStatus(CMUMEDIA)` must NOT schedule a re-route.
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::AmpTrim { bose_amp: true },
            HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            }),
        ],
        990,
    );
    assert_eq!(eng.next_poll_timeout_ms(990), 100);
    assert!(!has_tau_route_cmd(&eng.tick(1_200).bus_tx));

    let log = dump_flight_log(&mut eng, 1_300);
    assert!(!log.contains("prewake_acc_wake"), "{log}");
    assert!(!log.contains("reroute_on_bose_wake"), "{log}");
}

#[test]
fn prewake_bose_fallback_routes_at_1200ms_and_late_bose_1500ms_self_heals_once_with_stream_resync()
{
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        702,
    );

    let _ = eng.on_gpio106_acc(true, 10_000);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
    assert!(eng.audio.is_bose());

    // No `bose=true` by +1,199 ms -> still waiting; exact +1,200 ms starts bounded fallback!
    assert_eq!(eng.next_poll_timeout_ms(11_195), 5);
    assert!(!has_tau_route_cmd(&eng.tick(11_199).bus_tx));
    let fb0 = eng.tick(11_200);
    assert!(fb0.bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: crate::audio::MUTE_TYPE_EVENT,
    }));
    let fb1 = eng.tick(11_260);
    assert!(fb1.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
        old_src: crate::audio::AUDIO_SRC_NONE,
    }));
    let _ = eng.tick(11_320);
    assert!(eng.audio.tau_gate.is_routed());

    // Guest starts a Nav prompt at 11_350 (before slow Bose amp finishes waking at 11_500).
    let (_, nav_out) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        11_350,
    );
    assert_eq!(nav_out.bus_tx, vec![HwBusCommand::TauNaviInterrupt(true)]);

    // Slow Bose amp wakes at T_acc + 1,500 ms (11_500): refutes deferred `bose=false` AND
    // schedules EXACTLY ONE self-healing re-route +100 ms later (11_600 -> 11_660 -> 11_720)!
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 11_500);
    assert_eq!(eng.next_poll_timeout_ms(11_595), 5);
    assert!(!has_tau_route_cmd(&eng.tick(11_599).bus_tx));

    let heal0 = eng.tick(11_600);
    assert_eq!(
        heal0.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    let heal1 = eng.tick(11_660);
    assert_eq!(
        heal1.bus_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }]
    );
    let heal2 = eng.tick(11_720);
    assert_eq!(
        heal2.bus_tx,
        vec![
            HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_EVENT,
            },
            // Active Nav stream MUST be re-synced right after spaced CMUMEDIA re-route finishes!
            HwBusCommand::TauNaviInterrupt(true),
        ]
    );
    let _ = eng.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        11_750,
    );
    assert_eq!(eng.next_poll_timeout_ms(11_751), 100);

    // Passing 12_000 (T_acc + 2,000 ms) must NOT drop `bose_amp` (refuted at 11_500), and
    // repeated `bose=true` echoes must NEVER trigger a second re-route (no infinite loop!).
    let _ = eng.tick(12_000);
    assert!(eng.audio.is_bose());
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 12_500);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 20_000);
    assert!(!has_tau_route_cmd(&eng.tick(12_700).bus_tx));
    assert!(!has_tau_route_cmd(&eng.tick(20_200).bus_tx));

    let log = dump_flight_log(&mut eng, 20_300);
    assert!(
        log.contains("prewake_acc_wake=true bose_confirmed=false"),
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("reroute_on_bose_wake=true"))
            .count(),
        1,
        "self-healing late-Bose re-route must execute AT MOST ONCE:\n{log}"
    );
}

#[test]
fn prewake_non_bose_routes_at_900ms_and_unrefuted_bose_false_expires_at_2000ms() {
    // 1. Non-Bose expected (`bose_amp = false`): waits exact `900 ms` post-ACC settle.
    let mut non_bose = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: false,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = non_bose.on_bus_events(&[HwBusEvent::VbsReady], 500);
    let _ = non_bose.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        502,
    );
    let _ = non_bose.on_gpio106_acc(true, 5_000);
    assert_eq!(non_bose.next_poll_timeout_ms(5_895), 5);
    assert!(!has_tau_route_cmd(&non_bose.tick(5_899).bus_tx));
    let _ = non_bose.tick(5_900);
    let nb_route = non_bose.tick(5_960);
    assert!(nb_route.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
        old_src: crate::audio::AUDIO_SRC_NONE,
    }));
    let _ = non_bose.tick(6_020);
    assert!(non_bose.audio.tau_gate.is_routed());
    let _ = non_bose.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        6_040,
    );
    assert_eq!(non_bose.next_poll_timeout_ms(6_041), 100);

    // 2. Storage card moved from a Bose car to a genuine non-Bose car: `bose_amp=true` starts
    //    optimistic, suppresses `bose=false` at +225 ms, routes fallback at +1,200 ms, and
    //    cleanly flips `bose_amp=false` at +2,000 ms when no `bose=true` ever arrives.
    let mut moved = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = moved.on_bus_events(&[HwBusEvent::VbsReady], 500);
    let _ = moved.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        502,
    );
    let _ = moved.on_gpio106_acc(true, 10_000);
    let deferred = moved.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
    assert!(moved.audio.is_bose());
    assert!(deferred
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::Audio { .. })));

    let _ = moved.tick(11_200);
    let _ = moved.tick(11_260);
    let _ = moved.tick(11_320);
    assert!(moved.audio.tau_gate.is_routed());
    let _ = moved.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        11_350,
    );
    assert!(moved.audio.is_bose());
    assert_eq!(moved.next_poll_timeout_ms(11_995), 5);
    let pre_exp = moved.tick(11_999);
    assert!(moved.audio.is_bose());
    assert!(pre_exp.audio_hw.is_none());

    let exp = moved.tick(12_000);
    assert!(
        !moved.audio.is_bose(),
        "unrefuted bose=false must cleanly flip to non-Bose after 2,000 ms"
    );
    assert_eq!(exp.audio_hw.map(|h| h.bose_amp), Some(false));
    assert!(exp.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::Audio {
            bose_amp: false,
            ..
        }
    )));
    assert_eq!(moved.next_poll_timeout_ms(12_001), 100);
}

#[test]
fn quiesce_recovery_rearms_tau_wake_gate_and_aborted_acc_off_cancels_pending_drop() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 800);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        802,
    );
    assert!(has_tau_route_cmd(&eng.tick(803).bus_tx));
    let _ = eng.tick(863);
    let _ = eng.tick(923);
    assert!(eng.audio.tau_gate.is_routed());

    // ACC drops OFF -> enters Quiescing after debounce (`ACC_OFF_DEBOUNCE_MS`).
    let _ = eng.on_gpio106_acc(false, 10_000);
    let q_at = 10_000 + ACC_OFF_DEBOUNCE_MS;
    let _ = eng.tick(q_at + 50);
    assert!(eng.power.is_quiescing());

    // ACC returns ON out of Quiescing: resets `tau_gate.routed = false` and does NOT emit
    // premature TAU commands at T_acc + 0 ms; waits for Bose wake (`+825 ms`) + 100 ms settle!
    let rec_at = q_at + 100;
    let rec = eng.on_gpio106_acc(true, rec_at);
    assert!(!eng.power.is_quiescing());
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(!has_tau_route_cmd(&rec.bus_tx));
    assert!(!has_tau_route_cmd(&eng.tick(rec_at).bus_tx));

    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], rec_at + 225);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], rec_at + 825);
    assert!(!has_tau_route_cmd(&eng.tick(rec_at + 924).bus_tx));
    let _ = eng.tick(rec_at + 925);
    let rerouted = eng.tick(rec_at + 985);
    assert!(rerouted.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
        old_src: crate::audio::AUDIO_SRC_NONE,
    }));
    let _ = eng.tick(rec_at + 1_045);
    assert!(eng.audio.tau_gate.is_routed());

    // Aborted ACC-ON pulse (ACC OFF mid-wake while `bose=false` is deferred) cancels the
    // pending non-Bose drop so `bose_amp` never spuriously flips while ACC is OFF!
    let _ = eng.on_gpio106_acc(false, 20_000);
    let q2_at = 20_000 + ACC_OFF_DEBOUNCE_MS;
    let _ = eng.tick(q2_at + 50);
    let _ = eng.on_gpio106_acc(true, q2_at + 100);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], q2_at + 325);
    let _ = eng.on_gpio106_acc(false, q2_at + 500);
    let _ = eng.tick(q2_at + 3_000);
    assert!(
        eng.audio.is_bose(),
        "aborted ACC-ON pulse must cancel deferred bose=false drop"
    );
}

#[test]
fn post_acc_settle_suppresses_pre_route_bose_sync_and_quiesce_placeholder_hud_flashes() {
    let vol_frame = |vol| {
        HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(false),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(vol),
            ..crate::bus::AmpStatus2Snapshot::default()
        })
    };
    let find_ui = |out: &EngineStepOutput| {
        out.hal_events
            .iter()
            .find_map(|e| match e {
                HalEvent::VolumeUi(u) => Some(*u),
                _ => None,
            })
            .expect("expected VolumeUi")
    };

    // (a) Door-Open Pre-Wake: Bose sends initial `0x019b vol=11` at T_acc + 830 ms (> 500 ms
    //     after TAU's T_acc + 228 ms placeholder, and BEFORE T_route = T_acc + 924 ms while
    //     `routed_at_ms == None`): MUST stay `user_initiated == false`!
    let mut pw = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = pw.on_bus_events(&[HwBusEvent::VbsReady], 737);
    let _ = pw.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        739,
    );
    let _ = pw.on_gpio106_acc(true, 23_496);
    let ph = pw.on_bus_events(&[vol_frame(0)], 23_724);
    assert!(!find_ui(&ph).user_initiated);
    let _ = pw.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 23_725);
    let _ = pw.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 24_320);
    assert!(!pw.audio.tau_gate.is_routed());

    // Pre-route Bose sync at T_acc + 830 ms (`24_326 ms`, `602 ms` after `first_amp_rx_ms`!):
    let early_sync = pw.on_bus_events(&[vol_frame(11)], 24_326);
    assert_eq!(pw.audio.media_volume(), 11);
    assert!(
        !find_ui(&early_sync).user_initiated,
        "pre-route Bose 0x019b vol=11 at T_acc + 830 ms must NOT flash Volume HUD"
    );
    // Pre-route `0x01aa` mute echo must likewise stay silent.
    let early_mute = pw.on_bus_events(&[HwBusEvent::EntertainmentMute(true)], 24_327);
    assert!(!find_ui(&early_mute).user_initiated);
    let _ = pw.on_bus_events(&[HwBusEvent::EntertainmentMute(false)], 24_328);

    // Routes cleanly spaced at 24_420 -> 24_480 -> 24_540, confirms via 0x019D, and
    // post-settle knob turn at 25_100 (> 500 ms after 24_540) pops HUD immediately!
    assert!(has_tau_route_cmd(&pw.tick(24_420).bus_tx));
    assert!(has_tau_route_cmd(&pw.tick(24_480).bus_tx));
    assert!(has_tau_route_cmd(&pw.tick(24_540).bus_tx));
    let _ = pw.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        24_560,
    );
    let user_turn = pw.on_bus_events(&[vol_frame(12)], 25_100);
    assert!(find_ui(&user_turn).user_initiated);
    assert_eq!(find_ui(&user_turn).level, 12);

    // (b) Quiesce / starter-crank recovery: `first_amp_rx_ms` was already established during
    //     earlier driving (`vol=11`). On ACC recovery, TAU's booting placeholder `vol=0` at
    //     T_acc + 228 ms AND Bose's real `vol=11` at T_route + 53 ms MUST BOTH stay silent!
}

#[test]
fn quiesce_recovery_suppresses_placeholder_and_bose_restore_hud_flashes() {
    let mut q = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = q.on_bus_events(&[HwBusEvent::VbsReady], 800);
    let _ = q.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        802,
    );
    let _ = q.tick(803);
    let _ = q.tick(863);
    let _ = q.tick(923);
    let _ = q.on_bus_events(&[amp_vol_frame(11)], 950);
    assert_eq!(q.audio.media_volume(), 11);

    // ACC OFF -> Quiescing -> ACC ON after `ACC_OFF_DEBOUNCE_MS`:
    let _ = q.on_gpio106_acc(false, 10_000);
    let q_at = 10_000 + ACC_OFF_DEBOUNCE_MS;
    let _ = q.tick(q_at + 50);
    assert!(q.power.is_quiescing());
    let rec_at = q_at + 100;
    let _ = q.on_gpio106_acc(true, rec_at);
    assert!(!q.audio.tau_gate.is_routed());

    let q_placeholder = q.on_bus_events(&[amp_vol_frame(0)], rec_at + 228);
    assert!(
        !find_volume_ui(&q_placeholder).user_initiated,
        "quiesce recovery placeholder vol=0 at T_acc + 228 ms must NOT flash Volume HUD"
    );
    let _ = q.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], rec_at + 229);
    let _ = q.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], rec_at + 825);
    assert!(has_tau_route_cmd(&q.tick(rec_at + 925).bus_tx));
    assert!(has_tau_route_cmd(&q.tick(rec_at + 985).bus_tx));
    assert!(has_tau_route_cmd(&q.tick(rec_at + 1_045).bus_tx));

    let q_restore = q.on_bus_events(&[amp_vol_frame(11)], rec_at + 1_098);
    assert_eq!(q.audio.media_volume(), 11);
    assert!(q.audio.tau_gate.is_route_confirmed());
    assert!(
        !find_volume_ui(&q_restore).user_initiated,
        "post-route Bose vol=11 sync at T_route + 53 ms must NOT flash Volume HUD"
    );

    let q_knob = q.on_bus_events(&[amp_vol_frame(12)], rec_at + 1_600);
    assert!(find_volume_ui(&q_knob).user_initiated);
    assert_eq!(find_volume_ui(&q_knob).level, 12);
}

#[test]
fn safe_shutdown_during_post_acc_wake_blocks_cmumedia_unmute_and_cancels_bose_drop() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        702,
    );
    let _ = eng.on_gpio106_acc(true, 10_000);
    let _ = eng.on_bus_events(&[HwBusEvent::BatteryMv(11_400)], 10_100);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_225);
    assert!(eng.audio.is_bose());

    // SafeShutdown armed with sustained critical battery (`11.4 V`) while `power.acc_on` is
    // STILL `true`: once `SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS` (`3_000 ms`) expires, EmitShutdown
    // mutes Bose (`TauMute(true, EVENT)`), sets `quiescing = true`, resets `tau_gate.routed`,
    // and blocks any subsequent TAU routing / Bose unmute or transient drop!
    let _ = eng.on_bus_events(&[HwBusEvent::SafeShutdown], 10_400);
    let fire_at = 10_400 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS;
    let ss = eng.tick(fire_at);
    assert!(eng.power.acc_on());
    assert!(eng.power.is_quiescing());
    assert!(ss.bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: crate::audio::MUTE_TYPE_EVENT,
    }));
    assert_eq!(eng.next_poll_timeout_ms(fire_at), 100);

    // Even if `AmpTrim(bose=false / true)` arrives while quiescing and time advances into
    // `powerdown_sent`, TauRouteGate MUST emit ZERO CMUMEDIA / TauMute(false) commands and
    // MUST NOT flip `bose_amp = false`!
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], fire_at + 100);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], fire_at + 400);
    for t in [
        fire_at + 500,
        fire_at + 1_200,
        fire_at + 2_000,
        fire_at + 2_500,
    ] {
        let step = eng.tick(t);
        assert!(
            !has_tau_route_cmd(&step.bus_tx),
            "SafeShutdown/quiescing must NEVER unmute or route TAU at t={t}: {:?}",
            step.bus_tx
        );
    }
    assert!(!eng.audio.tau_gate.is_routed());
    assert!(eng.audio.is_bose());
}

#[test]
fn prewake_acc_on_defers_transient_019c_eq_polls_0244_and_gates_0243_in_stealth() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(eng.power.is_stealth_dark());

    // 1. Pre-Wake: VBS Ready + LastMode + 0x0245 arrive while stealth_dark=true.
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 737);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        739,
    );
    let pw_vol = eng.on_bus_events(
        &[HwBusEvent::PromptVolumes {
            bthf_vol: 20,
            ringtone_vol: 15,
            navi_vol: 18,
        }],
        745,
    );
    assert!(eng.audio.is_vol_mgr_hydrated());
    assert!(
        !pw_vol.persistence.hw_prefs,
        "no hw-prefs write during stealth"
    );
    assert!(pw_vol.bus_tx.is_empty());

    // Even with vol_mgr_hydrated=true, prompt volume edits during stealth_dark MUST NOT emit 0x0243!
    let (_, stealth_cmd) = eng.handle_command(
        HalCommand::SetVolume {
            level: 25,
            stream: Some(AudioStream::Nav),
        },
        1_000,
    );
    assert!(
        stealth_cmd
            .bus_tx
            .iter()
            .all(|c| !matches!(c, HwBusCommand::TauSetPromptVolumes { .. })),
        "must NOT emit 0x0243 while stealth_dark: {:?}",
        stealth_cmd.bus_tx
    );

    // 2. ACC ON wake emits TauGetPromptVolumes (0x0244) and ZERO TAU routing commands at T+0!
    let acc_out = eng.on_gpio106_acc(true, 10_000);
    assert!(acc_out.bus_tx.contains(&HwBusCommand::TauGetPromptVolumes));
    assert!(!has_tau_route_cmd(&acc_out.bus_tx));

    // Re-hydrate 0x0245 response right after ACC-ON wake poll (`nav=18`).
    let _ = eng.on_bus_events(
        &[HwBusEvent::PromptVolumes {
            bthf_vol: 20,
            ringtone_vol: 15,
            navi_vol: 18,
        }],
        10_020,
    );

    // P1-2: At T_acc + 100 ms (`10_100 ms`, BEFORE 0x019C bose=false arrives at 10_225 ms so
    // `has_pending_bose_transient()` is still false!), a booting TAU placeholder `0x019B`
    // (`Nav vol=0`) during `in_post_acc_settle` MUST NOT clobber `nav_vol=18` or emit `0x0243`!
    let early_019b = eng.on_bus_events(
        &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
            navi_vol_active: Some(true),
            volume: Some(0),
            ..crate::bus::AmpStatus2Snapshot::default()
        })],
        10_100,
    );
    assert!(
        early_019b.bus_tx.is_empty(),
        "post-ACC pre-route 0x019B must NEVER emit 0x0243: {:?}",
        early_019b.bus_tx
    );
    assert_eq!(eng.audio.nav_volume(), 18);

    // 3. T_acc + 225 ms: transient `0x019c` with `bose_amp=false` + bogus EQ MUST be deferred
    //    without mutating `bose_amp` OR `AudioController::eq`!
    assert_prewake_transient_019c_deferred_until_bose_wake(&mut eng);
}

fn assert_prewake_transient_019c_deferred_until_bose_wake(eng: &mut MzdCoreEngine) {
    use mzd_protocol::AudioEqParam;
    let blip = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            audiopilot: Some(false),
            centerpoint: Some(false),
            bose_amp: Some(false),
            bass: Some(6),
            treble: Some(-6),
            balance: Some(8),
            fade: Some(-8),
            speed_volume: Some(7),
        })],
        10_225,
    );
    assert!(eng.audio.is_bose());
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Treble), Some(&0));
    assert!(!eng
        .audio
        .eq_values()
        .contains_key(&AudioEqParam::SpeedVolume));
    assert!(!blip.persistence.hw_prefs);
    assert!(blip
        .hal_events
        .iter()
        .all(|e| !matches!(e, HalEvent::Audio { .. })));

    // Partial-mask EQ-only 0x019c while `pending_bose_false_drop` is active is also suppressed!
    let partial_blip = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bass: Some(5),
            ..AmpStatus1Snapshot::default()
        })],
        10_250,
    );
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));
    assert!(partial_blip.hal_events.is_empty());

    // 4. T_acc + 824 ms: real Bose 0x019c wakes -> hydrates Treble=-1, Centerpoint=1, AudioPilot=1!
    let bose_wake = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            audiopilot: Some(true),
            centerpoint: Some(true),
            bose_amp: Some(true),
            bass: Some(0),
            treble: Some(-1),
            balance: Some(0),
            fade: Some(0),
            speed_volume: Some(0),
        })],
        10_824,
    );
    assert!(eng.audio.is_bose());
    assert!(bose_wake.persistence.hw_prefs);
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

    // +100 ms settle starts spaced CMUMEDIA route cleanly (`10_924` -> `10_984` -> `11_044`).
    let route_tick0 = eng.tick(10_924);
    assert!(has_tau_route_cmd(&route_tick0.bus_tx));
    let _ = eng.tick(10_984);
    let _ = eng.tick(11_044);
    assert!(eng.audio.tau_gate.is_routed());
}

#[test]
fn prewake_standard_car_preserves_deferred_019c_eq_on_expiry() {
    use mzd_protocol::AudioEqParam;
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true, // Default before standard trim is detected
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        }],
        710,
    );
    let _ = eng.on_gpio106_acc(true, 10_000);

    // Standard car emits 0x019C (bose=false + custom EQ) at T_acc + 225 ms -> deferred for 2 s.
    let _ = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            audiopilot: Some(false),
            centerpoint: Some(false),
            bose_amp: Some(false),
            bass: Some(2),
            treble: Some(-2),
            balance: Some(3),
            fade: Some(-3),
            speed_volume: Some(5),
        })],
        10_225,
    );
    // Partial-mask follow-up merges into deferred snapshot while still keeping live EQ untouched.
    let _ = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bass: Some(4),
            ..AmpStatus1Snapshot::default()
        })],
        10_250,
    );
    assert!(eng.audio.is_bose());
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&0));

    // At T_acc + 2,000 ms (12,000 ms), suppression window expires -> flips to Standard trim
    // AND hydrates the cached deferred 0x019C EQ values (including SpeedVolume=5)!
    let exp = eng.tick(12_000);
    assert!(!eng.audio.is_bose());
    assert!(exp.persistence.hw_prefs);
    assert_eq!(eng.audio.eq_values().get(&AudioEqParam::Bass), Some(&4));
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
}

#[test]
fn camera_ever_detected_keeps_6v_warm_after_idle_streamoff_and_persists_across_boots() {
    let dir =
        std::env::temp_dir().join(format!("mzd-w25-cam-detected-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let prefs_path = dir.join("hw-prefs.cfg");

    // 1. Cameraless / bench CMU: never sees Locked -> camera_ever_detected stays false,
    //    no hw-prefs write, and 6 V rail turns OFF after 30 s boot cooldown.
    let mut bench = MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
    assert!(!bench.camera_ever_detected());
    assert_eq!(
        bench.tick(100).bus_tx,
        vec![HwBusCommand::CameraPower(true)]
    );
    let bench_no_sig = bench.on_camera_signal_state(CameraSignalState::NoSignal, 1_000);
    assert!(!bench.camera_ever_detected());
    assert!(!bench_no_sig.persistence.hw_prefs);
    assert_eq!(
        bench.tick(35_000).bus_tx,
        vec![HwBusCommand::CameraPower(false)]
    );

    // 2. Real-car camera warm-keep sequence:
    //    Reverse locks camera -> latches camera_ever_detected + persists hw-prefs once ->
    //    exits Reverse -> mzd-cam IDLE_STREAMOFF drops cam_signal back to Unknown ->
    //    highway >= 20 km/h for 10 s turns 6 V OFF -> slowing <= 15 km/h to park
    //    RE-ENABLES 6 V power BEFORE Reverse engages!
    let mut car = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(!car.camera_ever_detected());
    let _ = car.on_gpio43_edge(true, 1_000);
    let lock_out = car.on_camera_signal_state(CameraSignalState::Locked, 1_350);
    assert!(car.camera_ever_detected());
    assert!(lock_out.persistence.hw_prefs);
    // Repeat Locked must NOT re-trigger hw-prefs writes.
    let dup_lock = car.on_camera_signal_state(CameraSignalState::Locked, 1_400);
    assert!(!dup_lock.persistence.hw_prefs);

    // Persist hw-prefs to disk for Boot #2 check below.
    car.export_hw_prefs()
        .save_file_atomic(&prefs_path)
        .expect("save hw-prefs");

    // Exit Reverse at 5 s; 3 s later (8 s) mzd-cam enters IDLE_STREAMOFF (cam_signal -> Unknown).
    let _ = car.on_gpio43_edge(false, 5_000);
    let idle_out = car.on_camera_signal_state(CameraSignalState::Unknown, 8_000);
    assert!(!idle_out.persistence.hw_prefs);
    assert_eq!(
        car.snapshot(8_000).camera_sig_state,
        CameraSignalState::Unknown as u8
    );
    assert!(car.camera_ever_detected());

    // Past 30 s post-Reverse cooldown at low speed (10 km/h): 6 V power MUST STAY ON!
    let _ = car.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 100,
            gear: VehicleGear::Drive,
        }],
        40_000,
    );
    assert!(
        car.tick(40_000).bus_tx.is_empty(),
        "6 V rail must stay warm <= 15 km/h even after IDLE_STREAMOFF dropped cam_signal to Unknown"
    );

    // Highway cruise (>= 20 km/h for 10 s): 6 V rail turns OFF cleanly.
    let _ = car.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 500,
            gear: VehicleGear::Drive,
        }],
        50_000,
    );
    assert!(car.tick(50_000).bus_tx.is_empty());
    assert_eq!(
        car.tick(60_000).bus_tx,
        vec![HwBusCommand::CameraPower(false)]
    );

    // 30 minutes later (1890 s), driver slows to 12 km/h to park -> 6 V rail RE-ENABLES
    // BEFORE shifting into Reverse so ADV7182 has pre_lock=1!
    let _ = car.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 120,
            gear: VehicleGear::Drive,
        }],
        1_885_000,
    );
    assert_eq!(
        car.tick(1_885_000).bus_tx,
        vec![HwBusCommand::CameraPower(true)]
    );

    // 3. Boot #2 (forward-pullout drive — NEVER shifts into Reverse at departure!):
    //    Hydrates camera_ever_detected=true from hw-prefs.cfg so 6 V stays warm & re-enables < 15 km/h!
    let mut car2 = MzdCoreEngine::new(
        EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(car2.camera_ever_detected());
    assert_eq!(car2.tick(100).bus_tx, vec![HwBusCommand::CameraPower(true)]);
    // Past 30 s boot cooldown at 0 km/h with cam_signal still Unknown -> MUST stay ON!
    assert!(car2.tick(35_000).bus_tx.is_empty());
    // Highway >= 20 km/h for 10 s -> OFF, then slow <= 15 km/h -> ON!
    let _ = car2.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 400,
            gear: VehicleGear::Drive,
        }],
        40_000,
    );
    assert!(car2.tick(40_000).bus_tx.is_empty());
    assert_eq!(
        car2.tick(50_000).bus_tx,
        vec![HwBusCommand::CameraPower(false)]
    );
    let _ = car2.on_bus_events(
        &[HwBusEvent::WheelSpeed {
            speed_kph_x10: 100,
            gear: VehicleGear::Drive,
        }],
        90_000,
    );
    assert_eq!(
        car2.tick(90_000).bus_tx,
        vec![HwBusCommand::CameraPower(true)]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prewake_dropped_01b4_bounded_retry_019d_confirm_and_zero_hud_flash() {
    use crate::bus::{TauStatusSnapshot, TAU_CONNECT_CONNECTED, TAU_CONNECT_DISCONNECTED};

    // Exact real-car Pre-Wake replay (`acc=false, prewake=true, bose=true`):
    // - Pre-Wake: VBS Ready @ 858, LastMode @ 860, VolMgr @ 864 -> ZERO TAU route TX.
    // - ACC ON @ 5,423 ms -> emits `TauQueryStatus` (0x01D5 [95,01]) + `TauGetPromptVolumes`,
    //   ZERO premature TAU route TX at T+0.
    // - VIP replies `0x0195 Disconnected (2)` @ 5,440 ms; TAU placeholder `0x019B vol=0` @ 5,654;
    //   transient `0x019C bose=false` @ 5,655 (deferred!); `0x019C bose=true` @ 6,252.
    // - Because `0x0195` explicitly said `Disconnected`, gate waits for `0x0195 Connected (1)`
    //   @ 6,300 ms -> +100 ms settle starts Attempt #1 @ 6,400 ms (60 ms spaced!).
    // - Waking TAU drops Attempt #1 (sends `0x019D active_src=0x00`) & Retry #1 (+600 ms = 7,000);
    //   Retry #2 (+1,400 ms = 7,800) succeeds -> TAU replies `0x019D active_src=0x10` @ 7,890
    //   (while `EventMute OFF` STILL fires at 7,920!) and `0x019B vol=9` @ 7,950 (SILENT `ui=0`!).
    // - Remaining retries (+2,600 / +4,200 ms) are cancelled immediately (`next_poll_timeout_ms=100`);
    //   post-settle physical knob turn @ 8,500 pops Volume HUD (`ui=1`).
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: false,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(eng.power.is_stealth_dark());

    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 858);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        860,
    );
    let _ = eng.on_bus_events(
        &[HwBusEvent::PromptVolumes {
            bthf_vol: 25,
            ringtone_vol: 14,
            navi_vol: 28,
        }],
        864,
    );
    assert!(!has_tau_route_cmd(&eng.tick(4_000).bus_tx));

    // 1. ACC ON @ 5,423 ms -> proactively sends `0x01D5 [95, 01]` (`TauQueryStatus`) + `0x0244`.
    let acc_out = eng.on_gpio106_acc(true, 5_423);
    assert!(acc_out.bus_tx.contains(&HwBusCommand::TauQueryStatus));
    assert!(acc_out.bus_tx.contains(&HwBusCommand::TauGetPromptVolumes));
    assert!(!has_tau_route_cmd(&acc_out.bus_tx));

    // 2. VIP replies `0x0195 Disconnected (2)` @ 5,440 ms while TAU is still powered off.
    let _ = eng.on_bus_events(
        &[HwBusEvent::TauStatus(
            TauStatusSnapshot {
                tau_type: Some(0),
                dest_code: Some(1),
                xm_config: Some(1),
                connect_standby: Some(TAU_CONNECT_DISCONNECTED),
                rses_connect: Some(0),
                aux_connect: Some(0),
                dab_config: Some(0),
                ..TauStatusSnapshot::default()
            }
            .with_raw(&[0x7f, 0x00, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00]),
        )],
        5_440,
    );

    // 3. TAU placeholder `0x019B vol=0` @ 5,654 + transient `0x019C bose=false` @ 5,655 + `bose=true` @ 6,252.
    let vol_frame = |vol| {
        HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(false),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(vol),
            ..crate::bus::AmpStatus2Snapshot::default()
        })
    };
    let _ = eng.on_bus_events(&[vol_frame(0)], 5_654);
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 5_655);
    assert!(eng.audio.is_bose());
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 6_252);

    // Even at 6,352 (+100 ms after bose=true), `0x0195` still says Disconnected -> waits for
    // `0x0195 Connected (1)` (bounded by 5,423 + 1,200 = 6,623)!
    assert!(!has_tau_route_cmd(&eng.tick(6_299).bus_tx));

    // 4. `0x0195 Connected (1)` arrives @ 6,300 -> +100 ms settle starts Attempt #1 @ 6,400!
    let _ = eng.on_bus_events(
        &[HwBusEvent::TauStatus(
            TauStatusSnapshot {
                tau_type: Some(0),
                dest_code: Some(1),
                xm_config: Some(1),
                connect_standby: Some(TAU_CONNECT_CONNECTED),
                rses_connect: Some(0),
                aux_connect: Some(0),
                dab_config: Some(0),
                ..TauStatusSnapshot::default()
            }
            .with_raw(&[0x7f, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00]),
        )],
        6_300,
    );
    assert_eq!(eng.next_poll_timeout_ms(6_395), 5);
    assert!(!has_tau_route_cmd(&eng.tick(6_399).bus_tx));

    // Attempt #1 spaced 60 ms apart (`6,400` -> `6,460` -> `6,520`).
    let a1_s0 = eng.tick(6_400);
    assert_eq!(
        a1_s0.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    assert!(!has_tau_route_cmd(&eng.tick(6_459).bus_tx));
    let a1_s1 = eng.tick(6_460);
    assert_eq!(
        a1_s1.bus_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }]
    );
    let a1_s2 = eng.tick(6_520);
    assert_eq!(
        a1_s2.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    assert!(eng.audio.tau_gate.is_routed());
    assert!(!eng.audio.tau_gate.is_route_confirmed());

    // 5. Waking TAU dropped Attempt #1 (`0x019D active_src=0x00 NONE` does NOT confirm!).
    assert_dropped_01b4_retries_and_confirm(&mut eng);
}

fn assert_dropped_01b4_retries_and_confirm(eng: &mut MzdCoreEngine) {
    assert_dropped_01b4_retry_1(eng);
    assert_dropped_01b4_retry_2_confirm_and_logs(eng);
}

fn assert_dropped_01b4_retry_1(eng: &mut MzdCoreEngine) {
    use crate::bus::SoundSelectStatusSnapshot;
    let _ = eng.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            SoundSelectStatusSnapshot {
                active_src: 0x00,
                interrupt_idx: 0,
                ducking_state: Some(0),
                ..SoundSelectStatusSnapshot::default()
            }
            .with_raw(&[0x01, 0x00, 0x00, 0x00]),
        )],
        6_600,
    );
    assert!(!eng.audio.tau_gate.is_route_confirmed());

    // 6. Retry #1 fires at 6,400 + 600 = 7,000 ms (spaced 60 ms apart: 7,000 / 7,060 / 7,120).
    assert!(!has_tau_route_cmd(&eng.tick(6_999).bus_tx));
    let r1_s0 = eng.tick(7_000);
    assert_eq!(
        r1_s0.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    let r1_s1 = eng.tick(7_060);
    assert_eq!(
        r1_s1.bus_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }]
    );
    let r1_s2 = eng.tick(7_120);
    assert_eq!(
        r1_s2.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    assert!(!eng.audio.tau_gate.is_route_confirmed());
}

fn assert_dropped_01b4_retry_2_confirm_and_logs(eng: &mut MzdCoreEngine) {
    use crate::bus::SoundSelectStatusSnapshot;
    // 7. Retry #2 fires at 6,400 + 1,400 = 7,800 ms (7,800 EventMute ON -> 7,860 SourceSelect).
    assert!(!has_tau_route_cmd(&eng.tick(7_799).bus_tx));
    assert!(has_tau_route_cmd(&eng.tick(7_800).bus_tx));
    assert_eq!(
        eng.tick(7_860).bus_tx,
        vec![HwBusCommand::TauSourceSelect {
            new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            old_src: crate::audio::AUDIO_SRC_NONE,
        }]
    );

    // TAU accepts Retry #2 and emits `0x019D active_src=0x10 CMUMEDIA` at 7,890 ms!
    let _ = eng.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                interrupt_idx: 0,
                ducking_state: Some(0),
                ..SoundSelectStatusSnapshot::default()
            }
            .with_raw(&[0x01, 0x10, 0x00, 0x00]),
        )],
        7_890,
    );
    assert!(eng.audio.tau_gate.is_route_confirmed());

    // EventMute OFF MUST STILL emit at 7,920 ms (never leave TAU stuck event-muted!).
    let r2_s2 = eng.tick(7_920);
    assert_eq!(
        r2_s2.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: false,
            mute_type: crate::audio::MUTE_TYPE_EVENT,
        }]
    );
    assert_eq!(
        eng.next_poll_timeout_ms(7_921),
        100,
        "confirmation must cancel remaining retries immediately -> 100 ms idle"
    );

    // 8. Initial post-retry `0x019B vol=9` @ 7,950 hydrates silently (`ui=0`, ZERO Volume HUD!).
    let recover_vol = eng.on_bus_events(&[amp_vol_frame(9)], 7_950);
    assert!(
        !find_volume_ui(&recover_vol).user_initiated,
        "initial post-retry 0x019B vol=9 must NOT flash unsolicited Volume HUD"
    );
    assert_eq!(eng.audio.media_volume(), 9);

    // 9. Remaining retry timestamps (`9,000` & `10,600`) emit ZERO TAU route commands!
    assert!(!has_tau_route_cmd(&eng.tick(9_000).bus_tx));
    assert!(!has_tau_route_cmd(&eng.tick(10_600).bus_tx));

    // 10. Post-settle physical volume knob turn (`8,500 ms` -> `> 500 ms` after `7,920`, `9 -> 10`)
    //     immediately pops Volume HUD (`ui=1`)!
    let knob_turn = eng.on_bus_events(&[amp_vol_frame(10)], 8_500);
    let knob_ui = find_volume_ui(&knob_turn);
    assert!(knob_ui.user_initiated);
    assert_eq!(knob_ui.level, 10);

    // Verify flight recorder contains every single closed-loop TAU retry telemetry milestone!
    let log = dump_flight_log(eng, 10_700);
    assert!(
        log.contains("tau_status connect=Some(2)(Disconnected)"),
        "{log}"
    );
    assert!(
        log.contains("tau_status connect=Some(1)(Connected)"),
        "{log}"
    );
    assert!(log.contains("tau_route_step attempt=1 done=false"), "{log}");
    assert!(log.contains("tau_route_step attempt=1 done=true"), "{log}");
    assert!(log.contains("retry=true attempt=2"), "{log}");
    assert!(log.contains("retry=true attempt=3"), "{log}");
    assert!(
        log.contains("sound_select active_src=0x10 int=0 duck=0 confirmed=true raw=01100000"),
        "{log}"
    );
}

#[test]
fn eq_pending_tx_settle_and_flight_recorder_logs() {
    let rev = Arc::new(DualSourceReverse::new());
    let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

    // User drags Bass -> +4 at t=1_000 ms
    let (ack, set_out) = eng.handle_command(
        HalCommand::SetEq {
            param: mzd_protocol::AudioEqParam::Bass,
            value: 4,
        },
        1_000,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    assert_eq!(
        set_out.bus_tx,
        vec![HwBusCommand::TauEq {
            param: mzd_protocol::AudioEqParam::Bass,
            value: 4,
        }]
    );

    // Stale pre-TX 0x019c (Bass=0) at t=1_150 ms is suppressed (zero snap-back, zero Audio event!)
    let stale_out = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bass: Some(0),
            ..AmpStatus1Snapshot::default()
        })],
        1_150,
    );
    assert!(
        !stale_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::Audio { .. })),
        "stale pre-TX 0x019c echo must not emit HalEvent::Audio: {:?}",
        stale_out.hal_events
    );
    assert_eq!(
        eng.audio.eq_values().get(&mzd_protocol::AudioEqParam::Bass),
        Some(&4)
    );

    // After 450 ms settle window expires (t=1_500), authoritative TAU Bass=3 applies & logs!
    let exp_out = eng.on_bus_events(
        &[HwBusEvent::AmpStatus1(AmpStatus1Snapshot {
            bass: Some(3),
            ..AmpStatus1Snapshot::default()
        })],
        1_500,
    );
    assert!(exp_out
        .hal_events
        .iter()
        .any(|e| matches!(e, HalEvent::Audio { .. })));
    assert_eq!(
        eng.audio.eq_values().get(&mzd_protocol::AudioEqParam::Bass),
        Some(&3)
    );

    let log = dump_flight_log(&mut eng, 1_600);
    assert!(log.contains("amp_eq_tx param=Bass val=4"), "{log}");
    assert!(log.contains("amp_eq_rx bose=true bass=Some(3)"), "{log}");
}

#[test]
fn pre_v70_vip_13b_019b_ui_suppression_prompt_sync_and_3b_019d_confirm() {
    use crate::bus::{AmpStatus2Snapshot, SoundSelectStatusSnapshot};

    for bose in [true, false] {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: bose,
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 500);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            510,
        );
        let _ = eng.on_bus_events(
            &[HwBusEvent::PromptVolumes {
                bthf_vol: 20,
                ringtone_vol: 14,
                navi_vol: 18,
            }],
            520,
        );

        // Boot-burst 13 B 0x019B (slot 10 vol=5) updates state silently (`ui=0`).
        let raw_13 = [0xff, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5];
        let boot_out = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    event_mute: Some(false),
                    sw_mute: Some(false),
                    system_mute: Some(false),
                    bthf_vol_active: Some(false),
                    ringtone_vol_active: Some(false),
                    navi_vol_active: Some(false),
                    volume: Some(5),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&raw_13),
            )],
            600,
        );
        assert!(boot_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::VolumeUi(ui) if !ui.user_initiated && ui.level == 5)));

        // Route CMUMEDIA and confirm via pre-v70 3-byte 0x019D (preserving NAVI int=1, duck=None).
        let _ = eng.tick(600);
        let _ = eng.tick(660);
        let _ = eng.on_bus_events(
            &[HwBusEvent::SoundSelectStatus(
                SoundSelectStatusSnapshot {
                    active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                    interrupt_idx: 1,
                    ducking_state: None,
                    ..SoundSelectStatusSnapshot::default()
                }
                .with_raw(&[0x01, 0x10, 0x01]),
            )],
            690,
        );
        assert!(eng.audio.tau_gate.is_route_confirmed());
        let _ = eng.tick(720);

        // Steady-state knob turn pops Volume HUD (`ui=1`), and BTHF prompt change emits 0x0243.
        let knob_out = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    bthf_vol_active: Some(false),
                    volume: Some(9),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&raw_13),
            )],
            5_000,
        );
        assert!(knob_out
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::VolumeUi(ui) if ui.user_initiated && ui.level == 9)));

        let call_out = eng.on_bus_events(
            &[HwBusEvent::AmpStatus2(
                AmpStatus2Snapshot {
                    bthf_vol_active: Some(true),
                    volume: Some(30),
                    ..AmpStatus2Snapshot::default()
                }
                .with_raw(&[0xff, 0x0f, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 30]),
            )],
            5_200,
        );
        assert!(call_out
            .bus_tx
            .contains(&HwBusCommand::TauSetPromptVolumes {
                bthf_vol: 30,
                ringtone_vol: 14,
                navi_vol: 18,
            }));

        let log = dump_flight_log(&mut eng, 5_300);
        assert!(
            log.contains("sound_select active_src=0x10 int=1 duck=none confirmed=true raw=011001"),
            "{log}"
        );
    }
}

#[test]
fn reverse_paused_quiesce_acc_on_unmutes_stealth_and_logs_wake_probe_and_final_tx() {
    use crate::bus::{TauStatusSnapshot, TAU_CONNECT_STANDBY};

    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 100);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        110,
    );

    // 1. Enter AccOff Quiescing -> audio becomes stealth-muted (driver music_muted stays false).
    let _ = eng.on_gpio106_acc(false, 1_000);
    let _ = eng.tick(1_000 + crate::power::ACC_OFF_DEBOUNCE_MS);
    assert!(eng.power.is_quiescing());
    assert!(eng.audio.hw_target().muted);

    // Arm quiesce flush & verify next_poll_timeout_ms drops to 5 ms while awaiting flush.
    eng.power.begin_quiesce_flush();
    let _ = eng.power.on_guest_powerdown_ready_checked(4_010, false);
    assert_eq!(eng.next_poll_timeout_ms(4_050), 5);

    // 2. Reverse pauses Quiescing back to AccOffDebounce (`is_quiescing()` becomes false while
    //    `stealth_muted` is STILL true), then ACC returns ON -> stealth mute MUST clear while
    //    preserving the driver's own entertainment mute independently!
    let _ = eng.audio.set_mute(true);
    let _ = eng.on_gpio43_edge(true, 4_060);
    assert!(!eng.power.is_quiescing());
    assert!(eng.audio.hw_target().muted);
    let wake = eng.on_gpio106_acc(true, 4_100);
    assert!(!eng.audio.hw_target().muted);
    assert!(eng.audio.is_music_muted());
    assert!(wake.audio_hw.is_some());
    let _ = eng.on_gpio43_edge(false, 4_200);

    // 3. Explicit Standby postpones route to 4_100 + 1_200 + 1_400 = 6_700, fires read-only
    //    wake probe at 4_100 + 1_200 + 600 = 5_900, and logs tau_final_tx when all retries miss.
    let _ = eng.on_bus_events(
        &[HwBusEvent::TauStatus(TauStatusSnapshot {
            connect_standby: Some(TAU_CONNECT_STANDBY),
            ..TauStatusSnapshot::default()
        })],
        4_300,
    );
    let probe_out = eng.tick(5_900);
    assert_eq!(probe_out.bus_tx, vec![HwBusCommand::TauQueryStatus]);

    for start in [6_700u64, 7_300, 8_100, 9_300, 10_900] {
        let _ = eng.tick(start);
        let _ = eng.tick(start + 60);
        let _ = eng.tick(start + 120);
    }
    let log = dump_flight_log(&mut eng, 11_100);
    assert!(
        log.contains("tau_wake waiting_for_connected status_probe=true"),
        "{log}"
    );
    assert!(log.contains("tau_final_tx confirmed=false"), "{log}");

    // 4. Dying-alternator Quiescing(LowVoltage) while acc_on == true: an ignored CAN Ignition(Run)
    //    frame MUST NOT clear stealth mute or request LVDS wake.
    let mut alt = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = alt.on_bus_events(&[HwBusEvent::BatteryMv(11_200)], 1_000);
    let _ = alt.on_bus_events(&[HwBusEvent::SafeShutdown], 2_000);
    let _ = alt.tick(5_000);
    assert!(alt.power.is_quiescing());
    assert!(alt.audio.hw_target().muted);
    let ign_out = alt.on_bus_events(
        &[HwBusEvent::IgnitionChanged(
            mzd_protocol::IgnitionState::Run,
        )],
        5_050,
    );
    assert!(alt.power.is_quiescing());
    assert!(alt.audio.hw_target().muted);
    assert!(!ign_out.lvds_wake_requested);
}

#[test]
fn engine_swc_mute_within_focus_grace_pops_once_and_never_mutes_active_voice() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 500);
    let _ = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        }],
        502,
    );
    let _ = eng.tick(503);
    let _ = eng.tick(563);
    let _ = eng.tick(623);
    let _ = eng.on_bus_events(&[amp_vol_frame(8)], 650);

    // 1. Voice prompt active: SwcMute MUST NOT emit TauMute onto 0x18 (Voice), MUST keep
    //    TLV320 unmuted, and MUST emit UserMute HUD with latched_stream=Voice.
    let (_, voice_on) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Voice,
            active: true,
        },
        5_000,
    );
    assert!(voice_on.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: crate::audio::AUDIO_SRC_RINGTONE_PROMPT,
        old_src: crate::audio::AUDIO_SRC_CMUMEDIA,
    }));

    let mut mute_during_voice = EngineStepOutput::default();
    eng.process_input(
        MzdInputEvent::button(5_200, CarKey::SwcMute, true, 1),
        5_200,
        &mut mute_during_voice,
    );
    assert!(
        mute_during_voice
            .bus_tx
            .iter()
            .all(|c| !matches!(c, HwBusCommand::TauMute { .. })),
        "SwcMute during Voice must defer SoftMute and never mute 0x18: {:?}",
        mute_during_voice.bus_tx
    );
    assert!(!eng.audio.hw_target().muted);
    let voice_mute_ui = find_volume_ui(&mute_during_voice);
    assert!(voice_mute_ui.user_initiated);
    assert_eq!(voice_mute_ui.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(voice_mute_ui.display_stream, AudioStream::Media);
    assert_eq!(voice_mute_ui.latched_stream, AudioStream::Voice);

    // 2. Voice ends at 10,000 ms -> switches back to Media and flushes deferred SoftMute.
    let (_, voice_off) = eng.handle_command(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Voice,
            active: false,
        },
        10_000,
    );
    assert_eq!(
        voice_off.bus_tx,
        vec![
            HwBusCommand::MicPower(false),
            HwBusCommand::TauSourceSelect {
                new_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                old_src: crate::audio::AUDIO_SRC_RINGTONE_PROMPT,
            },
            HwBusCommand::TauMute {
                muted: true,
                mute_type: crate::audio::MUTE_TYPE_SOFT,
            },
        ]
    );

    // 3. Bose returns two-frame muted Media sync inside 600 ms grace: zero HUD pop.
    let f1 = eng.on_bus_events(&[amp_vol_frame(8)], 10_113);
    assert!(!find_volume_ui(&f1).user_initiated);
    let f2 = eng.on_bus_events(
        &[HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
            event_mute: Some(false),
            sw_mute: Some(true),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(8),
            ..crate::bus::AmpStatus2Snapshot::default()
        })],
        10_144,
    );
    assert!(!find_volume_ui(&f2).user_initiated);
    assert!(eng.audio.is_music_muted());

    // 4. Intentional SwcMute unmute INSIDE the 600 ms grace window (10,300 ms) STILL pops
    //    UserMute immediately, and trailing 0x019b echo at 10,340 ms does not double-pop!
    let mut unmute_in_grace = EngineStepOutput::default();
    eng.process_input(
        MzdInputEvent::button(10_300, CarKey::SwcMute, true, 2),
        10_300,
        &mut unmute_in_grace,
    );
    let unmute_ui = find_volume_ui(&unmute_in_grace);
    assert!(unmute_ui.user_initiated);
    assert_eq!(unmute_ui.event_origin, VolumeEventOrigin::UserMute);
    assert!(!unmute_ui.music_muted);
    assert!(unmute_in_grace.bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: crate::audio::MUTE_TYPE_SOFT,
    }));

    let trailing = eng.on_bus_events(&[amp_vol_frame(8)], 10_340);
    assert!(!find_volume_ui(&trailing).user_initiated);
}

fn audio_ready_edges(out: &EngineStepOutput) -> Vec<bool> {
    out.hal_events
        .iter()
        .filter_map(|e| match e {
            HalEvent::Audio {
                audio_output_ready, ..
            } => Some(*audio_output_ready),
            _ => None,
        })
        .collect()
}

fn tau_status_ev(connect_standby: u8) -> HwBusEvent {
    HwBusEvent::TauStatus(crate::bus::TauStatusSnapshot {
        connect_standby: Some(connect_standby),
        ..crate::bus::TauStatusSnapshot::default()
    })
}

#[test]
fn audio_output_ready_rejects_no_tau_bench_false_positives() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    assert!(!eng.is_audio_output_ready());
    let snap0 = eng.snapshot(0);
    assert!(snap0.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY));
    assert!(!snap0.is_audio_output_ready());

    // Bare bench CMU without a TAU emits VIP-cached LastMode (0x0242), PromptVolumes (0x0245),
    // EntertainmentMute (0x01AA), 0x0195 Disconnected (2), zero-vol 0x019B, and 0x019D src=0x00.
    // None of these may ever falsely advertise audio_output_ready = true.
    let events = [
        HwBusEvent::VbsReady,
        HwBusEvent::LastMode {
            ent_muted: false,
            active_src: 0x23,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x00,
        },
        HwBusEvent::PromptVolumes {
            bthf_vol: 35,
            ringtone_vol: 25,
            navi_vol: 28,
        },
        HwBusEvent::EntertainmentMute(false),
        tau_status_ev(crate::bus::TAU_CONNECT_DISCONNECTED),
        amp_vol_frame(0),
        HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
            active_src: crate::audio::AUDIO_SRC_NONE,
            ..crate::bus::SoundSelectStatusSnapshot::default()
        }),
    ];
    let step = eng.on_bus_events(&events, 1_000);
    assert!(!eng.is_audio_output_ready());
    assert!(!eng.snapshot(1_000).is_audio_output_ready());
    assert!(
        audio_ready_edges(&step).iter().all(|&r| !r),
        "bench false positives must never emit audio_output_ready=true: {:?}",
        step.hal_events
    );

    // Even after cold-boot CMUMEDIA route attempts fire unacknowledged on a bare bench,
    // audio_output_ready stays strictly false.
    let _ = eng.tick(1_000);
    let _ = eng.tick(1_060);
    let _ = eng.tick(1_120);
    assert!(!eng.is_audio_output_ready());
    assert!(!eng.snapshot(1_200).is_audio_output_ready());
}

#[test]
fn audio_output_ready_cold_boot_primary_and_corroborating_fallbacks() {
    let make_acc_eng = || {
        MzdCoreEngine::new(
            EngineConfig {
                bose_amp: false,
                power: crate::power::PowerConfig {
                    prewake_enabled: false,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: true,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        )
    };

    // 1. Primary path: 0x0195 Connected flips false -> true, explicit Disconnected drops true -> false.
    let mut primary = make_acc_eng();
    let up = primary.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 500);
    assert!(primary.is_audio_output_ready());
    assert!(primary.snapshot(500).is_audio_output_ready());
    assert_eq!(audio_ready_edges(&up), vec![true]);

    // Duplicate Connected does not spam redundant EvtAudio.
    let dup = primary.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 600);
    assert!(audio_ready_edges(&dup).is_empty());

    // Explicit Disconnected drops immediately and emits EvtAudio(false).
    let down = primary.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_DISCONNECTED)], 700);
    assert!(!primary.is_audio_output_ready());
    assert!(!primary.snapshot(700).is_audio_output_ready());
    assert_eq!(audio_ready_edges(&down), vec![false]);

    // 2. Cold-boot fallback (a): 0x019D active_src != 0x00 when 0x0195 unseen (blocked if Standby/Disconnected).
    let mut blocked_src = make_acc_eng();
    let _ = blocked_src.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_STANDBY)], 500);
    let _ = blocked_src.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        550,
    );
    assert!(!blocked_src.is_audio_output_ready());

    let mut fb_src = make_acc_eng();
    let src_up = fb_src.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        550,
    );
    assert!(fb_src.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&src_up), vec![true]);

    // 3. Cold-boot fallback (b): 0x019B vol > 0 when 0x0195 unseen (emits exactly ONE EvtAudio,
    //    blocked when 0x0195 is Disconnected).
    let mut blocked_vol = make_acc_eng();
    let _ = blocked_vol.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_DISCONNECTED)], 500);
    let _ = blocked_vol.on_bus_events(&[amp_vol_frame(14)], 550);
    assert!(!blocked_vol.is_audio_output_ready());

    let mut fb_vol = make_acc_eng();
    let vol_up = fb_vol.on_bus_events(&[amp_vol_frame(14)], 550);
    assert!(fb_vol.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&vol_up), vec![true]);
}

#[test]
fn audio_output_ready_prewake_rejects_standby_blip_and_wakes_on_connected_or_route_confirm() {
    let make_prewake = || {
        let mut eng = MzdCoreEngine::new(
            EngineConfig {
                bose_amp: true,
                power: crate::power::PowerConfig {
                    prewake_enabled: true,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: false,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 700);
        let _ = eng.on_bus_events(
            &[HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            }],
            705,
        );
        eng
    };

    // 1. Pre-Wake -> ACC ON -> Standby/placeholder/bose-blip stays false -> qualified Connected flips true.
    let mut eng = make_prewake();
    assert!(!eng.is_audio_output_ready());

    // Stray 0x0195 Connected while StealthDark (ACC OFF) cannot arm readiness.
    let _ = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 2_000);
    assert!(!eng.is_audio_output_ready());

    let _ = eng.on_gpio106_acc(true, 10_000);
    assert!(!eng.is_audio_output_ready());

    // Premature < 400 ms Connected before Standby/boot-transient is gated out by TauWakeReadiness.
    let _ = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 10_100);
    assert!(!eng.is_audio_output_ready());

    // Real-car T_acc + 196..234 ms Standby + placeholder burst stays strictly false.
    let _ = eng.on_bus_events(
        &[
            tau_status_ev(crate::bus::TAU_CONNECT_STANDBY),
            HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_NONE,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            }),
            amp_vol_frame(0),
            HwBusEvent::AmpTrim { bose_amp: false },
        ],
        10_225,
    );
    assert!(!eng.is_audio_output_ready());

    // Bose amp waking alone does not trigger audio_output_ready before TAU confirms.
    let _ = eng.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 10_829);
    assert!(!eng.is_audio_output_ready());

    // Qualified 0x0195 Connected flips true and emits EvtAudio(true).
    let conn = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 10_850);
    assert!(eng.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&conn), vec![true]);

    // 2. If 0x0195 Connected is missed after Pre-Wake ACC ON, closed-loop route confirmation
    //    (0x019B vol > 0 post-SourceSelect) still flips audio_output_ready = true cleanly.
    let mut no_0195 = make_prewake();
    let _ = no_0195.on_gpio106_acc(true, 10_000);
    let _ = no_0195.on_bus_events(&[amp_vol_frame(0)], 10_225);
    let _ = no_0195.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: false }], 10_226);
    let _ = no_0195.on_bus_events(&[HwBusEvent::AmpTrim { bose_amp: true }], 10_825);
    let _ = no_0195.tick(10_925);
    let _ = no_0195.tick(10_985);
    let _ = no_0195.tick(11_045);
    assert!(!no_0195.is_audio_output_ready());
    let confirm = no_0195.on_bus_events(&[amp_vol_frame(11)], 11_100);
    assert!(no_0195.audio.tau_gate.is_route_confirmed());
    assert!(no_0195.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&confirm), vec![true]);
}

#[test]
fn audio_output_ready_rides_through_crank_drops_on_sleep_and_blocks_acc_off_reverse_bounce() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 500);
    assert!(eng.is_audio_output_ready());

    // 1. Starter-crank < 3 s ACC-OFF -> ACC-ON rides through with zero false drops,
    //    even if post-crank 0x0195 briefly reports Standby (0).
    let crank_off = eng.on_gpio106_acc(false, 5_000);
    assert_eq!(eng.power.power_phase(), PowerPhase::AccOffDebounce);
    assert!(eng.power.display_power_mode().is_awake());
    assert!(eng.is_audio_output_ready());
    assert!(audio_ready_edges(&crank_off).is_empty());

    let crank_on = eng.on_gpio106_acc(true, 6_200);
    assert!(eng.is_audio_output_ready());
    assert!(audio_ready_edges(&crank_on).is_empty());

    let post_crank_standby =
        eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_STANDBY)], 6_400);
    assert!(eng.is_audio_output_ready());
    assert!(audio_ready_edges(&post_crank_standby).is_empty());

    // 2. Genuine >= 3 s ACC-OFF into PowerHold drops audio_output_ready immediately.
    let _ = eng.handle_command(HalCommand::PowerHold { hold: true }, 8_000);
    let _ = eng.on_bus_events(&[HwBusEvent::BatteryMv(12_800)], 8_050);
    let _ = eng.on_gpio106_acc(false, 10_000);
    assert!(eng.is_audio_output_ready());
    let hold_enter = eng.tick(10_000 + ACC_OFF_DEBOUNCE_MS);
    assert_eq!(eng.power.power_phase(), PowerPhase::PowerHold);
    assert!(!eng.is_audio_output_ready());
    assert!(!eng.snapshot(13_000).is_audio_output_ready());
    assert_eq!(audio_ready_edges(&hold_enter), vec![false]);

    // Wake back up and confirm TAU online before testing Quiescing + ACC-OFF Reverse bounce.
    let _ = eng.on_gpio106_acc(true, 15_000);
    assert!(!eng.is_audio_output_ready());
    let _ = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 15_500);
    assert!(eng.is_audio_output_ready());
    let _ = eng.handle_command(HalCommand::PowerHold { hold: false }, 16_000);

    // 3. Genuine >= 3 s ACC-OFF into Quiescing drops false; shifting into Reverse during
    //    Quiescing restores display_power_mode == Awake for backup camera, yet audio_output_ready
    //    MUST remain false (even if a stray VIP 0x0195 Connected arrives while ACC is OFF).
    let _ = eng.on_gpio106_acc(false, 20_000);
    let q_enter = eng.tick(20_000 + ACC_OFF_DEBOUNCE_MS);
    assert_eq!(eng.power.power_phase(), PowerPhase::Quiescing);
    assert!(!eng.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&q_enter), vec![false]);

    let rev_pause = eng.on_gpio43_edge(true, 23_100);
    assert!(
        eng.power.display_power_mode().is_awake(),
        "Reverse pauses Quiescing back to Awake display for backup camera"
    );
    assert!(
        !eng.is_audio_output_ready(),
        "ACC-OFF Reverse pause must NOT bounce audio_output_ready back to true"
    );
    assert!(audio_ready_edges(&rev_pause).is_empty());

    let stray = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 23_150);
    assert!(!eng.is_audio_output_ready());
    assert!(audio_ready_edges(&stray).is_empty());
}

#[test]
fn virtual_cmu_audio_output_ready_seed_power_lifecycle_and_sim_inject() {
    let mut vm = MzdCoreEngine::new_virtual_cmu(std::path::Path::new("/tmp/mzd-vm-aor-test"), true);
    assert!(vm.is_audio_output_ready());
    let snap0 = vm.snapshot(0);
    assert!(snap0.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY));
    assert!(snap0.is_audio_output_ready());
    assert!(vm.initial_events(0).iter().any(|e| matches!(
        e,
        HalEvent::Audio {
            audio_output_ready: true,
            ..
        }
    )));

    // ACC OFF drops audio_output_ready false; DoorUnlockWake enters PreWake (StealthDark)
    // staying false even if SimInject::AudioOutputReady { ready: true } is sent while asleep,
    // then ACC ON restores true.
    let (ack_off0, out_off0) = vm.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: false,
            ignition: IgnitionState::Off,
        }),
        100,
    );
    assert_eq!(ack_off0.status, AckStatus::Ok);
    assert!(!vm.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&out_off0), vec![false]);

    let (ack_dw, out_dw) = vm.handle_command(HalCommand::SimInject(SimInject::DoorUnlockWake), 150);
    assert_eq!(ack_dw.status, AckStatus::Ok);
    assert_eq!(
        vm.power.display_power_mode(),
        mzd_protocol::DisplayPowerMode::StealthDark
    );
    assert!(!vm.is_audio_output_ready());
    assert!(audio_ready_edges(&out_dw).is_empty());

    let (_, out_asleep_on) = vm.handle_command(
        HalCommand::SimInject(SimInject::AudioOutputReady { ready: true }),
        175,
    );
    assert!(!vm.is_audio_output_ready());
    assert!(audio_ready_edges(&out_asleep_on).is_empty());

    let (ack_acc, out_acc) = vm.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: true,
            ignition: IgnitionState::Run,
        }),
        200,
    );
    assert_eq!(ack_acc.status, AckStatus::Ok);
    assert!(vm.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&out_acc), vec![true]);

    // SimInject::AudioOutputReady { ready: false } overrides simulated TAU presence across ACC cycles.
    let (ack_off, out_off) = vm.handle_command(
        HalCommand::SimInject(SimInject::AudioOutputReady { ready: false }),
        300,
    );
    assert_eq!(ack_off.status, AckStatus::Ok);
    assert!(!vm.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&out_off), vec![false]);

    let (_, _) = vm.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: false,
            ignition: IgnitionState::Off,
        }),
        400,
    );
    let (_, out_reawake) = vm.handle_command(
        HalCommand::SimInject(SimInject::Acc {
            on: true,
            ignition: IgnitionState::Run,
        }),
        500,
    );
    assert!(!vm.is_audio_output_ready());
    assert!(audio_ready_edges(&out_reawake).is_empty());

    let (ack_on, out_on) = vm.handle_command(
        HalCommand::SimInject(SimInject::AudioOutputReady { ready: true }),
        600,
    );
    assert_eq!(ack_on.status, AckStatus::Ok);
    assert!(vm.is_audio_output_ready());
    assert_eq!(audio_ready_edges(&out_on), vec![true]);
}

#[test]
fn audio_output_ready_explicit_disconnect_after_confirmed_blocks_019d_and_019b_resurrection() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: true,
            power: crate::power::PowerConfig {
                prewake_enabled: true,
                prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                init_acc_on: true,
            },
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(
        &[
            HwBusEvent::VbsReady,
            HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x23,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x00,
            },
            tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED),
        ],
        500,
    );
    let _ = eng.tick(500);
    let _ = eng.tick(560);
    let _ = eng.tick(620);
    let _ = eng.on_bus_events(
        &[HwBusEvent::SoundSelectStatus(
            crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            },
        )],
        640,
    );
    assert!(eng.audio.tau_gate.is_route_confirmed());
    assert!(eng.is_audio_output_ready());

    // Explicit 0x0195 Disconnected drops audio_output_ready immediately.
    let disc = eng.on_bus_events(
        &[tau_status_ev(crate::bus::TAU_CONNECT_DISCONNECTED)],
        1_000,
    );
    assert!(!eng.is_audio_output_ready());
    assert!(!eng.snapshot(1_000).is_audio_output_ready());
    assert_eq!(audio_ready_edges(&disc), vec![false]);

    // While explicitly disconnected, none of 0x019D(NONE), 0x019B(vol=0, event_mute=true),
    // 0x019D(CMUMEDIA), or 0x019B(vol=12) may resurrect audio_output_ready via sticky Confirmed.
    let stray_frames = [
        HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
            active_src: crate::audio::AUDIO_SRC_NONE,
            ..crate::bus::SoundSelectStatusSnapshot::default()
        }),
        HwBusEvent::AmpStatus2(crate::bus::AmpStatus2Snapshot {
            event_mute: Some(true),
            sw_mute: Some(false),
            system_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(0),
            ..crate::bus::AmpStatus2Snapshot::default()
        }),
        HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
            active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
            ..crate::bus::SoundSelectStatusSnapshot::default()
        }),
        amp_vol_frame(12),
    ];
    for (idx, frame) in stray_frames.into_iter().enumerate() {
        let t = 1_100 + (idx as u64) * 50;
        let out = eng.on_bus_events(&[frame], t);
        assert!(
            !eng.is_audio_output_ready(),
            "stray frame #{idx} must not resurrect audio_output_ready while TAU is Disconnected"
        );
        assert!(!eng.snapshot(t).is_audio_output_ready());
        assert!(audio_ready_edges(&out).iter().all(|&r| !r));
    }

    // Fresh 0x0195 Connected cleanly restores audio_output_ready = true.
    let reconn = eng.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 1_500);
    assert!(eng.is_audio_output_ready());
    assert!(eng.snapshot(1_500).is_audio_output_ready());
    assert_eq!(audio_ready_edges(&reconn), vec![true]);
}

#[test]
fn audio_output_ready_partial_0195_delta_preserves_connect_standby_state() {
    let make_eng = || {
        MzdCoreEngine::new(
            EngineConfig {
                bose_amp: false,
                power: crate::power::PowerConfig {
                    prewake_enabled: false,
                    prewake_timeout_ms: crate::power::PREWAKE_DEFAULT_HOLD_MS,
                    init_acc_on: true,
                },
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        )
    };

    // 1. Standby followed by partial 0x0195 delta (connect_standby: None, aux_connect: Some(0))
    //    must preserve Standby and keep cold-boot 0x019D/0x019B fallbacks blocked.
    let mut standby = make_eng();
    let _ = standby.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_STANDBY)], 500);
    let _ = standby.on_bus_events(
        &[HwBusEvent::TauStatus(crate::bus::TauStatusSnapshot {
            connect_standby: None,
            aux_connect: Some(0),
            ..crate::bus::TauStatusSnapshot::default()
        })],
        520,
    );
    assert_eq!(
        standby
            .audio
            .tau_gate
            .last_tau_status()
            .unwrap()
            .connect_standby,
        Some(crate::bus::TAU_CONNECT_STANDBY)
    );
    assert_eq!(
        standby
            .audio
            .tau_gate
            .last_tau_status()
            .unwrap()
            .aux_connect,
        Some(0)
    );
    let _ = standby.on_bus_events(
        &[
            HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            }),
            amp_vol_frame(14),
        ],
        550,
    );
    assert!(!standby.is_audio_output_ready());

    // 2. Disconnected followed by partial 0x0195 delta preserves Disconnected and blocks fallbacks.
    let mut disc = make_eng();
    let _ = disc.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_DISCONNECTED)], 500);
    let _ = disc.on_bus_events(
        &[HwBusEvent::TauStatus(crate::bus::TauStatusSnapshot {
            connect_standby: None,
            dab_config: Some(1),
            ..crate::bus::TauStatusSnapshot::default()
        })],
        520,
    );
    assert_eq!(
        disc.audio
            .tau_gate
            .last_tau_status()
            .unwrap()
            .connect_standby,
        Some(crate::bus::TAU_CONNECT_DISCONNECTED)
    );
    let _ = disc.on_bus_events(
        &[
            HwBusEvent::SoundSelectStatus(crate::bus::SoundSelectStatusSnapshot {
                active_src: crate::audio::AUDIO_SRC_CMUMEDIA,
                ..crate::bus::SoundSelectStatusSnapshot::default()
            }),
            amp_vol_frame(14),
        ],
        550,
    );
    assert!(!disc.is_audio_output_ready());

    // 3. Connected followed by partial 0x0195 delta keeps is_tau_connected() and audio_output_ready true.
    let mut conn = make_eng();
    let _ = conn.on_bus_events(&[tau_status_ev(crate::bus::TAU_CONNECT_CONNECTED)], 500);
    assert!(conn.audio.tau_gate.is_tau_connected());
    assert!(conn.is_audio_output_ready());
    let delta = conn.on_bus_events(
        &[HwBusEvent::TauStatus(crate::bus::TauStatusSnapshot {
            connect_standby: None,
            aux_connect: Some(1),
            ..crate::bus::TauStatusSnapshot::default()
        })],
        520,
    );
    assert!(conn.audio.tau_gate.is_tau_connected());
    assert!(conn.is_audio_output_ready());
    assert_eq!(
        conn.audio
            .tau_gate
            .last_tau_status()
            .unwrap()
            .connect_standby,
        Some(crate::bus::TAU_CONNECT_CONNECTED)
    );
    assert_eq!(
        conn.audio.tau_gate.last_tau_status().unwrap().aux_connect,
        Some(1)
    );
    assert!(audio_ready_edges(&delta).is_empty());
}

#[test]
fn boot_soft_unmute_emits_silent_volume_ui_and_non_bose_emits_shutdown_tau_mute() {
    let mut eng = MzdCoreEngine::new(
        EngineConfig {
            bose_amp: false,
            ..EngineConfig::default()
        },
        Arc::new(DualSourceReverse::new()),
    );
    let _ = eng.on_bus_events(&[HwBusEvent::VbsReady], 100);
    let lm_out = eng.on_bus_events(
        &[HwBusEvent::LastMode {
            ent_muted: true,
            active_src: 0x03,
            prev_src: 0x03,
            broadcast_src: 0x03,
            current_src: 0x03,
        }],
        110,
    );
    assert!(eng.audio.is_music_muted());
    assert!(lm_out.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VolumeUi(ui)
            if ui.display_stream == AudioStream::Media
                && ui.music_muted
                && !ui.user_initiated
                && ui.event_origin == VolumeEventOrigin::HardwareSync
    )));

    // Drain spaced boot route: t+0 EventMute ON, t+60 SourceSelect, t+120 EventMute OFF, t+180 SoftMute OFF.
    let _ = eng.tick(120);
    let _ = eng.tick(180);
    let _ = eng.tick(240);
    let unmute_step = eng.tick(300);
    assert!(!eng.audio.is_music_muted());
    assert!(unmute_step.hal_events.iter().any(|e| matches!(
        e,
        HalEvent::VolumeUi(ui)
            if ui.display_stream == AudioStream::Media
                && !ui.music_muted
                && !ui.user_initiated
                && ui.event_origin == VolumeEventOrigin::HardwareSync
    )));

    // Non-Bose engine emits TAU volume, mute, and shutdown EventMute ON identically to Bose (#52).
    let (_, vol_out) = eng.handle_command(
        HalCommand::SetVolume {
            level: 25,
            stream: None,
        },
        500,
    );
    assert_eq!(vol_out.bus_tx, vec![HwBusCommand::TauVolume(25)]);
    let (_, mute_out) = eng.handle_command(HalCommand::SetMute { muted: true }, 600);
    assert_eq!(
        mute_out.bus_tx,
        vec![HwBusCommand::TauMute {
            muted: true,
            mute_type: crate::audio::MUTE_TYPE_SOFT,
        }]
    );
    assert!(eng.audio.is_music_muted());

    // Subsequent ClosedLoopRetry never silently unmutes the explicit user mute!
    for t in [720u64, 780, 840, 900] {
        let step = eng.tick(t);
        assert!(step.bus_tx.iter().all(|c| !matches!(
            c,
            HwBusCommand::TauMute {
                muted: false,
                mute_type: crate::audio::MUTE_TYPE_SOFT,
            }
        )));
    }
    assert!(eng.audio.is_music_muted());

    // ACC-OFF shutdown emits TAU EventMute ON on non-Bose too.
    let _ = eng.on_gpio106_acc(false, 2_000);
    let shut = eng.tick(2_000 + crate::power::ACC_OFF_DEBOUNCE_MS);
    assert!(shut.bus_tx.contains(&HwBusCommand::TauMute {
        muted: true,
        mute_type: crate::audio::MUTE_TYPE_EVENT,
    }));
}
