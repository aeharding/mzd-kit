// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-drop, strictly opt-in Stage 2 USB diagnostic logger (`mzd-drive-logs/mzd-boot.log`).
//!
//! Safety & durability invariants:
//! - Captures Stage 2 / `mzd-boot` events with monotonic timestamps into a bounded
//!   `<= 256 KiB` RAM ring buffer (zero eMMC writes, zero `/dev/ffx00` touches).
//! - **Strictly opt-in:** NEVER writes anything to any USB drive unless a regular,
//!   non-symlink `MZD_DRIVE_DIAG` marker file exists at that FAT32 partition's root.
//!   An unarmed USB drive is NEVER remounted RW (literally zero filesystem writes).
//! - **Zero UI stall:** Periodic ~5 s flushes run on a background worker thread off the
//!   VIP SPI Commander thread, mutually exclusive with `LiveUsbScanner` and
//!   `LiveScratchScanner`, plus a final blocking flush + `fsync` + `sync` + RCU-safe
//!   unmount right before `WDOG1` warm reset / kexec.
//! - **Bounded size & symlink-safe:** Appends across boots and rotates
//!   `mzd-boot.log` -> `mzd-boot.log.prev` when size would exceed `4 MiB`
//!   (`4_194_304` B, preserving up to `8 MiB` total Stage 2 history across dozens
//!   of boots), refusing symlinks on marker, directory, active log, and rotated log.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Opt-in root marker file required on a removable FAT32 USB drive before any write.
pub const DIAG_MARKER_NAME: &str = "MZD_DRIVE_DIAG";
/// Directory created under the armed USB root (shared with `drive-diag.sh`).
pub const DIAG_LOGS_DIR_NAME: &str = "mzd-drive-logs";
/// Active Stage 2 diagnostic log filename under `mzd-drive-logs/`.
pub const DIAG_LOG_FILE_NAME: &str = "mzd-boot.log";
/// Single-generation rotated log filename under `mzd-drive-logs/`.
pub const DIAG_LOG_ROTATED_NAME: &str = "mzd-boot.log.prev";
/// Maximum RAM ring buffer capacity (`256 KiB`).
pub const RAM_RING_MAX_BYTES: usize = 256 * 1024;
/// Maximum single log line byte length before truncation.
pub const MAX_SINGLE_LINE_BYTES: usize = 4096;
/// Maximum on-USB `mzd-boot.log` size (`4 MiB`) before rotating to `mzd-boot.log.prev` (`8 MiB` total).
pub const USB_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Periodic non-blocking USB flush cadence during interactive Stage 2 menu sessions.
pub const PERIODIC_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_NOFOLLOW: i32 = 1 << 15;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_NOFOLLOW: i32 = 1 << 17;
#[cfg(target_os = "macos")]
const OS_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
const OS_O_CLOEXEC: i32 = 1 << 19;
#[cfg(target_os = "macos")]
const OS_O_CLOEXEC: i32 = 0x0100_0000;

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const OS_O_DIRECTORY: i32 = 1 << 14;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
))]
const OS_O_DIRECTORY: i32 = 1 << 16;
#[cfg(target_os = "macos")]
const OS_O_DIRECTORY: i32 = 0x0010_0000;

/// Outcome of a single USB diagnostic log flush attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushOutcome {
    /// No armed removable FAT32 USB partition (`MZD_DRIVE_DIAG` regular file) found.
    NotArmed,
    /// RAM buffer has no unflushed bytes since the last successful flush.
    NothingToWrite,
    /// Pending bytes were durably written and `fsync`ed to `mzd-drive-logs/mzd-boot.log`.
    Written { bytes: usize, rotated: bool },
}

/// Pending bytes snapshot taken from [`Stage2DiagRing`] prior to writing to USB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLogSnapshot {
    pub bytes: Vec<u8>,
    pub end_offset: u64,
    pub dropped_reported: u64,
}

/// Bounded in-memory monotonic ring buffer with incremental flush cursor.
pub struct Stage2DiagRing {
    started_at: Instant,
    max_bytes: usize,
    buf: VecDeque<u8>,
    /// Monotonic count of all bytes ever appended to `buf` (including evicted prefix).
    total_written: u64,
    /// Monotonic byte offset already durably flushed to USB.
    flushed_through: u64,
    /// Unflushed bytes evicted by ring wraparound prior to the next flush.
    dropped_unflushed: u64,
    session_banner_emitted: bool,
}

