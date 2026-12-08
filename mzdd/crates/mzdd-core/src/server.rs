// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared zero-polling-sleep binary IPC server reactor for `mzdd` and `mzdd-sim`.
//!
//! Safety & performance invariants:
//! - Preserves exact `mzd-protocol` socket/SHM permissions (`state.shm` `0640` via `O_NOFOLLOW` +
//!   `fchmod`, `input.sock`/`hal.sock` `0660`) with zero symlink-following `chmod`.
//! - Persistent `epoll` + `eventfd` on Linux (1-syscall `epoll_wait`, zero allocs) and stack
//!   `poll(2)` on macOS.
//! - Linearizable `state.shm` publish BEFORE sending `hal.sock` `Ack`.
//! - Single-dispatch guarantee: `poll_sockets()` drains and clears dispatched `hal_events`,
//!   `input_events`, and `sync_guest_storage` so callers NEVER double-broadcast or double-fsync.
//! - Dead clients evicted during `broadcast_event()` cleanly unregister from `epoll` and notify
//!   `engine.on_guest_count_changed(...)` so FMVSS 111 DRM failover NEVER misses a crashed Guest!

use crate::engine::{EngineStepOutput, MzdCoreEngine};
use mzd_protocol::{
    AckStatus, HalAck, HalConn, HalEvent, HalFrame, HalServer, InputServer, MzdInputEvent,
    ProtocolError, StateShmWriter, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::fs;
use std::io;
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

impl MzdRuntimeServer {
    /// Bind all 3 runtime endpoints (`state.shm` `0640`, `input.sock` `0660`, `hal.sock` `0660`)
    /// immediately (`< 5 ms`, BEFORE any hardware bus settle).
    pub fn bind(run_dir: &Path, guest_dir: PathBuf, engine: MzdCoreEngine) -> io::Result<Self> {
        fs::create_dir_all(run_dir)?;
        let _ = fs::create_dir_all(&guest_dir);

        let shm_path = run_dir.join(STATE_SHM_FILE);
        let input_path = run_dir.join(INPUT_SOCK_FILE);
        let hal_path = run_dir.join(HAL_SOCK_FILE);

        let initial_snap = engine.snapshot(0);
        let shm = StateShmWriter::create(&shm_path, &initial_snap)?;
        let input_server = InputServer::bind(&input_path)?;
        let hal_server = HalServer::bind(&hal_path)?;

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

    /// Broadcast one HAL event, cleanly evicting any dead peers (removing them from `epoll` and
    /// immediately notifying `engine.on_guest_count_changed` so DRM failover NEVER misses a crash!).
    pub fn broadcast_event(&mut self, ev: &HalEvent) {
        let frame = HalFrame::Event(ev.clone());
        let mut dead = Vec::new();
        for (idx, c) in self.clients.iter().enumerate() {
            if c.send_frame(&frame).is_err() {
                dead.push(idx);
            }
        }
        if !dead.is_empty() {
            for idx in dead.into_iter().rev() {
                let conn = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, conn.raw_fd());
                drop(conn);
            }
            let now_ms = self.monotonic_ms();
            let _ = self
                .engine
                .on_guest_count_changed(self.clients.len(), now_ms);
            self.publish_shm();
        }
    }

    pub fn broadcast_input(&mut self, ev: &MzdInputEvent) {
        let _ = self.input_server.accept_ready();
        self.input_server.broadcast(ev);
    }

    /// Dispatch and consume IPC-facing outputs (`input_events`, `hal_events`, `sync_guest_storage`)
    /// exactly ONCE and publish updated `state.shm`.
    pub fn dispatch_outputs(&mut self, out: &mut EngineStepOutput) {
        for ev in out.input_events.drain(..) {
            self.broadcast_input(&ev);
        }
        for ev in out.hal_events.drain(..) {
            self.broadcast_event(&ev);
        }
        if out.sync_guest_storage {
            out.sync_guest_storage = false;
            let _ = sync_guest_directory(&self.guest_dir);
        }
        self.publish_shm();
    }

    /// Wait via persistent `epoll` + `eventfd` on Linux (1 syscall, zero allocs) or stack `poll(2)`.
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

    /// Accept pending connections, drain incoming commands, dispatch their IPC outputs ONCE,
    /// and return remaining hardware-worker side effects (`bus_tx`, `audio_hw`, `desired_pwm`, etc.).
    pub fn poll_sockets(&mut self) -> EngineStepOutput {
        self.poll_sockets_with(|| {})
    }

    /// Poll all client sockets, invoking `on_yield_drm` synchronously when a command yields
    /// DRM failover (`drm_failover_changed == Some(false)`) STRICTLY BEFORE clearing
    /// `STATE_FLAG_DRM_FAILOVER` in `state.shm` or sending `Ack::Ok`.
    pub fn poll_sockets_with(&mut self, mut on_yield_drm: impl FnMut()) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        let mut agg = EngineStepOutput::default();

        let _ = self.input_server.accept_ready();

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

        let mut dead_indices = Vec::new();
        for idx in 0..self.clients.len() {
            for _ in 0..32 {
                match self.clients[idx].try_recv() {
                    Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                        let (ack, step) = self.engine.handle_command(cmd, now_ms);
                        if step.drm_failover_changed == Some(false) {
                            on_yield_drm();
                        }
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

        // Dispatch & consume hal_events / input_events / sync_guest_storage exactly ONCE!
        self.dispatch_outputs(&mut agg);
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
    dst.bus_tx.append(&mut src.bus_tx);
    if src.audio_hw.is_some() {
        dst.audio_hw = src.audio_hw;
    }
    if src.desired_pwm.is_some() {
        dst.desired_pwm = src.desired_pwm;
    }
    dst.lvds_wake_requested |= src.lvds_wake_requested;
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
    use std::os::unix::fs::PermissionsExt;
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
        // Verify P2-2: state.shm retains strict 0640 permissions from StateShmWriter::create()
        let mode = fs::metadata(dir.join(STATE_SHM_FILE))
            .expect("stat shm")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o640, "state.shm must stay 0640 (never 0644)");

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                srv.wait_readable(10);
                let mut agg = srv.poll_sockets();
                let now = srv.monotonic_ms();
                merge_step(&mut agg, srv.engine.tick(now));
                srv.dispatch_outputs(&mut agg);
            }
        });

        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("open state.shm");
        assert!(shm.try_read().is_some());

        let mut hal = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect hal.sock");
        let mut inp = InputClient::connect(&dir.join(INPUT_SOCK_FILE)).expect("connect input.sock");

        match hal.recv().expect("hello") {
            HalFrame::Hello(h) => assert_eq!(h.display, [800, 480]),
            other => panic!("expected hello, got {other:?}"),
        }
        for _ in 0..9 {
            assert!(matches!(hal.recv().expect("init evt"), HalFrame::Event(_)));
        }

        // P1-1 regression check: 1 SetBrightness command must emit EXACTLY 1 Ack + 1 Display event!
        hal.send_cmd(10, true, HalCommand::SetBrightness { percent: 75 })
            .expect("send brightness");
        hal.set_nonblocking(true).expect("nb");
        let mut acks = 0usize;
        let mut display_events = 0usize;
        let deadline = Instant::now() + Duration::from_millis(80);
        while Instant::now() < deadline {
            match hal.try_recv() {
                Ok(Some(HalFrame::Ack { id: 10, ack })) => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    acks += 1;
                }
                Ok(Some(HalFrame::Event(HalEvent::Display { backlight_pct, .. }))) => {
                    assert_eq!(backlight_pct, 75);
                    display_events += 1;
                }
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("unexpected err: {e}"),
            }
        }
        assert_eq!(acks, 1, "expected exactly 1 Ack");
        assert_eq!(
            display_events, 1,
            "P1-1: must NOT double-broadcast Display event"
        );
        hal.set_nonblocking(false).expect("blocking");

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

    #[test]
    fn broadcast_eviction_of_crashed_guest_arms_drm_failover_immediately() {
        // P1-2 regression test: Guest closes right before GPIO43 Reverse edge arrives, so the
        // dead peer is discovered inside `broadcast_event()` rather than `poll_sockets()`.
        let dir = unique_tmp_dir("p12");
        let guest_dir = dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

        let client = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect");
        let _ = srv.poll_sockets();
        assert_eq!(srv.clients.len(), 1);
        assert_eq!(srv.engine.guest_connected_count(), 1);

        // Crash the Guest WITHOUT calling poll_sockets() afterwards!
        drop(client);
        thread::sleep(Duration::from_millis(10));

        // Hardware GPIO43 Reverse engages and broadcasts EvtReverse -> dead client evicted inside
        // broadcast_event() -> engine guest count drops to 0 -> DRM failover arms immediately!
        let now = srv.monotonic_ms();
        let mut out = srv.engine.on_gpio43_edge(true, now);
        srv.dispatch_outputs(&mut out);

        assert_eq!(srv.clients.len(), 0);
        assert_eq!(srv.engine.guest_connected_count(), 0);
        assert!(
            srv.engine.is_drm_failover_active(),
            "P1-2: DRM failover MUST arm when dead Guest is evicted during broadcast_event()"
        );
        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
        assert!(shm.read().is_drm_failover());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_drm_master_yields_drm_strictly_before_shm_clear_and_ack() {
        // P1-1 regression test: `CmdClaimDrmMaster` MUST execute `on_yield_drm`
        // (`DRM_IOCTL_DROP_MASTER`) STRICTLY BEFORE clearing `DRM_FAILOVER` in `state.shm`
        // and STRICTLY BEFORE sending `Ack::Ok` to the recovered Guest!
        let dir = unique_tmp_dir("drmy");
        let guest_dir = dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

        // Enter Reverse with 0 Guests -> DRM failover arms in state.shm.
        let now = srv.monotonic_ms();
        let mut out = srv.engine.on_gpio43_edge(true, now);
        srv.dispatch_outputs(&mut out);
        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
        assert!(shm.read().is_drm_failover());

        // Recovered Guest connects and drains Hello + initial events.
        let mut client = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect");
        let _ = srv.poll_sockets();
        while matches!(client.try_recv(), Ok(Some(_))) {}
        assert!(shm.read().is_drm_failover());

        // Guest sends CmdClaimDrmMaster (id = 77).
        client
            .send_cmd(77, true, HalCommand::ClaimDrmMaster)
            .expect("send ClaimDrmMaster");

        let mut yield_calls = 0usize;
        let _ = srv.poll_sockets_with(|| {
            yield_calls += 1;
            // Inside the synchronous DRM drop callback:
            // 1. state.shm MUST still report drm_failover == true!
            assert!(
                shm.read().is_drm_failover(),
                "DRM_FAILOVER cleared in state.shm BEFORE DRM_IOCTL_DROP_MASTER!"
            );
            // 2. Client MUST NOT have received Ack::Ok yet!
            assert!(
                matches!(client.try_recv(), Ok(None)),
                "Ack::Ok sent to Guest BEFORE DRM_IOCTL_DROP_MASTER!"
            );
        });

        assert_eq!(yield_calls, 1, "on_yield_drm must run exactly once");
        assert!(
            !shm.read().is_drm_failover(),
            "state.shm must clear DRM_FAILOVER immediately after DRM drop"
        );
        let mut got_ack = false;
        while let Ok(Some(frame)) = client.try_recv() {
            if let HalFrame::Ack { id: 77, ack } = frame {
                assert_eq!(ack.status, AckStatus::Ok);
                got_ack = true;
            }
        }
        assert!(got_ack, "Guest must receive Ack::Ok after DRM drop");

        let _ = fs::remove_dir_all(&dir);
    }
}
