// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end Rust + C11 starter verification against an in-process mock `mzdd`.

use super::*;
use crate::ui::{FontEngine, FontWeight, GuestDisplay, MUTED_SLATE_XRGB};
use mzd_protocol::{
    AudioStream, CarKey, DrmYieldReason, HalAck, HalServer, InputPhase, InputServer, MzdFlags,
    MzdInputEvent, RadioBand, RotaryId, ShutdownReason, StateShmWriter, StateSnapshot,
    DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
};
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::thread;

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("hello-cmu-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn rust_starter_e2e_against_mock_mzdd() {
    let dir = temp_dir("rust");
    let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);

    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY,
        backlight_pct: 60,
        volume: 18,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let srv_handle = thread::spawn(move || {
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let mut hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };

        let mut cmds = Vec::new();
        // Expect startup sequence: SetBrightness, SetVolume, GuestReady
        while cmds.len() < 3 {
            if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap() {
                cmds.push(cmd);
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }

        // Broadcast commander rotary (brightens display outside Reverse) + touch events.
        inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 2, 1));
        inp_srv.broadcast(&MzdInputEvent::touch(110, 0, InputPhase::Down, 400, 240, 2));

        // Receive SetBrightness command triggered by the commander rotary event.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && cmds.len() < 4 {
            if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                cmds.push(cmd);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }

        // Flip Reverse in state.shm, then request ACC-OFF shutdown and verify PowerdownReady.
        let mut rev_snap = initial;
        rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
        shm_writer.publish(&rev_snap);
        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && cmds.len() < 5 {
            if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                cmds.push(cmd);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        cmds
    });

    run_guest_with_display(&dir, None, false, None)
        .expect("rust starter must exit cleanly on ShutdownRequested");
    let cmds = srv_handle.join().unwrap();

    assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 60 });
    assert_eq!(
        cmds[1],
        HalCommand::SetVolume {
            level: 18,
            stream: Some(AudioStream::Media),
        }
    );
    assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
    assert_eq!(cmds[3], HalCommand::SetBrightness { percent: 70 });
    assert_eq!(cmds[4], HalCommand::PowerdownReady);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rust_starter_renders_visual_dashboard_into_display_shm() {
    use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
    let dir = temp_dir("rust-disp");
    let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        battery_mv: 12_800,
        backlight_pct: 75,
        volume: 24,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
    let disp_host = DisplayShmHost::create(&disp_path).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let srv_handle = thread::spawn(move || {
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let mut hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };
        let mut acked = 0usize;
        while acked < 3 {
            if let Some(HalFrame::Command { id, want_ack, .. }) = hal_conn.try_recv().unwrap() {
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
                acked += 1;
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        hal_conn
            .send_event(HalEvent::Tuner {
                band: RadioBand::Fm,
                freq_khz: 99_500,
                station: Some("MZD".to_string()),
                radio_text: None,
                pty: None,
                stereo: true,
                signal: 90,
                hd_subchannel: None,
            })
            .unwrap();
        inp_srv.broadcast(&MzdInputEvent::touch(50, 0, InputPhase::Down, 400, 240, 1));
        thread::sleep(Duration::from_millis(40));
        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();
    });

    run_guest_with_display(&dir, GuestDisplay::open_sim_shm(&disp_path), false, None)
        .expect("hello-cmu must render dashboard and exit cleanly on ShutdownRequested");
    srv_handle.join().unwrap();

    let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let seq = disp_host
        .read_latest_xrgb(&mut frame)
        .expect("hello-cmu must present at least one frame to $MZD_SIM_DISPLAY_SHM");
    assert!(seq >= 2);
    let unique: std::collections::HashSet<u32> = frame.iter().copied().collect();
    assert!(
        unique.len() >= 16,
        "Rust hello-cmu dashboard must render smooth anti-aliased multi-color UI (got {} unique colors)",
        unique.len()
    );
    // Verify embedded Inter Regular & Bold render proportional widths (e.g., 'W' wider than 'i').
    let eng = FontEngine::global();
    for weight in [FontWeight::Regular, FontWeight::Bold] {
        let w_wide = eng.measure_width("W", 24.0, weight);
        let w_narrow = eng.measure_width("i", 24.0, weight);
        assert!(
            w_wide > w_narrow * 2.0,
            "Inter {weight:?} must be proportional (W={w_wide}, i={w_narrow})"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rust_starter_yields_and_reclaims_mzd_display_master_across_reverse_failover() {
    use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
    let dir = temp_dir("rust-drm-yield");
    let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::BOSE_AMP,
        battery_mv: 12_800,
        backlight_pct: 75,
        volume: 24,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let mut shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
    let disp_host = DisplayShmHost::create(&disp_path).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let disp_path_srv = disp_path.clone();
    let srv_handle = thread::spawn(move || {
        let ro_disp = DisplayShmHost::open_readonly(&disp_path_srv).unwrap();
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let mut hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };

        // 1. Ack startup sequence (SetBrightness, SetVolume, GuestReady).
        let mut acked = 0usize;
        while acked < 3 {
            if let Some(HalFrame::Command { id, want_ack, .. }) = hal_conn.try_recv().unwrap() {
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
                acked += 1;
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        // Wait for Frame 0 to be published before triggering Reverse.
        let deadline = Instant::now() + Duration::from_secs(2);
        while ro_disp.current_seq() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            ro_disp.current_seq() >= 2,
            "Frame 0 must present before Reverse"
        );

        // 2. Engage Reverse -> emit EvtYieldDrmMaster and wait for CmdDrmYielded.
        let mut rev_snap = initial;
        rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
        shm_writer.publish(&rev_snap);
        hal_conn
            .send_event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150,
            })
            .unwrap();

        let mut saw_yielded = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(HalFrame::Command {
                id,
                want_ack,
                cmd: HalCommand::DrmYielded,
            }) = hal_conn.try_recv().unwrap()
            {
                rev_snap.flags |= MzdFlags::DRM_FAILOVER;
                shm_writer.publish(&rev_snap);
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
                saw_yielded = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            saw_yielded,
            "hello-cmu must send CmdDrmYielded after EvtYieldDrmMaster"
        );

        // 3. While mzdd owns DRM failover, hello-cmu MUST NOT present frames to Display.
        thread::sleep(Duration::from_millis(20));
        let seq_frozen = ro_disp.current_seq();
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            ro_disp.current_seq(),
            seq_frozen,
            "hello-cmu must not write frames while DRM master is dropped"
        );

        // 4. Disengage Reverse & clear DRM_FAILOVER -> expect CmdClaimDrmMaster and live repaint!
        shm_writer.publish(&initial);
        let mut saw_claim = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(HalFrame::Command {
                id,
                want_ack,
                cmd: HalCommand::ClaimDrmMaster,
            }) = hal_conn.try_recv().unwrap()
            {
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
                saw_claim = true;
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            saw_claim,
            "hello-cmu must send CmdClaimDrmMaster after failover ends"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while ro_disp.current_seq() <= seq_frozen && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            ro_disp.current_seq() > seq_frozen,
            "hello-cmu must resume presenting frames after reclaim_master()"
        );

        // 5. Clean ACC-OFF shutdown.
        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::AccOff,
                deadline_ms: 250,
            })
            .unwrap();
    });

    run_guest_with_display(&dir, GuestDisplay::open_sim_shm(&disp_path), false, None)
        .expect("hello-cmu must complete Reverse yield/reclaim lifecycle cleanly");
    srv_handle.join().unwrap();

    let mut frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    assert!(disp_host.read_latest_xrgb(&mut frame).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn c11_starter_compiles_strict_and_passes_e2e_against_mock_mzdd() {
    let dir = temp_dir("c11");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("c/hello_cmu.c");
    let bin_path = dir.join("hello_cmu_c");

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
            include_dir.to_str().unwrap(),
            c_src.to_str().unwrap(),
            "-o",
            bin_path.to_str().unwrap(),
        ])
        .output()
        .expect("failed to invoke C compiler");
    assert!(
        compile.status.success(),
        "C11 compile failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    use mzd_protocol::{DisplayShmHost, DISPLAY_SHM_FILE};
    let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
    let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
    let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
    let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);

    let initial = StateSnapshot {
        flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::REVERSE_ACTIVE | MzdFlags::MUTED,
        backlight_pct: 70,
        volume: 22,
        max_volume: 63,
        ..StateSnapshot::default()
    };
    let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
    let disp_host = DisplayShmHost::create(&disp_path).unwrap();
    let mut inp_srv = InputServer::bind(&inp_path).unwrap();
    let hal_srv = HalServer::bind(&hal_path).unwrap();

    let srv_handle = thread::spawn(move || {
        while inp_srv.accept_ready() == 0 {
            thread::sleep(Duration::from_millis(2));
        }
        let mut hal_conn = loop {
            if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                break c;
            }
            thread::sleep(Duration::from_millis(2));
        };

        let mut cmds = Vec::new();
        while cmds.len() < 3 {
            if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap() {
                cmds.push(cmd);
                if want_ack {
                    hal_conn
                        .send_ack(
                            id,
                            HalAck {
                                status: AckStatus::Ok,
                                detail: String::new(),
                                persisted: false,
                            },
                        )
                        .unwrap();
                }
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }

        inp_srv.broadcast(&MzdInputEvent::rotary(200, RotaryId::Commander, 1, 1));
        inp_srv.broadcast(&MzdInputEvent::button(210, CarKey::Home, true, 2));
        // Give the C11 Guest a moment to consume input events before requesting shutdown.
        thread::sleep(Duration::from_millis(20));

        hal_conn
            .send_event(HalEvent::ShutdownRequested {
                reason: ShutdownReason::User,
                deadline_ms: 250,
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && cmds.len() < 4 {
            if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                cmds.push(cmd);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        cmds
    });

    let run = Command::new(&bin_path)
        .env("MZD_RUN_DIR", &dir)
        .env(mzd_protocol::ENV_SIM_DISPLAY_SHM, &disp_path)
        .output()
        .expect("failed to execute compiled hello_cmu_c binary");
    let cmds = srv_handle.join().unwrap();

    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "hello_cmu_c failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
        run.status
    );
    assert!(stdout.contains("reverse=1"), "stdout:\n{stdout}");
    assert!(stdout.contains("commander"), "stdout:\n{stdout}");
    assert_eq!(cmds[0], HalCommand::SetBrightness { percent: 70 });
    assert_eq!(
        cmds[1],
        HalCommand::SetVolume {
            level: 22,
            stream: Some(AudioStream::Media),
        }
    );
    assert_eq!(cmds[2], HalCommand::GuestReady { caps: 0 });
    assert_eq!(cmds[3], HalCommand::PowerdownReady);

    // Verify C11 muted volume bar uses Quiescent Neutral Slate (0x94A3B8), never red.
    let mut c_frame = vec![0u32; DISPLAY_SHM_PIXEL_COUNT];
    let c_seq = disp_host
        .read_latest_xrgb(&mut c_frame)
        .expect("hello_cmu_c must present at least one frame to $MZD_SIM_DISPLAY_SHM");
    assert!(c_seq >= 1);
    let c_bar_px = c_frame[140 * DISPLAY_SHM_WIDTH as usize + 450];
    assert_eq!(
        c_bar_px, MUTED_SLATE_XRGB,
        "C11 muted volume bar must render Quiescent Neutral Slate (0x94A3B8), got 0x{c_bar_px:06X}"
    );
    assert!(
        !c_frame.contains(&0x9C3636),
        "C11 template must never render legacy red muted color 0x9C3636"
    );

    // Regression [P1-1]: 0-byte state.shm and symlink state.shm must exit cleanly (code 1), never SIGBUS.
    let bad_dir = temp_dir("c11-bad-shm");
    std::fs::File::create(endpoint_path(&bad_dir, STATE_SHM_FILE)).unwrap();
    let bad_run = Command::new(&bin_path)
        .env("MZD_RUN_DIR", &bad_dir)
        .output()
        .expect("failed to execute hello_cmu_c against 0-byte state.shm");
    assert_eq!(
        bad_run.status.code(),
        Some(1),
        "0-byte state.shm must exit(1) without SIGBUS: status={:?} stderr={}",
        bad_run.status,
        String::from_utf8_lossy(&bad_run.stderr)
    );
    let _ = std::fs::remove_dir_all(&bad_dir);

    let sym_dir = temp_dir("c11-sym-shm");
    std::os::unix::fs::symlink(
        endpoint_path(&dir, STATE_SHM_FILE),
        endpoint_path(&sym_dir, STATE_SHM_FILE),
    )
    .unwrap();
    let sym_run = Command::new(&bin_path)
        .env("MZD_RUN_DIR", &sym_dir)
        .output()
        .expect("failed to execute hello_cmu_c against symlink state.shm");
    assert_eq!(
        sym_run.status.code(),
        Some(1),
        "symlink state.shm must be rejected via O_NOFOLLOW: status={:?}",
        sym_run.status
    );
    let _ = std::fs::remove_dir_all(&sym_dir);

    let _ = std::fs::remove_dir_all(&dir);
}
