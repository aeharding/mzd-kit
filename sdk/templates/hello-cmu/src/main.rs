// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-cmu` — Minimal copy-pasteable 2D Layer-2 Guest starter for `mzd-kit`.
//!
//! Demonstrates the core `/run/mzd/*` binary C-ABI contracts and `mzd-display::Display`:
//! 1. Unified 2D `800×480` framebuffer via `mzd_display::Display::open()` (renders identically
//!    in `mzd-vm` via `$MZD_SIM_DISPLAY_SHM` and on physical Mazda Connect Gen-1 7" LVDS glass
//!    via `$MZD_DRM_DEVICE`).
//! 2. Zero-alloc cooperative FMVSS 111 Reverse / BootPrompt DRM handover via
//!    `mzd_display::CooperativeDrmYield`.
//! 3. `< 50 ns` zero-syscall Reverse & telemetry polling via `/run/mzd/state.shm`.
//! 4. `< 5 us` 16-byte binary Commander rotary, button, & touch via `/run/mzd/input.sock`.
//! 5. Binary C-ABI + TLV control commands & ACK verification via `/run/mzd/hal.sock`, including
//!    `CmdGuestReady` (`caps = 0`) after Frame 0 and `< 250 ms` `CmdPowerdownReady` on ACC-OFF.
//!
//! The 3-page showcase UI and embedded Inter renderer live in [`ui`] so this entrypoint stays a
//! single-screen reference for the Layer-2 runtime loop.

#[cfg(test)]
mod tests;
mod ui;

use mzd_display::CooperativeDrmYield;
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, AudioStream, HalClient, HalCommand, HalEvent, HalFrame,
    InputClient, ProtocolError, StateShmReader, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use ui::{
    handle_input, render_if_changed, DashboardState, GuestDisplay, OptionalDisplay,
    RenderFingerprint,
};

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
/// applying any interleaved connect-burst events.
fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
    ui: &mut DashboardState,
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
                HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                HalFrame::Event(ev) => println!("[hello-cmu] hal event: {ev:?}"),
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.as_raw_fd(),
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

/// Run the Guest event loop. Returns after clean shutdown or when `max_input_events` are handled.
fn run_guest(run_dir: &Path, max_input_events: Option<usize>) -> Result<(), String> {
    run_guest_with_display(run_dir, None, true, max_input_events)
}

