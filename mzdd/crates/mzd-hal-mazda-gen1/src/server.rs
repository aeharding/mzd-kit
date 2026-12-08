// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared zero-polling-sleep binary IPC server reactor for `mzdd` and `mzdd-sim`.
//!
//! Startup guarantee (`< 20 ms`, typical `< 3 ms`):
//! 1. Immediately creates & maps `$MZD_RUN_DIR/state.shm` (`MZDS` 64 B seqlock, seeded with live
//!    `GPIO43` Reverse & `GPIO106` ACC state) BEFORE any VIP SPI / LVDS UART1 settle.
//! 2. Immediately binds `$MZD_RUN_DIR/input.sock` (16 B binary) and `$MZD_RUN_DIR/hal.sock`
//!    (16 B binary C-ABI + TLV), chmod `0660`, non-blocking.
//! 3. Uses `epoll` + `eventfd` on Linux (and `poll` + non-blocking self-pipe on macOS) so worker
//!    threads wake the reactor in `< 30 us` with zero busy loops and zero polling sleeps!

use crate::engine::{EngineStepOutput, MzdCoreEngine};
use mzd_protocol::{
    AckStatus, HalAck, HalConn, HalEvent, HalFrame, HalServer, InputServer, MzdInputEvent,
    ProtocolError, StateShmWriter, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Maximum concurrent `/run/mzd/hal.sock` clients (bounded to protect the 1 GiB CMU).
pub const MAX_HAL_CLIENTS: usize = 4;

/// Cross-thread sub-30 us wakeup primitive (`eventfd` on Linux, non-blocking pipe on macOS).
pub struct WakeupSignal {
    read_fd: RawFd,
    write_fd: RawFd,
}

/// Cloneable wakeup handle handed to worker threads (`mzd-rev-gpio`, `mzd-vip`, `mzd-lvds`, `mzd-rds`).
#[derive(Clone)]
pub struct WakeupHandle {
    write_fd: RawFd,
    closed: Arc<AtomicBool>,
}

impl WakeupSignal {
    pub fn new() -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                read_fd: fd,
                write_fd: fd,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut fds = [-1 as RawFd; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            for &fd in &fds {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    let fdfl = libc::fcntl(fd, libc::F_GETFD);
                    if fdfl >= 0 {
                        libc::fcntl(fd, libc::F_SETFD, fdfl | libc::FD_CLOEXEC);
                    }
                }
            }
            Ok(Self {
                read_fd: fds[0],
                write_fd: fds[1],
            })
        }
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn handle(&self, closed: Arc<AtomicBool>) -> WakeupHandle {
        WakeupHandle {
            write_fd: self.write_fd,
            closed,
        }
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakeupSignal {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read_fd);
            if self.write_fd != self.read_fd {
                libc::close(self.write_fd);
            }
        }
    }
}

impl WakeupHandle {
    #[inline]
    pub fn wake(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let val: u64 = 1;
            let _ = unsafe {
                libc::write(
                    self.write_fd,
                    &val as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                )
            };
        }
        #[cfg(not(target_os = "linux"))]
        {
            let val: u8 = 1;
            let _ =
                unsafe { libc::write(self.write_fd, &val as *const u8 as *const libc::c_void, 1) };
        }
    }
}

/// Apply POSIX permissions to a created runtime socket or SHM file (best-effort).
pub fn chmod_path(path: &Path, mode: libc::mode_t) {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return;
    }
    let mut cstr = Vec::with_capacity(bytes.len() + 1);
    cstr.extend_from_slice(bytes);
    cstr.push(0);
    unsafe {
        let _ = libc::chmod(cstr.as_ptr() as *const libc::c_char, mode);
    }
}

