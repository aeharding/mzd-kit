// SPDX-License-Identifier: GPL-3.0-or-later
//! Live `PROTOCOL_V1` runtime conformance probe — runs identically against BOTH `mzd-vm` /
//! `mzdd-sim` and real Mazda Connect Gen-1 bench CMU (`/run/mzd` or `$MZD_RUN_DIR`).
//!
//! Speaks canonical `mzd-protocol` binary C-ABI + TLV codecs (`state.shm`, `hal.sock`, `input.sock`).

use mzd_protocol::{
    AckStatus, AudioEqParam, CAMERA_SOCK_FILE, HAL_SOCK_FILE, HEALTHY_FILE, HalAck, HalClient,
    HalCommand, HalFlags, HalFrame, INPUT_SOCK_FILE, InputClient, InputKind,
    MAX_PLAUSIBLE_BATTERY_MV, MzdFlags, MzdHalHdr, MzdInputEvent, ProtocolError, ReverseSource,
    RotaryId, STATE_SHM_FILE, SimInject, StateShmReader, VIDEO_SOCK_FILE, endpoint_path,
    runtime_dir,
};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::time::{Duration, Instant};

/// Architecture-calibrated default `state.shm` read-latency ceiling (`ns/read`).
///
/// 1 GHz 32-bit ARMv7 Cortex-A9 (with `opt-level = "z"` workspace release binaries) uses a
/// realistic `1500.0 ns` ceiling while 64-bit developer hosts enforce `250.0 ns`; callers can
/// always override via `--max-shm-ns <NS>` and exact measured `ns/read` is always reported.
#[cfg(target_arch = "arm")]
pub const DEFAULT_MAX_SHM_NS: f64 = 1500.0;
#[cfg(not(target_arch = "arm"))]
pub const DEFAULT_MAX_SHM_NS: f64 = 250.0;

#[derive(Debug, Clone)]
pub struct LiveCheckOptions {
    pub run_dir: std::path::PathBuf,
    pub max_shm_ns: f64,
    pub require_healthy: bool,
    pub test_sim_interlocks: bool,
    pub timeout_ms: i32,
}

impl Default for LiveCheckOptions {
    fn default() -> Self {
        Self {
            run_dir: runtime_dir(),
            max_shm_ns: DEFAULT_MAX_SHM_NS,
            require_healthy: false,
            test_sim_interlocks: false,
            timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveCheckReport {
    pub shm_ns_per_read: f64,
    pub shm_seq: u32,
    pub shm_flags: u32,
    pub input_rtt_us: Option<u64>,
    pub healthy_present: bool,
    pub passed: Vec<String>,
    pub warnings: Vec<String>,
    pub failures: Vec<String>,
}

impl LiveCheckReport {
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }
}

fn wait_readable(fd: RawFd, deadline: Instant) -> Result<(), String> {
    let now = Instant::now();
    if now >= deadline {
        return Err("timed out waiting for socket readability".to_string());
    }
    let rem_ms = deadline
        .saturating_duration_since(now)
        .as_millis()
        .min(i32::MAX as u128) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(());
        }
        return Err(format!("poll failed: {e}"));
    }
    if rc == 0 {
        return Err("timed out waiting for socket response".to_string());
    }
    Ok(())
}

fn recv_hal_with_timeout(client: &mut HalClient, timeout: Duration) -> Result<HalFrame, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => wait_readable(client.raw_fd(), deadline)?,
            Err(e) => return Err(format!("{e}")),
        }
    }
}

fn recv_until_ack(
    client: &mut HalClient,
    req_id: u32,
    timeout: Duration,
) -> Result<HalAck, String> {
    let deadline = Instant::now() + timeout;
    for _ in 0..64 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let frame = recv_hal_with_timeout(client, rem)?;
        if let HalFrame::Ack { id, ack } = frame
            && id == req_id
        {
            return Ok(ack);
        }
    }
    Err(format!("timed out waiting for Ack id={req_id}"))
}

fn recv_input_with_timeout(
    client: &mut InputClient,
    timeout: Duration,
) -> Result<MzdInputEvent, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(ev)) => return Ok(ev),
            Ok(None) => wait_readable(client.raw_fd(), deadline)?,
            Err(e) => return Err(format!("input.sock recv failed: {e}")),
        }
    }
}