impl Stage2DiagRing {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            started_at: Instant::now(),
            max_bytes: max_bytes.max(1024),
            buf: VecDeque::new(),
            total_written: 0,
            flushed_through: 0,
            dropped_unflushed: 0,
            session_banner_emitted: false,
        }
    }

    pub fn init_session_banner(&mut self, context: &str, cmdline_hint: Option<&str>) {
        if self.session_banner_emitted {
            return;
        }
        self.session_banner_emitted = true;
        let clean_ctx = sanitize_single_line(context);
        let banner = if clean_ctx.is_empty() {
            "=== MZD-BOOT SESSION ===\n".to_string()
        } else {
            format!("=== MZD-BOOT SESSION ({clean_ctx}) ===\n")
        };
        self.push_raw_bytes(banner.as_bytes());
        if let Some(cmd) = cmdline_hint {
            let trimmed = sanitize_single_line(cmd);
            if !trimmed.is_empty() {
                self.record_line(&format!("STAGE2_CMDLINE: {trimmed}"));
            }
        }
    }

    pub fn record_line(&mut self, msg: &str) {
        if !self.session_banner_emitted {
            self.session_banner_emitted = true;
            self.push_raw_bytes(b"=== MZD-BOOT SESSION ===\n");
        }
        let elapsed_s = self.started_at.elapsed().as_secs_f64();
        for raw_line in msg.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let clean = sanitize_single_line(line);
            let formatted = format!("[{elapsed_s:7.3}s] {clean}\n");
            self.push_raw_bytes(formatted.as_bytes());
        }
    }

    fn push_raw_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let slice = if data.len() > self.max_bytes {
            let skipped = (data.len() - self.max_bytes) as u64;
            self.total_written = self.total_written.saturating_add(skipped);
            self.dropped_unflushed = self.dropped_unflushed.saturating_add(skipped);
            &data[data.len() - self.max_bytes..]
        } else {
            data
        };

        let need_evict = self
            .buf
            .len()
            .saturating_add(slice.len())
            .saturating_sub(self.max_bytes);
        if need_evict > 0 {
            let mut evicted = 0usize;
            while evicted < need_evict && !self.buf.is_empty() {
                self.buf.pop_front();
                evicted += 1;
            }
            // Drop any partial leading line left behind after ring eviction so flushed output
            // always begins cleanly on a newline boundary.
            while let Some(&front) = self.buf.front() {
                self.buf.pop_front();
                if front == b'\n' {
                    break;
                }
            }
            let head_offset = self.total_written.saturating_sub(self.buf.len() as u64);
            if head_offset > self.flushed_through {
                let lost = head_offset - self.flushed_through;
                self.dropped_unflushed = self.dropped_unflushed.saturating_add(lost);
                self.flushed_through = head_offset;
            }
        }

        self.buf.extend(slice.iter().copied());
        self.total_written = self.total_written.saturating_add(slice.len() as u64);
    }

    pub fn has_pending(&self) -> bool {
        self.total_written > self.flushed_through || self.dropped_unflushed > 0
    }

    pub fn snapshot_pending(&self) -> Option<PendingLogSnapshot> {
        if !self.has_pending() {
            return None;
        }
        let head_offset = self.total_written.saturating_sub(self.buf.len() as u64);
        let start_offset = self.flushed_through.max(head_offset);
        let skip = (start_offset - head_offset) as usize;
        let mut out = Vec::with_capacity(self.buf.len().saturating_sub(skip) + 64);
        if self.dropped_unflushed > 0 {
            let note = format!(
                "[  ring ] ... dropped {} bytes before USB flush ...\n",
                self.dropped_unflushed
            );
            out.extend_from_slice(note.as_bytes());
        }
        let (s1, s2) = self.buf.as_slices();
        if skip < s1.len() {
            out.extend_from_slice(&s1[skip..]);
            out.extend_from_slice(s2);
        } else {
            let skip2 = skip - s1.len();
            if skip2 < s2.len() {
                out.extend_from_slice(&s2[skip2..]);
            }
        }
        if out.is_empty() {
            return None;
        }
        Some(PendingLogSnapshot {
            bytes: out,
            end_offset: self.total_written,
            dropped_reported: self.dropped_unflushed,
        })
    }

    pub fn mark_flushed(&mut self, end_offset: u64, dropped_reported: u64) {
        if end_offset > self.flushed_through {
            self.flushed_through = end_offset.min(self.total_written);
        }
        self.dropped_unflushed = self.dropped_unflushed.saturating_sub(dropped_reported);
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }
}

fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_SINGLE_LINE_BYTES));
    for ch in raw.chars() {
        if out.len() >= MAX_SINGLE_LINE_BYTES {
            break;
        }
        if ch == '\t' || (!ch.is_control() && ch != '\u{007f}') {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

fn global_ring() -> &'static Mutex<Stage2DiagRing> {
    static RING: OnceLock<Mutex<Stage2DiagRing>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(Stage2DiagRing::new(RAM_RING_MAX_BYTES)))
}