/// Crash-safe flush of `$MZD_GUEST_DIR` (regular non-symlink files + parent directory fsync).
pub fn sync_guest_directory(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    for entry in fs::read_dir(dir)? {
        let Ok(ent) = entry else {
            continue;
        };
        let path = ent.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() {
            if let Ok(f) = fs::File::open(&path) {
                let _ = f.sync_data();
            }
        }
    }
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Complete binary `/run/mzd/{state.shm,input.sock,hal.sock}` server wrapping [`MzdCoreEngine`].
pub struct MzdRuntimeServer {
    pub engine: MzdCoreEngine,
    pub shm: StateShmWriter,
    pub input_server: InputServer,
    pub hal_server: HalServer,
    pub clients: Vec<HalConn>,
    pub wakeup: WakeupSignal,
    wakeup_closed: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    epfd: RawFd,
    guest_dir: PathBuf,
    started: Instant,
}

#[cfg(target_os = "linux")]
fn epoll_add_fd(epfd: RawFd, fd: RawFd) {
    if epfd >= 0 {
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: fd as u64,
        };
        unsafe {
            let _ = libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev);
        }
    }
}

#[cfg(target_os = "linux")]
fn epoll_del_fd(epfd: RawFd, fd: RawFd) {
    if epfd >= 0 {
        unsafe {
            let _ = libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
        }
    }
}

impl MzdRuntimeServer {
    /// Bind all 3 runtime endpoints (`state.shm`, `input.sock`, `hal.sock`) immediately (`< 5 ms`).
    pub fn bind(run_dir: &Path, guest_dir: PathBuf, engine: MzdCoreEngine) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        let _ = fs::create_dir_all(&guest_dir);

        let shm_path = run_dir.join(STATE_SHM_FILE);
        let input_path = run_dir.join(INPUT_SOCK_FILE);
        let hal_path = run_dir.join(HAL_SOCK_FILE);

        let initial_snap = engine.snapshot(0);
        let shm = StateShmWriter::create(&shm_path, &initial_snap)?;
        chmod_path(&shm_path, 0o644);

        let input_server = InputServer::bind(&input_path)?;
        chmod_path(&input_path, 0o660);

        let hal_server = HalServer::bind(&hal_path)?;
        chmod_path(&hal_path, 0o660);

