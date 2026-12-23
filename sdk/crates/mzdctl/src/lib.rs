// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdctl` — Zero-bloat CLI for `/run/mzd/{state.shm,input.sock,hal.sock}`.

pub mod cli;
pub mod fmt;

use cli::{parse_args, usage_text, Action, ParsedCli};
use fmt::{
    ack_status_name, format_ack_json, format_ack_text, format_hal_frame_json,
    format_hal_frame_text, format_input_event_json, format_input_event_text, format_status_json,
    format_status_text, json_escape,
};
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, HalAck, HalClient, HalCommand, HalEvent, HalFrame,
    InputClient, ProtocolError, StateShmReader, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_stop_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // omit SA_RESTART so poll() returns EINTR promptly
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// Execute `mzdctl` for a CLI argument slice, returning a POSIX exit code (`0` = ok, `1` = runtime, `2` = usage).
pub fn run_from_args<W1: Write, W2: Write>(
    args: &[String],
    stdout: &mut W1,
    stderr: &mut W2,
) -> u8 {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            return 2;
        }
    };
    match execute(&parsed, stdout, stderr) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            1
        }
    }
}

pub fn resolve_run_dir(cli: &ParsedCli) -> PathBuf {
    cli.run_dir.clone().unwrap_or_else(runtime_dir)
}