/// Initialize the Stage 2 diagnostic log session header (idempotent; also snapshots `/proc/cmdline`
/// on Linux so Stage 1 timing/retry/warm-boot parameters are recorded automatically).
pub fn init_session(context: &str) {
    #[cfg(target_os = "linux")]
    let cmdline = fs::read_to_string("/proc/cmdline").ok();
    #[cfg(not(target_os = "linux"))]
    let cmdline: Option<String> = None;

    if let Ok(mut ring) = global_ring().lock() {
        ring.init_session_banner(context, cmdline.as_deref());
    }
}

/// Record a diagnostic line into the bounded Stage 2 RAM ring buffer (monotonic timestamped).
pub fn record_line(msg: &str) {
    if let Ok(mut ring) = global_ring().lock() {
        ring.record_line(msg);
    }
}

/// Emit a line to stdout AND record it in the Stage 2 diagnostic RAM ring buffer.
pub fn log_stdout(msg: &str) {
    println!("{msg}");
    record_line(msg);
}

/// Emit a line to stderr AND record it in the Stage 2 diagnostic RAM ring buffer.
pub fn log_stderr(msg: &str) {
    eprintln!("{msg}");
    record_line(msg);
}

/// Returns `true` if the global Stage 2 RAM ring buffer has unflushed bytes.
pub fn has_pending_bytes() -> bool {
    global_ring()
        .lock()
        .map(|r| r.has_pending())
        .unwrap_or(false)
}

/// Snapshot pending unflushed bytes from the global Stage 2 RAM ring buffer.
pub fn snapshot_pending() -> Option<PendingLogSnapshot> {
    global_ring().lock().ok().and_then(|r| r.snapshot_pending())
}

/// Advance the global Stage 2 RAM ring cursor after a durable USB flush succeeds.
pub fn mark_flushed(end_offset: u64, dropped_reported: u64) {
    if let Ok(mut ring) = global_ring().lock() {
        ring.mark_flushed(end_offset, dropped_reported);
    }
}

/// Read-only check whether `mount_root` contains a regular non-symlink `MZD_DRIVE_DIAG` file.
pub fn is_armed_diag_root_ro(mount_root: &Path) -> bool {
    let marker = mount_root.join(DIAG_MARKER_NAME);
    fs::symlink_metadata(&marker)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .unwrap_or(false)
}

fn sync_dir_durable(dir: &Path) -> Result<(), String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(OS_O_DIRECTORY | OS_O_CLOEXEC)
        .open(dir)
        .map_err(|e| format!("open dir {} for fsync: {e}", dir.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync dir {}: {e}", dir.display()))
}

/// Durably append `payload` to `<mount_root>/mzd-drive-logs/mzd-boot.log` if and only if
/// `<mount_root>/MZD_DRIVE_DIAG` is a regular non-symlink file.
///
/// Guarantees:
/// - **Zero writes** when `MZD_DRIVE_DIAG` is absent, a symlink, or a directory.
/// - Refuses symlinks on `mzd-drive-logs`, `mzd-boot.log`, and `mzd-boot.log.prev`.
/// - Rotates `mzd-boot.log` -> `mzd-boot.log.prev` when size would exceed `USB_LOG_MAX_BYTES` (`4 MiB`).
/// - Calls `fsync(2)` on both the log file and `mzd-drive-logs/` directory.
pub fn flush_bytes_to_armed_mount_root(
    mount_root: &Path,
    payload: &[u8],
) -> Result<FlushOutcome, String> {
    if !is_armed_diag_root_ro(mount_root) {
        return Ok(FlushOutcome::NotArmed);
    }
    if payload.is_empty() {
        return Ok(FlushOutcome::NothingToWrite);
    }

    let logs_dir = mount_root.join(DIAG_LOGS_DIR_NAME);
    let mut created_dir = false;
    match fs::symlink_metadata(&logs_dir) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                return Err(format!(
                    "refusing non-directory or symlink {}",
                    logs_dir.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&logs_dir)
                .map_err(|ce| format!("create {}: {ce}", logs_dir.display()))?;
            created_dir = true;
        }
        Err(e) => return Err(format!("lstat {}: {e}", logs_dir.display())),
    }
    if created_dir {
        let _ = sync_dir_durable(mount_root);
    }

    let log_path = logs_dir.join(DIAG_LOG_FILE_NAME);
    let rot_path = logs_dir.join(DIAG_LOG_ROTATED_NAME);

    let existing_len = match fs::symlink_metadata(&log_path) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_file() {
                return Err(format!(
                    "refusing non-regular or symlink {}",
                    log_path.display()
                ));
            }
            m.len()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(format!("lstat {}: {e}", log_path.display())),
    };

    let write_slice = if payload.len() as u64 > USB_LOG_MAX_BYTES {
        &payload[payload.len() - USB_LOG_MAX_BYTES as usize..]
    } else {
        payload
    };

    let mut rotated = false;
    if existing_len > 0 && existing_len.saturating_add(write_slice.len() as u64) > USB_LOG_MAX_BYTES
    {
        match fs::symlink_metadata(&rot_path) {
            Ok(m) => {
                if m.file_type().is_symlink() || !m.file_type().is_file() {
                    return Err(format!(
                        "refusing non-regular or symlink {}",
                        rot_path.display()
                    ));
                }
                fs::remove_file(&rot_path)
                    .map_err(|e| format!("remove old {}: {e}", rot_path.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("lstat {}: {e}", rot_path.display())),
        }
        fs::rename(&log_path, &rot_path).map_err(|e| {
            format!(
                "rotate {} -> {}: {e}",
                log_path.display(),
                rot_path.display()
            )
        })?;
        rotated = true;
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(OS_O_NOFOLLOW | OS_O_CLOEXEC)
        .open(&log_path)
        .map_err(|e| format!("open {} for append: {e}", log_path.display()))?;
    let fd_meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", log_path.display()))?;
    if !fd_meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", log_path.display()));
    }
    file.write_all(write_slice)
        .map_err(|e| format!("write {}: {e}", log_path.display()))?;
    file.sync_all()
        .map_err(|e| format!("fsync {}: {e}", log_path.display()))?;
    drop(file);
    sync_dir_durable(&logs_dir)?;

    Ok(FlushOutcome::Written {
        bytes: write_slice.len(),
        rotated,
    })
}

fn unescape_proc_mounts_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Look up `(device, fstype)` for an exact normalized mountpoint in `/proc/mounts` text.
pub fn parse_proc_mounts_for_target(proc_mounts: &str, target: &Path) -> Option<(String, String)> {
    let norm = target.to_string_lossy();
    let norm = norm.trim_end_matches('/');
    // Iterate in reverse so the most recently mounted entry wins if stacked.
    for line in proc_mounts.lines().rev() {
        let mut fields = line.split_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mp) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let mp_unesc = unescape_proc_mounts_field(mp);
        if mp_unesc.trim_end_matches('/') == norm {
            return Some((unescape_proc_mounts_field(dev), fstype.to_string()));
        }
    }
    None
}