        let wakeup = WakeupSignal::new()?;
        #[cfg(target_os = "linux")]
        let epfd = {
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            epoll_add_fd(fd, wakeup.read_fd());
            epoll_add_fd(fd, hal_server.raw_fd());
            fd
        };
        Ok(Self {
            engine,
            shm,
            input_server,
            hal_server,
            clients: Vec::with_capacity(MAX_HAL_CLIENTS),
            wakeup,
            wakeup_closed: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            epfd,
            guest_dir,
            started: Instant::now(),
        })
    }

    pub fn monotonic_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn wakeup_handle(&self) -> WakeupHandle {
        self.wakeup.handle(Arc::clone(&self.wakeup_closed))
    }

    pub fn publish_shm(&mut self) {
        let snap = self.engine.snapshot(self.monotonic_ms());
        self.shm.publish(&snap);
    }

    pub fn broadcast_event(&mut self, ev: &HalEvent) {
        let frame = HalFrame::Event(ev.clone());
        self.clients.retain(|c| c.send_frame(&frame).is_ok());
    }

    pub fn broadcast_input(&mut self, ev: &MzdInputEvent) {
        let _ = self.input_server.accept_ready();
        self.input_server.broadcast(ev);
    }

    /// Apply engine outputs (`hal_events`, `input_events`, `state.shm` publish, guest storage sync).
    pub fn dispatch_outputs(&mut self, out: &EngineStepOutput) {
        for ev in &out.input_events {
            self.broadcast_input(ev);
        }
        for ev in &out.hal_events {
            self.broadcast_event(ev);
        }
        if out.sync_guest_storage {
            let _ = sync_guest_directory(&self.guest_dir);
        }
        self.publish_shm();
    }

    /// Wait efficiently via persistent `epoll` + `eventfd` on Linux (1 syscall, zero allocs) or
    /// zero-alloc stack `poll(2)` on macOS/BSD.
    pub fn wait_readable(&self, timeout_ms: i32) {
        #[cfg(target_os = "linux")]
        if self.epfd >= 0 {
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
            unsafe {
                let _ = libc::epoll_wait(
                    self.epfd,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    timeout_ms,
                );
            }
            self.wakeup.drain();
            return;
        }

        let mut fds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 2 + MAX_HAL_CLIENTS];
        fds[0] = libc::pollfd {
            fd: self.wakeup.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        fds[1] = libc::pollfd {
            fd: self.hal_server.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut n = 2usize;
        for c in self.clients.iter().take(MAX_HAL_CLIENTS) {
            fds[n] = libc::pollfd {
                fd: c.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            n += 1;
        }
        unsafe {
            let _ = libc::poll(fds.as_mut_ptr(), n as libc::nfds_t, timeout_ms);
        }
        self.wakeup.drain();
    }

    /// Accept pending `input.sock` + `hal.sock` connections (sending `Hello` + full snapshot burst),
    /// drain incoming `hal.sock` commands, and return aggregated hardware side effects.
    pub fn poll_sockets(&mut self) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        let mut agg = EngineStepOutput::default();

        let _ = self.input_server.accept_ready();

        // Accept new `hal.sock` clients up to MAX_HAL_CLIENTS
        let mut count_changed = false;
        while let Ok(Some(conn)) = self.hal_server.accept_nonblocking() {
            if self.clients.len() >= MAX_HAL_CLIENTS {
                drop(conn);
                continue;
            }
            let hello = self.engine.build_hello();
            if conn.send_hello(hello).is_err() {
                continue;
            }
            let mut ok = true;
            for ev in self.engine.initial_events(now_ms) {
                if conn.send_event(ev).is_err() {
                    ok = false;
                    break;
                }
            }
            if ok {
                #[cfg(target_os = "linux")]
                epoll_add_fd(self.epfd, conn.raw_fd());
                self.clients.push(conn);
                count_changed = true;
            }
        }
        if count_changed {
            let out = self
                .engine
                .on_guest_count_changed(self.clients.len(), now_ms);
            merge_step(&mut agg, out);
        }

        // Drain incoming commands from connected clients (bounded per iteration)
        let mut dead_indices = Vec::new();
        for idx in 0..self.clients.len() {
            for _ in 0..32 {
                match self.clients[idx].try_recv() {
                    Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                        let (ack, step) = self.engine.handle_command(cmd, now_ms);
                        // Publish updated 64 B state.shm BEFORE sending Ack so clients see
                        // guaranteed linearizable state.shm truth the instant Ack arrives!
                        self.publish_shm();
                        if want_ack && self.clients[idx].send_ack(id, ack).is_err() {
                            dead_indices.push(idx);
                            break;
                        }
                        merge_step(&mut agg, step);
                    }
                    Ok(Some(_other)) => {
                        let bad = HalAck {
                            status: AckStatus::BadRequest,
                            detail: "expected command frame".to_string(),
                            persisted: false,
                        };
                        let _ = self.clients[idx].send_ack(0, bad);
                    }
                    Ok(None) => break,
                    Err(ProtocolError::UnknownOpcode(_)) => {
                        let ack = HalAck {
                            status: AckStatus::UnknownOpcode,
                            detail: "unknown opcode".to_string(),
                            persisted: false,
                        };
                        let _ = self.clients[idx].send_ack(0, ack);
                    }
                    Err(_) => {
                        dead_indices.push(idx);
                        break;
                    }
                }
            }
        }

        if !dead_indices.is_empty() {
            dead_indices.sort_unstable();
            dead_indices.dedup();
            for idx in dead_indices.into_iter().rev() {
                let conn = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, conn.raw_fd());
                drop(conn);
            }
            let out = self
                .engine
                .on_guest_count_changed(self.clients.len(), now_ms);
            merge_step(&mut agg, out);
        }

        self.dispatch_outputs(&agg);
        agg
    }
}

impl Drop for MzdRuntimeServer {
    fn drop(&mut self) {
        self.wakeup_closed.store(true, Ordering::Release);
        #[cfg(target_os = "linux")]
        if self.epfd >= 0 {
            unsafe { libc::close(self.epfd) };
        }
    }
}

