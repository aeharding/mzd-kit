// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware-level fake-HW integration tests for all below-API car-facing policies owned by
//! `mzdd-core` (`aeharding/mzd-kit#11` / `aeharding/greenlight#71`).
//!
//! Feeds fake low-level hardware bus events (`HwBusEvent`) and GPIO43 edges into a real
//! `MzdRuntimeServer` (`allow_sim_inject = false`) and asserts the normalized `/run/mzd/*`
//! API (`state.shm`, `input.sock`, `hal.sock`) + outbound `HwBusCommand` stream.

use mzd_protocol::{
    AckStatus, AudioStream, CarKey, HalAck, HalClient, HalCommand, HalEvent, HalFrame, InputClient,
    MzdInputEvent, RotaryId, ShutdownReason, StateShmReader, StateSnapshot, VolumeEventOrigin,
    VolumeUiEvent, GUEST_CAP_REVERSE_RENDER, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use mzdd_core::audio::{
    AUDIO_SRC_BTHF, AUDIO_SRC_CMUMEDIA, AUDIO_SRC_RINGTONE_PROMPT, MUTE_TYPE_SOFT,
    PROMPT_MIN_VOLUME, STICKY_LATCH_MS,
};
use mzdd_core::backlight::{REVERSE_MIN_DAY_PWM, REVERSE_MIN_NIGHT_PWM};
use mzdd_core::bus::{AmpStatus2Snapshot, HwBusCommand, HwBusEvent};
use mzdd_core::engine::{EngineConfig, EngineStepOutput, MzdCoreEngine};
use mzdd_core::power::{
    PowerPhase, ACC_OFF_DEBOUNCE_MS, BATTERY_MAX_AGE_MS, CRITICAL_BATTERY_MV,
    LOW_BATTERY_CUTOFF_MV, LOW_BATTERY_HYSTERESIS_MV, UNCALIBRATED_POWER_HOLD_MS,
};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::MzdRuntimeServer;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct DispatchedStep(EngineStepOutput);

impl std::ops::Deref for DispatchedStep {
    type Target = EngineStepOutput;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

struct FakeHwBench {
    dir: PathBuf,
    server: MzdRuntimeServer,
    shm: StateShmReader,
    input: InputClient,
    hal: HalClient,
    next_id: u32,
    input_seq: u32,
}

impl FakeHwBench {
    fn new(tag: &str, bose_amp: bool) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/mzd-pol-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp run dir");
        let guest_dir = dir.join("guest");
        fs::create_dir_all(&guest_dir).expect("create guest dir");

        let cfg = EngineConfig {
            board_id: "mazda-gen1-fake-hw".to_string(),
            bose_amp,
            allow_sim_inject: false,
            stock_backup_verified: true,
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            ..EngineConfig::default()
        };
        let eng = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        let mut server = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind server");

        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("open state.shm");
        let input = InputClient::connect(&dir.join(INPUT_SOCK_FILE)).expect("connect input.sock");
        let hal = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect hal.sock");
        hal.set_nonblocking(true).expect("hal nonblocking");

        let _ = server.poll_sockets_at(0);
        let mut bench = Self {
            dir,
            server,
            shm,
            input,
            hal,
            next_id: 1,
            input_seq: 0,
        };
        let _ = bench.drain_hal_events();
        bench
    }

    fn snap(&self) -> StateSnapshot {
        self.shm.read()
    }

    /// Post-dispatch inspection wrapper: `FakeHwBench` has already forwarded `EngineStepOutput`
    /// into `MzdRuntimeServer::dispatch_outputs_at`, so callers may inspect fields optionally.
    fn send_bus(&mut self, events: &[HwBusEvent], now_ms: u64) -> DispatchedStep {
        let mut out = self.server.engine.on_bus_events(events, now_ms);
        self.server.dispatch_outputs_at(&mut out, now_ms);
        DispatchedStep(out)
    }

    fn gpio43(&mut self, engaged: bool, now_ms: u64) -> DispatchedStep {
        let mut out = self.server.engine.on_gpio43_edge(engaged, now_ms);
        self.server.dispatch_outputs_at(&mut out, now_ms);
        DispatchedStep(out)
    }

    fn tick(&mut self, now_ms: u64) -> DispatchedStep {
        let mut out = self.server.engine.tick(now_ms);
        self.server.dispatch_outputs_at(&mut out, now_ms);
        DispatchedStep(out)
    }

    fn send_cmd(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.hal.send_cmd(id, true, cmd).expect("send hal cmd");
        let step = self.server.poll_sockets_at(now_ms);
        loop {
            match self.hal.try_recv().expect("recv hal") {
                Some(HalFrame::Ack { id: got, ack }) if got == id => return (ack, step),
                Some(_) => {}
                None => panic!("expected synchronous Ack for cmd id={id}"),
            }
        }
    }

    fn send_cmd_collecting(
        &mut self,
        cmd: HalCommand,
        now_ms: u64,
    ) -> (HalAck, Vec<HalEvent>, EngineStepOutput) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.hal.send_cmd(id, true, cmd).expect("send hal cmd");
        let step = self.server.poll_sockets_at(now_ms);
        let mut events = Vec::new();
        let mut ack_out = None;
        while let Some(frame) = self.hal.try_recv().expect("recv hal") {
            match frame {
                HalFrame::Ack { id: got, ack } if got == id => ack_out = Some(ack),
                HalFrame::Event(ev) => events.push(ev),
                _ => {}
            }
        }
        (
            ack_out.expect("expected synchronous Ack for cmd"),
            events,
            step,
        )
    }

    fn drain_hal_events(&mut self) -> Vec<HalEvent> {
        let mut out = Vec::new();
        while let Some(frame) = self.hal.try_recv().expect("drain hal") {
            if let HalFrame::Event(ev) = frame {
                out.push(ev);
            }
        }
        out
    }

    fn drain_inputs(&mut self) -> Vec<MzdInputEvent> {
        let mut out = Vec::new();
        while let Some(ev) = self.input.try_recv().expect("drain input") {
            out.push(ev);
        }
        out
    }

    fn next_rotary(&mut self, id: RotaryId, delta: i16, now_ms: u64) -> HwBusEvent {
        self.input_seq += 1;
        HwBusEvent::Input(MzdInputEvent::rotary(
            now_ms as u32,
            id,
            delta,
            self.input_seq,
        ))
    }

    fn next_key(&mut self, key: CarKey, pressed: bool, now_ms: u64) -> HwBusEvent {
        self.input_seq += 1;
        HwBusEvent::Input(MzdInputEvent::button(
            now_ms as u32,
            key,
            pressed,
            self.input_seq,
        ))
    }
}