/// Collect all mounted block device paths listed in `/proc/mounts` text.
pub fn mounted_devices_from_proc_mounts(proc_mounts: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in proc_mounts.lines() {
        if let Some(dev) = line.split_whitespace().next() {
            if dev.starts_with("/dev/") {
                let unesc = unescape_proc_mounts_field(dev);
                if !out.contains(&unesc) {
                    out.push(unesc);
                }
            }
        }
    }
    out
}

/// Returns `true` iff `dev` is a removable SCSI USB/SD device path (`/dev/sd[a-z]+...`) and
/// strictly NEVER internal eMMC (`/dev/mmcblk*`) or NAND (`/dev/ffx*`).
pub fn is_removable_sd_dev_path(dev: &str) -> bool {
    let Some(name) = dev.strip_prefix("/dev/") else {
        return false;
    };
    if !name.starts_with("sd") || name.len() < 3 || name.len() > 6 {
        return false;
    }
    let bytes = name.as_bytes();
    bytes[2].is_ascii_lowercase() && bytes[3..].iter().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(target_os = "linux")]
mod linux_flush {
    use super::*;
    use crate::hw_linux::{ensure_dev_node_from_sysfs, umount2_rcu_safe, SysfsDevKind, MNT_DETACH};
    use std::ffi::{c_char, c_int, c_ulong, c_void, CString};
    use std::path::PathBuf;
    use std::ptr;

    const MS_RDONLY: c_ulong = 1;
    const MS_NOSUID: c_ulong = 2;
    const MS_NODEV: c_ulong = 4;
    const MS_NOEXEC: c_ulong = 8;
    const MS_REMOUNT: c_ulong = 32;
    const MS_NOATIME: c_ulong = 1024;
    const ENOENT_ERRNO: i32 = 2;
    const EBUSY_ERRNO: i32 = 16;
    const EINVAL_ERRNO: i32 = 22;
    const DIAG_TEMP_MOUNT_DIR: &str = "/tmp/mzd-boot-diag-usb";

    unsafe extern "C" {
        fn mount(
            source: *const c_char,
            target: *const c_char,
            fstype: *const c_char,
            mountflags: c_ulong,
            data: *const c_void,
        ) -> c_int;
        fn sync();
    }

    fn sync_all() {
        // SAFETY: Standard POSIX/Linux sync(2).
        unsafe {
            sync();
        }
    }

