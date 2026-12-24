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
use crate::prefs::AsyncHwPrefsWriter;
use mzd_protocol::{
    AckStatus, HalAck, HalCommand, HalConn, HalEvent, HalFrame, HalServer, InputServer,
    MzdInputEvent, ProtocolError, StateShmWriter, GUEST_CAP_EXTENDED_TELEMETRY, HAL_SOCK_FILE,
    HEALTHY_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Crash-safe bounded flush of a directory tree (regular non-symlink files + directory fsyncs).
fn sync_dir_tree_bounded(dir: &Path, depth: usize) -> io::Result<()> {
    const MAX_SYNC_DEPTH: usize = 4;
    if depth > MAX_SYNC_DEPTH {
        return Ok(());
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing non-directory or symlink guest dir {}",
                dir.display()
            ),
        ));
    }
    for entry in fs::read_dir(dir)? {
        let ent = entry?;
        let path = ent.path();
        let emeta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if emeta.file_type().is_symlink() {
            continue;
        }
        if emeta.file_type().is_file() {
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(f) => f.sync_data()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        } else if emeta.file_type().is_dir() && depth < MAX_SYNC_DEPTH {
            sync_dir_tree_bounded(&path, depth + 1)?;
        }
    }
    let d = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    d.sync_all()?;
    Ok(())
}

