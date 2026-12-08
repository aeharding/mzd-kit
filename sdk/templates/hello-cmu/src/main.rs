// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-cmu` — Minimal copy-pasteable Layer-2 Guest starter for `mzd-kit`.
//!
//! Demonstrates the four core `/run/mzd/*` binary C-ABI contracts:
//! 1. `< 50 ns` zero-syscall Reverse & telemetry polling via `/run/mzd/state.shm`.
//! 2. `< 5 us` 16-byte binary Commander/Volume rotary, button, & touch via `/run/mzd/input.sock`.
//! 3. Binary C-ABI + TLV control commands & ACK verification via `/run/mzd/hal.sock`.
//! 4. Readiness handoff via `CmdGuestReady` + `/run/mzd/healthy` sentinel, and `< 250 ms`
//!    ACC-OFF quiesce via `CmdPowerdownReady`.

use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, AudioStream, CarKey, HalClient, HalCommand, HalEvent,
    HalFrame, InputClient, InputKind, InputPhase, MzdInputEvent, ProtocolError, RotaryId,
    StateShmReader, HAL_SOCK_FILE, INPUT_FLAG_L1_CONSUMED, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// Send a HAL command (`want_ack = true`) and wait for the matching `Ack` within `timeout`,
/// logging any interleaved events (such as the initial connect burst).
fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
) -> Result<AckStatus, String> {
    let id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    hal.send_cmd(id, true, cmd)
        .map_err(|e| format!("send_cmd failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = hal
            .try_recv()
            .map_err(|e| format!("hal recv failed: {e}"))?
        {
            match frame {
                HalFrame::Ack { id: ack_id, ack } if ack_id == id => return Ok(ack.status),
                HalFrame::Hello(h) => {
                    println!(
                        "[hello-cmu] hal hello: board={} {}x{} max_vol={}",
                        h.board_id, h.display[0], h.display[1], h.max_volume
                    );
                }
                HalFrame::Event(ev) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
}

/// Handle a 16-byte binary input event from `/run/mzd/input.sock`.
fn handle_input(
    ev: &MzdInputEvent,
    reverse_active: bool,
    brightness: &mut u8,
    hal: &HalClient,
    next_id: &mut u32,
) {
    match InputKind::try_from(ev.kind) {
        Ok(InputKind::Rotary) => match RotaryId::try_from(ev.code) {
            Ok(RotaryId::Volume) => {
                // Fork A/C v1 invariant: skip volume adjustment if Layer 1 (`mzdd`) already
                // applied this hardware detent (`INPUT_FLAG_L1_CONSUMED`) to avoid double-stepping!
                if (ev.flags & INPUT_FLAG_L1_CONSUMED) == 0 {
                    let id = *next_id;
                    *next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(
                        id,
                        false,
                        HalCommand::AdjustVolume {
                            delta: i32::from(ev.x),
                        },
                    );
                }
                println!("[hello-cmu] volume dial delta={:+}", ev.x);
            }
            Ok(RotaryId::Commander) => {
                if !reverse_active {
                    let next = (i32::from(*brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                    if next != *brightness {
                        *brightness = next;
                        let id = *next_id;
                        *next_id = next_id.wrapping_add(1).max(1);
                        let _ =
                            hal.send_cmd(id, false, HalCommand::SetBrightness { percent: next });
                    }
                }
                println!(
                    "[hello-cmu] commander dial delta={:+} -> brightness={}%",
                    ev.x, *brightness
                );
            }
            Err(_) => {}
        },
        Ok(InputKind::Button) => {
            if let Ok(key) = CarKey::try_from(ev.code) {
                let pressed = ev.phase == InputPhase::Down as u8;
                println!("[hello-cmu] button {key:?} pressed={pressed}");
            }
        }
        Ok(InputKind::Touch) => {
            println!(
                "[hello-cmu] touch slot={} phase={} ({}, {})",
                ev.code, ev.phase, ev.x, ev.y
            );
        }
        Err(_) => {}
    }
}

/// Run the Guest event loop. Returns after clean shutdown or when `max_input_events` are handled.
fn run_guest(run_dir: &Path, max_input_events: Option<usize>) -> Result<(), String> {
    // 1. Open 64-byte state.shm for < 50 ns lock-free Reverse & vehicle polling.
    let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
        .map_err(|e| format!("open state.shm failed: {e}"))?;
    let snap = shm
        .try_read()
        .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
    let mut last_reverse = snap.is_reverse();
    let mut brightness = if snap.backlight_pct > 0 {
        snap.backlight_pct
    } else {
        70
    };
    println!(
        "[hello-cmu] state.shm seq={} reverse={} backlight={}% vol={}/{}",
        snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume
    );

    // 2. Connect to 16-byte binary input.sock and binary C-ABI + TLV hal.sock.
    let mut input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
        .map_err(|e| format!("connect input.sock failed: {e}"))?;
    let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
        .map_err(|e| format!("connect hal.sock failed: {e}"))?;
    hal.set_nonblocking(true)
        .map_err(|e| format!("hal nonblocking failed: {e}"))?;

    // 3. Configure initial brightness/volume and announce GuestReady (`caps = 0`, fail-safe default;
    //    `mzdd` atomically writes `/run/mzd/healthy` and keeps `/run/mzd` read-only to Guests).
    let mut next_id: u32 = 1;
    let ack_timeout = Duration::from_secs(2);
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetBrightness {
            percent: brightness,
        },
        ack_timeout,
    )?;
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetVolume {
            level: snap.volume.min(snap.max_volume.max(1)),
            stream: Some(AudioStream::Media),
        },
        ack_timeout,
    )?;
    let ready_status = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        ack_timeout,
    )?;
    if ready_status != AckStatus::Ok {
        return Err(format!("CmdGuestReady rejected: {ready_status:?}"));
    }
    println!("[hello-cmu] ready (CmdGuestReady acked; mzdd manages healthy)");

    // 4. Zero-spin event loop polling input.sock + hal.sock while checking state.shm (< 50 ns).
    let mut handled_inputs: usize = 0;
    while !STOP.load(Ordering::SeqCst) {
        if let Some(live) = shm.try_read() {
            let rev = live.is_reverse();
            if rev != last_reverse {
                last_reverse = rev;
                println!(
                    "[hello-cmu] FMVSS 111 Reverse transition: active={rev} drm_failover={}",
                    live.is_drm_failover()
                );
            }
        }

        loop {
            match input.try_recv() {
                Ok(Some(ev)) => {
                    handle_input(&ev, last_reverse, &mut brightness, &hal, &mut next_id);
                    handled_inputs += 1;
                    if let Some(limit) = max_input_events {
                        if handled_inputs >= limit {
                            return Ok(());
                        }
                    }
                }
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(format!("input.sock read failed: {e}")),
            }
        }

        loop {
            match hal.try_recv() {
                Ok(Some(HalFrame::Event(HalEvent::ShutdownRequested {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] shutdown requested ({reason:?}, budget={deadline_ms} ms) — flushing"
                    );
                    let id = next_id;
                    let _ = hal.send_cmd(id, true, HalCommand::PowerdownReady);
                    return Ok(());
                }
                Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] DRM yield requested ({reason:?}, budget={deadline_ms} ms)"
                    );
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    let _ = hal.send_cmd(id, false, HalCommand::DrmYielded);
                }
                Ok(Some(HalFrame::Event(ev))) => {
                    println!("[hello-cmu] hal event: {ev:?}");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }

        let mut pfds = [
            libc::pollfd {
                fd: input.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hal.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 100) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    install_signals();
    let mut run_dir: Option<PathBuf> = None;
    let mut max_events: Option<usize> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                if let Some(v) = args.get(i + 1) {
                    run_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: missing value for --run-dir");
                    return ExitCode::from(2);
                }
            }
            "--max-events" => {
                if let Some(v) = args.get(i + 1) {
                    match v.parse() {
                        Ok(n) => max_events = Some(n),
                        Err(_) => {
                            eprintln!("error: invalid --max-events: {v}");
                            return ExitCode::from(2);
                        }
                    }
                    i += 2;
                } else {
                    eprintln!("error: missing value for --max-events");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("Usage: hello-cmu [--run-dir <DIR>] [--max-events <N>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest(&dir, max_events) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        HalAck, HalServer, InputServer, MzdFlags, ShutdownReason, StateShmWriter, StateSnapshot,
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
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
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

            // Flip Reverse in state.shm and broadcast rotary + button + touch events.
            let mut rev_snap = initial;
            rev_snap.flags |= MzdFlags::REVERSE_ACTIVE;
            shm_writer.publish(&rev_snap);
            inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Volume, 2, 1));
            inp_srv.broadcast(&MzdInputEvent::touch(110, 0, InputPhase::Down, 400, 240, 2));

            // Receive Volume AdjustVolume command triggered by the rotary event.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            // Request ACC-OFF shutdown and verify PowerdownReady reply.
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

        run_guest(&dir, None).expect("rust starter must exit cleanly on ShutdownRequested");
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
        assert_eq!(cmds[3], HalCommand::AdjustVolume { delta: 2 });
        assert_eq!(cmds[4], HalCommand::PowerdownReady);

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

        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);

        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON | MzdFlags::HAL_READY | MzdFlags::REVERSE_ACTIVE,
            backlight_pct: 70,
            volume: 22,
            max_volume: 63,
            ..StateSnapshot::default()
        };
        let _shm_writer = StateShmWriter::create(&shm_path, &initial).unwrap();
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
                if let Some(HalFrame::Command { id, want_ack, cmd }) = hal_conn.try_recv().unwrap()
                {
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
            inp_srv.broadcast(&MzdInputEvent::rotary(205, RotaryId::Volume, -1, 2));
            inp_srv.broadcast(&MzdInputEvent::button(210, CarKey::Home, true, 3));

            // Synchronize on the C11 Guest's AdjustVolume reply before sending ShutdownRequested.
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && cmds.len() < 4 {
                if let Some(HalFrame::Command { cmd, .. }) = hal_conn.try_recv().unwrap() {
                    cmds.push(cmd);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }

            hal_conn
                .send_event(HalEvent::ShutdownRequested {
                    reason: ShutdownReason::User,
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

        let run = Command::new(&bin_path)
            .env("MZD_RUN_DIR", &dir)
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
        assert_eq!(cmds[3], HalCommand::AdjustVolume { delta: -1 });
        assert_eq!(cmds[4], HalCommand::PowerdownReady);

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
}