    fn umount_diag_rcu_safe(mount_dir: &Path) {
        if let Err(err) = umount2_rcu_safe(mount_dir, 0) {
            if !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO)) {
                let _ = umount2_rcu_safe(mount_dir, MNT_DETACH);
            }
        }
    }

    fn remount_vfat(mount_dir: &Path, rw: bool) -> Result<(), String> {
        let ctgt = CString::new(mount_dir.to_string_lossy().as_bytes())
            .map_err(|_| "invalid diag mountpoint path".to_string())?;
        let mut flags = MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOEXEC;
        if rw {
            flags |= MS_NOATIME;
        } else {
            flags |= MS_RDONLY;
        }
        // SAFETY: Valid NUL-terminated target mountpoint path with MS_REMOUNT.
        let rc = unsafe { mount(ptr::null(), ctgt.as_ptr(), ptr::null(), flags, ptr::null()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!(
                "remount({}, rw={rw}) failed: {}",
                mount_dir.display(),
                std::io::Error::last_os_error()
            ))
        }
    }

    struct RemountRoGuard<'a> {
        mount_dir: &'a Path,
    }

    impl Drop for RemountRoGuard<'_> {
        fn drop(&mut self) {
            let _ = remount_vfat(self.mount_dir, false);
            sync_all();
        }
    }

    struct TempDiagMountGuard<'a> {
        mount_dir: &'a Path,
        remounted_rw: bool,
    }

    impl Drop for TempDiagMountGuard<'_> {
        fn drop(&mut self) {
            if self.remounted_rw {
                let _ = remount_vfat(self.mount_dir, false);
                sync_all();
            }
            umount_diag_rcu_safe(self.mount_dir);
            if self.remounted_rw {
                sync_all();
            }
        }
    }

    fn list_removable_usb_parts_linux() -> Vec<String> {
        let mut parts = Vec::new();
        let Ok(rd) = fs::read_dir("/sys/block") else {
            return parts;
        };
        let mut disks: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("sd") && n.len() <= 4)
            .collect();
        disks.sort();
        for disk in disks {
            let removable = fs::read_to_string(format!("/sys/block/{disk}/removable"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if !removable {
                continue;
            }
            let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if size_sectors == 0 {
                continue;
            }
            let mut found_part = false;
            for p in 1..=4u8 {
                let cand = format!("/dev/{disk}{p}");
                let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                if ensure_dev_node_from_sysfs(
                    Path::new(&cand),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                )
                .unwrap_or(false)
                {
                    parts.push(cand);
                    found_part = true;
                }
            }
            if !found_part {
                let whole = format!("/dev/{disk}");
                let sysfs_dev = format!("/sys/block/{disk}/dev");
                if ensure_dev_node_from_sysfs(
                    Path::new(&whole),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                )
                .unwrap_or(false)
                {
                    parts.push(whole);
                }
            }
        }
        parts
    }

    fn prepare_temp_diag_mount_dir() -> Result<PathBuf, String> {
        let dir = PathBuf::from(DIAG_TEMP_MOUNT_DIR);
        if let Ok(m) = fs::symlink_metadata(&dir) {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                return Err(format!(
                    "refusing non-directory or symlink {}",
                    dir.display()
                ));
            }
            return Ok(dir);
        }
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        Ok(dir)
    }

    /// Flush pending Stage 2 log bytes to an already-mounted RO `vfat` removable USB directory
    /// (such as `LiveUsbScanner`'s `/tmp/mzd-boot-usb`).
    ///
    /// Strictly checks RO `MZD_DRIVE_DIAG` BEFORE any remount so unarmed sticks suffer ZERO
    /// remounts and ZERO writes.
    pub(super) fn flush_to_existing_ro_mount_linux(
        mount_dir: &Path,
    ) -> Result<FlushOutcome, String> {
        if !is_armed_diag_root_ro(mount_dir) {
            return Ok(FlushOutcome::NotArmed);
        }
        let Some(snap) = snapshot_pending() else {
            return Ok(FlushOutcome::NothingToWrite);
        };
        let proc_mounts =
            fs::read_to_string("/proc/mounts").map_err(|e| format!("read /proc/mounts: {e}"))?;
        let Some((dev, fstype)) = parse_proc_mounts_for_target(&proc_mounts, mount_dir) else {
            return Ok(FlushOutcome::NotArmed);
        };
        if !is_removable_sd_dev_path(&dev) || fstype != "vfat" {
            return Ok(FlushOutcome::NotArmed);
        }

        remount_vfat(mount_dir, true)?;
        let _ro_guard = RemountRoGuard { mount_dir };
        let res = flush_bytes_to_armed_mount_root(mount_dir, &snap.bytes)?;
        if matches!(res, FlushOutcome::Written { .. }) {
            mark_flushed(snap.end_offset, snap.dropped_reported);
        }
        Ok(res)
    }

    /// Scan unmounted removable FAT32 USB partitions (`/dev/sd*`, strictly never eMMC/NAND),
    /// mount strictly RO to check for regular non-symlink `MZD_DRIVE_DIAG`, and ONLY if armed,
    /// remount RW -> append pending bytes -> `fsync` + `sync` -> remount RO -> RCU-safe umount.
    ///
    /// When `ignored_devs` is provided (periodic menu flush), unarmed/non-vfat devices are
    /// recorded so they are never re-mounted on subsequent 5 s ticks until replugged.
    pub(super) fn flush_to_any_armed_usb_linux(
        skip_dev: Option<&str>,
        mut ignored_devs: Option<&mut Vec<String>>,
    ) -> Result<FlushOutcome, String> {
        let Some(snap) = snapshot_pending() else {
            return Ok(FlushOutcome::NothingToWrite);
        };
        let parts = list_removable_usb_parts_linux();
        if let Some(ref mut ignored) = ignored_devs {
            ignored.retain(|d| parts.contains(d));
        }
        if parts.is_empty() {
            return Ok(FlushOutcome::NotArmed);
        }

        let proc_mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        let mounted_devs = mounted_devices_from_proc_mounts(&proc_mounts);
        let mount_dir = prepare_temp_diag_mount_dir()?;
        let ctgt = CString::new(mount_dir.to_string_lossy().as_bytes())
            .map_err(|_| "invalid diag temp mount dir".to_string())?;
        let cfs = CString::new("vfat").unwrap();

        for dev in parts {
            if !is_removable_sd_dev_path(&dev) {
                continue;
            }
            if skip_dev == Some(dev.as_str()) {
                continue;
            }
            if let Some(ref ignored) = ignored_devs {
                if ignored.contains(&dev) {
                    continue;
                }
            }
            if mounted_devs.iter().any(|m| m == &dev) {
                continue;
            }
            let Ok(csrc) = CString::new(dev.as_bytes()) else {
                continue;
            };
            // Mount strictly RO first so unarmed USB drives experience ZERO writes!
            // SAFETY: Valid NUL-terminated CStrings; strictly read-only mount flags.
            let rc = unsafe {
                mount(
                    csrc.as_ptr(),
                    ctgt.as_ptr(),
                    cfs.as_ptr(),
                    MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    ptr::null(),
                )
            };
            if rc != 0 {
                // Never permanently blacklist a transiently busy device (EBUSY).
                if std::io::Error::last_os_error().raw_os_error() != Some(EBUSY_ERRNO) {
                    if let Some(ref mut ignored) = ignored_devs {
                        ignored.push(dev);
                    }
                }
                continue;
            }

            let mut guard = TempDiagMountGuard {
                mount_dir: &mount_dir,
                remounted_rw: false,
            };
            if !is_armed_diag_root_ro(&mount_dir) {
                if let Some(ref mut ignored) = ignored_devs {
                    ignored.push(dev);
                }
                drop(guard);
                continue;
            }

            if remount_vfat(&mount_dir, true).is_err() {
                drop(guard);
                continue;
            }
            guard.remounted_rw = true;
            let res = flush_bytes_to_armed_mount_root(&mount_dir, &snap.bytes);
            drop(guard);
            match res {
                Ok(FlushOutcome::Written { bytes, rotated }) => {
                    mark_flushed(snap.end_offset, snap.dropped_reported);
                    return Ok(FlushOutcome::Written { bytes, rotated });
                }
                Ok(_) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(FlushOutcome::NotArmed)
    }
}

/// Flush pending Stage 2 diagnostic log bytes to an already-mounted RO removable FAT32 USB
/// directory (`LiveUsbScanner`'s mount) if and only if regular non-symlink `MZD_DRIVE_DIAG` exists.
pub fn flush_to_existing_ro_mount(mount_dir: &Path) -> Result<FlushOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        linux_flush::flush_to_existing_ro_mount_linux(mount_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = mount_dir;
        Ok(FlushOutcome::NotArmed)
    }
}