/// Crash-safe flush of `$MZD_GUEST_DIR` (regular non-symlink files, bounded subdirs, directory
/// `fsync`, and Linux `syncfs(2)` committing the backing `mmcblk0p3` ext4 journal atomically
/// while remaining a 0-write no-op on tmpfs in Live-USB Try mode).
pub fn sync_guest_directory(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing non-directory or symlink guest dir {}",
                        dir.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(e) => return Err(e),
    }
    sync_dir_tree_bounded(dir, 0)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let d = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)?;
        if unsafe { libc::syncfs(d.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// One-shot `/init` uncontested Frame-1 gate release sentinel (`$MZD_RUN_DIR/guest-ready`).
/// Stamped strictly BEFORE `$MZD_RUN_DIR/healthy` on `CmdGuestReady` so `/init`'s
/// `wait_for_guest_first_frame` never races into `reason=healthy` (`reveal_hold_ms=0`).
pub const GUEST_READY_FILE: &str = "guest-ready";

/// Atomically create or unlink `$MZD_RUN_DIR/guest-ready` (symlink-safe `O_CREAT | O_EXCL | O_NOFOLLOW`
/// `0644` + `fsync` + `rename` + dir `fsync`).
pub fn sync_guest_ready_marker(run_dir: &Path, ready: bool) -> io::Result<()> {
    let target = run_dir.join(GUEST_READY_FILE);
    if ready {
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to overwrite non-regular guest-ready path {}",
                        target.display()
                    ),
                ));
            }
        }
        let tmp = run_dir.join(format!(".{GUEST_READY_FILE}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)?;
            f.write_all(b"1\n")?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    } else {
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to unlink non-regular guest-ready path {}",
                            target.display()
                        ),
                    ));
                }
                if let Err(e) = fs::remove_file(&target) {
                    if e.kind() == io::ErrorKind::NotFound {
                        return Ok(());
                    }
                    return Err(e);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    if let Ok(d) = File::open(run_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Atomically create or unlink `$MZD_RUN_DIR/healthy` (Fork A: Layer-1-only writer;
/// uses `O_CREAT | O_EXCL | O_NOFOLLOW` `0644` + `fsync` + `rename` + dir `fsync`).
pub fn sync_healthy_sentinel(run_dir: &Path, healthy: bool) -> io::Result<()> {
    let target = run_dir.join(HEALTHY_FILE);
    if healthy {
        let tmp = run_dir.join(format!(".{HEALTHY_FILE}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)?;
            f.write_all(b"ready\n")?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    } else {
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to unlink non-regular healthy path {}",
                            target.display()
                        ),
                    ));
                }
                if let Err(e) = fs::remove_file(&target) {
                    if e.kind() == io::ErrorKind::NotFound {
                        return Ok(());
                    }
                    return Err(e);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    if let Ok(d) = File::open(run_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Per-connection metadata tracked by [`MzdRuntimeServer`] for Fork A/C Guest ownership.
pub struct ClientSlot {
    pub id: u64,
    pub conn: HalConn,
    pub peer_pid: Option<libc::pid_t>,
    pub sent_guest_lifecycle: bool,
    pub sent_utility_cmd: bool,
    /// Per-client opt-in for additive extended telemetry (`0x0018..=0x001E`, `0x0021`, `0x0025`),
    /// enabled strictly when this peer sends `CmdGuestReady { caps }` with
    /// `GUEST_CAP_EXTENDED_TELEMETRY` set.
    pub extended_telemetry_opt_in: bool,
}

#[inline]
fn is_guest_lifecycle_command(cmd: &HalCommand) -> bool {
    matches!(
        cmd,
        HalCommand::GuestReady { .. }
            | HalCommand::ClaimDrmMaster
            | HalCommand::GuestHeartbeat { .. }
            | HalCommand::DrmYielded
    )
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
    pub clients: Vec<ClientSlot>,
    next_client_id: u64,
    pub wakeup: WakeupSignal,
    wakeup_closed: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    epfd: RawFd,
    run_dir: PathBuf,
    guest_dir: PathBuf,
    prefs_writer: AsyncHwPrefsWriter,
    defer_hw_prefs: bool,
    pending_deferred_hw_prefs: bool,
    guest_ready_marker_written: bool,
    started: Instant,
    clock_offset_ms: Arc<AtomicU64>,
}

impl MzdRuntimeServer {
    /// Bind all 3 runtime endpoints (`state.shm` `0640`, `input.sock` `0660`, `hal.sock` `0660`)
    /// immediately (`< 5 ms`, BEFORE any hardware bus settle).
    pub fn bind(run_dir: &Path, guest_dir: PathBuf, engine: MzdCoreEngine) -> io::Result<Self> {
        match fs::symlink_metadata(run_dir) {
            Ok(meta) => {
                if !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "runtime directory {} must be a real directory (not a symlink or file)",
                            run_dir.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(run_dir)?;
                let meta = fs::symlink_metadata(run_dir)?;
                if !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "runtime directory {} is not a real directory",
                            run_dir.display()
                        ),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
        let _ = fs::create_dir_all(&guest_dir);
        // Clear any stale `/run/mzd/guest-ready` & `/run/mzd/healthy` from a previous boot/crash
        // before a Guest is ready.
        let _ = sync_guest_ready_marker(run_dir, false);
        let _ = sync_healthy_sentinel(run_dir, false);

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
            next_client_id: 1,
            wakeup,
            wakeup_closed: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            epfd,
            run_dir: run_dir.to_path_buf(),
            guest_dir,
            prefs_writer: AsyncHwPrefsWriter::new(),
            defer_hw_prefs: false,
            pending_deferred_hw_prefs: false,
            guest_ready_marker_written: false,
            started: Instant::now(),
            clock_offset_ms: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn monotonic_ms(&self) -> u64 {
        (self.started.elapsed().as_millis() as u64)
            .saturating_add(self.clock_offset_ms.load(Ordering::Relaxed))
    }

    /// Return a handle to the monotonic clock offset (default `0`; used by trace/conformance
    /// harnesses to advance time deterministically without wall-clock sleeps).
    pub fn clock_offset_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.clock_offset_ms)
    }

    pub fn wakeup_handle(&self) -> WakeupHandle {
        self.wakeup.handle(Arc::clone(&self.wakeup_closed))
    }

    pub fn publish_shm(&mut self) {
        let now_ms = self.monotonic_ms();
        self.publish_shm_at(now_ms);
    }

    pub fn publish_shm_at(&mut self, now_ms: u64) {
        let snap = self.engine.snapshot(now_ms);
        self.shm.publish(&snap);
    }

    /// Drop any open `hal.sock` connections belonging to an evicted PID (`SO_PEERCRED`).
    pub fn drop_clients_by_pid(&mut self, pid: libc::pid_t) {
        let mut idx = self.clients.len();
        while idx > 0 {
            idx -= 1;
            if self.clients[idx].peer_pid == Some(pid) {
                let slot = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, slot.conn.raw_fd());
                drop(slot);
            }
        }
    }

    fn broadcast_frame(&mut self, frame: &HalFrame, needs_ext: bool) {
        let mut dead = Vec::new();
        for (idx, c) in self.clients.iter().enumerate() {
            if needs_ext && !c.extended_telemetry_opt_in {
                continue;
            }
            if c.conn.send_frame(frame).is_err() {
                dead.push(idx);
            }
        }
        if !dead.is_empty() {
            let now_ms = self.monotonic_ms();
            let mut removed = Vec::with_capacity(dead.len());
            for idx in dead.into_iter().rev() {
                let slot = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, slot.conn.raw_fd());
                removed.push((slot.id, slot.sent_guest_lifecycle, slot.sent_utility_cmd));
                drop(slot);
            }
            let remaining = self.clients.len();
            for (cid, sent_lc, sent_util) in removed {
                let step = self
                    .engine
                    .on_peer_disconnected(cid, sent_lc, sent_util, remaining, now_ms);
                if let Some(healthy) = step.healthy_file_state {
                    let _ = sync_healthy_sentinel(&self.run_dir, healthy);
                }
            }
            self.publish_shm();
        }
    }

    /// Broadcast an updated `HalFrame::Hello` to all connected clients when runtime capabilities
    /// change (e.g. BCM/SSU/HEC/FSC2 vehicle settings or ADD HUD discovered after initial connect).
    pub fn broadcast_hello(&mut self) {
        let frame = HalFrame::Hello(Box::new(self.engine.build_hello()));
        self.broadcast_frame(&frame, false);
    }

    /// Broadcast one HAL event, cleanly evicting any dead peers (removing them from `epoll` and
    /// immediately notifying `engine.on_peer_disconnected` so DRM failover NEVER misses a crash!).
    ///
    /// Extended telemetry events (`0x0018..=0x001E`, `0x0021`, `0x0025`) are strictly filtered
    /// per client so peers without `GUEST_CAP_EXTENDED_TELEMETRY` never receive unknown opcodes.
    pub fn broadcast_event(&mut self, ev: &HalEvent) {
        let needs_ext = ev.requires_extended_telemetry();
        let frame = HalFrame::Event(ev.clone());
        self.broadcast_frame(&frame, needs_ext);
    }

    pub fn sync_input_clients(&mut self) {
        let _ = self.input_server.accept_ready();
        self.engine
            .set_input_client_count(self.input_server.client_count());
    }

    pub fn broadcast_input(&mut self, ev: &MzdInputEvent) {
        let _ = self.input_server.accept_ready();
        self.input_server.broadcast(ev);
        self.engine
            .set_input_client_count(self.input_server.client_count());
    }

    /// Defer async `hw-prefs.cfg` disk writes in RAM while Path A `/mnt/p3-persist` is still
    /// mounted RO during early cold boot (covering BOTH HAL-socket commands dispatched inside
    /// `poll_sockets_with()` and hardware-bus updates!). Turning deferral off immediately enqueues
    /// one coalesced snapshot if any update arrived while deferred.
    pub fn set_defer_hw_prefs(&mut self, defer: bool) {
        self.defer_hw_prefs = defer;
        if !defer && self.pending_deferred_hw_prefs {
            self.pending_deferred_hw_prefs = false;
            self.submit_hw_prefs_now();
        }
    }

    /// True when at least one `hw-prefs.cfg` update was coalesced in RAM while deferral is active.
    pub fn has_deferred_hw_prefs(&self) -> bool {
        self.pending_deferred_hw_prefs
    }

    fn submit_hw_prefs_now(&mut self) {
        if let Some(path) = self.engine.hw_prefs_path().map(Path::to_path_buf) {
            let prefs = self.engine.export_hw_prefs();
            self.prefs_writer.submit(path, prefs);
        }
    }

    /// Submit any pending `hw-prefs.cfg` update to the non-blocking coalescing background writer
    /// (`mzd-prefs`), clearing `out.persist_hw_prefs` with zero reactor stall. When `defer_hw_prefs`
    /// is enabled (Path A RO early boot), latches `pending_deferred_hw_prefs` in RAM instead of
    /// issuing an `EROFS` write.
    pub fn submit_hw_prefs_async(&mut self, out: &mut EngineStepOutput) {
        if out.persist_hw_prefs {
            out.persist_hw_prefs = false;
            if self.defer_hw_prefs {
                self.pending_deferred_hw_prefs = true;
            } else {
                self.submit_hw_prefs_now();
            }
        }
    }

    /// Block until any previously enqueued background `hw-prefs.cfg` write has completed on disk.
    pub fn flush_hw_prefs_blocking(&self) {
        self.prefs_writer.flush_blocking();
    }

    /// Synchronous durability barrier for ACC-OFF / powerdown / reboot / explicit storage sync:
    /// submits any pending (or deferred) `hw-prefs.cfg`, waits for the background `mzd-prefs`
    /// writer to finish, and runs `sync_guest_directory` (`fsync` + Linux `syncfs(2)`), logging any
    /// I/O error loudly.
    pub fn flush_persistence(&mut self, out: &mut EngineStepOutput) {
        let had_pending = out.persist_hw_prefs || self.pending_deferred_hw_prefs;
        out.persist_hw_prefs = false;
        self.pending_deferred_hw_prefs = false;
        if had_pending {
            self.submit_hw_prefs_now();
        }
        self.prefs_writer.flush_blocking();
        if out.sync_guest_storage {
            out.sync_guest_storage = false;
            if let Err(e) = sync_guest_directory(&self.guest_dir) {
                eprintln!(
                    "mzdd: failed to sync guest directory {}: {e}",
                    self.guest_dir.display()
                );
            }
        }
    }

    /// Dispatch and consume IPC-facing outputs (`input_events`, `hal_events`, `healthy_file_state`,
    /// `persist_hw_prefs`, `sync_guest_storage`) exactly ONCE and publish updated `state.shm`.
    /// Normal `persist_hw_prefs` updates are offloaded asynchronously (zero reactor stall);
    /// `sync_guest_storage` runs the synchronous durability barrier.
    pub fn dispatch_outputs(&mut self, out: &mut EngineStepOutput) {
        let now_ms = self.monotonic_ms();
        self.dispatch_outputs_at(out, now_ms);
    }

    fn ensure_guest_ready_marker_before_healthy(&mut self) {
        if !self.guest_ready_marker_written && self.engine.is_guest_ready() {
            self.guest_ready_marker_written = true;
            if let Err(e) = sync_guest_ready_marker(&self.run_dir, true) {
                eprintln!(
                    "mzdd: failed to stamp {}/{GUEST_READY_FILE}: {e}",
                    self.run_dir.display()
                );
            }
        }
    }

    pub fn dispatch_outputs_at(&mut self, out: &mut EngineStepOutput, now_ms: u64) {
        if let Some(healthy) = out.healthy_file_state.take() {
            if healthy {
                self.ensure_guest_ready_marker_before_healthy();
            }
            if let Err(e) = sync_healthy_sentinel(&self.run_dir, healthy) {
                eprintln!(
                    "mzdd: failed to update healthy sentinel in {}: {e}",
                    self.run_dir.display()
                );
            }
        }
        if out.sync_guest_storage {
            self.flush_persistence(out);
        } else {
            self.submit_hw_prefs_async(out);
        }
        for ev in out.input_events.drain(..) {
            self.broadcast_input(&ev);
        }
        if out.broadcast_hello {
            out.broadcast_hello = false;
            self.broadcast_hello();
        }
        for ev in out.hal_events.drain(..) {
            self.broadcast_event(&ev);
        }
        self.publish_shm_at(now_ms);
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
                fd: c.conn.raw_fd(),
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

    /// Deterministic virtual-clock variant of [`Self::poll_sockets`] for hardware-level &
    /// trace-replay test harnesses asserting exact `/run/mzd/*` timing without sleeping.
    pub fn poll_sockets_at(&mut self, now_ms: u64) -> EngineStepOutput {
        self.poll_sockets_with_at(now_ms, || {})
    }

    /// Poll all client sockets, invoking `on_yield_drm` synchronously when a command yields
    /// DRM failover (`drm_failover_changed == Some(false)`) STRICTLY BEFORE clearing
    /// `STATE_FLAG_DRM_FAILOVER` in `state.shm` or sending `Ack::Ok`.
    fn drain_and_reap_clients(
        &mut self,
        start_idx: usize,
        now_ms: u64,
        agg: &mut EngineStepOutput,
        on_yield_drm: &mut impl FnMut(),
    ) {
        let mut dead_indices = Vec::new();
        for idx in start_idx..self.clients.len() {
            for _ in 0..32 {
                match self.clients[idx].conn.try_recv() {
                    Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                        let is_lifecycle = is_guest_lifecycle_command(&cmd);
                        let is_sync_cmd = matches!(cmd, HalCommand::SyncGuestStorage);
                        let guest_ready_ext = match cmd {
                            HalCommand::GuestReady { caps } => {
                                Some((caps & GUEST_CAP_EXTENDED_TELEMETRY) != 0)
                            }
                            _ => None,
                        };
                        let cid = self.clients[idx].id;
                        let peer_pid = self.clients[idx].peer_pid;
                        let (mut ack, mut step) = self
                            .engine
                            .handle_command_from_peer(cmd, peer_pid, cid, now_ms);
                        if is_lifecycle && ack.status == AckStatus::Ok {
                            self.clients[idx].sent_guest_lifecycle = true;
                        } else if !self.clients[idx].sent_guest_lifecycle {
                            self.clients[idx].sent_utility_cmd = true;
                        }
                        if let Some(ext) = guest_ready_ext {
                            if ack.status == AckStatus::Ok {
                                self.clients[idx].extended_telemetry_opt_in = ext;
                            }
                        }
                        if step.drm_failover_changed == Some(false) {
                            on_yield_drm();
                        }
                        // Stamp `/run/mzd/guest-ready` STRICTLY BEFORE `/run/mzd/healthy` & `Ack::Ok`
                        // so `/init`'s `wait_for_guest_first_frame` never observes `healthy` first!
                        if self.engine.is_guest_ready() {
                            self.ensure_guest_ready_marker_before_healthy();
                        }
                        if let Some(healthy) = step.healthy_file_state.take() {
                            if let Err(e) = sync_healthy_sentinel(&self.run_dir, healthy) {
                                eprintln!(
                                    "mzdd: failed to update healthy sentinel in {}: {e}",
                                    self.run_dir.display()
                                );
                            }
                        }
                        // Execute `sync_guest_directory` (+ pending `hw-prefs` barrier) strictly
                        // BEFORE sending the client ACK so `CmdSyncGuestStorage` never falsely
                        // confirms `AckStatus::Ok, persisted: true` before flush or on I/O error!
                        if step.sync_guest_storage {
                            step.sync_guest_storage = false;
                            let had_pending =
                                step.persist_hw_prefs || self.pending_deferred_hw_prefs;
                            step.persist_hw_prefs = false;
                            self.pending_deferred_hw_prefs = false;
                            if had_pending {
                                self.submit_hw_prefs_now();
                            }
                            self.prefs_writer.flush_blocking();
                            if let Err(e) = sync_guest_directory(&self.guest_dir) {
                                let detail = format!("guest storage sync failed: {e}");
                                eprintln!("mzdd: {detail} ({})", self.guest_dir.display());
                                if is_sync_cmd {
                                    ack = HalAck {
                                        status: AckStatus::Unsupported,
                                        detail,
                                        persisted: false,
                                    };
                                }
                            }
                        }
                        self.publish_shm_at(now_ms);
                        let mut send_failed = false;
                        for ev in step.unicast_events.drain(..) {
                            if self.clients[idx].conn.send_event(ev).is_err() {
                                send_failed = true;
                                break;
                            }
                        }
                        if !send_failed
                            && want_ack
                            && self.clients[idx].conn.send_ack(id, ack).is_err()
                        {
                            send_failed = true;
                        }
                        merge_step(agg, step);
                        if send_failed {
                            dead_indices.push(idx);
                            break;
                        }
                    }
                    Ok(Some(_other)) => {
                        let bad = HalAck {
                            status: AckStatus::BadRequest,
                            detail: "expected command frame".to_string(),
                            persisted: false,
                        };
                        let _ = self.clients[idx].conn.send_ack(0, bad);
                    }
                    Ok(None) => break,
                    Err(ProtocolError::UnknownOpcode(_)) => {
                        let ack = HalAck {
                            status: AckStatus::UnknownOpcode,
                            detail: "unknown opcode".to_string(),
                            persisted: false,
                        };
                        let _ = self.clients[idx].conn.send_ack(0, ack);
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
            let mut removed = Vec::with_capacity(dead_indices.len());
            for idx in dead_indices.into_iter().rev() {
                let slot = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, slot.conn.raw_fd());
                removed.push((slot.id, slot.sent_guest_lifecycle, slot.sent_utility_cmd));
                drop(slot);
            }
            let remaining = self.clients.len();
            for (cid, sent_lc, sent_util) in removed {
                let out = self
                    .engine
                    .on_peer_disconnected(cid, sent_lc, sent_util, remaining, now_ms);
                merge_step(agg, out);
            }
        }
    }

    pub fn poll_sockets_with(&mut self, on_yield_drm: impl FnMut()) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        self.poll_sockets_with_at(now_ms, on_yield_drm)
    }

    fn poll_sockets_with_at(
        &mut self,
        now_ms: u64,
        mut on_yield_drm: impl FnMut(),
    ) -> EngineStepOutput {
        let mut agg = EngineStepOutput::default();

        // 1. Poll & reap disconnected existing clients FIRST so freed slots at `MAX_HAL_CLIENTS`
        //    are immediately available to newcomers connecting in the same wakeup tick!
        self.drain_and_reap_clients(0, now_ms, &mut agg, &mut on_yield_drm);

        // 2. Accept newly arriving input & HAL connections.
        self.sync_input_clients();
        let first_new_idx = self.clients.len();
        let mut count_changed = false;
        while let Ok(Some(conn)) = self.hal_server.accept_nonblocking() {
            if self.clients.len() >= MAX_HAL_CLIENTS {
                drop(conn);
                continue;
            }
            let peer_pid = conn.peer_pid();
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
                let cid = self.next_client_id;
                self.next_client_id = self.next_client_id.wrapping_add(1).max(1);
                #[cfg(target_os = "linux")]
                epoll_add_fd(self.epfd, conn.raw_fd());
                self.clients.push(ClientSlot {
                    id: cid,
                    conn,
                    peer_pid,
                    sent_guest_lifecycle: false,
                    sent_utility_cmd: false,
                    extended_telemetry_opt_in: false,
                });
                count_changed = true;
            }
        }
        if count_changed {
            let out = self
                .engine
                .on_guest_count_changed(self.clients.len(), now_ms);
            merge_step(&mut agg, out);
        }

        // 3. Immediately service any commands already queued on newly accepted clients.
        if self.clients.len() > first_new_idx {
            self.drain_and_reap_clients(first_new_idx, now_ms, &mut agg, &mut on_yield_drm);
        }

        // Dispatch & consume hal_events / input_events / healthy / prefs / sync_guest_storage ONCE!
        self.dispatch_outputs_at(&mut agg, now_ms);
        agg
    }
}

impl Drop for MzdRuntimeServer {
    fn drop(&mut self) {
        self.wakeup_closed.store(true, Ordering::Release);
        let _ = sync_healthy_sentinel(&self.run_dir, false);
        #[cfg(target_os = "linux")]
        if self.epfd >= 0 {
            unsafe { libc::close(self.epfd) };
        }
    }
}

pub fn merge_step(dst: &mut EngineStepOutput, mut src: EngineStepOutput) {
    dst.broadcast_hello |= src.broadcast_hello;
    dst.hal_events.append(&mut src.hal_events);
    dst.unicast_events.append(&mut src.unicast_events);
    dst.input_events.append(&mut src.input_events);
    dst.bus_tx.append(&mut src.bus_tx);
    dst.bt_commands.append(&mut src.bt_commands);
    if src.audio_hw.is_some() {
        dst.audio_hw = src.audio_hw;
    }
    if src.desired_pwm.is_some() {
        dst.desired_pwm = src.desired_pwm;
    }
    dst.lvds_wake_requested |= src.lvds_wake_requested;
    dst.sync_guest_storage |= src.sync_guest_storage;
    dst.persist_hw_prefs |= src.persist_hw_prefs;
    if src.healthy_file_state.is_some() {
        dst.healthy_file_state = src.healthy_file_state;
    }
    if src.radio_coex_wifi_priority.is_some() {
        dst.radio_coex_wifi_priority = src.radio_coex_wifi_priority;
    }
    if src.evict_guest_pid.is_some() {
        dst.evict_guest_pid = src.evict_guest_pid;
    }
    dst.request_boot_menu |= src.request_boot_menu;
    dst.request_reboot_stock |= src.request_reboot_stock;
    dst.request_uninstall |= src.request_uninstall;
    if src.request_usb_update.is_some() {
        dst.request_usb_update = src.request_usb_update;
    }
    dst.boot_prompt_keys.append(&mut src.boot_prompt_keys);
    if src.drm_failover_changed.is_some() {
        dst.drm_failover_changed = src.drm_failover_changed;
    }
    if src.drm_failover_mode.is_some() {
        dst.drm_failover_mode = src.drm_failover_mode;
    }
    dst.first_commander_rx = dst.first_commander_rx.or(src.first_commander_rx);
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

    #[test]
    fn fork_a_mzdd_owns_healthy_sentinel_and_flight_recorder_dumps_unicast() {
        let dir = unique_tmp_dir("forka");
        let guest_dir = dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, eng).expect("bind");

        let healthy_path = dir.join(HEALTHY_FILE);
        assert!(
            !healthy_path.exists(),
            "healthy sentinel must NOT exist before CmdGuestReady"
        );
        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
        assert!(!shm.read().is_guest_ready());

        // Primary Guest connects & sends CmdGuestReady
        let mut guest = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect guest");
        let _ = srv.poll_sockets();
        while matches!(guest.try_recv(), Ok(Some(_))) {}

        guest
            .send_cmd(1, true, HalCommand::GuestReady { caps: 0 })
            .expect("send GuestReady");
        let _ = srv.poll_sockets();
        assert!(
            healthy_path.is_file(),
            "mzdd must create healthy atomically"
        );
        let mode = fs::metadata(&healthy_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        assert!(shm.read().is_guest_ready());
        while matches!(guest.try_recv(), Ok(Some(_))) {}

        // Second transient `mzdctl diag` client connects, pulls flight recorder unicast, & exits:
        // 1. diag client gets EvtFlightRecorder BEFORE Ack::Ok
        // 2. Primary Guest receives ZERO unsolicited EvtFlightRecorder frames
        // 3. Disconnecting diag client MUST NOT remove /run/mzd/healthy or clear GUEST_READY!
        let mut diag = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("connect diag");
        let _ = srv.poll_sockets();
        while matches!(diag.try_recv(), Ok(Some(_))) {}

        diag.send_cmd(9, true, HalCommand::DumpFlightRecorder)
            .expect("send diag");
        let _ = srv.poll_sockets();

        let mut got_log = String::new();
        let mut got_ack = false;
        while let Ok(Some(frame)) = diag.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::FlightRecorder { text, .. }) => {
                    assert!(!got_ack, "EvtFlightRecorder must arrive BEFORE Ack::Ok");
                    got_log.push_str(&text);
                }
                HalFrame::Ack { id: 9, ack } => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    got_ack = true;
                }
                _ => {}
            }
        }
        assert!(got_ack);
        assert!(got_log.contains("CmdGuestReady"), "flight log:\n{got_log}");

        // Primary Guest must NOT have received diag client's unicast EvtFlightRecorder!
        assert_eq!(guest.try_recv().unwrap(), None);

        drop(diag);
        thread::sleep(Duration::from_millis(5));
        let _ = srv.poll_sockets();
        assert!(
            healthy_path.is_file(),
            "transient CLI disconnect must NOT remove /run/mzd/healthy"
        );
        assert!(shm.read().is_guest_ready());

        // Primary Guest crashes/disconnects -> /run/mzd/healthy unlinked & GUEST_READY cleared!
        drop(guest);
        thread::sleep(Duration::from_millis(5));
        let _ = srv.poll_sockets();
        assert!(
            !healthy_path.exists(),
            "primary Guest disconnect must unlink /run/mzd/healthy"
        );
        assert!(!shm.read().is_guest_ready());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_rejects_symlink_run_dir_healthy_unlink_checks_regular_and_reap_before_accept() {
        use std::os::unix::fs::symlink;

        let base = unique_tmp_dir("hardening");
        let real_dir = base.join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_run_dir = base.join("run-link");
        symlink(&real_dir, &sym_run_dir).unwrap();

        // 1. MzdRuntimeServer::bind MUST reject a symlink run_dir fail-closed!
        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let err = match MzdRuntimeServer::bind(&sym_run_dir, base.join("guest"), eng) {
            Ok(_) => panic!("bind must reject symlink run_dir"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // 2. sync_healthy_sentinel(..., false) MUST refuse to unlink a symlink at `healthy`!
        let decoy = base.join("decoy.txt");
        fs::write(&decoy, b"keep").unwrap();
        let healthy_link = real_dir.join(HEALTHY_FILE);
        symlink(&decoy, &healthy_link).unwrap();
        let err = sync_healthy_sentinel(&real_dir, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(decoy.exists());
        fs::remove_file(&healthy_link).unwrap();

        // 3. At MAX_HAL_CLIENTS (4), disconnecting one client and connecting a 5th in the SAME
        //    poll tick MUST reap the dead slot BEFORE accepting the newcomer (zero transient drop)!
        let rev2 = Arc::new(DualSourceReverse::new());
        let eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
        let mut srv = MzdRuntimeServer::bind(&real_dir, base.join("guest2"), eng2).unwrap();
        let hal_path = real_dir.join(HAL_SOCK_FILE);

        let mut clients: Vec<HalClient> = (0..MAX_HAL_CLIENTS)
            .map(|_| HalClient::connect(&hal_path).unwrap())
            .collect();
        let _ = srv.poll_sockets();
        assert_eq!(srv.clients.len(), MAX_HAL_CLIENTS);
        for c in &mut clients {
            while matches!(c.try_recv(), Ok(Some(_))) {}
        }

        // Drop client #3 AND connect newcomer #5 BEFORE calling poll_sockets()!
        drop(clients.pop());
        let mut newcomer = HalClient::connect(&hal_path).unwrap();
        thread::sleep(Duration::from_millis(5));
        let _ = srv.poll_sockets();
        assert_eq!(srv.clients.len(), MAX_HAL_CLIENTS);

        // Verify newcomer received Hello cleanly (was NOT transiently dropped!)
        let mut saw_hello = false;
        while let Ok(Some(frame)) = newcomer.try_recv() {
            if matches!(frame, HalFrame::Hello(_)) {
                saw_hello = true;
            }
        }
        assert!(
            saw_hello,
            "newcomer connecting in same wakeup tick as disconnect must receive Hello"
        );

        drop(newcomer);
        drop(clients);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_guest_directory_flushes_nested_subdirs_rejects_symlinks_and_flush_persistence_is_idempotent(
    ) {
        use std::os::unix::fs::symlink;

        let base = unique_tmp_dir("sync-p3");
        let guest_dir = base.join("guest");
        let nested = guest_dir.join("db").join("v1");
        fs::create_dir_all(&nested).unwrap();
        fs::write(guest_dir.join("settings.json"), b"{\"theme\":\"dark\"}\n").unwrap();
        fs::write(nested.join("state.bin"), b"123456").unwrap();

        // Symlink inside guest dir is safely skipped without error, while symlinked root fails closed.
        let outside = base.join("outside.txt");
        fs::write(&outside, b"do-not-follow").unwrap();
        symlink(&outside, guest_dir.join("link-file")).unwrap();
        sync_guest_directory(&guest_dir).expect("nested guest dir sync succeeds");

        let sym_root = base.join("sym-guest");
        symlink(&guest_dir, &sym_root).unwrap();
        let err = sync_guest_directory(&sym_root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // flush_persistence writes hw-prefs atomically and clears both flags so subsequent
        // dispatch_outputs never double-writes or double-syncs.
        let run_dir = base.join("run");
        let prefs_path = base.join("system").join("hw-prefs.cfg");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            hw_prefs_path: Some(prefs_path.clone()),
            ..Default::default()
        };
        let eng = MzdCoreEngine::new(cfg, rev);
        let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir.clone(), eng).unwrap();
        let mut out = EngineStepOutput {
            persist_hw_prefs: true,
            sync_guest_storage: true,
            ..Default::default()
        };
        srv.flush_persistence(&mut out);
        assert!(!out.persist_hw_prefs);
        assert!(!out.sync_guest_storage);
        assert!(
            prefs_path.is_file(),
            "hw-prefs.cfg must be persisted on flush"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_guest_storage_command_flushes_before_ack_fails_loudly_on_symlink_and_honors_volatile_memory(
    ) {
        use mzd_protocol::GuestStorageBacking;
        use std::os::unix::fs::symlink;

        let base = unique_tmp_dir("sync-cmd-ack");
        let drain_initial = |cli: &mut HalClient| {
            assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
            for _ in 0..9 {
                assert!(matches!(cli.recv().expect("init evt"), HalFrame::Event(_)));
            }
        };

        // 1. Durable backing + valid guest_dir -> flushes strictly BEFORE Ack::Ok(persisted=true)
        //    (verifies guest_dir is created & flushed BEFORE client receives Ack!).
        let run1 = base.join("run-ok");
        let guest1 = base.join("guest-ok");
        let cfg1 = EngineConfig {
            guest_storage_backing: GuestStorageBacking::Boot1,
            guest_storage_path: guest1.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut srv1 = MzdRuntimeServer::bind(
            &run1,
            guest1.clone(),
            MzdCoreEngine::new(cfg1, Arc::new(DualSourceReverse::new())),
        )
        .unwrap();
        let mut cli1 = HalClient::connect(&run1.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv1.poll_sockets();
        drain_initial(&mut cli1);
        // Remove guest1 after bind() so we prove SyncGuestStorage creates & syncs it strictly
        // BEFORE sending AckStatus::Ok (persisted=true).
        fs::remove_dir(&guest1).unwrap();
        assert!(!guest1.exists());
        cli1.send_cmd(101, true, HalCommand::SyncGuestStorage)
            .unwrap();
        let _ = srv1.poll_sockets();
        match cli1.recv().expect("ack1") {
            HalFrame::Ack { id: 101, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                assert!(ack.persisted, "durable sync must report persisted=true");
                assert!(
                    guest1.is_dir(),
                    "sync_guest_directory must complete strictly BEFORE sending Ack"
                );
            }
            other => panic!("expected ack 101, got {other:?}"),
        }

        // 2. Durable backing + symlinked guest_dir -> fails loudly (non-Ok, persisted=false)!
        let run2 = base.join("run-fail");
        let real_target = base.join("real-target");
        fs::create_dir_all(&real_target).unwrap();
        let sym_guest = base.join("guest-symlink");
        symlink(&real_target, &sym_guest).unwrap();
        let cfg2 = EngineConfig {
            guest_storage_backing: GuestStorageBacking::Boot1,
            guest_storage_path: sym_guest.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut srv2 = MzdRuntimeServer::bind(
            &run2,
            sym_guest.clone(),
            MzdCoreEngine::new(cfg2, Arc::new(DualSourceReverse::new())),
        )
        .unwrap();
        let mut cli2 = HalClient::connect(&run2.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv2.poll_sockets();
        drain_initial(&mut cli2);
        cli2.send_cmd(102, true, HalCommand::SyncGuestStorage)
            .unwrap();
        let _ = srv2.poll_sockets();
        match cli2.recv().expect("ack2") {
            HalFrame::Ack { id: 102, ack } => {
                assert_ne!(
                    ack.status,
                    AckStatus::Ok,
                    "failed guest storage sync must NEVER return AckStatus::Ok"
                );
                assert!(!ack.persisted);
                assert!(
                    ack.detail.contains("sync failed"),
                    "expected loud error detail, got '{}'",
                    ack.detail
                );
            }
            other => panic!("expected ack 102, got {other:?}"),
        }

        // 3. Volatile Live-USB Try (`Memory` / `live_usb=true`) -> honest persisted=false, 0 writes!
        let run3 = base.join("run-try");
        let guest3 = base.join("guest-try-untouched");
        let cfg3 = EngineConfig {
            guest_storage_backing: GuestStorageBacking::Memory,
            live_usb: true,
            guest_storage_path: guest3.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut srv3 = MzdRuntimeServer::bind(
            &run3,
            guest3.clone(),
            MzdCoreEngine::new(cfg3, Arc::new(DualSourceReverse::new())),
        )
        .unwrap();
        let mut cli3 = HalClient::connect(&run3.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv3.poll_sockets();
        drain_initial(&mut cli3);
        fs::remove_dir(&guest3).unwrap();
        assert!(!guest3.exists());
        cli3.send_cmd(103, true, HalCommand::SyncGuestStorage)
            .unwrap();
        let _ = srv3.poll_sockets();
        match cli3.recv().expect("ack3") {
            HalFrame::Ack { id: 103, ack } => {
                assert_eq!(ack.status, AckStatus::Ok);
                assert!(
                    !ack.persisted,
                    "Live-USB Try / volatile Memory must honestly report persisted=false"
                );
                assert!(
                    !guest3.exists(),
                    "Live-USB Try must not create or touch guest_dir on disk"
                );
            }
            other => panic!("expected ack 103, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn defer_hw_prefs_suppresses_socket_and_bus_writes_until_p4_rw_ready_then_flushes_coalesced() {
        use mzd_protocol::{AudioStream, NightModePolicy};

        let base = unique_tmp_dir("defer-prefs");
        let run = base.join("run");
        let guest = base.join("guest");
        let prefs_path = base.join("system").join("hw-prefs.cfg");
        fs::create_dir_all(prefs_path.parent().unwrap()).unwrap();

        let cfg = EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..Default::default()
        };
        let mut srv = MzdRuntimeServer::bind(
            &run,
            guest,
            MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new())),
        )
        .unwrap();
        // Simulate steady-state Path A RO boot before `/run/mzd-init/p4-rw-ready`.
        srv.set_defer_hw_prefs(true);

        let mut cli = HalClient::connect(&run.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv.poll_sockets();
        assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
        for _ in 0..9 {
            assert!(matches!(cli.recv().expect("init evt"), HalFrame::Event(_)));
        }

        // Send startup HAL commands that mutate persisted hw-prefs (`SetNightMode` + `SetVolume`).
        cli.send_cmd(
            201,
            true,
            HalCommand::SetNightMode {
                mode: NightModePolicy::Night,
            },
        )
        .unwrap();
        cli.send_cmd(
            202,
            true,
            HalCommand::SetVolume {
                stream: Some(AudioStream::Media),
                level: 28,
            },
        )
        .unwrap();
        let _ = srv.poll_sockets();
        let mut saw_201 = false;
        let mut saw_202 = false;
        while !(saw_201 && saw_202) {
            match cli.recv().expect("frame") {
                HalFrame::Ack { id: 201, ack } => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    saw_201 = true;
                }
                HalFrame::Ack { id: 202, ack } => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    saw_202 = true;
                }
                HalFrame::Event(_) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }

        // Flush background writer: MUST NOT have written to disk while deferred (zero EROFS!).
        srv.flush_hw_prefs_blocking();
        assert!(
            srv.has_deferred_hw_prefs(),
            "socket commands must latch pending_deferred_hw_prefs in RAM while RO"
        );
        assert!(
            !prefs_path.exists(),
            "hw-prefs.cfg must NOT be written while defer_hw_prefs=true"
        );

        // Once `/run/mzd-init/p4-rw-ready` lands, clearing deferral enqueues ONE coalesced write.
        srv.set_defer_hw_prefs(false);
        assert!(!srv.has_deferred_hw_prefs());
        srv.flush_hw_prefs_blocking();
        let loaded = crate::prefs::HwPrefs::load_file(&prefs_path, 63)
            .expect("coalesced hw-prefs.cfg must exist after clearing deferral");
        assert_eq!(loaded.night_mode, NightModePolicy::Night);
        assert_eq!(loaded.media_vol, 28);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn guest_ready_marker_is_stamped_strictly_before_healthy_sentinel_on_cmd_guest_ready() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "mzdd-guest-ready-before-healthy-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let run_dir = base.join("run");
        fs::create_dir_all(&run_dir).unwrap();
        // Seed stale markers to prove bind() clears both cleanly.
        fs::write(run_dir.join(GUEST_READY_FILE), b"stale\n").unwrap();
        fs::write(run_dir.join(HEALTHY_FILE), b"stale\n").unwrap();

        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
        assert!(!run_dir.join(GUEST_READY_FILE).exists());
        assert!(!run_dir.join(HEALTHY_FILE).exists());

        // Ordering proof: block `healthy` with a non-empty directory so `rename(tmp, healthy)`
        // fails, proving `guest-ready` is STILL created strictly BEFORE `sync_healthy_sentinel`.
        let healthy_blocker = run_dir.join(HEALTHY_FILE);
        fs::create_dir_all(healthy_blocker.join("keep")).unwrap();

        let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv.poll_sockets();
        while matches!(cli.try_recv(), Ok(Some(_))) {}

        cli.send_cmd(301, true, HalCommand::GuestReady { caps: 0 })
            .unwrap();
        let _ = srv.poll_sockets();
        assert!(
            run_dir.join(GUEST_READY_FILE).is_file(),
            "guest-ready must be stamped strictly before sync_healthy_sentinel runs"
        );
        assert!(
            healthy_blocker.is_dir(),
            "healthy rename must not have overwritten directory blocker"
        );
        fs::remove_dir_all(&healthy_blocker).unwrap();

        // Normal clean boot proof: fresh server creates BOTH `guest-ready` & `healthy` before Ack::Ok.
        drop(cli);
        drop(srv);
        let rev2 = Arc::new(DualSourceReverse::new());
        let eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
        let mut srv2 = MzdRuntimeServer::bind(&run_dir, base.join("guest2"), eng2).unwrap();
        assert!(!run_dir.join(GUEST_READY_FILE).exists());
        assert!(!run_dir.join(HEALTHY_FILE).exists());

        let mut cli2 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv2.poll_sockets();
        while matches!(cli2.try_recv(), Ok(Some(_))) {}

        cli2.send_cmd(302, true, HalCommand::GuestReady { caps: 0 })
            .unwrap();
        let _ = srv2.poll_sockets();

        let mut saw_ack = false;
        while let Ok(Some(frame)) = cli2.try_recv() {
            if let HalFrame::Ack { id: 302, ack } = frame {
                assert_eq!(ack.status, AckStatus::Ok);
                assert!(
                    run_dir.join(GUEST_READY_FILE).is_file(),
                    "guest-ready must exist before Ack::Ok"
                );
                assert!(
                    run_dir.join(HEALTHY_FILE).is_file(),
                    "healthy must exist before Ack::Ok"
                );
                saw_ack = true;
            }
        }
        assert!(saw_ack);

        // Symlink safety: sync_guest_ready_marker refuses symlinks fail-closed.
        let decoy = base.join("decoy.txt");
        fs::write(&decoy, b"keep").unwrap();
        fs::remove_file(run_dir.join(GUEST_READY_FILE)).unwrap();
        symlink(&decoy, run_dir.join(GUEST_READY_FILE)).unwrap();
        assert!(sync_guest_ready_marker(&run_dir, true).is_err());
        assert!(sync_guest_ready_marker(&run_dir, false).is_err());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "keep");

        drop(cli2);
        drop(srv2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn runtime_server_syncs_input_client_count_into_first_commander_rx() {
        let base = unique_tmp_dir("cmd-rx-input-cnt");
        let run_dir = base.join("run");
        fs::create_dir_all(&run_dir).unwrap();

        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
        assert_eq!(srv.engine.input_client_count(), 0);

        let inp_cli = InputClient::connect(&run_dir.join(INPUT_SOCK_FILE)).unwrap();
        srv.sync_input_clients();
        assert_eq!(srv.engine.input_client_count(), 1);

        let out = srv.engine.on_bus_events(
            &[crate::bus::HwBusEvent::Input(MzdInputEvent::rotary(
                2_100,
                RotaryId::Commander,
                -1,
                1,
            ))],
            2_100,
        );
        let rec = out
            .first_commander_rx
            .expect("first Commander RX must latch");
        assert!(rec.input_client_connected);
        assert_eq!(
            rec.kind,
            crate::engine::FirstCommanderKind::Rotary { delta: -1 }
        );

        drop(inp_cli);
        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wave28_extended_telemetry_capability_gating_shields_wave27_clients_and_replays_opt_in() {
        use crate::bus::{EcoBusDelta, MaintBusDelta};
        use mzd_protocol::{
            GUEST_CAP_BOOT_UI, GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER,
        };

        let base = unique_tmp_dir("w28-cap-gate");
        let run_dir = base.join("run");
        fs::create_dir_all(&run_dir).unwrap();

        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        // Pre-seed eco & maintenance telemetry BEFORE any client connects!
        let _ = eng.on_bus_events(
            &[
                crate::bus::HwBusEvent::EcoUpdate(EcoBusDelta {
                    regen_type: Some(1),
                    cluster_avg_fuel_raw: Some(793),
                    dist_unit_cfg: Some(2),
                    ..EcoBusDelta::default()
                }),
                crate::bus::HwBusEvent::MaintUpdate(MaintBusDelta {
                    oil_deteriorate_raw: Some(9), // 80%
                    maint_wrench_active: Some(1),
                    ..MaintBusDelta::default()
                }),
            ],
            100,
        );

        let mut srv = MzdRuntimeServer::bind(&run_dir, base.join("guest"), eng).unwrap();
        let hal_path = run_dir.join(HAL_SOCK_FILE);

        // 1. Wave 27 client (caps = 0x0003) connects: initial burst MUST NOT contain 0x001E / 0x0021!
        let mut w27 = HalClient::connect(&hal_path).unwrap();
        let _ = srv.poll_sockets();
        while let Ok(Some(frame)) = w27.try_recv() {
            assert!(
                !matches!(
                    frame,
                    HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
                ),
                "Wave 27 initial_events must NEVER carry 0x001E/0x0021: {frame:?}"
            );
        }
        w27.send_cmd(
            1,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
            },
        )
        .unwrap();
        let _ = srv.poll_sockets();
        let mut w27_ack = false;
        while let Ok(Some(frame)) = w27.try_recv() {
            assert!(
                !matches!(
                    frame,
                    HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
                ),
                "Wave 27 CmdGuestReady (0x0003) must NEVER receive 0x001E/0x0021: {frame:?}"
            );
            if matches!(frame, HalFrame::Ack { id: 1, .. }) {
                w27_ack = true;
            }
        }
        assert!(w27_ack);

        // 2. Wave 28 client connects (still 0x001E/0x0021-free on initial connect), then opts in
        //    with GUEST_CAP_EXTENDED_TELEMETRY (0x0007) -> receives BOTH snapshots BEFORE Ack::Ok!
        let mut w28 = HalClient::connect(&hal_path).unwrap();
        let _ = srv.poll_sockets();
        while let Ok(Some(frame)) = w28.try_recv() {
            assert!(
                !matches!(
                    frame,
                    HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
                ),
                "pre-opt-in connect must not emit 0x001E/0x0021: {frame:?}"
            );
        }
        w28.send_cmd(
            2,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
            },
        )
        .unwrap();
        let _ = srv.poll_sockets();

        let mut saw_eco_replay = false;
        let mut saw_maint_replay = false;
        let mut saw_w28_ack = false;
        while let Ok(Some(frame)) = w28.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::EnergyEconomy(e)) => {
                    assert!(!saw_w28_ack, "Eco replay must arrive BEFORE Ack::Ok");
                    assert_eq!(e.cluster_avg_fuel_raw, 793);
                    assert_eq!(e.regen_type, 1);
                    saw_eco_replay = true;
                }
                HalFrame::Event(HalEvent::Maintenance(m)) => {
                    assert!(!saw_w28_ack, "Maint replay must arrive BEFORE Ack::Ok");
                    assert_eq!(m.oil_deterioration_pct, 80);
                    assert_eq!(m.maint_wrench_active, 1);
                    saw_maint_replay = true;
                }
                HalFrame::Ack { id: 2, ack } => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    saw_w28_ack = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_eco_replay,
            "opted-in client must receive EvtEnergyEconomy replay"
        );
        assert!(
            saw_maint_replay,
            "opted-in client must receive EvtMaintenance replay"
        );
        assert!(saw_w28_ack);

        // Drain any non-extended events (none expected on w27).
        while let Ok(Some(frame)) = w27.try_recv() {
            assert!(!matches!(
                frame,
                HalFrame::Event(HalEvent::EnergyEconomy(_) | HalEvent::Maintenance(_))
            ));
        }

        // 3. Live broadcast reaches ONLY w28 and NEVER leaks to w27!
        let mut live_out = srv.engine.on_bus_events(
            &[
                crate::bus::HwBusEvent::EcoUpdate(EcoBusDelta {
                    regen_bar_lvl: Some(7),
                    ..EcoBusDelta::default()
                }),
                crate::bus::HwBusEvent::MaintUpdate(MaintBusDelta {
                    maint_wrench_active: Some(0),
                    ..MaintBusDelta::default()
                }),
            ],
            500,
        );
        srv.dispatch_outputs(&mut live_out);

        assert_eq!(
            w27.try_recv().unwrap(),
            None,
            "Wave 27 client (0x0003) must receive ZERO live 0x001E/0x0021 broadcasts"
        );
        let mut live_eco = false;
        let mut live_maint = false;
        while let Ok(Some(frame)) = w28.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::EnergyEconomy(e)) if e.regen_bar_lvl == 7 => {
                    live_eco = true;
                }
                HalFrame::Event(HalEvent::Maintenance(m)) if m.maint_wrench_active == 0 => {
                    live_maint = true;
                }
                _ => {}
            }
        }
        assert!(
            live_eco && live_maint,
            "opted-in client must receive live broadcasts"
        );

        // 4. Re-sending CmdGuestReady without bit 2 revokes extended telemetry delivery cleanly.
        w28.send_cmd(3, true, HalCommand::GuestReady { caps: 0x0003 })
            .unwrap();
        let _ = srv.poll_sockets();
        while matches!(w28.try_recv(), Ok(Some(_))) {}
        let mut post_opt_out = srv.engine.on_bus_events(
            &[crate::bus::HwBusEvent::EcoUpdate(EcoBusDelta {
                regen_bar_lvl: Some(9),
                ..EcoBusDelta::default()
            })],
            900,
        );
        srv.dispatch_outputs(&mut post_opt_out);
        assert_eq!(w28.try_recv().unwrap(), None);

        // 5. VehicleCapabilities (0x0018), Keyless (0x0019), Body (0x001A), Safety (0x001B),
        //    ParkingSensors (0x001C), VehicleDynamics (0x001D), HudStatus (0x0020),
        //    VehicleWarnings (0x0022), and VehicleClock (0x0025) obey the exact same
        //    GUEST_CAP_EXTENDED_TELEMETRY unicast-replay & live-broadcast gating!
        use mzd_protocol::{
            BodyLightingWipersEvent, KeylessDriverEvent, ParkingSensorsEvent, SafetyAdasEvent,
            VehicleCapabilitiesEvent, VehicleClockEvent, VehicleDynamicsEvent,
            VehicleWarningsEvent, BODY_VALID_DOORS, DOOR_AJAR_DRIVER, DYNAMICS_VALID_YAW,
            HUD_TYPE_COLOR_COMBINER, KEYLESS_VALID_STATUS, KEY_FLAG_GREEN, OCCUPANT_BUCKLE_DRIVER,
            PARKING_STATUS_ACTIVE, PARKING_VALID_SONAR_0114, SAFETY_VALID_RCM,
            VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
            VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEH_CAP_BLK_BF10, VEH_CAP_FEAT_BOSE, WARN_MIL,
            WARN_SRC_0157,
        };
        let mut seed_kbs = srv.engine.on_bus_events(
            &[
                crate::bus::HwBusEvent::VehicleCapabilitiesUpdate(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF10,
                    feature_flags: VEH_CAP_FEAT_BOSE,
                    amp_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                }),
                crate::bus::HwBusEvent::KeylessDriverUpdate(KeylessDriverEvent {
                    valid_mask: KEYLESS_VALID_STATUS,
                    key_flags: KEY_FLAG_GREEN,
                    ..KeylessDriverEvent::default()
                }),
                crate::bus::HwBusEvent::BodyLightingWipersUpdate(BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS,
                    doors_ajar_mask: DOOR_AJAR_DRIVER,
                    ..BodyLightingWipersEvent::default()
                }),
                crate::bus::HwBusEvent::SafetyAdasUpdate(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_RCM,
                    occupant_flags: OCCUPANT_BUCKLE_DRIVER,
                    ..SafetyAdasEvent::default()
                }),
                crate::bus::HwBusEvent::ParkingSensorsUpdate(ParkingSensorsEvent {
                    valid_mask: PARKING_VALID_SONAR_0114,
                    status_flags: PARKING_STATUS_ACTIVE,
                    zones: [1, 2, 3, 4, 5, 6],
                    ..ParkingSensorsEvent::default()
                }),
                crate::bus::HwBusEvent::VehicleDynamicsUpdate {
                    delta: VehicleDynamicsEvent {
                        valid_mask: DYNAMICS_VALID_YAW,
                        yaw_rate_sum_raw: 10_500,
                        yaw_sample_count: 5,
                        yaw_rate_deg_s_x10: 20,
                        ..VehicleDynamicsEvent::default()
                    },
                    source_mask: DYNAMICS_VALID_YAW,
                },
                crate::bus::HwBusEvent::HudEquipment {
                    equipped: Some(true),
                    active: Some(true),
                    hud_type: Some(1),
                    version_status: Some(1),
                    dist_unit_cfg: Some(2),
                },
                crate::bus::HwBusEvent::TsrStatus {
                    tsr_mode: 1,
                    tsr_status: 2,
                },
                crate::bus::HwBusEvent::IgnitionTimer5SecRaw(5),
                crate::bus::HwBusEvent::VehicleWarningsUpdate(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157,
                    warning_bits_lo: WARN_MIL,
                    ..VehicleWarningsEvent::default()
                }),
                crate::bus::HwBusEvent::VehicleClockUpdate(VehicleClockEvent {
                    observed_mono_ms: 1_000,
                    global_real_time_ds: 0xc060_bc3b,
                    ig_on_timer_s: 42,
                    flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                        | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                        | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                    power_mode_raw: 7,
                }),
            ],
            1_000,
        );
        srv.dispatch_outputs(&mut seed_kbs);
        let mut settle_warn = srv
            .engine
            .tick(1_000 + crate::engine::WARNING_SET_DEBOUNCE_DEFAULT_MS);
        srv.dispatch_outputs(&mut settle_warn);
        // Drain non-extended VehicleSetting/Hello frames on w27/w28 caused by HudEquipment while
        // proving ZERO extended telemetry frames (0x0018..=0x0025) leaked before opt-in.
        for cli in [&mut w27, &mut w28] {
            while let Ok(Some(frame)) = cli.try_recv() {
                if let HalFrame::Event(ref ev) = frame {
                    assert!(
                        !ev.requires_extended_telemetry(),
                        "unopted client must NEVER receive extended telemetry: {ev:?}"
                    );
                }
            }
        }

        // Re-enabling GUEST_CAP_EXTENDED_TELEMETRY replays all 9 latched snapshots before Ack::Ok.
        w28.send_cmd(
            4,
            true,
            HalCommand::GuestReady {
                caps: GUEST_CAP_EXTENDED_TELEMETRY,
            },
        )
        .unwrap();
        let _ = srv.poll_sockets();
        let (
            mut saw_cap,
            mut saw_k,
            mut saw_b,
            mut saw_s,
            mut saw_p,
            mut saw_d,
            mut saw_hud,
            mut saw_warn,
            mut saw_vc,
        ) = (
            false, false, false, false, false, false, false, false, false,
        );
        let mut saw_ack4 = false;
        while let Ok(Some(frame)) = w28.try_recv() {
            match frame {
                HalFrame::Event(HalEvent::VehicleCapabilities(c)) => {
                    assert!(!saw_ack4);
                    assert_eq!(c.has_bose_amp(), Some(true));
                    saw_cap = true;
                }
                HalFrame::Event(HalEvent::KeylessAndDriver(k)) => {
                    assert!(!saw_ack4);
                    assert!(k.is_key_green());
                    saw_k = true;
                }
                HalFrame::Event(HalEvent::BodyLightingWipers(b)) => {
                    assert!(!saw_ack4);
                    assert!(b.driver_door_ajar());
                    saw_b = true;
                }
                HalFrame::Event(HalEvent::SafetyAndAdas(s)) => {
                    assert!(!saw_ack4);
                    assert_eq!(s.driver_seatbelt_buckled(), Some(true));
                    saw_s = true;
                }
                HalFrame::Event(HalEvent::ParkingSensors(p)) => {
                    assert!(!saw_ack4);
                    assert_eq!(p.zones, [1, 2, 3, 4, 5, 6]);
                    saw_p = true;
                }
                HalFrame::Event(HalEvent::VehicleDynamics(d)) => {
                    assert!(!saw_ack4);
                    assert_eq!(d.yaw_rate_deg_s_x10(), Some(20));
                    saw_d = true;
                }
                HalFrame::Event(HalEvent::HudStatus(h)) => {
                    assert!(!saw_ack4);
                    assert_eq!(h.is_equipped(), Some(true));
                    assert_eq!(h.hud_type, HUD_TYPE_COLOR_COMBINER);
                    assert_eq!(h.tsr(), Some((1, 2)));
                    saw_hud = true;
                }
                HalFrame::Event(HalEvent::VehicleWarnings(w)) => {
                    assert!(!saw_ack4);
                    assert!(w.has_warning(WARN_MIL));
                    saw_warn = true;
                }
                HalFrame::Event(HalEvent::VehicleClock(vc)) => {
                    assert!(!saw_ack4);
                    assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc3b));
                    assert_eq!(vc.ig_on_timer_s(), Some(42));
                    assert_eq!(vc.power_mode_raw(), Some(7));
                    saw_vc = true;
                }
                HalFrame::Ack { id: 4, ack } => {
                    assert_eq!(ack.status, AckStatus::Ok);
                    saw_ack4 = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_cap
                && saw_k
                && saw_b
                && saw_s
                && saw_p
                && saw_d
                && saw_hud
                && saw_warn
                && saw_vc
                && saw_ack4,
            "opt-in client must receive latched 0x0018..=0x001D/0x0020/0x0022/0x0025 before Ack::Ok"
        );

        drop(w28);
        drop(w27);
        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn wave29_dynamic_hello_rebroadcast_and_initial_vehicle_settings_replay() {
        use crate::bus::{HwBusEvent, VehicleSettingsBusDelta};
        use mzd_protocol::{VehicleSettingKey, VehicleSettingValue};

        let base = unique_tmp_dir("w29-hello");
        let run_dir = base.join("run");
        let guest_dir = base.join("guest");
        fs::create_dir_all(&guest_dir).unwrap();
        let eng = MzdCoreEngine::new(
            EngineConfig {
                guest_storage_path: guest_dir.to_string_lossy().into_owned(),
                ..EngineConfig::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).unwrap();

        // 1. Client #1 connects BEFORE ECUs wake -> initial Hello has verified_bcm_mask == 0.
        let mut c1 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv.poll_sockets();
        let hello1 = match c1.try_recv().unwrap() {
            Some(HalFrame::Hello(h)) => h,
            other => panic!("expected initial Hello, got {other:?}"),
        };
        assert_eq!(hello1.verified_bcm_mask, 0);
        assert!(hello1.vehicle_settings.is_empty());
        while matches!(c1.try_recv(), Ok(Some(_))) {}

        // 2. Live ECU SSU frame arrives at runtime -> server broadcasts updated Hello STRICTLY BEFORE EvtVehicleSetting!
        let mut out = srv.engine.on_bus_events(
            &[HwBusEvent::VehicleSettingsRx(VehicleSettingsBusDelta {
                ssu_walk_away_lock: Some(2),
                ssu_auto_relock_time: Some(2),
                ..VehicleSettingsBusDelta::default()
            })],
            1_000,
        );
        assert!(out.broadcast_hello);
        srv.dispatch_outputs(&mut out);

        let mut frames_c1 = Vec::new();
        while let Ok(Some(f)) = c1.try_recv() {
            frames_c1.push(f);
        }
        assert!(
            matches!(
                frames_c1.first(),
                Some(HalFrame::Hello(h))
                    if (h.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit()) != 0
                        && (h.verified_bcm_mask & VehicleSettingKey::AutoRelockTimeSec.mask_bit()) != 0
            ),
            "updated Hello must arrive FIRST before EvtVehicleSetting, got {frames_c1:?}"
        );
        assert!(frames_c1.iter().skip(1).any(|f| matches!(
            f,
            HalFrame::Event(HalEvent::VehicleSetting {
                key_id: VehicleSettingKey::WalkAwayLock,
                value: VehicleSettingValue::Bool(true),
                ..
            })
        )));

        // 3. Client #2 connects AFTER discovery -> receives updated Hello + initial_events() replay!
        let mut c2 = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).unwrap();
        let _ = srv.poll_sockets();
        let hello2 = match c2.try_recv().unwrap() {
            Some(HalFrame::Hello(h)) => h,
            other => panic!("expected Hello for c2, got {other:?}"),
        };
        assert_ne!(
            hello2.verified_bcm_mask & VehicleSettingKey::WalkAwayLock.mask_bit(),
            0
        );
        let mut c2_replayed_wal = false;
        let mut c2_replayed_relock = false;
        while let Ok(Some(f)) = c2.try_recv() {
            match f {
                HalFrame::Event(HalEvent::VehicleSetting {
                    key_id: VehicleSettingKey::WalkAwayLock,
                    value: VehicleSettingValue::Bool(true),
                    ..
                }) => c2_replayed_wal = true,
                HalFrame::Event(HalEvent::VehicleSetting {
                    key_id: VehicleSettingKey::AutoRelockTimeSec,
                    value: VehicleSettingValue::Int(60),
                    ..
                }) => c2_replayed_relock = true,
                _ => {}
            }
        }
        assert!(
            c2_replayed_wal && c2_replayed_relock,
            "newly connecting client must hydrate cached vehicle settings via initial_events()"
        );

        drop(c2);
        drop(c1);
        drop(srv);
        let _ = fs::remove_dir_all(&base);
    }
}