pub fn execute<W1: Write, W2: Write>(
    cli: &ParsedCli,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<(), String> {
    match &cli.action {
        Action::Help => {
            let _ = write!(stdout, "{}", usage_text());
            Ok(())
        }
        Action::Version => {
            let _ = writeln!(stdout, "mzdctl {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Action::Status => {
            let run_dir = resolve_run_dir(cli);
            run_status(&run_dir, cli.json, stdout)
        }
        Action::Diag => {
            let run_dir = resolve_run_dir(cli);
            let timeout = Duration::from_millis(cli.timeout_ms);
            run_diag(&run_dir, timeout, cli.json, stdout)
        }
        Action::Watch { hal, input, count } => {
            let run_dir = resolve_run_dir(cli);
            install_signal_handlers();
            run_watch(&run_dir, *hal, *input, *count, cli.json, stdout, stderr)
        }
        Action::Commands(cmds) => {
            let run_dir = resolve_run_dir(cli);
            let timeout = Duration::from_millis(cli.timeout_ms);
            run_commands(&run_dir, cmds, timeout, cli.json, stdout)
        }
    }
}

/// Read the 64-byte `state.shm` seqlock snapshot (`< 50 ns`) and format it.
pub fn run_status<W: Write>(run_dir: &Path, json: bool, stdout: &mut W) -> Result<(), String> {
    let path = endpoint_path(run_dir, STATE_SHM_FILE);
    let reader = StateShmReader::open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let snap = reader
        .try_read()
        .ok_or_else(|| format!("{} is uninitialized or invalid MZDS header", path.display()))?;
    if json {
        let _ = writeln!(stdout, "{}", format_status_json(&snap));
    } else {
        let _ = write!(stdout, "{}", format_status_text(&snap));
    }
    Ok(())
}

/// Request and print `mzdd`'s bounded 64 KiB in-memory flight recorder (`CmdDumpFlightRecorder`).
pub fn run_diag<W: Write>(
    run_dir: &Path,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    let path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut client = HalClient::connect(&path)
        .map_err(|e| format!("failed to connect to {}: {e}", path.display()))?;
    client
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set hal.sock non-blocking: {e}"))?;

    let req_id: u32 = 1;
    client
        .send_cmd(req_id, true, HalCommand::DumpFlightRecorder)
        .map_err(|e| format!("failed to send DumpFlightRecorder: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut chunks: Vec<(u16, String)> = Vec::new();
    let mut total_entries = 0u32;
    let mut dropped_entries = 0u32;

    loop {
        while let Some(frame) = client
            .try_recv()
            .map_err(|e| format!("hal.sock recv failed: {e}"))?
        {
            match frame {
                HalFrame::Event(HalEvent::FlightRecorder {
                    chunk_index,
                    total_entries: tot,
                    dropped_entries: drp,
                    text,
                    ..
                }) => {
                    total_entries = tot;
                    dropped_entries = drp;
                    chunks.push((chunk_index, text));
                }
                HalFrame::Ack { id, ack } if id == req_id => {
                    if ack.status != AckStatus::Ok {
                        return Err(format!(
                            "diag rejected ({}: {})",
                            ack_status_name(ack.status),
                            ack.detail
                        ));
                    }
                    chunks.sort_by_key(|(idx, _)| *idx);
                    let mut full = String::new();
                    for (_, t) in chunks {
                        full.push_str(&t);
                    }
                    if json {
                        let _ = writeln!(
                            stdout,
                            "{{\"total_entries\":{total_entries},\"dropped_entries\":{dropped_entries},\"log\":{}}}",
                            json_escape(&full)
                        );
                    } else {
                        let _ = writeln!(
                            stdout,
                            "# mzdd flight recorder (total_entries={total_entries} dropped_entries={dropped_entries})"
                        );
                        let _ = write!(stdout, "{full}");
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "timed out after {} ms waiting for flight recorder dump",
                timeout.as_millis()
            ));
        }
        let rem_ms = (deadline - now).as_millis().min(250) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: client.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll(hal.sock) failed: {err}"));
        }
    }
}

/// Send one or more commands over `hal.sock` (`want_ack = true`) and wait for each matching `Ack`.
pub fn run_commands<W: Write>(
    run_dir: &Path,
    cmds: &[HalCommand],
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    let path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut client = HalClient::connect(&path)
        .map_err(|e| format!("failed to connect to {}: {e}", path.display()))?;
    client
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set hal.sock non-blocking: {e}"))?;

    for (idx, cmd) in cmds.iter().enumerate() {
        let id = (idx as u32) + 1;
        let ack = send_and_wait_ack(&mut client, id, cmd.clone(), timeout)?;
        if json {
            let _ = writeln!(stdout, "{}", format_ack_json(id, &ack));
        } else {
            let _ = writeln!(stdout, "{}", format_ack_text(id, &ack));
        }
        if ack.status != AckStatus::Ok {
            let reason = if ack.detail.is_empty() {
                ack_status_name(ack.status).to_string()
            } else {
                format!("{}: {}", ack_status_name(ack.status), ack.detail)
            };
            return Err(format!("command rejected ({reason})"));
        }
    }
    Ok(())
}

/// Send `cmd` with `want_ack = true` and poll until the matching `HalFrame::Ack { id, .. }` arrives,
/// skipping any connect-burst `Hello` / `Event` frames.
pub fn send_and_wait_ack(
    client: &mut HalClient,
    id: u32,
    cmd: HalCommand,
    timeout: Duration,
) -> Result<HalAck, String> {
    client
        .send_cmd(id, true, cmd)
        .map_err(|e| format!("failed to send HAL command: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = client
            .try_recv()
            .map_err(|e| format!("hal.sock recv failed: {e}"))?
        {
            if let HalFrame::Ack { id: ack_id, ack } = frame {
                if ack_id == id {
                    return Ok(ack);
                }
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "timed out after {} ms waiting for HAL ack id={id}",
                timeout.as_millis()
            ));
        }
        let rem_ms = (deadline - now).as_millis().min(250) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: client.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll(hal.sock) failed: {err}"));
        }
    }
}

/// Stream decoded frames from `hal.sock` and/or `input.sock` using zero-spin `poll()`.
pub fn run_watch<W1: Write, W2: Write>(
    run_dir: &Path,
    want_hal: bool,
    want_input: bool,
    limit: Option<usize>,
    json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<(), String> {
    let mut hal_client = if want_hal {
        let path = endpoint_path(run_dir, HAL_SOCK_FILE);
        match HalClient::connect(&path) {
            Ok(cli) => {
                cli.set_nonblocking(true)
                    .map_err(|e| format!("failed to set hal.sock non-blocking: {e}"))?;
                Some(cli)
            }
            Err(e) => {
                if !want_input {
                    return Err(format!("failed to connect to {}: {e}", path.display()));
                }
                let _ = writeln!(stderr, "warn: skipping {} ({e})", path.display());
                None
            }
        }
    } else {
        None
    };

    let mut input_client = if want_input {
        let path = endpoint_path(run_dir, INPUT_SOCK_FILE);
        match InputClient::connect(&path) {
            Ok(cli) => Some(cli),
            Err(e) => {
                if hal_client.is_none() {
                    return Err(format!("failed to connect to {}: {e}", path.display()));
                }
                let _ = writeln!(stderr, "warn: skipping {} ({e})", path.display());
                None
            }
        }
    } else {
        None
    };

    if hal_client.is_none() && input_client.is_none() {
        return Err(format!(
            "no watchable sockets available in {}",
            run_dir.display()
        ));
    }

    let mut emitted: usize = 0;

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if let Some(max) = limit {
            if emitted >= max {
                break;
            }
        }

        // Drain any already-buffered frames first before sleeping in poll().
        if let Some(hal) = hal_client.as_mut() {
            match drain_hal(hal, limit, &mut emitted, json, stdout) {
                Ok(DrainOutcome::Continue) => {}
                Ok(DrainOutcome::Eof) => hal_client = None,
                Ok(DrainOutcome::BrokenPipe) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        if let Some(max) = limit {
            if emitted >= max {
                break;
            }
        }
        if let Some(inp) = input_client.as_mut() {
            match drain_input(inp, limit, &mut emitted, json, stdout) {
                Ok(DrainOutcome::Continue) => {}
                Ok(DrainOutcome::Eof) => input_client = None,
                Ok(DrainOutcome::BrokenPipe) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        if let Some(max) = limit {
            if emitted >= max {
                break;
            }
        }
        if hal_client.is_none() && input_client.is_none() {
            break;
        }

        let mut pfds: [libc::pollfd; 2] = [
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        ];
        let mut nfds = 0usize;
        if let Some(hal) = hal_client.as_ref() {
            pfds[nfds] = make_pollfd(hal.raw_fd());
            nfds += 1;
        }
        if let Some(inp) = input_client.as_ref() {
            pfds[nfds] = make_pollfd(inp.raw_fd());
            nfds += 1;
        }

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, 250) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll() failed: {err}"));
        }
        if pfds[..nfds]
            .iter()
            .any(|p| (p.revents & libc::POLLNVAL) != 0)
        {
            break;
        }
    }

    if let Err(e) = stdout.flush() {
        if e.kind() != io::ErrorKind::BrokenPipe {
            return Err(format!("stdout flush failed: {e}"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    Continue,
    Eof,
    BrokenPipe,
}

fn write_watch_line<W: Write>(stdout: &mut W, line: &str) -> Result<bool, String> {
    match writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(format!("stdout write failed: {e}")),
    }
}

fn make_pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn drain_hal<W: Write>(
    hal: &mut HalClient,
    limit: Option<usize>,
    emitted: &mut usize,
    json: bool,
    stdout: &mut W,
) -> Result<DrainOutcome, String> {
    loop {
        if let Some(max) = limit {
            if *emitted >= max {
                return Ok(DrainOutcome::Continue);
            }
        }
        match hal.try_recv() {
            Ok(Some(frame)) => {
                let line = if json {
                    format_hal_frame_json(&frame)
                } else {
                    format_hal_frame_text(&frame)
                };
                if !write_watch_line(stdout, &line)? {
                    return Ok(DrainOutcome::BrokenPipe);
                }
                *emitted += 1;
            }
            Ok(None) => return Ok(DrainOutcome::Continue),
            Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(DrainOutcome::Eof);
            }
            Err(e) => return Err(format!("hal.sock decode error: {e}")),
        }
    }
}

fn drain_input<W: Write>(
    inp: &mut InputClient,
    limit: Option<usize>,
    emitted: &mut usize,
    json: bool,
    stdout: &mut W,
) -> Result<DrainOutcome, String> {
    loop {
        if let Some(max) = limit {
            if *emitted >= max {
                return Ok(DrainOutcome::Continue);
            }
        }
        match inp.try_recv() {
            Ok(Some(ev)) => {
                let line = if json {
                    format_input_event_json(&ev)
                } else {
                    format_input_event_text(&ev)
                };
                if !write_watch_line(stdout, &line)? {
                    return Ok(DrainOutcome::BrokenPipe);
                }
                *emitted += 1;
            }
            Ok(None) => return Ok(DrainOutcome::Continue),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(DrainOutcome::Eof),
            Err(e) => return Err(format!("input.sock read error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        AudioEqParam, AudioStream, CarKey, GuestStorageBacking, GuestStorageInfo, HalEvent,
        HalHello, HalServer, IgnitionState, InputPhase, InputServer, MzdFlags, MzdInputEvent,
        NightModePolicy, RadioBand, ReverseSource, RotaryId, SimInject, StateShmWriter,
        StateSnapshot, VehicleGear,
    };
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_run_dir(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mzdctl-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn cli_parses_all_commands_and_negative_values() {
        let p = parse_args(&svec(&["vol", "42", "--stream", "nav"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetVolume {
                level: 42,
                stream: Some(AudioStream::Nav),
            }])
        );

        let p = parse_args(&svec(&["mute", "on"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetMute { muted: true }])
        );

        let p = parse_args(&svec(&["brightness", "75"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetBrightness { percent: 75 }])
        );

        let p = parse_args(&svec(&["night-trim", "-4"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetNightTrimStep { step: -4 }])
        );

        let p = parse_args(&svec(&["backlight-scale", "28", "380"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetBacklightScale {
                scale_pct: 28,
                ramp_ms: 380,
            }])
        );
        let p = parse_args(&svec(&["backlight-scale", "100"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetBacklightScale {
                scale_pct: 100,
                ramp_ms: 0,
            }])
        );

        let p = parse_args(&svec(&["coex", "wifi"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetRadioCoex {
                wifi_priority: true,
            }])
        );

        let p = parse_args(&svec(&["diag"])).unwrap();
        assert_eq!(p.action, Action::Diag);

        let p = parse_args(&svec(&["theme", "night"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetNightMode {
                mode: NightModePolicy::Night,
            }])
        );

        // Negative EQ value must not be misparsed as a flag!
        let p = parse_args(&svec(&["eq", "bass", "-4"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: -4,
            }])
        );

        let p = parse_args(&svec(&["tune", "fm", "89900"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::TuneRadio {
                band: RadioBand::Fm,
                freq_khz: 89_900,
            }])
        );

        let p = parse_args(&svec(&["seek", "down"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SeekRadio { up: false }])
        );

        // `inject time` parses valid (including 1975 + negative offset) and `invalid`.
        let p = parse_args(&svec(&[
            "inject",
            "time",
            "gnss",
            "172065600000",
            "--offset-min",
            "-360",
            "--dst-min",
            "60",
            "--uncertainty-ms",
            "250",
        ]))
        .unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SimInject(
                mzd_protocol::SimInject::TimeObservation(mzd_protocol::TimeObservation {
                    source: mzd_protocol::TimeSource::Gnss,
                    valid: true,
                    observed_mono_ms: 0,
                    utc_ms: Some(172_065_600_000),
                    utc_offset_min: Some(-360),
                    dst_offset_min: Some(60),
                    uncertainty_ms: Some(250),
                })
            )])
        );

        let p = parse_args(&svec(&["inject", "time", "rtc", "invalid"])).unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SimInject(
                mzd_protocol::SimInject::TimeObservation(mzd_protocol::TimeObservation::invalid(
                    mzd_protocol::TimeSource::Rtc,
                    0,
                ))
            )])
        );

        assert_eq!(
            parse_args(&svec(&["bt", "pair"])).unwrap().action,
            Action::Commands(vec![HalCommand::BtStartPairing])
        );
        assert_eq!(
            parse_args(&svec(&["bt", "cancel"])).unwrap().action,
            Action::Commands(vec![HalCommand::BtCancelPairing])
        );
        assert_eq!(
            parse_args(&svec(&["bt", "clear"])).unwrap().action,
            Action::Commands(vec![HalCommand::BtClearAll])
        );
        assert_eq!(
            parse_args(&svec(&["reboot-stock"])).unwrap().action,
            Action::Commands(vec![HalCommand::RebootStock])
        );
        assert_eq!(
            parse_args(&svec(&["enter-boot-menu"])).unwrap().action,
            Action::Commands(vec![HalCommand::EnterBootMenu])
        );
        assert!(parse_args(&svec(&["enter-boot-menu", "extra"])).is_err());
        assert_eq!(
            parse_args(&svec(&["uninstall"])).unwrap().action,
            Action::Commands(vec![HalCommand::Uninstall])
        );
        assert_eq!(
            parse_args(&svec(&["usb-update"])).unwrap().action,
            Action::Commands(vec![HalCommand::UsbUpdate {
                mode: mzd_protocol::UsbUpdateMode::Install
            }])
        );
        assert_eq!(
            parse_args(&svec(&["usb-update", "try"])).unwrap().action,
            Action::Commands(vec![HalCommand::UsbUpdate {
                mode: mzd_protocol::UsbUpdateMode::Try
            }])
        );
        assert_eq!(
            parse_args(&svec(&["inject", "usb-bundle", "remove"]))
                .unwrap()
                .action,
            Action::Commands(vec![HalCommand::SimInject(SimInject::UsbBundle(
                mzd_protocol::UsbBundleInfo::absent()
            ))])
        );
        let p = parse_args(&svec(&[
            "inject",
            "usb-bundle",
            "insert",
            "Greenlight OS",
            "--no-install",
        ]))
        .unwrap();
        if let Action::Commands(cmds) = p.action {
            match &cmds[0] {
                HalCommand::SimInject(SimInject::UsbBundle(b)) => {
                    assert!(b.present);
                    assert!(!b.can_install);
                    assert_eq!(b.name, "Greenlight OS");
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        } else {
            panic!("expected Commands");
        }

        // Inject variants including negative dial delta and negative steering angle
        let p = parse_args(&svec(&["inject", "dial", "commander", "-3"])).unwrap();
        if let Action::Commands(cmds) = p.action {
            assert_eq!(cmds.len(), 1);
            match &cmds[0] {
                HalCommand::SimInject(SimInject::Input(ev)) => {
                    assert_eq!(ev.kind, mzd_protocol::InputKind::Rotary as u8);
                    assert_eq!(ev.code, RotaryId::Commander as u8);
                    assert_eq!(ev.x, -3);
                    assert_ne!(ev.flags & mzd_protocol::INPUT_FLAG_SIM, 0);
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        } else {
            panic!("expected Commands");
        }

        let p = parse_args(&svec(&[
            "inject", "speed", "54.5", "--steer", "-12.5", "--gear", "drive",
        ]))
        .unwrap();
        assert_eq!(
            p.action,
            Action::Commands(vec![HalCommand::SimInject(SimInject::Vehicle {
                speed_kph_x10: 545,
                steering_deg_x10: -125,
                gear: VehicleGear::Drive,
                parking_brake: false,
            })])
        );

        let p = parse_args(&svec(&["inject", "key", "home", "tap"])).unwrap();
        if let Action::Commands(cmds) = p.action {
            assert_eq!(cmds.len(), 2);
        } else {
            panic!("expected two tap commands");
        }

        let p = parse_args(&svec(&[
            "inject", "touch", "move", "400", "240", "--slot", "1",
        ]))
        .unwrap();
        if let Action::Commands(cmds) = p.action {
            match &cmds[0] {
                HalCommand::SimInject(SimInject::Input(ev)) => {
                    assert_eq!(ev.kind, mzd_protocol::InputKind::Touch as u8);
                    assert_eq!(ev.code, 1);
                    assert_eq!(ev.phase, InputPhase::Move as u8);
                    assert_eq!(ev.x, 400);
                    assert_eq!(ev.y, 240);
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        } else {
            panic!("expected touch command");
        }

        // Validation rejections
        assert!(parse_args(&svec(&["vol", "101"])).is_err());
        assert!(parse_args(&svec(&["brightness", "200"])).is_err());
        assert!(parse_args(&svec(&["eq", "bass", "9"])).is_err());
        assert!(parse_args(&svec(&["inject", "battery", "25000"])).is_err());
        assert!(parse_args(&svec(&["inject", "touch", "down", "900", "100"])).is_err());
        assert!(parse_args(&svec(&["bt", "connect", "not-a-mac"])).is_err());
    }

    #[test]
    fn e2e_status_reads_state_shm_text_and_json() {
        let dir = temp_run_dir("status");
        let shm_path = endpoint_path(&dir, STATE_SHM_FILE);
        let initial = StateSnapshot {
            flags: MzdFlags::ACC_ON
                | MzdFlags::REVERSE_ACTIVE
                | MzdFlags::NIGHT_MODE
                | MzdFlags::BOSE_AMP
                | MzdFlags::HAL_READY,
            mono_ms: 98_765,
            battery_mv: 13_820,
            speed_kph_x10: 540,
            steering_deg_x10: -145,
            backlight_pct: 65,
            scrim_alpha: 0,
            volume: 24,
            max_volume: 63,
            active_stream: AudioStream::Nav as u8,
            gear: VehicleGear::Reverse as u8,
            ignition: IgnitionState::Run as u8,
            camera_sig_state: 2,
            boot_phase: 2,
            ..StateSnapshot::default()
        };
        let _writer = StateShmWriter::create(&shm_path, &initial).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_from_args(
            &svec(&["--run-dir", dir.to_str().unwrap(), "status"]),
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("MZDS v1"));
        assert!(text.contains("speed=54.0 km/h"));
        assert!(text.contains("steer=-14.5 deg"));
        assert!(text.contains("volume=24/63"));
        assert!(text.contains("reverse_active"));

        let mut jout = Vec::new();
        let mut jerr = Vec::new();
        let code = run_from_args(
            &svec(&["--run-dir", dir.to_str().unwrap(), "status", "--json"]),
            &mut jout,
            &mut jerr,
        );
        assert_eq!(code, 0);
        let jtext = String::from_utf8(jout).unwrap();
        assert!(jtext.contains("\"reverse\":true"));
        assert!(jtext.contains("\"battery_mv\":13820"));
        assert!(jtext.contains("\"volume\":24"));
        assert!(jtext.contains("\"max_volume\":63"));
        assert!(jtext.contains("\"active_stream\":\"nav\""));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e2e_commands_skip_connect_burst_and_propagate_ack_status() {
        let dir = temp_run_dir("cmd");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let srv = HalServer::bind(&hal_path).unwrap();

        let server_thread = thread::spawn(move || {
            let mut received = Vec::new();
            // Handle 3 sequential mzdctl invocations: vol (ok), inject reverse (ok), eq (inhibited)
            for idx in 0..3 {
                let mut conn = loop {
                    if let Some(c) = srv.accept_nonblocking().unwrap() {
                        break c;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                // Emit a connect-burst Hello + Event before reading command!
                conn.send_hello(HalHello {
                    board_id: "sim-bench".into(),
                    display: [800, 480],
                    has_backup_camera: true,
                    has_carplay: true,
                    has_tuner: true,
                    has_hud: false,
                    hud_support: mzd_protocol::CapabilitySupport::Unsupported,
                    hud_live_tx_enabled: false,
                    bose_amp: true,
                    max_volume: 63,
                    region: mzd_protocol::VehicleRegion::NorthAmerica,
                    boot1_bytes: 0,
                    verified_eq_mask: mzd_protocol::AudioEqParam::verified_mask(true),
                    verified_bcm_mask: 0,
                    audio_eq: vec![],
                    vehicle_settings: vec![],
                    guest_storage: GuestStorageInfo {
                        path: "/var/lib/mzd/guest/test".into(),
                        backing: GuestStorageBacking::Memory,
                        quota_bytes: 4_194_304,
                    },
                })
                .unwrap();
                conn.send_event(HalEvent::Reverse {
                    engaged: idx == 2,
                    source: ReverseSource::Sim,
                })
                .unwrap();

                let frame = loop {
                    if let Some(f) = conn.try_recv().unwrap() {
                        break f;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                if let HalFrame::Command { id, want_ack, cmd } = frame {
                    assert!(want_ack);
                    received.push(cmd);
                    let ack = if idx == 2 {
                        HalAck {
                            status: AckStatus::InhibitedByReverse,
                            detail: "reverse active".into(),
                            persisted: false,
                        }
                    } else {
                        HalAck {
                            status: AckStatus::Ok,
                            detail: String::new(),
                            persisted: true,
                        }
                    };
                    conn.send_ack(id, ack).unwrap();
                } else {
                    panic!("expected Command frame, got {frame:?}");
                }
            }
            received
        });

        let rdir = dir.to_str().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let c1 = run_from_args(
            &svec(&["--run-dir", rdir, "vol", "28", "--stream", "media"]),
            &mut out,
            &mut err,
        );
        assert_eq!(c1, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(String::from_utf8_lossy(&out).contains("status=ok persisted"));

        out.clear();
        err.clear();
        let c2 = run_from_args(
            &svec(&["--run-dir", rdir, "inject", "reverse", "on"]),
            &mut out,
            &mut err,
        );
        assert_eq!(c2, 0, "stderr: {}", String::from_utf8_lossy(&err));

        out.clear();
        err.clear();
        let c3 = run_from_args(
            &svec(&["--run-dir", rdir, "eq", "bass", "3"]),
            &mut out,
            &mut err,
        );
        assert_eq!(c3, 1);
        assert!(String::from_utf8_lossy(&err).contains("inhibited_by_reverse"));

        let received = server_thread.join().unwrap();
        assert_eq!(
            received,
            vec![
                HalCommand::SetVolume {
                    level: 28,
                    stream: Some(AudioStream::Media),
                },
                HalCommand::SimInject(SimInject::Reverse {
                    engaged: true,
                    source: ReverseSource::Sim,
                }),
                HalCommand::SetEq {
                    param: AudioEqParam::Bass,
                    value: 3,
                },
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e2e_watch_streams_both_hal_and_input_events() {
        let dir = temp_run_dir("watch");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_srv = HalServer::bind(&hal_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();

        let server_thread = thread::spawn(move || {
            let hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            hal_conn
                .send_event(HalEvent::Reverse {
                    engaged: true,
                    source: ReverseSource::Gpio,
                })
                .unwrap();
            hal_conn
                .send_event(HalEvent::Display {
                    backlight_pct: 70,
                    scrim_alpha: 0,
                    night_mode: true,
                    screen_off: false,
                    drm_failover: false,
                    reverse_override: false,
                    last_wake: Some("touch".into()),
                })
                .unwrap();
            inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 2, 1));
            inp_srv.broadcast(&MzdInputEvent::button(110, CarKey::Home, true, 2));
            // Give client time to drain before sockets drop.
            thread::sleep(Duration::from_millis(50));
        });

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_from_args(
            &svec(&[
                "--run-dir",
                dir.to_str().unwrap(),
                "watch",
                "--json",
                "--count",
                "4",
            ]),
            &mut out,
            &mut err,
        );
        server_thread.join().unwrap();
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "output:\n{text}");
        assert!(text.contains("\"type\":\"reverse\""));
        assert!(text.contains("\"type\":\"display\""));
        assert!(text.contains("\"kind\":\"rotary\""));
        assert!(text.contains("\"key\":\"home\""));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_formatter_escapes_special_chars_and_covers_all_events() {
        assert_eq!(
            fmt::json_escape("a\"b\\c\n\t\x07"),
            "\"a\\\"b\\\\c\\n\\t\\u0007\""
        );

        let mut eq = std::collections::BTreeMap::new();
        eq.insert(AudioEqParam::Bass, -2);
        eq.insert(AudioEqParam::Audiopilot, 1);

        let frames = vec![
            HalFrame::Event(HalEvent::Reverse {
                engaged: false,
                source: ReverseSource::Vip,
            }),
            HalFrame::Event(HalEvent::Camera {
                signal: mzd_protocol::CameraSignalState::Locked,
                standard: mzd_protocol::VideoStandard::Ntsc,
                power_good: true,
            }),
            HalFrame::Event(HalEvent::Audio {
                active_stream: AudioStream::Media,
                latched_stream: AudioStream::Media,
                volume: 20,
                media_volume: 20,
                nav_volume: 15,
                call_volume: 18,
                max_volume: 63,
                muted: false,
                ducked: false,
                mic_enabled: false,
                bose_amp: true,
                eq,
            }),
            HalFrame::Event(HalEvent::Power {
                acc_on: true,
                ignition: IgnitionState::Run,
                battery_mv: Some(13_900),
                prewake_active: false,
                stealth_dark: false,
                quiescing: false,
                power_hold_active: true,
                battery_fresh: true,
                power_phase: mzd_protocol::PowerPhase::Running,
            }),
            HalFrame::Event(HalEvent::DoorUnlockWake),
            HalFrame::Event(HalEvent::ShutdownRequested {
                reason: mzd_protocol::ShutdownReason::AccOff,
                deadline_ms: 250,
            }),
            HalFrame::Event(HalEvent::WatchdogHeartbeat {
                seq: 1,
                uptime_ms: 5000,
            }),
            HalFrame::Event(HalEvent::Vehicle {
                speed_kph_x10: 0,
                gear: VehicleGear::Park,
                parking_brake: true,
                steering_deg_x10: 0,
                night_mode: false,
                dimmer_level: 10,
            }),
            HalFrame::Event(HalEvent::Tuner {
                band: RadioBand::Fm,
                freq_khz: 89_900,
                station: Some("W\"ORT".into()),
                radio_text: Some("Line1\nLine2".into()),
                pty: Some("Public".into()),
                stereo: true,
                signal: 88,
                hd_subchannel: Some(1),
            }),
            HalFrame::Event(HalEvent::Bluetooth {
                adapter_name: "Mazda CMU".into(),
                discoverable: true,
                remaining_s: 120,
                pairable: true,
                bt_ready: true,
                devices: vec![mzd_protocol::BluetoothDevice {
                    address: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Phone".into(),
                    connected: true,
                    connecting: false,
                }],
                fault: None,
            }),
            HalFrame::Event(HalEvent::BtSspRequest {
                address: "11:22:33:44:55:66".into(),
                name: "Driver".into(),
                passkey: 123_456,
            }),
            HalFrame::Event(HalEvent::BtSspCleared),
            HalFrame::Event(HalEvent::VehicleSetting {
                key_id: mzd_protocol::VehicleSettingKey::WalkAwayLock,
                key: "walk_away_lock".into(),
                value: mzd_protocol::VehicleSettingValue::Bool(true),
            }),
            HalFrame::Event(HalEvent::VolumeUi(mzd_protocol::VolumeUiEvent {
                display_stream: mzd_protocol::AudioStream::Media,
                latched_stream: mzd_protocol::AudioStream::Nav,
                level: 28,
                max_level: 63,
                music_muted: true,
                user_initiated: true,
                event_origin: mzd_protocol::VolumeEventOrigin::UserMute,
            })),
            HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: mzd_protocol::DrmYieldReason::Reverse,
                deadline_ms: 150,
            }),
            HalFrame::Event(HalEvent::FlightRecorder {
                chunk_index: 0,
                total_chunks: 1,
                total_entries: 1,
                dropped_entries: 0,
                text: "0000000001ms boot\n".into(),
            }),
            HalFrame::Event(HalEvent::TimeObservation(mzd_protocol::TimeObservation {
                source: mzd_protocol::TimeSource::Gnss,
                valid: true,
                observed_mono_ms: 4_200,
                utc_ms: Some(1_765_315_200_000),
                utc_offset_min: Some(-360),
                dst_offset_min: Some(0),
                uncertainty_ms: Some(100),
            })),
            HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: mzd_protocol::DrmYieldReason::BootPrompt,
                deadline_ms: 500,
            }),
            HalFrame::Event(HalEvent::UsbBundleReady(mzd_protocol::UsbBundleInfo {
                present: true,
                can_install: true,
                has_initramfs: true,
                schema: 1,
                kernel_bytes: 4_123_456,
                initramfs_bytes: 5_123_456,
                total_bytes: 9_292_590,
                name: "Test OS".into(),
                version: "0.5.0".into(),
                board: "mazda-gen1-imx6q".into(),
                sha256: "a".repeat(64),
                bundle_dir: "/run/mzd/usb-bundle/sda1".into(),
            })),
            HalFrame::Event(HalEvent::UsbBundleReady(
                mzd_protocol::UsbBundleInfo::absent(),
            )),
            HalFrame::Event(HalEvent::Lifecycle {
                storage: GuestStorageBacking::Boot1,
                can_reboot_stock: true,
                can_uninstall: true,
                usb_update_ready: false,
                first_boot_notice: false,
                interlock_block: mzd_protocol::InterlockBlock::None,
            }),
            HalFrame::Event(HalEvent::KeylessAndDriver(
                mzd_protocol::KeylessDriverEvent {
                    valid_mask: mzd_protocol::KEYLESS_VALID_STATUS
                        | mzd_protocol::KEYLESS_VALID_START_KEY,
                    engine_start_key: 2,
                    key_flags: mzd_protocol::KEY_FLAG_GREEN,
                    ..mzd_protocol::KeylessDriverEvent::default()
                },
            )),
            HalFrame::Event(HalEvent::BodyLightingWipers(
                mzd_protocol::BodyLightingWipersEvent {
                    valid_mask: mzd_protocol::BODY_VALID_DOORS
                        | mzd_protocol::BODY_VALID_LIGHTS_WIPERS,
                    doors_ajar_mask: mzd_protocol::DOOR_AJAR_DRIVER,
                    exterior_lamp_mask: mzd_protocol::EXT_LAMP_HIGH_BEAM,
                    headlight_mode: 3,
                    ..mzd_protocol::BodyLightingWipersEvent::default()
                },
            )),
            HalFrame::Event(HalEvent::SafetyAndAdas(mzd_protocol::SafetyAdasEvent {
                valid_mask: mzd_protocol::SAFETY_VALID_RCM | mzd_protocol::SAFETY_VALID_BSM,
                occupant_flags: mzd_protocol::OCCUPANT_BUCKLE_DRIVER,
                bsm_warn_left: 1,
                bsm_status: 2,
                ..mzd_protocol::SafetyAdasEvent::default()
            })),
            HalFrame::Event(HalEvent::VehicleClock(mzd_protocol::VehicleClockEvent {
                observed_mono_ms: 12_345,
                global_real_time_ds: 0xc060_bc3b,
                ig_on_timer_s: 42,
                flags: mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_GRT
                    | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                    | mzd_protocol::VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                power_mode_raw: 7,
            })),
        ];

        for frame in &frames {
            let txt = format_hal_frame_text(frame);
            assert!(txt.starts_with("[hal]"));
            let js = format_hal_frame_json(frame);
            assert!(js.starts_with('{') && js.ends_with('}'), "bad json: {js}");
        }
        assert!(format_hal_frame_json(&frames[8]).contains("\\\"ORT"));
        assert!(format_hal_frame_json(&frames[8]).contains("Line1\\nLine2"));
    }

    #[test]
    fn e2e_inject_key_tap_and_remaining_commands() {
        let dir = temp_run_dir("tap");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let srv = HalServer::bind(&hal_path).unwrap();

        let server_thread = thread::spawn(move || {
            let mut got = Vec::new();
            // First connection receives 2 frames (inject key home tap = down + up)
            let mut c1 = loop {
                if let Some(c) = srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            while got.len() < 2 {
                if let Some(HalFrame::Command { id, cmd, .. }) = c1.try_recv().unwrap() {
                    got.push(cmd);
                    c1.send_ack(
                        id,
                        HalAck {
                            status: AckStatus::Ok,
                            detail: String::new(),
                            persisted: false,
                        },
                    )
                    .unwrap();
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            // Next 4 connections: tune, seek, bt pair, reboot-stock
            for _ in 0..4 {
                let mut cx = loop {
                    if let Some(c) = srv.accept_nonblocking().unwrap() {
                        break c;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                let frame = loop {
                    if let Some(f) = cx.try_recv().unwrap() {
                        break f;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                if let HalFrame::Command { id, cmd, .. } = frame {
                    got.push(cmd);
                    cx.send_ack(
                        id,
                        HalAck {
                            status: AckStatus::Ok,
                            detail: String::new(),
                            persisted: false,
                        },
                    )
                    .unwrap();
                }
            }
            got
        });

        let rdir = dir.to_str().unwrap();
        let invocations: &[&[&str]] = &[
            &["--run-dir", rdir, "inject", "key", "home", "tap"],
            &["--run-dir", rdir, "tune", "fm", "89900"],
            &["--run-dir", rdir, "seek", "up"],
            &["--run-dir", rdir, "bt", "pair"],
            &["--run-dir", rdir, "reboot-stock"],
        ];
        for args in invocations {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_from_args(&svec(args), &mut out, &mut err);
            assert_eq!(
                code,
                0,
                "args={args:?} stderr={}",
                String::from_utf8_lossy(&err)
            );
        }

        let got = server_thread.join().unwrap();
        assert_eq!(got.len(), 6);
        assert!(
            matches!(got[0], HalCommand::SimInject(SimInject::Input(ev)) if ev.phase == InputPhase::Down as u8 && ev.code == CarKey::Home as u8)
        );
        assert!(
            matches!(got[1], HalCommand::SimInject(SimInject::Input(ev)) if ev.phase == InputPhase::Up as u8 && ev.code == CarKey::Home as u8)
        );
        assert_eq!(
            got[2],
            HalCommand::TuneRadio {
                band: RadioBand::Fm,
                freq_khz: 89_900,
            }
        );
        assert_eq!(got[3], HalCommand::SeekRadio { up: true });
        assert_eq!(got[4], HalCommand::BtStartPairing);
        assert_eq!(got[5], HalCommand::RebootStock);

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct BrokenPipeAfter {
        remaining_writes: usize,
        buf: Vec<u8>,
    }

    impl Write for BrokenPipeAfter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.remaining_writes == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "downstream pipe closed",
                ));
            }
            self.remaining_writes -= 1;
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn e2e_watch_exits_cleanly_on_stdout_broken_pipe() {
        let dir = temp_run_dir("broken-pipe");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let inp_path = endpoint_path(&dir, INPUT_SOCK_FILE);
        let hal_srv = HalServer::bind(&hal_path).unwrap();
        let mut inp_srv = InputServer::bind(&inp_path).unwrap();

        let server_thread = thread::spawn(move || {
            let hal_conn = loop {
                if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                    break c;
                }
                thread::sleep(Duration::from_millis(2));
            };
            while inp_srv.accept_ready() == 0 {
                thread::sleep(Duration::from_millis(2));
            }
            // Keep both sockets open while sending multiple events (simulating `mzdctl watch | head -n 1`).
            hal_conn
                .send_event(HalEvent::Reverse {
                    engaged: true,
                    source: ReverseSource::Sim,
                })
                .unwrap();
            inp_srv.broadcast(&MzdInputEvent::rotary(100, RotaryId::Commander, 1, 1));
            inp_srv.broadcast(&MzdInputEvent::rotary(110, RotaryId::Commander, 2, 2));
            // Keep server alive briefly so exit must come from BrokenPipe, not EOF.
            thread::sleep(Duration::from_millis(400));
            drop(hal_conn);
        });

        let mut writer = BrokenPipeAfter {
            remaining_writes: 1,
            buf: Vec::new(),
        };
        let mut err = Vec::new();
        let start = Instant::now();
        let code = run_from_args(
            &svec(&["--run-dir", dir.to_str().unwrap(), "watch"]),
            &mut writer,
            &mut err,
        );
        let elapsed = start.elapsed();
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            elapsed < Duration::from_millis(300),
            "watch waited for server EOF instead of exiting promptly on BrokenPipe ({elapsed:?})"
        );
        assert!(!writer.buf.is_empty());

        server_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e2e_diag_collects_chunked_flight_recorder_text_and_json() {
        let dir = temp_run_dir("diag");
        let hal_path = endpoint_path(&dir, HAL_SOCK_FILE);
        let hal_srv = HalServer::bind(&hal_path).unwrap();

        let server_thread = thread::spawn(move || {
            for _ in 0..2 {
                let mut conn = loop {
                    if let Some(c) = hal_srv.accept_nonblocking().unwrap() {
                        break c;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                conn.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                let req_id = loop {
                    if let Some(HalFrame::Command {
                        id,
                        cmd: HalCommand::DumpFlightRecorder,
                        ..
                    }) = conn.try_recv().unwrap()
                    {
                        break id;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for DumpFlightRecorder"
                    );
                    thread::sleep(Duration::from_millis(2));
                };
                // Emit chunks out of order to verify chunk_index reassembly.
                conn.send_event(HalEvent::FlightRecorder {
                    chunk_index: 1,
                    total_chunks: 2,
                    total_entries: 42,
                    dropped_entries: 3,
                    text: "0000010200ms coex wifi_priority=0\n".to_string(),
                })
                .unwrap();
                conn.send_event(HalEvent::FlightRecorder {
                    chunk_index: 0,
                    total_chunks: 2,
                    total_entries: 42,
                    dropped_entries: 3,
                    text: "0000010000ms boot ready\n".to_string(),
                })
                .unwrap();
                conn.send_ack(
                    req_id,
                    HalAck {
                        status: AckStatus::Ok,
                        detail: "chunks=2".into(),
                        persisted: false,
                    },
                )
                .unwrap();
            }
        });

        let mut out_text = Vec::new();
        let mut err_text = Vec::new();
        let code_text = run_from_args(
            &svec(&["--run-dir", dir.to_str().unwrap(), "diag"]),
            &mut out_text,
            &mut err_text,
        );
        assert_eq!(
            code_text,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&err_text)
        );
        let text = String::from_utf8(out_text).unwrap();
        assert!(
            text.contains("total_entries=42 dropped_entries=3"),
            "{text}"
        );
        let idx0 = text
            .find("0000010000ms boot ready\n")
            .expect("chunk 0 missing");
        let idx1 = text
            .find("0000010200ms coex wifi_priority=0\n")
            .expect("chunk 1 missing");
        assert!(idx0 < idx1, "chunks must be sorted by chunk_index: {text}");

        let mut out_json = Vec::new();
        let mut err_json = Vec::new();
        let code_json = run_from_args(
            &svec(&["--run-dir", dir.to_str().unwrap(), "--json", "diag"]),
            &mut out_json,
            &mut err_json,
        );
        assert_eq!(
            code_json,
            0,
            "stderr: {}",
            String::from_utf8_lossy(&err_json)
        );
        let json = String::from_utf8(out_json).unwrap();
        assert!(json.contains("\"total_entries\":42"), "{json}");
        assert!(json.contains("\"dropped_entries\":3"), "{json}");
        assert!(
            json.contains("0000010000ms boot ready\\n0000010200ms coex wifi_priority=0\\n"),
            "{json}"
        );

        server_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_tier2_extended_telemetry_events_text_and_json() {
        use mzd_protocol::{
            ParkingSensorsEvent, VehicleCapabilitiesEvent, VehicleDynamicsEvent,
            DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_YAW, PARKING_STATUS_ACTIVE,
            PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, VEH_CAP_BLK_BF10, VEH_CAP_BLK_C104,
            VEH_CAP_FEAT_BOSE,
        };

        let cap = HalFrame::Event(HalEvent::VehicleCapabilities(VehicleCapabilitiesEvent {
            observed_blocks_mask: VEH_CAP_BLK_BF10 | VEH_CAP_BLK_C104,
            feature_flags: VEH_CAP_FEAT_BOSE,
            tire_circumference_mm: 1981,
            amp_type: 2,
            ..VehicleCapabilitiesEvent::default()
        }));
        let cap_txt = format_hal_frame_text(&cap);
        let cap_json = format_hal_frame_json(&cap);
        assert!(cap_txt.contains("vehicle_capabilities") && cap_txt.contains("tire_mm=1981"));
        assert!(
            cap_json.contains("\"type\":\"vehicle_capabilities\"")
                && cap_json.contains("\"tire_circumference_mm\":1981")
        );

        let park = HalFrame::Event(HalEvent::ParkingSensors(ParkingSensorsEvent {
            valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
            status_flags: PARKING_STATUS_ACTIVE,
            sys_variation: 2,
            zones: [1, 2, 3, 4, 5, 6],
            camera_view_status: 5,
            view_system_status: 4,
        }));
        let park_txt = format_hal_frame_text(&park);
        let park_json = format_hal_frame_json(&park);
        assert!(park_txt.contains("zones=[1,2,3,4,5,6]"));
        assert!(
            park_json.contains("\"type\":\"parking_sensors\"")
                && park_json.contains("\"zones\":[1,2,3,4,5,6]")
        );

        let dyn_ev = HalFrame::Event(HalEvent::VehicleDynamics(VehicleDynamicsEvent {
            valid_mask: DYNAMICS_VALID_YAW | DYNAMICS_VALID_BRAKE_PRESSURE,
            yaw_rate_sum_raw: 10_152,
            yaw_sample_count: 5,
            yaw_rate_deg_s_x10: -6,
            brake_pressure_raw: 152,
            brake_pressure_qf: 3,
            brake_pressure_kpa: -19,
            ..VehicleDynamicsEvent::default()
        }));
        let dyn_txt = format_hal_frame_text(&dyn_ev);
        let dyn_json = format_hal_frame_json(&dyn_ev);
        assert!(dyn_txt.contains("yaw=-0.6deg/s") && dyn_txt.contains("lat=SNA"));
        assert!(
            dyn_json.contains("\"type\":\"vehicle_dynamics\"")
                && dyn_json.contains("\"yaw_rate_deg_s_x10\":-6")
                && dyn_json.contains("\"lat_accel_cm_s2\":null")
                && dyn_json.contains("\"brake_pressure_kpa\":-19")
        );

        let hud = HalFrame::Event(HalEvent::HudStatus(mzd_protocol::HudStatusEvent {
            valid_mask: mzd_protocol::HUD_VALID_EQUIPPED
                | mzd_protocol::HUD_VALID_ACTIVE
                | mzd_protocol::HUD_VALID_TYPE
                | mzd_protocol::HUD_VALID_TSR
                | mzd_protocol::HUD_VALID_OWNER,
            equipped: 1,
            active: 1,
            hud_type: mzd_protocol::HUD_TYPE_COLOR_COMBINER,
            owner: mzd_protocol::HudGuidanceSource::Carplay as u8,
            tsr_mode: 2,
            tsr_status: 1,
        }));
        let hud_txt = format_hal_frame_text(&hud);
        let hud_json = format_hal_frame_json(&hud);
        assert!(
            hud_txt.contains("hud_status")
                && hud_txt.contains("owner=carplay")
                && hud_txt.contains("tsr=2/1")
        );
        assert!(
            hud_json.contains("\"type\":\"hud_status\"")
                && hud_json.contains("\"hud_type\":2")
                && hud_json.contains("\"tsr_mode\":2")
                && hud_json.contains("\"tsr_status\":1")
        );

        let warn = HalFrame::Event(HalEvent::VehicleWarnings(
            mzd_protocol::VehicleWarningsEvent {
                valid_mask: mzd_protocol::WARN_SRC_0157 | mzd_protocol::WARN_SRC_0143,
                warning_bits_lo: mzd_protocol::WARN_MIL,
                coolant_warn_raw: 3,
                tpms_state_raw: 0,
                epb_disp_raw: 0,
            },
        ));
        let warn_txt = format_hal_frame_text(&warn);
        let warn_json = format_hal_frame_json(&warn);
        assert!(
            warn_txt.contains("vehicle_warnings")
                && warn_txt.contains("count=1")
                && warn_txt.contains("coolant_raw=3")
        );
        assert!(
            warn_json.contains("\"type\":\"vehicle_warnings\"")
                && warn_json.contains("\"active_warning_count\":1")
                && warn_json.contains("\"coolant_warn_raw\":3")
        );
    }
}