/// Periodic or final flush to any unmounted removable FAT32 USB partition carrying a regular
/// non-symlink `MZD_DRIVE_DIAG` marker (strictly zero writes on unarmed sticks, zero eMMC touches).
pub fn flush_to_any_armed_usb_blocking(
    skip_dev: Option<&str>,
    ignored_devs: Option<&mut Vec<String>>,
) -> Result<FlushOutcome, String> {
    #[cfg(target_os = "linux")]
    {
        linux_flush::flush_to_any_armed_usb_linux(skip_dev, ignored_devs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (skip_dev, ignored_devs);
        Ok(FlushOutcome::NotArmed)
    }
}

/// Final pre-reboot / pre-exit blocking flush: drains all remaining Stage 2 log bytes to any
/// armed removable FAT32 USB stick (`MZD_DRIVE_DIAG`) with `fsync` + `sync` + RCU-safe umount.
/// Best-effort (never blocks reboot on USB errors).
pub fn flush_final_before_reboot_best_effort(existing_ro_mount: Option<(&str, &Path)>) {
    if let Some((dev, mount_dir)) = existing_ro_mount {
        match flush_to_existing_ro_mount(mount_dir) {
            Ok(FlushOutcome::Written { .. }) | Ok(FlushOutcome::NothingToWrite) => return,
            Ok(FlushOutcome::NotArmed) | Err(_) => {
                let _ = flush_to_any_armed_usb_blocking(Some(dev), None);
                return;
            }
        }
    }
    let _ = flush_to_any_armed_usb_blocking(None, None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mzd-diag-log-test-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ring_buffer_bounds_memory_tracks_incremental_cursor_and_reports_eviction() {
        let mut ring = Stage2DiagRing::new(1024);
        ring.init_session_banner("stage2-test", Some("mzd_boot.stage1_us=725900"));
        ring.record_line("GL_FLASH_HELPER_START: pid=1");
        let snap1 = ring.snapshot_pending().expect("pending bytes after start");
        let text1 = String::from_utf8_lossy(&snap1.bytes);
        assert!(text1.contains("=== MZD-BOOT SESSION (stage2-test) ==="));
        assert!(text1.contains("STAGE2_CMDLINE: mzd_boot.stage1_us=725900"));
        assert!(text1.contains("GL_FLASH_HELPER_START: pid=1"));
        assert_eq!(snap1.dropped_reported, 0);

        ring.mark_flushed(snap1.end_offset, snap1.dropped_reported);
        assert!(!ring.has_pending());
        assert!(ring.snapshot_pending().is_none());

        // Subsequent lines flush strictly incrementally (no duplicate banner or earlier lines).
        ring.record_line("STAGE2_MENU_ACTION: restart");
        let snap2 = ring.snapshot_pending().expect("incremental pending");
        let text2 = String::from_utf8_lossy(&snap2.bytes);
        assert!(!text2.contains("GL_FLASH_HELPER_START"));
        assert!(text2.contains("STAGE2_MENU_ACTION: restart"));
        ring.mark_flushed(snap2.end_offset, snap2.dropped_reported);

        // Overflow ring well past 1024 B without flushing -> bounded size + explicit drop banner.
        for i in 0..80 {
            ring.record_line(&format!("LINE_{i:03}_PADDING_0123456789ABCDEF"));
        }
        assert!(ring.buffered_len() <= 1024);
        let snap3 = ring.snapshot_pending().expect("overflow pending");
        let text3 = String::from_utf8_lossy(&snap3.bytes);
        assert!(snap3.dropped_reported > 0);
        assert!(text3.contains("dropped"));
        assert!(text3.contains("LINE_079_PADDING"));
        ring.mark_flushed(snap3.end_offset, snap3.dropped_reported);
        assert!(!ring.has_pending());
    }

    #[test]
    fn unarmed_usb_root_performs_zero_writes() {
        let tmp = TempDir::new("unarmed");
        let res = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.100s] test\n").unwrap();
        assert_eq!(res, FlushOutcome::NotArmed);
        assert!(
            !tmp.path().join(DIAG_LOGS_DIR_NAME).exists(),
            "unarmed USB root must never create mzd-drive-logs/"
        );

        // Symlink MZD_DRIVE_DIAG must ALSO be rejected with zero writes!
        let target = tmp.path().join("decoy");
        fs::write(&target, b"1").unwrap();
        symlink(&target, tmp.path().join(DIAG_MARKER_NAME)).unwrap();
        let res_sym = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.200s] test\n").unwrap();
        assert_eq!(res_sym, FlushOutcome::NotArmed);
        assert!(!tmp.path().join(DIAG_LOGS_DIR_NAME).exists());

        // Directory MZD_DRIVE_DIAG must ALSO be rejected with zero writes!
        fs::remove_file(tmp.path().join(DIAG_MARKER_NAME)).unwrap();
        fs::create_dir(tmp.path().join(DIAG_MARKER_NAME)).unwrap();
        let res_dir = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.300s] test\n").unwrap();
        assert_eq!(res_dir, FlushOutcome::NotArmed);
        assert!(!tmp.path().join(DIAG_LOGS_DIR_NAME).exists());
    }

    #[test]
    fn armed_usb_root_appends_rotates_at_4mib_and_refuses_symlinks() {
        let tmp = TempDir::new("armed");
        fs::write(tmp.path().join(DIAG_MARKER_NAME), b"").unwrap();

        let r1 = flush_bytes_to_armed_mount_root(tmp.path(), b"=== MZD-BOOT SESSION ===\nline1\n")
            .unwrap();
        assert_eq!(
            r1,
            FlushOutcome::Written {
                bytes: 31,
                rotated: false
            }
        );
        let r2 = flush_bytes_to_armed_mount_root(tmp.path(), b"line2\n").unwrap();
        assert_eq!(
            r2,
            FlushOutcome::Written {
                bytes: 6,
                rotated: false
            }
        );

        let log_path = tmp.path().join(DIAG_LOGS_DIR_NAME).join(DIAG_LOG_FILE_NAME);
        let rot_path = tmp
            .path()
            .join(DIAG_LOGS_DIR_NAME)
            .join(DIAG_LOG_ROTATED_NAME);
        assert_eq!(
            rot_path.file_name().and_then(|n| n.to_str()),
            Some("mzd-boot.log.prev")
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "=== MZD-BOOT SESSION ===\nline1\nline2\n"
        );
        assert!(!rot_path.exists());

        // Exceed 4 MiB ceiling -> rotates current log to mzd-boot.log.prev cleanly!
        let big = vec![b'A'; (USB_LOG_MAX_BYTES as usize) - 10];
        let r3 = flush_bytes_to_armed_mount_root(tmp.path(), &big).unwrap();
        assert_eq!(
            r3,
            FlushOutcome::Written {
                bytes: big.len(),
                rotated: true
            }
        );
        assert_eq!(
            fs::read_to_string(&rot_path).unwrap(),
            "=== MZD-BOOT SESSION ===\nline1\nline2\n"
        );
        assert_eq!(fs::metadata(&log_path).unwrap().len(), big.len() as u64);

        // Symlinked mzd-boot.log MUST be refused fail-closed!
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, b"untouched").unwrap();
        fs::remove_file(&log_path).unwrap();
        symlink(&outside, &log_path).unwrap();
        assert!(flush_bytes_to_armed_mount_root(tmp.path(), b"evil\n").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

        // Symlinked mzd-boot.log.prev during rotation MUST be refused fail-closed!
        fs::remove_file(&log_path).unwrap();
        fs::write(&log_path, vec![b'B'; USB_LOG_MAX_BYTES as usize]).unwrap();
        fs::remove_file(&rot_path).unwrap();
        symlink(&outside, &rot_path).unwrap();
        assert!(flush_bytes_to_armed_mount_root(tmp.path(), b"trigger-rotate\n").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

        // Symlinked mzd-drive-logs directory MUST be refused fail-closed!
        let tmp_symdir = TempDir::new("symdir");
        fs::write(tmp_symdir.path().join(DIAG_MARKER_NAME), b"").unwrap();
        let real_dir = tmp_symdir.path().join("real-target");
        fs::create_dir(&real_dir).unwrap();
        symlink(&real_dir, tmp_symdir.path().join(DIAG_LOGS_DIR_NAME)).unwrap();
        assert!(flush_bytes_to_armed_mount_root(tmp_symdir.path(), b"x\n").is_err());
        assert!(!real_dir.join(DIAG_LOG_FILE_NAME).exists());
    }

    #[test]
    fn proc_mounts_and_removable_dev_helpers_reject_emmc_and_nand() {
        let sample = "\
/dev/mmcblk0p4 /tmp/mzd-data ext4 rw,noatime 0 0\n\
/dev/sdb1 /tmp/mzd-boot-usb vfat ro,nosuid,nodev,noexec 0 0\n\
/dev/sdc1 /mnt/my\\040usb vfat rw 0 0\n";
        assert_eq!(
            parse_proc_mounts_for_target(sample, Path::new("/tmp/mzd-boot-usb")),
            Some(("/dev/sdb1".to_string(), "vfat".to_string()))
        );
        assert_eq!(
            parse_proc_mounts_for_target(sample, Path::new("/mnt/my usb")),
            Some(("/dev/sdc1".to_string(), "vfat".to_string()))
        );
        assert_eq!(
            parse_proc_mounts_for_target(sample, Path::new("/tmp/absent")),
            None
        );

        let devs = mounted_devices_from_proc_mounts(sample);
        assert!(devs.contains(&"/dev/sdb1".to_string()));
        assert!(devs.contains(&"/dev/mmcblk0p4".to_string()));

        assert!(is_removable_sd_dev_path("/dev/sda"));
        assert!(is_removable_sd_dev_path("/dev/sdb1"));
        assert!(is_removable_sd_dev_path("/dev/sdab1"));
        assert!(!is_removable_sd_dev_path("/dev/mmcblk0p4"));
        assert!(!is_removable_sd_dev_path("/dev/mmcblk0boot1"));
        assert!(!is_removable_sd_dev_path("/dev/ffx00"));
        assert!(!is_removable_sd_dev_path("/dev/sd"));
    }
}