impl Drop for FakeHwBench {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn find_volume_ui(events: &[HalEvent]) -> Option<VolumeUiEvent> {
    events.iter().rev().find_map(|e| match e {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    })
}

fn has_shutdown(events: &[HalEvent], expected_reason: ShutdownReason) -> bool {
    events.iter().any(|e| {
        matches!(
            e,
            HalEvent::ShutdownRequested { reason, .. } if *reason == expected_reason
        )
    })
}

// ============================================================================
// 1. Audio / Bose Latch, Music-Only Mute, Prompt Floor, & Auto-Unmute
// ============================================================================

#[test]
fn bose_audio_sticky_latch_music_only_mute_prompt_min4_and_auto_unmute_over_mzd_api() {
    let mut b = FakeHwBench::new("bose-audio", true);
    let (ack, _) = b.send_cmd(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        10,
    );
    assert_eq!(ack.status, AckStatus::Ok);
    let _ = b.drain_hal_events();

    // 1. VBS Ready + LastMode routes Bose CMUMEDIA once ACC is ON.
    b.send_bus(
        &[
            HwBusEvent::VbsReady,
            HwBusEvent::LastMode {
                ent_muted: false,
                active_src: 0x03,
                prev_src: 0x03,
                broadcast_src: 0x03,
                current_src: 0x03,
            },
            HwBusEvent::AmpTrim { bose_amp: true },
        ],
        50,
    );
    let _ = b.tick(60);
    let route_out = b.tick(120);
    assert!(route_out.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_CMUMEDIA,
        old_src: 0x03,
    }));
    let _ = b.tick(180);

    // 2. Bose 0x019b double boot burst (< 500 ms) updates media volume silently (ZERO overlay!).
    b.send_bus(
        &[HwBusEvent::AmpStatus2(AmpStatus2Snapshot {
            sw_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(18),
            ..AmpStatus2Snapshot::default()
        })],
        200,
    );
    let ui1 = find_volume_ui(&b.drain_hal_events()).expect("boot burst 1 VolumeUi");
    assert!(!ui1.user_initiated);
    assert_eq!(ui1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(ui1.level, 18);

    b.send_bus(
        &[HwBusEvent::AmpStatus2(AmpStatus2Snapshot {
            sw_mute: Some(false),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(20),
            ..AmpStatus2Snapshot::default()
        })],
        240,
    );
    let ui2 = find_volume_ui(&b.drain_hal_events()).expect("boot burst 2 VolumeUi");
    assert!(!ui2.user_initiated);
    assert_eq!(b.snap().volume, 20);
    assert_eq!(b.snap().max_volume, 63);

    // 3. Nav prompt starts -> Bose TauNaviInterrupt(true), knob adjusts Nav with PROMPT_MIN_VOLUME=4!
    let (ack_nav, nav_step) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        1_000,
    );
    assert_eq!(ack_nav.status, AckStatus::Ok);
    assert!(nav_step
        .bus_tx
        .contains(&HwBusCommand::TauNaviInterrupt(true)));
    let _ = b.drain_hal_events();

    let ev_down = b.next_rotary(RotaryId::Volume, -50, 1_050);
    let down_step = b.send_bus(&[ev_down], 1_050);
    assert!(down_step
        .bus_tx
        .contains(&HwBusCommand::TauVolume(PROMPT_MIN_VOLUME)));
    let ui_down = find_volume_ui(&b.drain_hal_events()).expect("nav min4 VolumeUi");
    assert!(ui_down.user_initiated);
    assert_eq!(ui_down.event_origin, VolumeEventOrigin::UserKnob);
    assert_eq!(ui_down.display_stream, AudioStream::Nav);
    assert_eq!(ui_down.latched_stream, AudioStream::Nav);
    assert_eq!(ui_down.level, PROMPT_MIN_VOLUME);
    assert_eq!(b.snap().volume, PROMPT_MIN_VOLUME);

    // 4. Nav ends while Guest holds Volume HUD open -> Bose stays in TauNaviInterrupt(true),
    //    sticky latch stays on Nav, and knob turns still send TauVolume to Bose!
    let (ack_hold, _) = b.send_cmd(HalCommand::SetVolumeHudHold { active: true }, 1_100);
    assert_eq!(ack_hold.status, AckStatus::Ok);
    let (ack_nav_off, nav_off_step) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: false,
        },
        1_120,
    );
    assert_eq!(ack_nav_off.status, AckStatus::Ok);
    assert!(
        !nav_off_step
            .bus_tx
            .contains(&HwBusCommand::TauNaviInterrupt(false)),
        "volume_hud_hold must hold Bose Nav bus channel until HUD closes"
    );
    let _ = b.drain_hal_events();

    let ev_up = b.next_rotary(RotaryId::Volume, 2, 1_200);
    let up_step = b.send_bus(&[ev_up], 1_200);
    assert!(
        up_step
            .bus_tx
            .contains(&HwBusCommand::TauVolume(PROMPT_MIN_VOLUME + 2)),
        "knob twist during HUD-held sticky Nav latch must transmit TauVolume"
    );
    let ui_up = find_volume_ui(&b.drain_hal_events()).expect("sticky nav VolumeUi");
    assert_eq!(ui_up.display_stream, AudioStream::Nav);
    assert_eq!(ui_up.latched_stream, AudioStream::Nav);
    assert_eq!(ui_up.level, PROMPT_MIN_VOLUME + 2);

    // Explicit Media SetVolume while HUD hold still pins Bose on Nav MUST NOT leak TauVolume onto Nav!
    let (ack_med_bg, med_bg_step) = b.send_cmd(
        HalCommand::SetVolume {
            level: 20,
            stream: Some(AudioStream::Media),
        },
        1_250,
    );
    assert_eq!(ack_med_bg.status, AckStatus::Ok);
    assert!(
        med_bg_step.bus_tx.is_empty(),
        "explicit Media volume update must not send TauVolume while HUD hold pins Bose Nav channel"
    );
    let _ = b.drain_hal_events();

    // 5. SwcMute during Nav latch -> mutes Media ONLY, preserves & refreshes Nav latch,
    //    and next Nav knob turn MUST NOT unmute Media!
    let ev_mute = b.next_key(CarKey::SwcMute, true, 3_000);
    let _ = b.send_bus(&[ev_mute], 3_000);
    let ui_mute = find_volume_ui(&b.drain_hal_events()).expect("mute VolumeUi");
    assert!(ui_mute.user_initiated);
    assert_eq!(ui_mute.event_origin, VolumeEventOrigin::UserMute);
    assert_eq!(ui_mute.display_stream, AudioStream::Media);
    assert_eq!(ui_mute.latched_stream, AudioStream::Nav);
    assert!(ui_mute.music_muted);

    // Release HUD hold -> immediately releases Bose TauNaviInterrupt(false) AND flushes pending
    // Bose soft-mute (`TauMute(true, SOFT)`) that was deferred while HUD hold pinned Nav!
    let (ack_hold_off, hold_off_step) =
        b.send_cmd(HalCommand::SetVolumeHudHold { active: false }, 3_100);
    assert_eq!(ack_hold_off.status, AckStatus::Ok);
    assert_eq!(
        hold_off_step.bus_tx,
        vec![
            HwBusCommand::TauNaviInterrupt(false),
            HwBusCommand::TauMute {
                muted: true,
                mute_type: MUTE_TYPE_SOFT,
            },
        ],
        "releasing volume_hud_hold must exit Nav interrupt and flush deferred Bose soft mute"
    );

    // Still inside refreshed 2,500 ms sticky window after SwcMute at t=3000 -> adjusts Nav, Media stays muted!
    let ev_nav2 = b.next_rotary(RotaryId::Volume, 3, 5_000);
    let _ = b.send_bus(&[ev_nav2], 5_000);
    let ui_nav2 = find_volume_ui(&b.drain_hal_events()).expect("post-mute nav VolumeUi");
    assert_eq!(ui_nav2.display_stream, AudioStream::Nav);
    assert_eq!(ui_nav2.latched_stream, AudioStream::Nav);
    assert_eq!(ui_nav2.level, PROMPT_MIN_VOLUME + 5);
    assert!(
        ui_nav2.music_muted,
        "adjusting Nav volume MUST NEVER unmute muted Media"
    );

    // 6. After sticky window expires (> 5000 + 2500 ms):
    //    - Turning Volume CCW while Media muted keeps Media muted.
    //    - Turning Volume CW while Media muted auto-unmutes Media and emits TauMute(false) + TauVolume!
    let t_media = 5_000 + STICKY_LATCH_MS + 100;
    let ev_ccw = b.next_rotary(RotaryId::Volume, -1, t_media);
    let ccw_step = b.send_bus(&[ev_ccw], t_media);
    assert!(!ccw_step.bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_SOFT,
    }));
    let ui_ccw = find_volume_ui(&b.drain_hal_events()).expect("ccw muted Media VolumeUi");
    assert_eq!(ui_ccw.display_stream, AudioStream::Media);
    assert!(ui_ccw.music_muted);
    assert_eq!(ui_ccw.level, 19);

    let ev_cw = b.next_rotary(RotaryId::Volume, 2, t_media + 50);
    let cw_step = b.send_bus(&[ev_cw], t_media + 50);
    assert!(
        cw_step.bus_tx.contains(&HwBusCommand::TauMute {
            muted: false,
            mute_type: MUTE_TYPE_SOFT,
        }),
        "turning Media volume UP while muted must auto-unmute Bose"
    );
    assert!(cw_step.bus_tx.contains(&HwBusCommand::TauVolume(21)));
    let ui_cw = find_volume_ui(&b.drain_hal_events()).expect("cw auto-unmute VolumeUi");
    assert_eq!(ui_cw.display_stream, AudioStream::Media);
    assert!(!ui_cw.music_muted);
    assert_eq!(ui_cw.level, 21);

    // 7. Hardware 0x019b reporting Media vol=0 with sw_mute=true preserves remembered_media_vol (21),
    //    so SwcMute unmute restores 21 instead of stranding driver at 0!
    b.send_bus(
        &[HwBusEvent::AmpStatus2(AmpStatus2Snapshot {
            sw_mute: Some(true),
            bthf_vol_active: Some(false),
            ringtone_vol_active: Some(false),
            navi_vol_active: Some(false),
            volume: Some(0),
            ..AmpStatus2Snapshot::default()
        })],
        t_media + 200,
    );
    let _ = b.drain_hal_events();
    assert!(b.server.engine.audio.is_music_muted());
    assert_eq!(b.server.engine.audio.media_volume(), 0);

    let ev_unmute = b.next_key(CarKey::SwcMute, true, t_media + 300);
    let unmute_step = b.send_bus(&[ev_unmute], t_media + 300);
    assert!(unmute_step.bus_tx.contains(&HwBusCommand::TauMute {
        muted: false,
        mute_type: MUTE_TYPE_SOFT,
    }));
    assert!(unmute_step.bus_tx.contains(&HwBusCommand::TauVolume(21)));
    let ui_unmute = find_volume_ui(&b.drain_hal_events()).expect("unmute restore VolumeUi");
    assert!(!ui_unmute.music_muted);
    assert_eq!(ui_unmute.level, 21);

    // 7b. Explicitly turning Media down to 0 while unmuted clears remembered_media_vol to 0,
    //     so muting at 0 and turning CW steps cleanly 0 -> 1 (never jumping back to 21!).
    let ev_zero = b.next_rotary(RotaryId::Volume, -30, t_media + 320);
    let _ = b.send_bus(&[ev_zero], t_media + 320);
    assert_eq!(b.server.engine.audio.media_volume(), 0);
    let ev_mute_at_zero = b.next_key(CarKey::SwcMute, true, t_media + 340);
    let _ = b.send_bus(&[ev_mute_at_zero], t_media + 340);
    let ev_up_from_zero = b.next_rotary(RotaryId::Volume, 1, t_media + 360);
    let _ = b.send_bus(&[ev_up_from_zero], t_media + 360);
    let ui_one = find_volume_ui(&b.drain_hal_events()).expect("up from 0 VolumeUi");
    assert!(!ui_one.music_muted);
    assert_eq!(ui_one.level, 1);

    // 8. Voice & Call focus priority (Call > Voice > Nav > Media) + MicPower + Bose source routing.
    let (_, voice_step) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Voice,
            active: true,
        },
        t_media + 400,
    );
    assert!(voice_step.bus_tx.contains(&HwBusCommand::MicPower(true)));
    assert!(voice_step.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_RINGTONE_PROMPT,
        old_src: AUDIO_SRC_CMUMEDIA,
    }));

    let (_, call_step) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Call,
            active: true,
        },
        t_media + 500,
    );
    assert!(call_step.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_BTHF,
        old_src: AUDIO_SRC_RINGTONE_PROMPT,
    }));
    assert_eq!(b.snap().active_stream, AudioStream::Call as u8);

    let (_, call_end) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Call,
            active: false,
        },
        t_media + 600,
    );
    assert!(
        !call_end.bus_tx.contains(&HwBusCommand::MicPower(false)),
        "Voice still active so MicPower must remain enabled"
    );
    let (_, voice_end) = b.send_cmd(
        HalCommand::SetAudioFocus {
            stream: AudioStream::Voice,
            active: false,
        },
        t_media + 700,
    );
    assert!(voice_end.bus_tx.contains(&HwBusCommand::MicPower(false)));
    assert!(voice_end.bus_tx.contains(&HwBusCommand::TauSourceSelect {
        new_src: AUDIO_SRC_CMUMEDIA,
        old_src: AUDIO_SRC_RINGTONE_PROMPT,
    }));
    assert!(
        b.drain_inputs().is_empty(),
        "L1-consumed volume/mute controls must never leak onto input.sock"
    );
}