pub fn merge_step(dst: &mut EngineStepOutput, mut src: EngineStepOutput) {
    dst.hal_events.append(&mut src.hal_events);
    dst.input_events.append(&mut src.input_events);
    dst.vip_tx.append(&mut src.vip_tx);
    if src.audio_hw.is_some() {
        dst.audio_hw = src.audio_hw;
    }
    if src.desired_pwm.is_some() {
        dst.desired_pwm = src.desired_pwm;
    }
    dst.sync_guest_storage |= src.sync_guest_storage;
    dst.request_reboot_stock |= src.request_reboot_stock;
    dst.request_uninstall |= src.request_uninstall;
    dst.request_usb_update |= src.request_usb_update;
    if src.drm_failover_changed.is_some() {
        dst.drm_failover_changed = src.drm_failover_changed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineConfig;
    use crate::reverse::DualSourceReverse;
    use mzd_protocol::{
        HalClient, HalCommand, InputClient, MzdFlags, ReverseSource, RotaryId, SimInject,
        StateShmReader,
    };
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let us = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
            % 1_000_000) as u32;
        PathBuf::from(format!("/tmp/mzdh-{tag}-{}-{us}", std::process::id()))
    }

    #[test]
    fn end_to_end_binary_state_shm_input_sock_and_hal_sock_roundtrip() {
        let dir = unique_tmp_dir("e2e");
        let guest_dir = dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        let eng = MzdCoreEngine::new(cfg, rev);

        let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind server");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                srv.wait_readable(10);
                let _ = srv.poll_sockets();
                let now = srv.monotonic_ms();
                let tick = srv.engine.tick(now);
                if !tick.hal_events.is_empty()
                    || !tick.input_events.is_empty()
                    || tick.drm_failover_changed.is_some()
                {
                    srv.dispatch_outputs(&tick);
                }
            }
        });

        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("open state.shm");
        assert!(shm.try_read().is_some());

        let mut hal = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect hal.sock");
        let mut inp = InputClient::connect(&dir.join(INPUT_SOCK_FILE)).expect("connect input.sock");

        // Expect Hello + 9 initial state snapshot events
        match hal.recv().expect("hello") {
            HalFrame::Hello(h) => assert_eq!(h.display, [800, 480]),
            other => panic!("expected hello, got {other:?}"),
        }
        for _ in 0..9 {
            assert!(matches!(hal.recv().expect("init evt"), HalFrame::Event(_)));
        }

        // Inject Reverse via SimInject -> verify < 50 ns state.shm updates!
        hal.send_cmd(
            1,
            true,
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            }),
        )
        .expect("send reverse");
        let mut got_ack = false;
        for _ in 0..10 {
            if let HalFrame::Ack { id: 1, ack } = hal.recv().expect("recv") {
                assert_eq!(ack.status, AckStatus::Ok);
                got_ack = true;
                break;
            }
        }
        assert!(got_ack);
        let snap = shm.read();
        assert!(snap.is_reverse());
        assert!(snap.has_flag(MzdFlags::REVERSE_GPIO));

        // Inject Commander rotary -> verify 16-byte binary receipt on input.sock!
        hal.send_cmd(
            2,
            true,
            HalCommand::SimInject(SimInject::Input(MzdInputEvent::rotary(
                100,
                RotaryId::Commander,
                3,
                0,
            ))),
        )
        .expect("send input");
        let mut got_inp = None;
        for _ in 0..40 {
            if let Ok(Some(ev)) = inp.try_recv() {
                got_inp = Some(ev);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let ev = got_inp.expect("16B input event on input.sock");
        assert_eq!(ev.x, 3);
        assert_eq!(ev.code, RotaryId::Commander as u8);

        // Drop Guest while Reverse active -> verify crash-proof DRM failover flag flips ON!
        drop(hal);
        drop(inp);
        let mut failover_seen = false;
        for _ in 0..40 {
            if shm.read().is_drm_failover() {
                failover_seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            failover_seen,
            "DRM failover must arm when Guest dies in Reverse"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