fn run_guest_with_display(
    run_dir: &Path,
    explicit_display: Option<GuestDisplay>,
    auto_open_display: bool,
    max_input_events: Option<usize>,
) -> Result<(), String> {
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

    // 3. Open unified Display + CooperativeDrmYield, render Frame 0, and send CmdGuestReady(0).
    let mut ui = DashboardState::default();
    let mut next_id: u32 = 1;
    let ack_timeout = Duration::from_secs(2);
    let mut drm_yield = if snap.is_drm_failover() && snap.is_reverse() {
        CooperativeDrmYield::new_yielded()
    } else {
        if snap.is_drm_failover() {
            let _ = send_cmd_checked(
                &mut hal,
                &mut next_id,
                HalCommand::ClaimDrmMaster,
                ack_timeout,
                &mut ui,
            );
        }
        CooperativeDrmYield::new()
    };

    let mut display = OptionalDisplay {
        inner: explicit_display.or_else(|| {
            if auto_open_display && !drm_yield.is_yielded() {
                GuestDisplay::open()
            } else {
                None
            }
        }),
        auto_open: auto_open_display,
    };

    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetBrightness {
            percent: brightness,
        },
        ack_timeout,
        &mut ui,
    )?;
    let _ = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::SetVolume {
            level: snap.volume.min(snap.max_volume.max(1)),
            stream: Some(AudioStream::Media),
        },
        ack_timeout,
        &mut ui,
    )?;

    let mut last_rendered: Option<RenderFingerprint> = None;
    let cur = shm.try_read().unwrap_or(snap);
    if !drm_yield.is_yielded() {
        render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
    }

    let ready_status = send_cmd_checked(
        &mut hal,
        &mut next_id,
        HalCommand::GuestReady { caps: 0 },
        ack_timeout,
        &mut ui,
    )?;
    if ready_status != AckStatus::Ok {
        return Err(format!("CmdGuestReady rejected: {ready_status:?}"));
    }
    println!("[hello-cmu] ready (CmdGuestReady acked; mzdd manages healthy)");

    // 4. Zero-spin poll(2) main loop over input.sock + hal.sock + < 50 ns state.shm snapshot.
    let mut handled_inputs: usize = 0;
    let mut last_snap = snap;
    while !STOP.load(Ordering::SeqCst) {
        if let Some(live) = shm.try_read() {
            last_snap = live;
            let rev = live.is_reverse();
            if rev != last_reverse {
                last_reverse = rev;
                println!(
                    "[hello-cmu] FMVSS 111 Reverse transition: active={rev} drm_failover={}",
                    live.is_drm_failover()
                );
            }
        }

        match drm_yield.poll_reclaim(&last_snap, &mut display, &hal, next_id) {
            Ok(true) => next_id = next_id.wrapping_add(1).max(1),
            Ok(false) => {}
            Err(e) => eprintln!("[hello-cmu] warn: drm reclaim tick failed: {e}"),
        }

        loop {
            match input.try_recv() {
                Ok(Some(ev)) => {
                    handle_input(
                        &ev,
                        &last_snap,
                        &mut brightness,
                        &hal,
                        &mut next_id,
                        &mut ui,
                        Instant::now(),
                    );
                    handled_inputs += 1;
                    if let Some(limit) = max_input_events {
                        if handled_inputs >= limit {
                            let cur = shm.try_read().unwrap_or(last_snap);
                            if !drm_yield.is_yielded() {
                                render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
                            }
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
                Ok(Some(HalFrame::Ack { id, ack })) => {
                    match drm_yield.on_ack(id, &ack, &mut display) {
                        Ok(true) => {
                            last_rendered = None;
                            println!("[hello-cmu] DRM master reclaimed after failover");
                        }
                        Ok(false) => {}
                        Err(e) => eprintln!("[hello-cmu] warn: reclaim_master failed: {e}"),
                    }
                }
                Ok(Some(HalFrame::Event(HalEvent::ShutdownRequested {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] shutdown requested ({reason:?}, budget={deadline_ms} ms) — flushing"
                    );
                    let cur = shm.try_read().unwrap_or(last_snap);
                    if !drm_yield.is_yielded() {
                        render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
                    }
                    let _ = hal.send_cmd(next_id, true, HalCommand::PowerdownReady);
                    return Ok(());
                }
                Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                    reason,
                    deadline_ms,
                }))) => {
                    println!(
                        "[hello-cmu] DRM yield requested ({reason:?}, budget={deadline_ms} ms) — dropping master"
                    );
                    last_rendered = None;
                    let id = next_id;
                    next_id = next_id.wrapping_add(1).max(1);
                    if let Err(e) = drm_yield.on_yield_requested(&mut display, &hal, id) {
                        eprintln!("[hello-cmu] warn: drm yield failed: {e}");
                    }
                }
                Ok(Some(HalFrame::Event(HalEvent::Tuner {
                    band,
                    freq_khz,
                    station,
                    ..
                }))) => {
                    ui.band = band;
                    ui.freq_khz = freq_khz;
                    ui.station = station.unwrap_or_default();
                }
                Ok(Some(HalFrame::Event(HalEvent::VolumeUi(vol)))) => {
                    if vol.user_initiated {
                        ui.last_input = if vol.music_muted {
                            format!("Volume {}/{} (Muted)", vol.level, vol.max_level)
                        } else {
                            format!("Volume {}/{}", vol.level, vol.max_level)
                        };
                    }
                    println!("[hello-cmu] hal volume_ui: {vol:?}");
                }
                Ok(Some(HalFrame::Event(ev))) => println!("[hello-cmu] hal event: {ev:?}"),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(());
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }

        let frame_now = Instant::now();
        if ui.is_animating() {
            let dt = frame_now
                .saturating_duration_since(ui.last_anim_at)
                .as_secs_f32();
            ui.last_anim_at = frame_now;
            ui.step_animations(dt);
        } else {
            ui.last_anim_at = frame_now;
        }

        let cur = shm.try_read().unwrap_or(last_snap);
        if !drm_yield.is_yielded() {
            render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
        }

        let mut pfds = [
            libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: hal.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let poll_ms = if ui.is_animating() || drm_yield.is_yielded() {
            16
        } else {
            100
        };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, poll_ms) };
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