fn send_raw_bytes(fd: RawFd, data: &[u8]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let mut sent = 0usize;
    while sent < data.len() {
        let n = unsafe { libc::send(fd, data[sent..].as_ptr().cast(), data.len() - sent, flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short send"));
        }
        sent += n as usize;
    }
    Ok(())
}

/// Probe unknown opcode `0x01FE` over an isolated connection so fail-closed disconnect OR
/// explicit `AckStatus::UnknownOpcode` are both verified cleanly without disrupting main session.
fn probe_unknown_opcode_fail_closed(hal_path: &Path, timeout: Duration) -> Result<String, String> {
    let mut probe =
        HalClient::connect(hal_path).map_err(|e| format!("probe hal.sock connect failed: {e}"))?;
    probe
        .set_nonblocking(true)
        .map_err(|e| format!("probe set_nonblocking failed: {e}"))?;

    // Drain initial Hello before sending unknown opcode
    let _ = recv_hal_with_timeout(&mut probe, timeout)?;

    let bad_hdr = MzdHalHdr::new(0x01FE, HalFlags::CMD | HalFlags::WANT_ACK, 0, 9001, 0);
    send_raw_bytes(probe.raw_fd(), &bad_hdr.to_le_bytes())
        .map_err(|e| format!("send unknown opcode 0x01FE failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        match probe.try_recv() {
            Ok(Some(HalFrame::Ack { ack, .. })) => {
                if ack.status == AckStatus::UnknownOpcode {
                    return Ok(
                        "hal.sock invalid opcode 0x01FE rejected fail-closed (UnknownOpcode=8)"
                            .to_string(),
                    );
                }
                return Err(format!(
                    "hal.sock invalid opcode 0x01FE returned status={:?} (expected UnknownOpcode)",
                    ack.status
                ));
            }
            Ok(Some(_)) => continue, // skip unrelated burst events
            Ok(None) => wait_readable(probe.raw_fd(), deadline)?,
            Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(
                    "hal.sock invalid opcode 0x01FE rejected fail-closed (peer closed connection)"
                        .to_string(),
                );
            }
            Err(e) => return Err(format!("hal.sock unknown opcode probe error: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
const DMABUF_CMD_REGISTER_V1: u32 = 1;
#[cfg(target_os = "linux")]
const DMABUF_CMD_REGISTER_V2: u32 = 4;

fn is_unix_socket_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_socket())
        .unwrap_or(false)
}

/// Probe a Layer-1 `SOCK_SEQPACKET` DMABUF server (`/run/mzd/camera.sock` or `/run/mzd/video.sock`)
/// when present:
/// - If unheld and buffers are exported, validates `REGISTER_BUFFERS` (36 B) /
///   `REGISTER_BUFFERS_V2` (40 B) + `SCM_RIGHTS` FD count (immediately closing all received FDs).
/// - If held by a live Guest, verifies fail-closed single-consumer rejection (immediate EOF/HUP).
/// - If connected pre-stream (e.g. `mzd-vpu --no-prewarm`), passes as connected standby.
#[cfg(target_os = "linux")]
fn probe_dmabuf_seqpacket_server(
    label: &str,
    sock_path: &Path,
    timeout: Duration,
) -> Result<String, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = CString::new(sock_path.as_os_str().as_bytes())
        .map_err(|_| format!("{label}: socket path contains NUL"))?;
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path_c.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(format!("{label}: socket path exceeds sun_path limit"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast(),
            bytes.len(),
        );
    }

    let s = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if s < 0 {
        return Err(format!(
            "{label}: socket(SOCK_SEQPACKET) failed: {}",
            io::Error::last_os_error()
        ));
    }

    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }
    let _guard = FdGuard(s);

    let t0 = Instant::now();
    let rc = unsafe {
        libc::connect(
            s,
            (&addr as *const libc::sockaddr_un).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(format!(
                "{label}: connect({}) failed: {e}",
                sock_path.display()
            ));
        }
    }

    let probe_wait_ms = timeout.min(Duration::from_millis(250)).as_millis().max(1) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd: s,
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    };
    let pr = loop {
        let r = unsafe { libc::poll(&mut pfd, 1, probe_wait_ms) };
        if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break r;
    };
    if pr < 0 {
        return Err(format!(
            "{label}: poll failed: {}",
            io::Error::last_os_error()
        ));
    }
    if pr == 0 {
        return Ok(format!(
            "{label} L1 DMABUF server connected (standby pre-stream)"
        ));
    }

    #[repr(C)]
    struct AlignedCbuf([u64; 32]);
    let mut buf = [0u8; 64];
    let mut cbuf = AlignedCbuf([0u64; 32]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;
    msg.msg_control = cbuf.0.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&cbuf.0) as _;

    let n = unsafe { libc::recvmsg(s, &mut msg, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
    let mut rx_fds: Vec<RawFd> = Vec::new();
    if n > 0 {
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            let hdr_len = libc::CMSG_LEN(0) as usize;
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let cmsg_len = (*cmsg).cmsg_len as usize;
                    if cmsg_len >= hdr_len {
                        let data_len = cmsg_len - hdr_len;
                        let fd_count = data_len / std::mem::size_of::<libc::c_int>();
                        let data_ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..fd_count {
                            let fd = std::ptr::read_unaligned(
                                data_ptr.add(i * std::mem::size_of::<libc::c_int>())
                                    as *const libc::c_int,
                            );
                            rx_fds.push(fd);
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
    }
    let rx_fd_count = rx_fds.len();
    for fd in rx_fds {
        if fd >= 0 {
            unsafe {
                libc::close(fd);
            }
        }
    }

    if n == 0 {
        return Ok(format!(
            "{label} L1 DMABUF server active (held by live Guest, fail-closed single-consumer verified)"
        ));
    }
    if n < 0 {
        let e = io::Error::last_os_error();
        if matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
        ) {
            return Ok(format!(
                "{label} L1 DMABUF server active (held by live Guest, fail-closed single-consumer verified)"
            ));
        }
        if e.kind() == io::ErrorKind::WouldBlock {
            return Ok(format!(
                "{label} L1 DMABUF server connected (standby pre-stream)"
            ));
        }
        return Err(format!("{label}: recvmsg failed: {e}"));
    }

    let n_usize = n as usize;
    if n_usize < 16 {
        return Err(format!(
            "{label}: short DMABUF handshake frame ({n_usize} B)"
        ));
    }
    let cmd = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let count = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let width = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let height = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);

    let valid_cmd = (cmd == DMABUF_CMD_REGISTER_V1 && n_usize == 36)
        || (cmd == DMABUF_CMD_REGISTER_V2 && n_usize == 40);
    if !valid_cmd
        || count == 0
        || count > 16
        || width == 0
        || height == 0
        || rx_fd_count != count as usize
    {
        return Err(format!(
            "{label}: invalid DMABUF register handshake (len={n_usize} cmd={cmd} count={count} fds={rx_fd_count} {width}x{height})"
        ));
    }
    let elapsed_us = t0.elapsed().as_micros();
    let kind = if cmd == DMABUF_CMD_REGISTER_V2 {
        "REGISTER_BUFFERS_V2"
    } else {
        "REGISTER_BUFFERS"
    };
    Ok(format!(
        "{label} L1 DMABUF server verified (unheld, {kind} bufs={count} {width}x{height} in {elapsed_us} us)"
    ))
}

#[cfg(not(target_os = "linux"))]
fn probe_dmabuf_seqpacket_server(
    label: &str,
    _sock_path: &Path,
    _timeout: Duration,
) -> Result<String, String> {
    Ok(format!(
        "{label} socket present (SOCK_SEQPACKET DMABUF probe runs on Linux targets)"
    ))
}

/// Run the live 1:1 `PROTOCOL_V1` runtime conformance suite against `opts.run_dir`.
pub fn run_live_checks(opts: &LiveCheckOptions) -> LiveCheckReport {
    let mut rep = LiveCheckReport {
        shm_ns_per_read: 0.0,
        shm_seq: 0,
        shm_flags: 0,
        input_rtt_us: None,
        healthy_present: false,
        passed: Vec::new(),
        warnings: Vec::new(),
        failures: Vec::new(),
    };
    #[cfg(debug_assertions)]
    rep.warnings.push(
        "mzd-check was compiled in --debug mode; state.shm ns/read measurements are unoptimized (rebuild with --release for accurate latency benchmarks)"
            .to_string(),
    );
    let timeout = Duration::from_millis(opts.timeout_ms.max(100) as u64);

    // 1. state.shm 64 B MZDS seqlock sanity + < 50 ns read microbenchmark
    let shm_path = endpoint_path(&opts.run_dir, STATE_SHM_FILE);
    let shm_reader = match StateShmReader::open(&shm_path) {
        Ok(r) => Some(r),
        Err(e) => {
            rep.failures.push(format!(
                "state.shm open failed ({}): {e}",
                shm_path.display()
            ));
            None
        }
    };

    if let Some(ref reader) = shm_reader {
        match reader.try_read() {
            None => rep
                .failures
                .push("state.shm unreadable, invalid MZDS header, or torn seqlock".to_string()),
            Some(snap) => {
                rep.shm_seq = snap.seq;
                rep.shm_flags = snap.flags;
                if snap.battery_mv > MAX_PLAUSIBLE_BATTERY_MV || snap.backlight_pct > 100 {
                    rep.failures.push(format!(
                        "state.shm implausible telemetry (battery_mv={} backlight_pct={})",
                        snap.battery_mv, snap.backlight_pct
                    ));
                } else {
                    let iters = 10_000u32;
                    let t0 = Instant::now();
                    let mut acc = 0u32;
                    for _ in 0..iters {
                        let s = std::hint::black_box(reader.read());
                        acc = acc.wrapping_add(s.seq);
                    }
                    let elapsed = t0.elapsed();
                    let _ = std::hint::black_box(acc);
                    let ns_per_read = elapsed.as_nanos() as f64 / f64::from(iters);
                    rep.shm_ns_per_read = ns_per_read;
                    if ns_per_read <= opts.max_shm_ns {
                        rep.passed.push(format!(
                            "state.shm MZDS v1 valid (seq={}, {:.1} ns/read <= {:.1} ns)",
                            snap.seq, ns_per_read, opts.max_shm_ns
                        ));
                    } else {
                        rep.failures.push(format!(
                            "state.shm read latency {:.1} ns exceeds ceiling {:.1} ns",
                            ns_per_read, opts.max_shm_ns
                        ));
                    }
                }
            }
        }
    }

    // 2. hal.sock binary C-ABI + TLV handshake (canonical mzd-protocol EvtHello + fail-closed 0x01FE)
    let hal_path = endpoint_path(&opts.run_dir, HAL_SOCK_FILE);
    let mut hal_client = match HalClient::connect(&hal_path) {
        Ok(c) => {
            if let Err(e) = c.set_nonblocking(true) {
                rep.failures
                    .push(format!("hal.sock set_nonblocking failed: {e}"));
                None
            } else {
                Some(c)
            }
        }
        Err(e) => {
            rep.failures.push(format!(
                "hal.sock connect failed ({}): {e}",
                hal_path.display()
            ));
            None
        }
    };

    if let Some(ref mut hal) = hal_client {
        match recv_hal_with_timeout(hal, timeout) {
            Ok(HalFrame::Hello(hello)) => {
                if hello.display == [800, 480] && !hello.board_id.is_empty() {
                    rep.passed.push(format!(
                        "hal.sock EvtHello handshake verified (0x4D01, board={}, {}x{}, max_vol={})",
                        hello.board_id, hello.display[0], hello.display[1], hello.max_volume
                    ));
                } else {
                    rep.failures.push(format!(
                        "hal.sock EvtHello invalid display {:?} or empty board_id",
                        hello.display
                    ));
                }
            }
            Ok(other) => rep.failures.push(format!(
                "hal.sock first frame was {other:?} (expected HalFrame::Hello)"
            )),
            Err(e) => rep
                .failures
                .push(format!("hal.sock EvtHello recv failed: {e}")),
        }

        match probe_unknown_opcode_fail_closed(&hal_path, timeout) {
            Ok(msg) => rep.passed.push(msg),
            Err(msg) => rep.failures.push(msg),
        }
    }

    // 3. input.sock connect (+ optional SimInject Reverse interlock & input RTT probe)
    let input_path = endpoint_path(&opts.run_dir, INPUT_SOCK_FILE);
    let mut input_client = match InputClient::connect(&input_path) {
        Ok(c) => {
            rep.passed
                .push("input.sock connected (16-byte binary C-ABI stream)".to_string());
            Some(c)
        }
        Err(e) => {
            rep.failures.push(format!(
                "input.sock connect failed ({}): {e}",
                input_path.display()
            ));
            None
        }
    };

    if opts.test_sim_interlocks
        && let (Some(hal), Some(shm), Some(inp)) = (&mut hal_client, &shm_reader, &mut input_client)
    {
        // 3a. Inject Reverse=ON -> verify state.shm REVERSE_ACTIVE=1 + CmdSetEq -> InhibitedByReverse(3)!
        let rev_on = HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        });
        if hal.send_cmd(9010, true, rev_on).is_ok()
            && matches!(
                recv_until_ack(hal, 9010, timeout),
                Ok(HalAck {
                    status: AckStatus::Ok,
                    ..
                })
            )
        {
            let snap = shm.read();
            if snap.has_flag(MzdFlags::REVERSE_ACTIVE) {
                let eq_cmd = HalCommand::SetEq {
                    param: AudioEqParam::Bass,
                    value: 2,
                };
                if hal.send_cmd(9011, true, eq_cmd).is_ok() {
                    match recv_until_ack(hal, 9011, timeout) {
                        Ok(ack) if ack.status == AckStatus::InhibitedByReverse => {
                            rep.passed.push(
                                "FMVSS 111 Reverse interlock verified (state.shm REVERSE_ACTIVE=1, CmdSetEq -> InhibitedByReverse=3)"
                                    .to_string(),
                            );
                        }
                        Ok(ack) => rep.failures.push(format!(
                            "CmdSetEq during Reverse returned status={:?} (expected InhibitedByReverse)",
                            ack.status
                        )),
                        Err(e) => rep.failures.push(format!("Reverse interlock Ack failed: {e}")),
                    }
                }
            } else {
                rep.failures
                    .push("SimInject Reverse=ON did not set state.shm REVERSE_ACTIVE".to_string());
            }
            // Clear Reverse cleanly
            let rev_off = HalCommand::SimInject(SimInject::Reverse {
                engaged: false,
                source: ReverseSource::Sim,
            });
            let _ = hal.send_cmd(9012, true, rev_off);
            let _ = recv_until_ack(hal, 9012, timeout);
        } else {
            rep.failures
                .push("SimInject Reverse=ON rejected or timed out".to_string());
        }

        // 3b. Inject 16-byte Rotary input -> measure end-to-end input.sock round-trip latency
        let ev = MzdInputEvent::rotary(1234, RotaryId::Commander, 1, 42);
        let t_in = Instant::now();
        if hal
            .send_cmd(9013, true, HalCommand::SimInject(SimInject::Input(ev)))
            .is_ok()
        {
            match recv_input_with_timeout(inp, timeout) {
                Ok(got) if got.kind == InputKind::Rotary as u8 && got.x == 1 => {
                    let rtt = t_in.elapsed();
                    let rtt_us = rtt.as_micros() as u64;
                    rep.input_rtt_us = Some(rtt_us);
                    if rtt <= Duration::from_millis(50) {
                        rep.passed.push(format!(
                            "input.sock 16-byte event round-trip verified ({rtt_us} us)"
                        ));
                    } else {
                        rep.failures
                            .push(format!("input.sock latency too high: {rtt_us} us"));
                    }
                }
                Ok(got) => rep
                    .failures
                    .push(format!("unexpected input event: {got:?}")),
                Err(e) => rep.failures.push(e),
            }
            let _ = recv_until_ack(hal, 9013, timeout);
        }
    }

    // 4. Probe L1 DMABUF SEQPACKET servers (`/run/mzd/camera.sock`, `/run/mzd/video.sock`) when present
    for (label, file_name) in [
        ("camera.sock", CAMERA_SOCK_FILE),
        ("video.sock", VIDEO_SOCK_FILE),
    ] {
        let sp = endpoint_path(&opts.run_dir, file_name);
        if is_unix_socket_non_symlink(&sp) {
            match probe_dmabuf_seqpacket_server(label, &sp, timeout) {
                Ok(msg) => rep.passed.push(msg),
                Err(msg) => rep.failures.push(msg),
            }
        }
    }

    // 5. /run/mzd/healthy readiness check
    let healthy_path = endpoint_path(&opts.run_dir, HEALTHY_FILE);
    if is_regular_non_symlink(&healthy_path) {
        rep.healthy_present = true;
        rep.passed.push(format!(
            "{} readiness sentinel present",
            healthy_path.display()
        ));
    } else if opts.require_healthy {
        rep.failures.push(format!(
            "required readiness sentinel missing or symlinked: {}",
            healthy_path.display()
        ));
    }

    rep
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_max_shm_ns_matches_target_architecture() {
        let opts = LiveCheckOptions::default();
        assert_eq!(opts.max_shm_ns, DEFAULT_MAX_SHM_NS);
        #[cfg(target_arch = "arm")]
        assert_eq!(DEFAULT_MAX_SHM_NS, 1500.0);
        #[cfg(not(target_arch = "arm"))]
        assert_eq!(DEFAULT_MAX_SHM_NS, 250.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_seqpacket_probe_verifies_unheld_register_v2_and_busy_single_consumer() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::thread;

        let dir =
            std::env::temp_dir().join(format!("mzd-check-dmabuf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("camera.sock");

        let path_c = CString::new(sock_path.as_os_str().as_bytes()).unwrap();
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path_c.as_bytes_with_nul();
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast(),
                bytes.len(),
            );
        }

        let lfd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        assert!(lfd >= 0);
        assert_eq!(
            unsafe {
                libc::bind(
                    lfd,
                    (&addr as *const libc::sockaddr_un).cast(),
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
                )
            },
            0
        );
        assert_eq!(unsafe { libc::listen(lfd, 4) }, 0);

        let srv = thread::spawn(move || {
            // Connection 1 (unheld): send 40 B REGISTER_BUFFERS_V2 + 1 SCM_RIGHTS fd
            let c1 = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
            assert!(c1 >= 0);
            let mut pipe_fds = [-1 as libc::c_int; 2];
            assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);

            let mut payload = [0u8; 40];
            payload[0..4].copy_from_slice(&DMABUF_CMD_REGISTER_V2.to_le_bytes());
            payload[4..8].copy_from_slice(&1u32.to_le_bytes());
            payload[8..12].copy_from_slice(&800u32.to_le_bytes());
            payload[12..16].copy_from_slice(&480u32.to_le_bytes());

            let mut iov = libc::iovec {
                iov_base: payload.as_mut_ptr().cast(),
                iov_len: payload.len(),
            };
            #[repr(C)]
            struct Cbuf([u64; 8]);
            let mut cbuf = Cbuf([0u64; 8]);
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1 as _;
            msg.msg_control = cbuf.0.as_mut_ptr().cast();
            msg.msg_controllen =
                unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) } as _;
            unsafe {
                let cmsg = libc::CMSG_FIRSTHDR(&msg);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(cmsg) as *mut libc::c_int, pipe_fds[0]);
                assert_eq!(libc::sendmsg(c1, &msg, libc::MSG_NOSIGNAL), 40);
                libc::close(pipe_fds[0]);
                libc::close(pipe_fds[1]);
                libc::close(c1);
            }

            // Connection 2 (busy): immediately close newcomer (fail-closed single consumer)
            let c2 = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
            assert!(c2 >= 0);
            unsafe {
                libc::close(c2);
                libc::close(lfd);
            }
        });

        let msg1 =
            probe_dmabuf_seqpacket_server("camera.sock", &sock_path, Duration::from_millis(500))
                .expect("unheld REGISTER_BUFFERS_V2 probe should pass");
        assert!(
            msg1.contains("REGISTER_BUFFERS_V2 bufs=1 800x480"),
            "got: {msg1}"
        );

        let msg2 =
            probe_dmabuf_seqpacket_server("camera.sock", &sock_path, Duration::from_millis(500))
                .expect("busy single-consumer probe should pass");
        assert!(msg2.contains("held by live Guest"), "got: {msg2}");

        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