// ============================================================================
// 2. Post-Drive Power-Hold & 12 V Battery Safety Policy
// ============================================================================

#[test]
fn post_drive_power_hold_battery_cutoffs_hysteresis_stale_atod_and_driving_guard_over_mzd_api() {
    // A. P0 Driving Guard: CmdPowerHold(true) while ACC ON MUST NEVER shut down while driving!
    {
        let mut b = FakeHwBench::new("pwr-drive", true);
        let (ack, _) = b.send_cmd(HalCommand::PowerHold { hold: true }, 1_000);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Running);
        let _ = b.drain_hal_events();

        // Drive for 120 seconds (> 50 s MAX_POWER_HOLD_MS): must stay Running with ZERO shutdown!
        let drive_out = b.tick(121_000);
        assert!(!drive_out.bus_tx.contains(&HwBusCommand::PowerdownReady));
        assert!(!drive_out.bus_tx.contains(&HwBusCommand::PowerHold(false)));
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Running);
        assert!(b.snap().is_acc_on());
        assert!(b.drain_hal_events().is_empty());

        // Now turn ACC OFF at t=125_000 (uncalibrated: no battery sample seen) -> 45 s conservative cap!
        b.send_bus(&[HwBusEvent::AccChanged(false)], 125_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        assert!(b.server.engine.power.is_post_drive_hold_active());
        assert_eq!(b.snap().power_phase, PowerPhase::PowerHold as u8);
        assert!(b.snap().is_power_hold_active());
        assert!(!b.snap().is_battery_fresh());
        let _ = b.drain_hal_events();

        b.tick(125_000 + UNCALIBRATED_POWER_HOLD_MS - 1);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        assert!(b.drain_hal_events().is_empty());

        b.tick(125_000 + UNCALIBRATED_POWER_HOLD_MS);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
        assert!(has_shutdown(&b.drain_hal_events(), ShutdownReason::AccOff));

        // Guest finishes flush & sends CmdPowerdownReady -> PowerdownReady + PowerHold(false) on VIP!
        let (ack_pd, pd_step) = b.send_cmd(
            HalCommand::PowerdownReady,
            125_000 + UNCALIBRATED_POWER_HOLD_MS + 40,
        );
        assert_eq!(ack_pd.status, AckStatus::Ok);
        assert!(pd_step.bus_tx.contains(&HwBusCommand::PowerdownReady));
        assert!(pd_step.bus_tx.contains(&HwBusCommand::PowerHold(false)));
        assert_eq!(
            b.server.engine.power.power_phase(),
            PowerPhase::PoweringDown
        );
        assert_eq!(b.snap().power_phase, PowerPhase::PoweringDown as u8);
        assert!(!b.snap().is_power_hold_active());
    }

    // B. Calibrated ATOD: sustained low-V (<11.9V x2) + 150mV hysteresis + implausible CAN SNA guard!
    {
        let mut b = FakeHwBench::new("pwr-hyst", true);
        let (ack, _) = b.send_cmd(HalCommand::PowerHold { hold: true }, 100);
        assert_eq!(ack.status, AckStatus::Ok);
        b.send_bus(&[HwBusEvent::BatteryMv(12_600)], 200);
        assert_eq!(b.snap().battery_mv, 12_600);
        assert!(b.snap().is_battery_fresh());
        b.send_bus(&[HwBusEvent::AccChanged(false)], 1_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        let _ = b.drain_hal_events();

        // Sample 1 below 11.9 V -> streak=1, stays holding
        b.send_bus(&[HwBusEvent::BatteryMv(11_820)], 2_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        assert_eq!(b.server.engine.power.low_voltage_streak(), 1);
        assert!(!has_shutdown(
            &b.drain_hal_events(),
            ShutdownReason::LowVoltage
        ));

        // Ripple at 12_049 mV (< 11_900 + 150) MUST NOT clear low_voltage_streak!
        b.send_bus(
            &[HwBusEvent::BatteryMv(
                LOW_BATTERY_CUTOFF_MV + LOW_BATTERY_HYSTERESIS_MV - 1,
            )],
            3_000,
        );
        assert_eq!(b.server.engine.power.low_voltage_streak(), 1);

        // Implausible readings (0, 4_999, 20_001, 65_535 CAN SNA) MUST fail closed & keep streak=1!
        for bogus in [0u16, 4_999, 20_001, 65_535] {
            b.send_bus(&[HwBusEvent::BatteryMv(bogus)], 4_000);
            assert_eq!(b.server.engine.power.low_voltage_streak(), 1);
            assert_ne!(b.snap().battery_mv, bogus);
        }

        // Recovery >= 12_050 mV DOES clear streak to 0!
        b.send_bus(
            &[HwBusEvent::BatteryMv(
                LOW_BATTERY_CUTOFF_MV + LOW_BATTERY_HYSTERESIS_MV,
            )],
            5_000,
        );
        assert_eq!(b.server.engine.power.low_voltage_streak(), 0);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        let _ = b.drain_hal_events();

        // Two genuine dips below 11.9 V -> immediate LowVoltage shutdown!
        b.send_bus(&[HwBusEvent::BatteryMv(11_850)], 6_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        let _ = b.drain_hal_events();
        b.send_bus(&[HwBusEvent::BatteryMv(11_810)], 7_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
        assert!(has_shutdown(
            &b.drain_hal_events(),
            ShutdownReason::LowVoltage
        ));
    }

    // C. Single-sample critical cutoff (<= 11.5 V) across PowerHold & Quiescing!
    {
        let mut b = FakeHwBench::new("pwr-crit", true);
        let _ = b.send_cmd(HalCommand::PowerHold { hold: true }, 100);
        b.send_bus(&[HwBusEvent::BatteryMv(12_500)], 200);
        b.send_bus(&[HwBusEvent::AccChanged(false)], 1_000);
        let _ = b.drain_hal_events();

        // Single critical reading immediately ends hold -> Quiescing(LowVoltage)
        b.send_bus(&[HwBusEvent::BatteryMv(CRITICAL_BATTERY_MV)], 2_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
        assert!(has_shutdown(
            &b.drain_hal_events(),
            ShutdownReason::LowVoltage
        ));

        // Second critical reading while Quiescing immediately drops PowerHold + signals PowerdownReady!
        let crit_q = b.send_bus(&[HwBusEvent::BatteryMv(11_400)], 2_050);
        assert!(crit_q.bus_tx.contains(&HwBusCommand::PowerdownReady));
        assert!(crit_q.bus_tx.contains(&HwBusCommand::PowerHold(false)));
        assert_eq!(
            b.server.engine.power.power_phase(),
            PowerPhase::PoweringDown
        );
        assert_eq!(b.snap().power_phase, PowerPhase::PoweringDown as u8);
        assert!(!b.snap().is_power_hold_active());
    }

    // D. Calibrated stale-ATOD guard (15 s) + implausible reading cannot refresh staleness +
    //    calibrated 50 s ceiling (< 53 s VIP cut)!
    {
        let mut b = FakeHwBench::new("pwr-stale", true);
        let _ = b.send_cmd(HalCommand::PowerHold { hold: true }, 100);
        b.send_bus(&[HwBusEvent::BatteryMv(12_500)], 200);
        b.send_bus(&[HwBusEvent::AccChanged(false)], 1_000);
        let _ = b.drain_hal_events();

        // Bogus 65_535 mV at t=10_000 MUST NOT refresh stale clock or emit Power/Shutdown!
        b.send_bus(&[HwBusEvent::BatteryMv(65_535)], 10_000);
        b.tick(1_000 + BATTERY_MAX_AGE_MS - 1);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        let pre_stale_evs = b.drain_hal_events();
        assert!(pre_stale_evs.iter().all(|e| !matches!(
            e,
            HalEvent::Power { .. } | HalEvent::ShutdownRequested { .. }
        )));

        b.tick(1_000 + BATTERY_MAX_AGE_MS);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
        assert!(has_shutdown(
            &b.drain_hal_events(),
            ShutdownReason::LowVoltage
        ));
    }

    // E. Calibrated healthy samples hold cleanly past 45 s up to exact 50 s ceiling;
    //    early release enters clean Quiescing; ACC-ON mid-hold wakes dimmed screen!
    {
        let mut b = FakeHwBench::new("pwr-cal50", true);
        let _ = b.send_cmd(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            10,
        );
        let _ = b.send_cmd(HalCommand::PowerHold { hold: true }, 100);
        b.send_bus(&[HwBusEvent::BatteryMv(12_600)], 200);
        b.send_bus(&[HwBusEvent::AccChanged(false)], 1_000);
        let _ = b.send_cmd(HalCommand::SetScreenOff { off: true }, 1_050);
        b.tick(1_900);
        assert_eq!(b.server.engine.effective_lvds_pwm(), 0);
        let _ = b.drain_hal_events();

        // Feed fresh 12.6 V every 10 s: still holding at 46 s (> 45 s uncalibrated cap)!
        for t in [11_000u64, 21_000, 31_000, 41_000, 47_000] {
            b.send_bus(&[HwBusEvent::BatteryMv(12_600)], t);
            b.tick(t);
            assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        }
        // ACC returns ON at t=48_000 -> aborts hold cleanly and wakes dimmed screen!
        b.send_bus(&[HwBusEvent::AccChanged(true)], 48_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Running);
        assert!(b.snap().is_acc_on());
        b.tick(48_025);
        assert!(
            b.server.engine.effective_lvds_pwm() > 0,
            "returning to ACC ON must restore LVDS backlight after post-drive dim"
        );

        // Next ACC-OFF with early Guest CmdPowerHold(false) -> clean Quiescing before dropping hold!
        b.send_bus(&[HwBusEvent::AccChanged(false)], 50_000);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::PowerHold);
        let _ = b.drain_hal_events();
        let (ack_rel, evs_rel, rel_step) =
            b.send_cmd_collecting(HalCommand::PowerHold { hold: false }, 51_000);
        assert_eq!(ack_rel.status, AckStatus::Ok);
        assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
        assert!(has_shutdown(&evs_rel, ShutdownReason::AccOff));
        assert!(
            !rel_step.bus_tx.contains(&HwBusCommand::PowerHold(false)),
            "must wait for PowerdownReady / 250 ms flush budget before dropping VIP power hold"
        );
    }
}

// ============================================================================
// 3. Reverse Power, Sleep-Inhibit, Deferred Shutdown, & Backlight Floor Policy
// ============================================================================

#[test]
fn reverse_inhibits_powerdown_power_hold_release_safe_shutdown_and_backlight_blanking_over_mzd_api()
{
    let mut b = FakeHwBench::new("rev-policy", true);
    let (ack_ready, _) = b.send_cmd(
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        10,
    );
    assert_eq!(ack_ready.status, AckStatus::Ok);
    let _ = b.send_cmd(HalCommand::PowerHold { hold: true }, 20);
    let _ = b.drain_hal_events();

    // 1. Engage Reverse via GPIO43 -> blanking brightness to 0% or screen_off MUST hold Reverse floor!
    b.gpio43(true, 1_000);
    assert!(b.snap().is_reverse());
    assert!(b.server.engine.effective_lvds_pwm() >= REVERSE_MIN_DAY_PWM);

    let (ack_b0, _) = b.send_cmd(HalCommand::SetBrightness { percent: 0 }, 1_050);
    assert_eq!(ack_b0.status, AckStatus::Ok);
    assert!(
        b.server.engine.effective_lvds_pwm() >= REVERSE_MIN_DAY_PWM,
        "Day Reverse must hold >= 1500 PWM even when Guest requests 0%"
    );
    assert!(b.snap().backlight_pct >= 25);
    assert_eq!(b.snap().scrim_alpha, 0);

    // Night mode during Reverse enforces Night Reverse floor (>= 233 PWM), never 0!
    b.send_bus(
        &[HwBusEvent::Illumination {
            night_mode: true,
            dimmer_level: 1,
        }],
        1_080,
    );
    let _ = b.send_cmd(HalCommand::SetBrightness { percent: 0 }, 1_090);
    assert!(
        b.server.engine.effective_lvds_pwm() >= REVERSE_MIN_NIGHT_PWM,
        "Night Reverse must hold >= 233 PWM even at 0%"
    );

    // 2. CmdPowerHold(false) and CmdPowerdownReady fail closed with InhibitedByReverse!
    let (ack_ph, ph_step) = b.send_cmd(HalCommand::PowerHold { hold: false }, 1_100);
    assert_eq!(ack_ph.status, AckStatus::InhibitedByReverse);
    assert!(ph_step.bus_tx.is_empty());
    assert!(b.server.engine.power.hw_power_hold());

    let (ack_pd, pd_step) = b.send_cmd(HalCommand::PowerdownReady, 1_110);
    assert_eq!(ack_pd.status, AckStatus::InhibitedByReverse);
    assert!(pd_step.bus_tx.is_empty());
    assert!(b.server.engine.power.hw_power_hold());

    // 3. ACC-OFF + SafeShutdown during Reverse are INHIBITED while Reverse is active!
    b.send_bus(&[HwBusEvent::AccChanged(false)], 1_200);
    b.send_bus(&[HwBusEvent::SafeShutdown], 1_250);
    let _ = b.drain_hal_events();
    b.tick(20_000);
    assert!(b.server.engine.power.hw_power_hold());
    assert!(!b.server.engine.power.quiescing);
    assert!(b.server.engine.power.has_deferred_shutdown());
    assert!(
        !has_shutdown(&b.drain_hal_events(), ShutdownReason::LowVoltage),
        "SafeShutdown must not emit during active Reverse"
    );

    // 4. ACC returns ON while STILL in Reverse -> cancels deferred shutdown cleanly!
    b.send_bus(&[HwBusEvent::AccChanged(true)], 20_500);
    assert!(!b.server.engine.power.has_deferred_shutdown());
    b.gpio43(false, 21_000);
    // Exiting Reverse restores pre-Reverse requested brightness (0% -> 0 PWM) and stays Running!
    assert!(!b.snap().is_reverse());
    assert_eq!(b.server.engine.effective_lvds_pwm(), 0);
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Running);
    assert!(b
        .drain_hal_events()
        .iter()
        .all(|e| !matches!(e, HalEvent::ShutdownRequested { .. })));

    // 5. ACC-OFF without client hold -> Reverse mid-debounce MUST NOT wipe acc_off_since_ms!
    let (ack_rel, _) = b.send_cmd(HalCommand::PowerHold { hold: false }, 21_500);
    assert_eq!(ack_rel.status, AckStatus::Ok);
    b.send_bus(&[HwBusEvent::AccChanged(false)], 22_000);
    assert_eq!(
        b.server.engine.power.power_phase(),
        PowerPhase::AccOffDebounce
    );
    // Shift into Reverse at t=24_000 (2s into 6s debounce), stay in Reverse past 6s until t=30_000
    b.gpio43(true, 24_000);
    b.tick(29_000);
    assert!(!b.server.engine.power.quiescing);
    assert!(b.server.engine.power.hw_power_hold());
    let _ = b.drain_hal_events();
    // Exit Reverse at t=30_000 (ACC still OFF, > 6s since t=22_000) -> immediately shuts down on tick!
    b.gpio43(false, 30_000);
    b.tick(30_010);
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
    assert!(has_shutdown(&b.drain_hal_events(), ShutdownReason::AccOff));

    // 6. Reverse engaging mid-Quiescing pauses shutdown and preserves deferred shutdown until exit!
    b.gpio43(true, 30_050);
    assert!(!b.server.engine.power.quiescing);
    assert!(b.server.engine.power.has_deferred_shutdown());
    b.tick(35_000);
    assert!(b.server.engine.power.hw_power_hold());
    let _ = b.drain_hal_events();

    // SafeShutdown during Reverse upgrades/keeps deferred LowVoltage shutdown and fires on exit!
    b.send_bus(&[HwBusEvent::SafeShutdown], 35_100);
    b.gpio43(false, 36_000);
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
    assert!(has_shutdown(
        &b.drain_hal_events(),
        ShutdownReason::LowVoltage
    ));
    assert!(
        b.tick(36_000 + 250)
            .bus_tx
            .contains(&HwBusCommand::PowerdownReady),
        "quiesce deadline completes clean VIP powerdown once Reverse clears"
    );
    assert_eq!(
        b.server.engine.power.power_phase(),
        PowerPhase::PoweringDown
    );
    assert_eq!(b.snap().power_phase, PowerPhase::PoweringDown as u8);
    assert!(!b.snap().is_power_hold_active());
}

#[test]
fn acc_off_debounce_critical_voltage_and_fresh_low_battery_on_acc_off_fail_closed() {
    let mut b = FakeHwBench::new("pwr-acc-crit", true);
    b.send_bus(&[HwBusEvent::BatteryMv(11_450)], 1_000);
    // While ACC ON, critical battery does NOT drop driving power (e.g. starter cranking sag)
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Running);
    assert!(!b.server.engine.power.quiescing);

    // If ACC turns OFF while fresh 11.45 V reading is present, immediately begin LowVoltage quiesce!
    let _ = b.drain_hal_events();
    b.send_bus(&[HwBusEvent::AccChanged(false)], 2_000);
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
    assert!(has_shutdown(
        &b.drain_hal_events(),
        ShutdownReason::LowVoltage
    ));

    // Engaging Reverse mid-LowVoltage Quiescing (without SafeShutdown) preserves exact LowVoltage reason!
    b.gpio43(true, 2_050);
    assert!(!b.server.engine.power.quiescing);
    assert!(b.server.engine.power.has_deferred_shutdown());
    let _ = b.drain_hal_events();
    b.gpio43(false, 2_500);
    assert_eq!(b.server.engine.power.power_phase(), PowerPhase::Quiescing);
    assert!(has_shutdown(
        &b.drain_hal_events(),
        ShutdownReason::LowVoltage
    ));

    // Confirm ACC-OFF debounce boundary still honors 6s when battery is healthy
    let mut b2 = FakeHwBench::new("pwr-acc-6s", true);
    b2.send_bus(&[HwBusEvent::BatteryMv(12_700)], 1_000);
    b2.send_bus(&[HwBusEvent::AccChanged(false)], 2_000);
    assert_eq!(
        b2.server.engine.power.power_phase(),
        PowerPhase::AccOffDebounce
    );
    b2.tick(2_000 + ACC_OFF_DEBOUNCE_MS - 1);
    assert_eq!(
        b2.server.engine.power.power_phase(),
        PowerPhase::AccOffDebounce
    );
    let _ = b2.drain_hal_events();
    b2.tick(2_000 + ACC_OFF_DEBOUNCE_MS);
    assert_eq!(b2.server.engine.power.power_phase(), PowerPhase::Quiescing);
    assert!(has_shutdown(&b2.drain_hal_events(), ShutdownReason::AccOff));
}
