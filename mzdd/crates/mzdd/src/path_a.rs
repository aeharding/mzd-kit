// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage (`MZB1` on `boot1` + `mmcblk0p4:/mzd-boot/next-action`) lifecycle handoff helpers:
//! boot menu, reboot-to-stock, factory restore, USB Try/Install, and bounded-stderr helper reaping.

use crate::boot_prompt::detect_installed_os_name;
use mzd_protocol::{UsbUpdateMode, ENV_DRM_DEVICE};
use mzdd_core::engine::UsbUpdateRequest;
use mzdd_core::power::verify_stock_backup;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const BOOT_MENU_RAN_MARKER: &str = "/run/mzd-boot/menu-ran";
pub(crate) const HOSTAPD_PID_PATH: &str = "/run/mzd-init/hostapd.pid";
pub(crate) const HOSTAPD_BIN_PATH: &str = "/usr/sbin/hostapd";
pub(crate) const HOSTAPD_CONF_PATH: &str = "/tmp/hostapd.conf";
pub(crate) const HOSTAPD_LOG_PATH: &str = "/tmp/hostapd.log";
pub(crate) const HOSTAPD_CTRL_SOCK_PATH: &str = "/var/run/hostapd/wlan0";
pub(crate) const BUSYBOX_BIN_PATH: &str = "/bin/busybox";
pub(crate) const IW_BIN_PATH: &str = "/usr/bin/iw";
pub(crate) const WIFI_AP_IP_CIDR: &str = "192.168.100.1/24";
pub(crate) const DRIVE_DIAG_PID_PATH: &str = "/run/mzd-init/drive-diag.pid";
pub(crate) const DRIVE_DIAG_FLUSHED_PATH: &str = "/run/mzd-init/drive-diag-flushed";
pub(crate) const FLIGHT_RECORDER_TMP_PATH: &str = "/tmp/mzdd-flight-recorder.txt";
pub(crate) const DRIVE_DIAG_FLUSH_WAIT_MS: u64 = 800;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const USB_BUNDLE_MOUNT_PREFIX: &str = "/run/mzd/usb-bundle";
const MZD_BOOT_BIN: &str = "/bin/mzd-boot";
const MAX_HELPER_STDERR_BYTES: usize = 4096;
#[cfg(target_os = "linux")]
const REBOOT_WATCHDOG_DEV: &str = "/dev/watchdog";
#[cfg(target_os = "linux")]
const REBOOT_WATCHDOG_TIMEOUT_SECS: u32 = 5;
/// Linux `WDIOC_SETTIMEOUT` (`_IOWR('W', 6, int)` = `0xC004_5706` on ARMv7, x86_64, & AArch64).
#[cfg(target_os = "linux")]
const WDIOC_SETTIMEOUT: libc::c_ulong = 0xC004_5706;

/// Run a lifecycle helper binary (`mzd-boot` / `mzd-carrier`), drain stderr with a bounded 4 KiB
/// capture (never blocking the child on pipe backpressure and never discarding errors silently),
/// explicitly reap the child (`child.wait()`), and log loudly on spawn failure or non-zero exit.
pub(crate) fn spawn_and_wait_logged(bin: &str, args: &[String]) -> Result<(), String> {
    if !Path::new(bin).is_file() {
        let msg = format!("lifecycle helper not found: {bin}");
        eprintln!("mzdd: {msg}");
        return Err(msg);
    }
    let mut child = match Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("failed to spawn {bin} {args:?}: {e}");
            eprintln!("mzdd: {msg}");
            return Err(msg);
        }
    };

    let mut stderr_buf = Vec::new();
    let mut stderr_truncated = false;
    if let Some(mut err_pipe) = child.stderr.take() {
        let mut chunk = [0u8; 512];
        loop {
            match err_pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if stderr_buf.len() < MAX_HELPER_STDERR_BYTES {
                        let keep = n.min(MAX_HELPER_STDERR_BYTES - stderr_buf.len());
                        stderr_buf.extend_from_slice(&chunk[..keep]);
                        if keep < n {
                            stderr_truncated = true;
                        }
                    } else {
                        stderr_truncated = true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let raw = String::from_utf8_lossy(&stderr_buf);
            let trimmed = raw.trim();
            let detail = if trimmed.is_empty() {
                "(no stderr)".to_owned()
            } else if stderr_truncated {
                format!("{trimmed} [truncated]")
            } else {
                trimmed.to_owned()
            };
            let msg = format!("helper {bin} {args:?} failed (exit={status}): {detail}");
            eprintln!("mzdd: {msg}");
            Err(msg)
        }
        Err(e) => {
            let msg = format!("wait failed for {bin} {args:?}: {e}");
            eprintln!("mzdd: {msg}");
            Err(msg)
        }
    }
}

pub(crate) fn cmdline_requests_skip_menu(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.skip_menu=1")
}

pub(crate) fn cmdline_has_live_usb(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.live_usb=1")
}

pub(crate) fn build_boot_menu_args(
    stock_backup: &Path,
    installed_name: Option<&str>,
    drm_device: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "menu".to_owned(),
        "--stock-toob".to_owned(),
        stock_backup.to_string_lossy().into_owned(),
    ];
    if let Some(name) = installed_name.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--installed-name".to_owned());
        args.push(name.to_owned());
    }
    if let Some(dev) = drm_device {
        args.push("--drm-device".to_owned());
        args.push(dev.to_string_lossy().into_owned());
    }
    args
}

pub(crate) fn build_usb_try_args(bundle_dir: &str, stock_backup: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "live-usb-boot".to_owned(),
        "--usb-dir".to_owned(),
        bundle_dir.to_owned(),
    ];
    if let Some(backup) = stock_backup {
        args.push("--stock-toob".to_owned());
        args.push(backup.to_string_lossy().into_owned());
    }
    args.push("--cmdline-file".to_owned());
    args.push("/dev/null".to_owned());
    args.push("--no-evdev".to_owned());
    args
}

pub(crate) fn wait_pid_gone(pid: libc::pid_t, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let rc = unsafe { libc::kill(pid, 0) };
        if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Strictly symlink-safe PID-file reader: accepts ONLY regular non-symlink files (bounded to 32 B)
/// containing a positive PID (`> 1` and `!= own_pid`) so `mzdd` can never signal PID 1, a process
/// group (`<= 0`), itself, or follow an attacker/stale symlink.
pub(crate) fn read_pid_file_safe(path: &Path) -> Option<libc::pid_t> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 32];
    let n = f.read(&mut buf).ok()?;
    let s = std::str::from_utf8(&buf[..n]).ok()?.trim();
    let pid: libc::pid_t = s.parse().ok()?;
    let own = unsafe { libc::getpid() };
    if pid <= 1 || pid == own {
        return None;
    }
    Some(pid)
}

/// Returns `true` strictly when `path` exists as a regular non-symlink file.
pub(crate) fn is_regular_non_symlink_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

/// Send `sig` to a daemon identified by a regular non-symlink PID file (`read_pid_file_safe`).
/// Returns `Some(pid)` when `kill(pid, sig)` succeeded, `None` if absent/invalid/already gone.
pub(crate) fn signal_process_from_pidfile(path: &Path, sig: libc::c_int) -> Option<libc::pid_t> {
    let pid = read_pid_file_safe(path)?;
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        Some(pid)
    } else {
        None
    }
}

/// Send `SIGTERM` to a daemon identified by a regular non-symlink PID file (`read_pid_file_safe`).
/// Returns `Some(pid)` when `kill(pid, SIGTERM)` succeeded, `None` if absent/invalid/already gone.
pub(crate) fn stop_process_from_pidfile(path: &Path) -> Option<libc::pid_t> {
    signal_process_from_pidfile(path, libc::SIGTERM)
}

/// Immediately signal `hostapd` (`SIGTERM` -> 802.11 Deauth to connected phones) on ACC-OFF.
pub(crate) fn stop_hostapd_for_acc_off() -> Option<libc::pid_t> {
    stop_process_from_pidfile(Path::new(HOSTAPD_PID_PATH))
}

/// Bring `wlan0` down directly via `SIOCSIFFLAGS` clearing `IFF_UP` (zero shell fork!).
/// Returns `Ok(true)` if `IFF_UP` was cleared, `Ok(false)` if already down or interface absent.
pub(crate) fn bring_wlan0_down_ioctl() -> Result<bool, String> {
    set_iface_up_ioctl("wlan0", false)
}

/// Bring `wlan0` up directly via `SIOCSIFFLAGS` setting `IFF_UP` (zero shell fork!).
/// Returns `Ok(true)` if `IFF_UP` was set, `Ok(false)` if already up or interface absent.
pub(crate) fn bring_wlan0_up_ioctl() -> Result<bool, String> {
    set_iface_up_ioctl("wlan0", true)
}

#[cfg(target_os = "linux")]
fn set_iface_up_ioctl(ifname: &str, up: bool) -> Result<bool, String> {
    if ifname.is_empty() || ifname.len() >= libc::IFNAMSIZ || ifname.contains('\0') {
        return Err(format!("invalid interface name: {ifname:?}"));
    }
    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!(
            "socket(AF_INET, SOCK_DGRAM): {}",
            std::io::Error::last_os_error()
        ));
    }
    let guard = FdGuard(fd);
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, &src) in ifr.ifr_name.iter_mut().zip(ifname.as_bytes().iter()) {
        *dst = src as libc::c_char;
    }
    let grc = unsafe { libc::ioctl(guard.0, libc::SIOCGIFFLAGS as _, &mut ifr) };
    if grc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENODEV) {
            return Ok(false);
        }
        return Err(format!("SIOCGIFFLAGS({ifname}): {err}"));
    }
    let cur_flags = unsafe { ifr.ifr_ifru.ifru_flags };
    let is_up = (cur_flags & (libc::IFF_UP as libc::c_short)) != 0;
    if is_up == up {
        return Ok(false);
    }
    ifr.ifr_ifru.ifru_flags = if up {
        cur_flags | (libc::IFF_UP as libc::c_short)
    } else {
        cur_flags & !(libc::IFF_UP as libc::c_short)
    };
    let src = unsafe { libc::ioctl(guard.0, libc::SIOCSIFFLAGS as _, &mut ifr) };
    if src != 0 {
        let label = if up { "IFF_UP" } else { "~IFF_UP" };
        return Err(format!(
            "SIOCSIFFLAGS({ifname}, {label}): {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
fn set_iface_up_ioctl(_ifname: &str, _up: bool) -> Result<bool, String> {
    Ok(false)
}

fn remove_non_symlink_if_exists(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() && !meta.file_type().is_dir() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Symmetrical Wi-Fi AP recovery after a cancelled ACC-OFF (e.g. Mazda starter crank-sag > 500 ms,
/// ignition OFF->ON within VIP hold window, or late ACC-ON after Stealth Pre-Wake).
///
/// Runs on a short-lived background thread (`mzd-ap-recover`) so `mzdd`'s main reactor loop never
/// stalls on `hostapd` firmware bring-up (~750 ms). Guards against double-bounce OFF->ON->OFF races
/// via `recover_gen`: if a newer ACC-OFF incremented `recover_gen` while `hostapd` was starting,
/// tears the AP back down immediately!
pub(crate) fn spawn_wifi_ap_recovery_after_cancelled_acc_off(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: Arc<AtomicU64>,
    expected_gen: u64,
) -> bool {
    if !is_regular_non_symlink_file(Path::new(HOSTAPD_BIN_PATH))
        || !is_regular_non_symlink_file(Path::new(HOSTAPD_CONF_PATH))
    {
        return false;
    }
    match std::thread::Builder::new()
        .name("mzd-ap-recover".to_owned())
        .spawn(move || {
            recover_wifi_ap_blocking(prev_hostapd_pid, &recover_gen, expected_gen);
        }) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("mzdd: WARNING: failed to spawn mzd-ap-recover thread: {e}");
            false
        }
    }
}

fn recover_wifi_ap_blocking(
    prev_hostapd_pid: Option<libc::pid_t>,
    recover_gen: &AtomicU64,
    expected_gen: u64,
) {
    // 1. Wait briefly for prior `hostapd` SIGTERM exit so nl80211 AP interface & control socket
    //    are completely released before relaunching (bounded 500 ms + SIGKILL fallback).
    if let Some(pid) = prev_hostapd_pid {
        let deadline = Instant::now() + Duration::from_millis(500);
        while !is_pid_gone_or_zombie(pid) && Instant::now() < deadline {
            if recover_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !is_pid_gone_or_zombie(pid) {
            let _ = unsafe { libc::kill(pid, libc::SIGKILL) };
            let kill_deadline = Instant::now() + Duration::from_millis(100);
            while !is_pid_gone_or_zombie(pid) && Instant::now() < kill_deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    if recover_gen.load(Ordering::Acquire) != expected_gen {
        return;
    }
    if !is_regular_non_symlink_file(Path::new(HOSTAPD_BIN_PATH))
        || !is_regular_non_symlink_file(Path::new(HOSTAPD_CONF_PATH))
    {
        return;
    }

    // 2. Clean stale PID/control socket files (non-symlink only) and re-assert IPv6 nodad + IFF_UP.
    remove_non_symlink_if_exists(Path::new(HOSTAPD_PID_PATH));
    remove_non_symlink_if_exists(Path::new(HOSTAPD_CTRL_SOCK_PATH));
    for sysctl in [
        "/proc/sys/net/ipv6/conf/wlan0/dad_transmits",
        "/proc/sys/net/ipv6/conf/wlan0/accept_dad",
    ] {
        if is_regular_non_symlink_file(Path::new(sysctl)) {
            let _ = std::fs::write(sysctl, b"0\n");
        }
    }
    if let Err(e) = bring_wlan0_up_ioctl() {
        eprintln!("mzdd: WARNING: AP recovery failed to raise wlan0 IFF_UP: {e}");
    }

    // 3. Relaunch `hostapd -B` cleanly (reaped via `.status()`, stdout/stderr appended to
    //    non-symlink `/tmp/hostapd.log` or `/dev/null` so background daemon never holds a pipe).
    let open_log = || -> Stdio {
        let log_path = Path::new(HOSTAPD_LOG_PATH);
        let symlink_safe = std::fs::symlink_metadata(log_path)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .unwrap_or(true);
        if symlink_safe {
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
            {
                return Stdio::from(f);
            }
        }
        Stdio::null()
    };
    match Command::new(HOSTAPD_BIN_PATH)
        .args(["-B", "-P", HOSTAPD_PID_PATH, HOSTAPD_CONF_PATH])
        .stdin(Stdio::null())
        .stdout(open_log())
        .stderr(open_log())
        .status()
    {
        Ok(st) if st.success() => {
            // 4. Re-assert static AP IPv4 (`192.168.100.1/24`) & disable power_save on `wlan0`.
            if is_regular_non_symlink_file(Path::new(BUSYBOX_BIN_PATH)) {
                let ip_args = [
                    "ip".to_owned(),
                    "addr".to_owned(),
                    "replace".to_owned(),
                    WIFI_AP_IP_CIDR.to_owned(),
                    "dev".to_owned(),
                    "wlan0".to_owned(),
                ];
                if let Err(e) = spawn_and_wait_logged(BUSYBOX_BIN_PATH, &ip_args) {
                    eprintln!("mzdd: WARNING: AP recovery ip addr replace failed: {e}");
                }
            }
            if is_regular_non_symlink_file(Path::new(IW_BIN_PATH)) {
                let iw_args = [
                    "dev".to_owned(),
                    "wlan0".to_owned(),
                    "set".to_owned(),
                    "power_save".to_owned(),
                    "off".to_owned(),
                ];
                if let Err(e) = spawn_and_wait_logged(IW_BIN_PATH, &iw_args) {
                    eprintln!("mzdd: WARNING: AP recovery wlan0 power_save off failed: {e}");
                }
            }
            eprintln!("mzdd: Wi-Fi AP recovered after cancelled ACC-OFF");
        }
        Ok(st) => {
            eprintln!("mzdd: WARNING: AP recovery hostapd exited non-zero: {st}");
        }
        Err(e) => {
            eprintln!("mzdd: WARNING: AP recovery failed to launch hostapd: {e}");
        }
    }

    // 5. Double-bounce race guard: if ACC dropped OFF *again* while `hostapd -B` was booting,
    //    immediately tear the AP back down so RF stays off!
    if recover_gen.load(Ordering::Acquire) != expected_gen {
        let _ = stop_hostapd_for_acc_off();
        if let Err(e) = bring_wlan0_down_ioctl() {
            eprintln!("mzdd: WARNING: AP double-bounce teardown wlan0 down failed: {e}");
        }
    }
}

/// Atomically dump `mzdd`'s 64 KiB Flight Recorder to tmpfs (`path`) before signaling `drive-diag.sh`
/// `SIGTERM` so `drive-diag.sh`'s fast shutdown path captures the complete final flight trace with
/// ZERO Unix-socket IPC deadlock while `mzdd` waits `<= 800 ms`!
pub(crate) fn dump_flight_recorder_to_tmp(
    flight: &mzdd_core::flight::FlightRecorder,
    path: &Path,
) -> bool {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return false;
        }
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if let Ok(pm) = std::fs::symlink_metadata(parent) {
        if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
            return false;
        }
    } else {
        return false;
    }
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("fr"),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp);
    if std::fs::write(&tmp, flight.dump_text()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Returns `true` if `pid` no longer exists (`ESRCH`) OR is already an exited zombie (`Z`/`X`)
/// awaiting PID 1 `/init` periodic reaping (so `wait_drive_diag_flushed` never spins 800 ms on a
/// finished zombie!).
pub(crate) fn is_pid_gone_or_zombie(pid: libc::pid_t) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // Format: `<pid> (<comm>) <state> ...` — find last `)` in case `<comm>` contains `)`.
            if let Some(after) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start()) {
                if matches!(after.as_bytes().first(), Some(b'Z' | b'X' | b'x')) {
                    return true;
                }
            }
        }
    }
    false
}

/// Signal `drive-diag.sh` (`SIGUSR1`) for a fast NON-EXITING USB flush (clears any stale
/// `flushed_path` first so `wait_drive_diag_flushed` waits strictly for the new flush!). Keeps
/// `drive-diag.sh` alive across cancelled ACC-OFF / starter crank-sag so road-trip logging never dies!
pub(crate) fn signal_drive_diag_for_quiesce(
    pid_path: &Path,
    flushed_path: &Path,
) -> Option<libc::pid_t> {
    remove_non_symlink_if_exists(flushed_path);
    signal_process_from_pidfile(pid_path, libc::SIGUSR1)
}

/// Signal `drive-diag.sh` (`SIGTERM`) for an exiting fast USB shutdown flush (pre-reboot).
/// Clears any stale `flushed_path` first. Returns `Some(pid)` if signaled, `None` if absent.
pub(crate) fn signal_drive_diag_for_shutdown(
    pid_path: &Path,
    flushed_path: &Path,
) -> Option<libc::pid_t> {
    remove_non_symlink_if_exists(flushed_path);
    stop_process_from_pidfile(pid_path)
}

/// Wait up to `timeout_ms` for a previously signaled `drive-diag.sh` to complete its fast flush
/// (marked by regular non-symlink `flushed_path` or process exit/zombie). Returns immediately
/// (`0 ms`) when `pid` is `None`.
pub(crate) fn wait_drive_diag_flushed(
    pid: Option<libc::pid_t>,
    flushed_path: &Path,
    timeout_ms: u64,
) -> bool {
    let Some(dpid) = pid else {
        return true;
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let marker_ready = std::fs::symlink_metadata(flushed_path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file());
        if marker_ready || is_pid_gone_or_zombie(dpid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unescape_proc_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            match &bytes[i + 1..i + 4] {
                b"040" => {
                    out.push(' ');
                    i += 4;
                    continue;
                }
                b"011" => {
                    out.push('\t');
                    i += 4;
                    continue;
                }
                b"012" => {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                b"134" => {
                    out.push('\\');
                    i += 4;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parse `/proc/mounts` and return every mountpoint at or beneath `/run/mzd/usb-bundle`,
/// sorted deepest-first so nested mounts detach cleanly before parent mounts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_usb_bundle_mountpoints(proc_mounts: &str) -> Vec<String> {
    let mut mounts = Vec::new();
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(_dev) = fields.next() else {
            continue;
        };
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let mnt = unescape_proc_mount_path(raw_mnt);
        let trimmed = mnt.trim_end_matches('/');
        if trimmed == USB_BUNDLE_MOUNT_PREFIX
            || trimmed
                .strip_prefix(USB_BUNDLE_MOUNT_PREFIX)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            mounts.push(mnt);
        }
    }
    mounts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    mounts.dedup();
    mounts
}

/// Best-effort lazy detach (`MNT_DETACH`) of all `/run/mzd/usb-bundle/*` mounts right before
/// `libc::reboot()` so mounted FAT32 update/diagnostic USB drives never stall kernel shutdown.
pub(crate) fn detach_unmount_usb_bundles() -> usize {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let Ok(raw) = std::fs::read_to_string("/proc/mounts") else {
            return 0;
        };
        let targets = parse_usb_bundle_mountpoints(&raw);
        let mut detached = 0usize;
        for mp in targets {
            let Ok(c_mp) = CString::new(mp.as_str()) else {
                continue;
            };
            let rc = unsafe { libc::umount2(c_mp.as_ptr(), libc::MNT_DETACH) };
            if rc == 0 {
                detached += 1;
            } else {
                eprintln!(
                    "mzdd: umount2({mp}, MNT_DETACH) before reboot failed: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        detached
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// Best-effort hardware watchdog backstop (`/dev/watchdog`, `imx2-wdt`, `timeout = 5 s`) armed
/// strictly right before `libc::reboot(LINUX_REBOOT_CMD_RESTART)` so i.MX6Q WDOG1 guarantees a
/// clean hardware reset within 5 s even if any kernel shutdown path ever stalls.
#[cfg(target_os = "linux")]
fn arm_hardware_watchdog_backstop(timeout_secs: u32) -> Option<libc::c_int> {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;

    let path = Path::new(REBOOT_WATCHDOG_DEV);
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return None;
    };
    if meta.file_type().is_symlink() || (meta.mode() & libc::S_IFMT) != libc::S_IFCHR {
        eprintln!(
            "mzdd: refusing non-char/symlink watchdog node {}",
            path.display()
        );
        return None;
    }
    let cpath = CString::new(REBOOT_WATCHDOG_DEV).ok()?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        eprintln!(
            "mzdd: watchdog backstop open({REBOOT_WATCHDOG_DEV}) skipped: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    let mut secs = timeout_secs as libc::c_int;
    let rc = unsafe { libc::ioctl(fd, WDIOC_SETTIMEOUT as _, &mut secs) };
    if rc != 0 {
        eprintln!(
            "mzdd: watchdog WDIOC_SETTIMEOUT({timeout_secs}s) failed (keeping default timeout): {}",
            std::io::Error::last_os_error()
        );
    } else {
        eprintln!("mzdd: armed {REBOOT_WATCHDOG_DEV} hardware backstop (timeout={secs}s)");
    }
    Some(fd)
}

#[cfg(target_os = "linux")]
fn disarm_hardware_watchdog_backstop(fd: Option<libc::c_int>) {
    if let Some(fd) = fd {
        let magic = b'V';
        unsafe {
            let _ = libc::write(fd, (&magic as *const u8).cast::<libc::c_void>(), 1);
            libc::close(fd);
        }
    }
}

#[cfg(target_os = "linux")]
const PATH_A_P4_DEV: &str = "/dev/mmcblk0p4";
#[cfg(target_os = "linux")]
const PATH_A_INTENT_MNT: &str = "/run/mzd-boot/p3-intent";
#[cfg(target_os = "linux")]
const PATH_A_P3_BOOTED_MARKER: &str = "/run/mzd-boot/p3-booted";
#[cfg(target_os = "linux")]
const PATH_A_PROBE_MNT: &str = "/run/mzd-boot/p3-probe";
pub(crate) const PATH_A_PERSIST_MNT: &str = "/mnt/p3-persist";
#[cfg(target_os = "linux")]
pub(crate) const PATH_A_PERSIST_ACTIVE_MARKER: &str = "/run/mzd-init/p3-persist-active";
pub(crate) const PATH_A_P4_RW_READY_MARKER: &str = "/run/mzd-init/p4-rw-ready";

/// Pure selector strictly targeting Two-Stage 4-partition `/dev/mmcblk0p4`
/// (`mmcblk0p3` is strictly the 16 MiB kernel-RO Stage 2 partition; legacy 3-part is retired).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const fn select_path_a_data_dev(p4_is_block: bool) -> Option<&'static str> {
    if p4_is_block {
        Some("/dev/mmcblk0p4")
    } else {
        None
    }
}

/// Planned `#38` Stage 1 `MZB1` handoff for a Path A `next-action` request:
/// - `menu` and `boot-stock` write ONLY `MZB1.next_action` on `boot1` (ZERO `p4` remount!).
/// - `confirm-install` and `confirm-restore` write `p4:/mzd-boot/next-action` AND arm
///   `MZB1.next_action = boot-menu` so Stage 1 enters Stage 2 directly on the requested confirm screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Mzb1HandoffPlan {
    pub mzb1_action: &'static str,
    pub write_data_file_action: Option<&'static str>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn plan_mzb1_next_action(action: &str) -> Result<Mzb1HandoffPlan, String> {
    match validate_path_a_next_action(action)? {
        "menu" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: None,
        }),
        "boot-stock" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-stock",
            write_data_file_action: None,
        }),
        "confirm-install" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-install"),
        }),
        "confirm-restore" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-restore"),
        }),
        _ => unreachable!("validate_path_a_next_action covers all 4 actions"),
    }
}

#[cfg(target_os = "linux")]
fn is_non_symlink_block_dev(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
}

#[cfg(target_os = "linux")]
fn resolve_active_path_a_dev() -> Option<&'static str> {
    select_path_a_data_dev(is_non_symlink_block_dev(PATH_A_P4_DEV))
}

#[cfg(target_os = "linux")]
fn is_mzb1_active() -> bool {
    let args = vec!["mzb1".to_owned(), "read".to_owned()];
    spawn_and_wait_logged(MZD_BOOT_BIN, &args).is_ok()
}

/// Parse `/proc/mounts` text and verify whether `mount_point` is currently mounted `ext4` (either
/// `ro` during early async boot promotion or `rw`) from `expected_dev`. Pure cross-platform helper.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn proc_mounts_has_ext4(
    proc_mounts: &str,
    expected_dev: &str,
    mount_point: &str,
) -> bool {
    let target = if mount_point.len() > 1 {
        mount_point.trim_end_matches('/')
    } else {
        mount_point
    };
    if expected_dev.is_empty() || target.is_empty() {
        return false;
    }
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mnt) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let Some(_opts) = fields.next() else {
            continue;
        };
        if dev == expected_dev && mnt == target && fstype == "ext4" {
            return true;
        }
    }
    false
}

/// Parse `/proc/mounts` text and verify whether `mount_point` is currently mounted `ext4` with
/// the `rw` option (exact comma-delimited option token) from `expected_dev`. Pure cross-platform helper.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn proc_mounts_has_ext4_rw(
    proc_mounts: &str,
    expected_dev: &str,
    mount_point: &str,
) -> bool {
    let target = if mount_point.len() > 1 {
        mount_point.trim_end_matches('/')
    } else {
        mount_point
    };
    if expected_dev.is_empty() || target.is_empty() {
        return false;
    }
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mnt) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let Some(opts) = fields.next() else {
            continue;
        };
        if dev == expected_dev
            && mnt == target
            && fstype == "ext4"
            && opts.split(',').any(|o| o == "rw")
        {
            return true;
        }
    }
    false
}

/// True when Path A (`mmcblk0p4` two-stage or legacy `mmcblk0p3`) persistence is currently
/// mounted as `ext4` (either `ro` during early async boot promotion or `rw`) at `/mnt/p3-persist`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_p3_persist_mounted() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mnt_ok = std::fs::symlink_metadata(PATH_A_PERSIST_MNT)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
        if !mnt_ok {
            return false;
        }
        let Some(dev) = resolve_active_path_a_dev() else {
            return false;
        };
        std::fs::read_to_string("/proc/mounts")
            .map(|raw| proc_mounts_has_ext4(&raw, dev, PATH_A_PERSIST_MNT))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when Path A (`mmcblk0p4` two-stage or legacy `mmcblk0p3`) persistence is currently
/// mounted read-write at `/mnt/p3-persist`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_p3_persist_mounted_rw() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mnt_ok = std::fs::symlink_metadata(PATH_A_PERSIST_MNT)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
        if !mnt_ok {
            return false;
        }
        let Some(dev) = resolve_active_path_a_dev() else {
            return false;
        };
        std::fs::read_to_string("/proc/mounts")
            .map(|raw| proc_mounts_has_ext4_rw(&raw, dev, PATH_A_PERSIST_MNT))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when `/init` initialized Path A `mmcblk0p4`/`mmcblk0p3` ext4 persistence
/// (`/run/mzd-init/p3-persist-active` regular non-symlink AND `/mnt/p3-persist` is live ext4,
/// including during the early boot window before background `remount,rw` completes).
pub(crate) fn is_p3_persist_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        let marker_ok = std::fs::symlink_metadata(PATH_A_PERSIST_ACTIVE_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file());
        marker_ok && is_p3_persist_mounted()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when `/init`'s async `p4` RO -> RW promotion has completed and stamped the regular
/// non-symlink `/run/mzd-init/p4-rw-ready` marker (meaning BOTH `/mnt/p3-persist` AND its 4
/// `/var` bind mounts — including `/var/lib/mzd` — have cleared `MNT_READONLY`).
pub(crate) fn is_p3_persist_rw_ready() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::symlink_metadata(PATH_A_P4_RW_READY_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Remount live `/mnt/p3-persist` ext4 superblock read-write (with `commit=1` fallback to default
/// ext4 data), preserving `nosuid,nodev,noexec,noatime,nodiratime` while keeping `/` `MNT_READONLY`.
#[cfg(target_os = "linux")]
pub(crate) fn remount_p3_persist_rw() -> Result<(), String> {
    use std::ffi::CString;
    let cmnt = CString::new(PATH_A_PERSIST_MNT).map_err(|e| e.to_string())?;
    let copt = CString::new("commit=1").map_err(|e| e.to_string())?;
    let flags = libc::MS_REMOUNT
        | libc::MS_NOSUID
        | libc::MS_NODEV
        | libc::MS_NOEXEC
        | libc::MS_NOATIME
        | libc::MS_NODIRATIME;
    // SAFETY: Valid NUL-terminated mountpoint and ext4 option string for MS_REMOUNT.
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            cmnt.as_ptr(),
            std::ptr::null(),
            flags,
            copt.as_ptr().cast::<libc::c_void>(),
        )
    };
    if rc == 0 {
        return Ok(());
    }
    // Retry without `commit=1` in case kernel rejects option on remount.
    // SAFETY: Valid NUL-terminated mountpoint with NULL data for MS_REMOUNT.
    let rc2 = unsafe {
        libc::mount(
            std::ptr::null(),
            cmnt.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc2 == 0 {
        Ok(())
    } else {
        Err(format!(
            "remount {PATH_A_PERSIST_MNT} rw failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// Clean ACC-OFF shutdown quiesce: commits all dirty pages via `syncfs(2)` and remounts
/// `/mnt/p3-persist` (`mmcblk0p4`/`mmcblk0p3` ext4 superblock) strictly `MS_REMOUNT | MS_RDONLY`
/// BEFORE VIP `PowerdownReady`/`PowerHold(false)` so the kernel clears `EXT4_FEATURE_INCOMPAT_RECOVER`
/// and marks `EXT4_VALID_FS=1` on-disk (saving ~1.1 s on the next cold boot!).
///
/// Logs fail-loud diagnostics on error and NEVER blocks or aborts ACC-OFF powerdown.
/// Returns `true` iff `/mnt/p3-persist` was transitioned from RW to RO by this call.
pub(crate) fn quiesce_p3_persist_ro_for_powerdown() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        if !is_p3_persist_mounted_rw() {
            return false;
        }
        let persist_root = Path::new(PATH_A_PERSIST_MNT);
        if let Err(e) = syncfs_dir(persist_root) {
            eprintln!("mzdd: ACC-OFF syncfs {PATH_A_PERSIST_MNT} failed: {e}");
        }
        let Ok(cmnt) = CString::new(PATH_A_PERSIST_MNT) else {
            return false;
        };
        let ro_flags = libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | libc::MS_NOATIME
            | libc::MS_NODIRATIME;
        // SAFETY: Valid NUL-terminated mountpoint path; MS_REMOUNT | MS_RDONLY cleanly flushes
        // JBD2 journal and clears needs_recovery without touching `/` MNT_READONLY.
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                cmnt.as_ptr(),
                std::ptr::null(),
                ro_flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            eprintln!("mzdd: ACC-OFF quiesced {PATH_A_PERSIST_MNT} RO (clean ext4 superblock)");
            true
        } else {
            let err = std::io::Error::last_os_error();
            eprintln!(
                "mzdd: ACC-OFF remount RO {PATH_A_PERSIST_MNT} failed: {err} (continuing powerdown after syncfs)"
            );
            false
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// If ACC returns ON before VIP cuts power after [`quiesce_p3_persist_ro_for_powerdown`],
/// remount `/mnt/p3-persist` back RW so subsequent `hw-prefs.cfg` / BlueZ / CarPlay writes never
/// hit `-EROFS`. Logs loudly on error.
pub(crate) fn resume_p3_persist_rw_after_cancelled_powerdown() -> bool {
    #[cfg(target_os = "linux")]
    {
        if !is_p3_persist_mounted() || is_p3_persist_mounted_rw() {
            return true;
        }
        match remount_p3_persist_rw() {
            Ok(()) => {
                eprintln!("mzdd: ACC-ON resumed {PATH_A_PERSIST_MNT} RW after cancelled powerdown");
                true
            }
            Err(e) => {
                eprintln!("mzdd: ACC-ON failed to resume {PATH_A_PERSIST_MNT} RW: {e}");
                false
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Query available bytes on `/mnt/p3-persist` via `statvfs(2)` for honest `GuestStorageInfo.quota_bytes`.
pub(crate) fn query_p3_persist_avail_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let cpath = CString::new(PATH_A_PERSIST_MNT).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let avail = (st.f_bavail as u64).checked_mul(st.f_frsize as u64);
        avail
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Crash-safe non-symlink directory `fsync` + Linux `syncfs(2)` committing the backing filesystem
/// journal immediately (used for `next-action` handoff and BlueZ pairing durability).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn syncfs_dir(path: &Path) -> std::io::Result<()> {
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-directory or symlink path {}", path.display()),
        ));
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    dir.sync_all()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn path_a_p4_root_has_os_meta(p4_root: &Path) -> bool {
    let mb_dir = p4_root.join("mzd-boot");
    if !std::fs::symlink_metadata(&mb_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return false;
    }
    let os_dir = mb_dir.join("os");
    if !std::fs::symlink_metadata(&os_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return false;
    }
    let meta = os_dir.join("meta.toml");
    std::fs::symlink_metadata(&meta)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

pub(crate) fn path_a_p4_has_os_meta() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let Some(data_dev) = resolve_active_path_a_dev() else {
            return false;
        };
        // Fast 0-ms check when Two-Stage ext4 persistence is live (RO or RW) at `/mnt/p3-persist`.
        if is_p3_persist_mounted() {
            return path_a_p4_root_has_os_meta(Path::new(PATH_A_PERSIST_MNT));
        }
        // Fast 0-ms check when already booted from internal Two-Stage `mmcblk0p4`.
        if std::fs::symlink_metadata(PATH_A_P3_BOOTED_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return true;
        }
        // Two-Stage #38: valid MZB1 v2 on boot1 confirms installed Two-Stage even in Try mode.
        if is_mzb1_active() {
            return true;
        }
        // Live-USB Try mode on a Two-Stage car: briefly mount active data partition strictly
        // read-only to check for `/mzd-boot/os/meta.toml`, then unconditionally unmount.
        let mnt_dir = Path::new(PATH_A_PROBE_MNT);
        if let Some(parent) = mnt_dir.parent() {
            if let Ok(pm) = std::fs::symlink_metadata(parent) {
                if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                    return false;
                }
            } else if std::fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        if let Ok(mm) = std::fs::symlink_metadata(mnt_dir) {
            if mm.file_type().is_symlink() || !mm.file_type().is_dir() {
                return false;
            }
        } else if std::fs::create_dir(mnt_dir).is_err() {
            return false;
        }
        let Ok(cdev) = CString::new(data_dev) else {
            return false;
        };
        let Ok(cmnt) = CString::new(PATH_A_PROBE_MNT) else {
            return false;
        };
        let Ok(cfs) = CString::new("ext4") else {
            return false;
        };
        let ro_flags =
            libc::MS_RDONLY | libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let rc = unsafe {
            libc::mount(
                cdev.as_ptr(),
                cmnt.as_ptr(),
                cfs.as_ptr(),
                ro_flags,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return false;
        }
        struct ProbeMountGuard(CString);
        impl Drop for ProbeMountGuard {
            fn drop(&mut self) {
                unsafe {
                    if libc::umount2(self.0.as_ptr(), 0) != 0 {
                        let _ = libc::umount2(self.0.as_ptr(), libc::MNT_DETACH);
                    }
                }
            }
        }
        let _guard = ProbeMountGuard(cmnt);
        path_a_p4_root_has_os_meta(mnt_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub(crate) fn validate_path_a_next_action(action: &str) -> Result<&'static str, String> {
    match action {
        "menu" => Ok("menu"),
        "confirm-install" => Ok("confirm-install"),
        "confirm-restore" => Ok("confirm-restore"),
        "boot-stock" => Ok("boot-stock"),
        other => Err(format!(
            "unsupported Path A next-action '{other}' (expected menu, confirm-install, confirm-restore, or boot-stock)"
        )),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn write_path_a_next_action_atomic(
    p3_root: &Path,
    action: &str,
) -> Result<PathBuf, String> {
    let valid = validate_path_a_next_action(action)?;
    let mzd_boot_dir = p3_root.join("mzd-boot");
    let dir_meta = std::fs::symlink_metadata(&mzd_boot_dir)
        .map_err(|e| format!("stat {}: {e}", mzd_boot_dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(format!(
            "refusing non-directory or symlink {}",
            mzd_boot_dir.display()
        ));
    }
    let dst = mzd_boot_dir.join("next-action");
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if m.file_type().is_symlink() {
            return Err(format!("refusing symlink target {}", dst.display()));
        }
    }
    let tmp = mzd_boot_dir.join(format!("next-action.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        f.write_all(format!("{valid}\n").as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        ));
    }
    if let Ok(dir_f) = std::fs::File::open(&mzd_boot_dir) {
        let _ = dir_f.sync_all();
    }
    Ok(dst)
}

#[cfg(target_os = "linux")]
fn write_next_action_on_data_partition(data_dev: &str, valid: &str) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::fs::FileTypeExt;

    let dev_meta =
        std::fs::symlink_metadata(data_dev).map_err(|e| format!("stat {data_dev}: {e}"))?;
    if dev_meta.file_type().is_symlink() || !dev_meta.file_type().is_block_device() {
        return Err(format!("{data_dev} is not a non-symlink block device"));
    }

    // Shared-superblock safety: when `/mnt/p3-persist` is already mounted ext4 (RW, or RO during
    // early async boot promotion), promote to RW if needed, write `next-action` directly in-place
    // + `syncfs`, and NEVER issue `MS_REMOUNT | MS_RDONLY` (which would flip `SB_RDONLY` across
    // all live bind-mounted `/var` persist directories).
    if is_p3_persist_mounted() {
        if !is_p3_persist_mounted_rw() {
            remount_p3_persist_rw()?;
        }
        let persist_root = Path::new(PATH_A_PERSIST_MNT);
        if !path_a_p4_root_has_os_meta(persist_root) {
            return Err(format!(
                "live persist mount {PATH_A_PERSIST_MNT} is missing /mzd-boot/os/meta.toml"
            ));
        }
        write_path_a_next_action_atomic(persist_root, valid)?;
        syncfs_dir(persist_root)
            .map_err(|e| format!("syncfs {PATH_A_PERSIST_MNT} after next-action={valid}: {e}"))?;
        return Ok(());
    }

    let mnt_dir = Path::new(PATH_A_INTENT_MNT);
    if let Some(parent) = mnt_dir.parent() {
        if let Ok(pm) = std::fs::symlink_metadata(parent) {
            if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                return Err(format!(
                    "refusing non-directory or symlink {}",
                    parent.display()
                ));
            }
        } else {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    if let Ok(mm) = std::fs::symlink_metadata(mnt_dir) {
        if mm.file_type().is_symlink() || !mm.file_type().is_dir() {
            return Err(format!(
                "refusing non-directory or symlink {}",
                mnt_dir.display()
            ));
        }
    } else {
        std::fs::create_dir(mnt_dir).map_err(|e| format!("create {}: {e}", mnt_dir.display()))?;
    }

    let cdev = CString::new(data_dev).map_err(|e| e.to_string())?;
    let cmnt = CString::new(PATH_A_INTENT_MNT).map_err(|e| e.to_string())?;
    let cfs = CString::new("ext4").map_err(|e| e.to_string())?;
    let base_flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let rw_flags = base_flags | libc::MS_SYNCHRONOUS;
    let ro_flags = base_flags | libc::MS_RDONLY;

    let rc = unsafe {
        libc::mount(
            cdev.as_ptr(),
            cmnt.as_ptr(),
            cfs.as_ptr(),
            rw_flags,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EBUSY) {
            return Err(format!("mount {data_dev} rw: {err}"));
        }
        let ro_rc = unsafe {
            libc::mount(
                cdev.as_ptr(),
                cmnt.as_ptr(),
                cfs.as_ptr(),
                ro_flags,
                std::ptr::null(),
            )
        };
        if ro_rc != 0 {
            let ro_err = std::io::Error::last_os_error();
            return Err(format!("mount {data_dev} ro fallback: {ro_err}"));
        }
        let rem_rc = unsafe {
            libc::mount(
                std::ptr::null(),
                cmnt.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT | rw_flags,
                std::ptr::null(),
            )
        };
        if rem_rc != 0 {
            let rem_err = std::io::Error::last_os_error();
            unsafe {
                let _ = libc::umount2(cmnt.as_ptr(), 0);
            }
            return Err(format!("remount {PATH_A_INTENT_MNT} rw: {rem_err}"));
        }
    }

    struct P3IntentMountGuard {
        cmnt: CString,
        ro_remount_flags: libc::c_ulong,
    }
    impl Drop for P3IntentMountGuard {
        fn drop(&mut self) {
            unsafe {
                libc::sync();
                let _ = libc::mount(
                    std::ptr::null(),
                    self.cmnt.as_ptr(),
                    std::ptr::null(),
                    self.ro_remount_flags,
                    std::ptr::null(),
                );
                libc::sync();
                if libc::umount2(self.cmnt.as_ptr(), 0) != 0 {
                    let _ = libc::umount2(self.cmnt.as_ptr(), libc::MNT_DETACH);
                }
            }
        }
    }

    let guard = P3IntentMountGuard {
        cmnt,
        ro_remount_flags: libc::MS_REMOUNT | ro_flags | libc::MS_SYNCHRONOUS,
    };

    write_path_a_next_action_atomic(mnt_dir, valid)?;
    drop(guard);
    Ok(())
}

#[cfg(target_os = "linux")]
fn request_path_a_next_action<F: FnMut()>(
    action: &str,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) -> Result<(), String> {
    let valid = validate_path_a_next_action(action)?;
    let data_dev = resolve_active_path_a_dev()
        .ok_or_else(|| format!("Two-Stage data partition {PATH_A_P4_DEV} is not present"))?;

    // Two-Stage #38 Stage 1 path: requires valid MZB1 on boot1. Uses atomic `mzd-boot mzb1
    // set-next-action` (ZERO p4 remount for `menu` & `boot-stock`; writes `p4/mzd-boot/next-action`
    // + arms `MZB1.next_action = boot-menu` for `confirm-install` / `confirm-restore`).
    if !is_mzb1_active() {
        return Err(
            "MZB1 control block on /dev/mmcblk0boot1 is missing or invalid (legacy non-MZB1 handoff retired)"
                .to_owned(),
        );
    }
    let plan = plan_mzb1_next_action(valid)?;
    if let Some(file_action) = plan.write_data_file_action {
        write_next_action_on_data_partition(data_dev, file_action)?;
    }
    let args = vec![
        "mzb1".to_owned(),
        "set-next-action".to_owned(),
        "--action".to_owned(),
        plan.mzb1_action.to_owned(),
    ];
    spawn_and_wait_logged(MZD_BOOT_BIN, &args)?;
    eprintln!(
        "mzdd: armed MZB1 next-action={} (file_action={:?}); flushing diag, sleeping LVDS and rebooting into Stage 1",
        plan.mzb1_action, plan.write_data_file_action
    );
    flight.record(
        now_ms,
        "lifecycle",
        &format!(
            "reboot_handoff armed mzb1={} file_action={:?}",
            plan.mzb1_action, plan.write_data_file_action
        ),
    );
    prepare_and_hardware_reboot(valid, flight, now_ms, before_reboot)
}

#[cfg(not(target_os = "linux"))]
fn request_path_a_next_action<F: FnMut()>(
    action: &str,
    _flight: &mut mzdd_core::flight::FlightRecorder,
    _now_ms: u64,
    _before_reboot: F,
) -> Result<(), String> {
    let _ = validate_path_a_next_action(action)?;
    Err("Path A next-action reboot requires Linux".to_owned())
}

pub(crate) fn invoke_boot_menu<F: FnMut()>(
    stock_backup: &Path,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) {
    if path_a_p4_has_os_meta() {
        if let Err(e) = request_path_a_next_action("menu", flight, now_ms, before_reboot) {
            eprintln!("mzdd: Path A boot menu handoff failed (refusing inline fallback): {e}");
            flight.record(
                now_ms,
                "lifecycle",
                &format!("reboot_handoff menu failed ({e})"),
            );
        }
        return;
    }
    if let Some(parent) = Path::new(BOOT_MENU_RAN_MARKER).parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("mzdd: failed to create parent dir for {BOOT_MENU_RAN_MARKER}: {e}");
        }
    }
    if let Err(e) = std::fs::write(BOOT_MENU_RAN_MARKER, b"1\n") {
        eprintln!("mzdd: failed to write {BOOT_MENU_RAN_MARKER}: {e}");
    }
    let installed = detect_installed_os_name();
    let drm_device = std::env::var_os(ENV_DRM_DEVICE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let args = build_boot_menu_args(stock_backup, installed.as_deref(), drm_device.as_deref());
    if let Err(e) = spawn_and_wait_logged(MZD_BOOT_BIN, &args) {
        eprintln!("mzdd: WARNING: inline mzd-boot menu invocation failed: {e}");
        flight.record(
            now_ms,
            "lifecycle",
            &format!("inline mzd-boot menu failed ({e})"),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebootStockPlan {
    PathANextAction,
    LiveUsbHardwareRestart,
    Unavailable,
}

pub(crate) fn choose_reboot_stock_plan(path_a_available: bool, live_usb: bool) -> RebootStockPlan {
    if path_a_available {
        RebootStockPlan::PathANextAction
    } else if live_usb {
        RebootStockPlan::LiveUsbHardwareRestart
    } else {
        RebootStockPlan::Unavailable
    }
}

fn prepare_and_hardware_reboot<F: FnMut()>(
    reason: &str,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    mut before_reboot: F,
) -> Result<(), String> {
    flight.record(
        now_ms,
        "lifecycle",
        &format!("reboot_handoff begin reason={reason}"),
    );
    // 1. Pre-dump final flight recorder into RAM tmpfs & fast-flush `drive-diag.sh` (<= 800 ms,
    //    0 ms when absent/dormant) so zero real-car pre-reboot logs are lost!
    if read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some()
        && !dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH))
    {
        eprintln!(
            "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} before reboot ({reason})"
        );
    }
    let diag_pid = signal_drive_diag_for_shutdown(
        Path::new(DRIVE_DIAG_PID_PATH),
        Path::new(DRIVE_DIAG_FLUSHED_PATH),
    );
    let diag_flushed = wait_drive_diag_flushed(
        diag_pid,
        Path::new(DRIVE_DIAG_FLUSHED_PATH),
        DRIVE_DIAG_FLUSH_WAIT_MS,
    );
    flight.record(
        now_ms,
        "lifecycle",
        &format!("reboot_handoff diag_flushed={diag_flushed} pid={diag_pid:?}"),
    );
    // 2. Detach-unmount any `/run/mzd/usb-bundle/*` mounts so mounted USB sticks cannot hang shutdown.
    let detached = detach_unmount_usb_bundles();
    if detached > 0 {
        flight.record(
            now_ms,
            "lifecycle",
            &format!("reboot_handoff detached_usb_bundles={detached}"),
        );
    }
    // 3. Sleep LVDS (`PWM=0` + 8 ms + `SleepMode 6`) and cleanly join hardware worker threads.
    before_reboot();
    // 4. Clean RO `p4` quiesce + `sync()` + 5 s `/dev/watchdog` backstop + `LINUX_REBOOT_CMD_RESTART`.
    hardware_reboot_restart()
}

fn hardware_reboot_restart() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            libc::sync();
        }
        let _ = quiesce_p3_persist_ro_for_powerdown();
        unsafe {
            libc::sync();
        }
        let wdt_fd = arm_hardware_watchdog_backstop(REBOOT_WATCHDOG_TIMEOUT_SECS);
        let rc = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_RESTART) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            disarm_hardware_watchdog_backstop(wdt_fd);
            return Err(format!("reboot(LINUX_REBOOT_CMD_RESTART) failed: {err}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("hardware reboot requires Linux".to_owned())
    }
}

pub(crate) fn invoke_reboot_stock<F: FnMut()>(
    live_usb: bool,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    mut before_reboot: F,
) {
    let p4_available = path_a_p4_has_os_meta();
    match choose_reboot_stock_plan(p4_available, live_usb) {
        RebootStockPlan::PathANextAction => {
            eprintln!("mzdd: reboot-stock via Two-Stage MZB1 next-action=boot-stock (live_usb={live_usb})");
            flight.record(
                now_ms,
                "lifecycle",
                "reboot-stock: path_a next-action=boot-stock",
            );
            if let Err(e) =
                request_path_a_next_action("boot-stock", flight, now_ms, &mut before_reboot)
            {
                eprintln!("mzdd: Two-Stage next-action=boot-stock failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot-stock: path_a failed ({e})"),
                );
                if live_usb {
                    eprintln!(
                        "mzdd: Two-Stage next-action failed in Live-USB Try mode; sleeping LVDS and issuing hardware restart"
                    );
                    flight.record(
                        now_ms,
                        "lifecycle",
                        "reboot-stock: fallback live_usb hardware restart",
                    );
                    if let Err(re) = prepare_and_hardware_reboot(
                        "live-usb-reboot-stock-fallback",
                        flight,
                        now_ms,
                        &mut before_reboot,
                    ) {
                        eprintln!("mzdd: hardware restart failed: {re}");
                        flight.record(
                            now_ms,
                            "lifecycle",
                            &format!("reboot-stock: hardware restart failed ({re})"),
                        );
                    }
                }
            }
        }
        RebootStockPlan::LiveUsbHardwareRestart => {
            eprintln!(
                "mzdd: reboot-stock via Live-USB Try hardware restart (Bone-Stock /dev/ffx00)"
            );
            flight.record(
                now_ms,
                "lifecycle",
                "reboot-stock: live_usb hardware restart",
            );
            if let Err(e) = prepare_and_hardware_reboot(
                "live-usb-reboot-stock",
                flight,
                now_ms,
                &mut before_reboot,
            ) {
                eprintln!("mzdd: Live-USB reboot-stock hardware restart failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot-stock: live_usb restart failed ({e})"),
                );
            }
        }
        RebootStockPlan::Unavailable => {
            eprintln!(
                "mzdd: reboot-stock unavailable (no Two-Stage /dev/mmcblk0p4 and live_usb=false)"
            );
            flight.record(now_ms, "lifecycle", "reboot-stock: unavailable");
        }
    }
}

pub(crate) fn invoke_uninstall<F: FnMut()>(
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) {
    if path_a_p4_has_os_meta() {
        if let Err(e) = request_path_a_next_action("confirm-restore", flight, now_ms, before_reboot)
        {
            eprintln!(
                "mzdd: Two-Stage restore-factory handoff failed (refusing inline fallback): {e}"
            );
            flight.record(
                now_ms,
                "lifecycle",
                &format!("reboot_handoff confirm-restore failed ({e})"),
            );
        }
        return;
    }
    eprintln!(
        "mzdd: refusing restore-factory — Two-Stage /dev/mmcblk0p4 not installed (legacy Split-TOOB retired)"
    );
}

pub(crate) fn invoke_usb_update<F: FnMut()>(
    req: &UsbUpdateRequest,
    stock_backup: &Path,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
    before_reboot: F,
) {
    if req.bundle.bundle_dir.is_empty() {
        eprintln!(
            "mzdd: WARNING: refusing USB update ({:?}) with empty bundle_dir",
            req.mode
        );
        flight.record(
            now_ms,
            "lifecycle",
            &format!("usb_update {:?} refused (empty bundle_dir)", req.mode),
        );
        return;
    }
    match req.mode {
        UsbUpdateMode::Try => {
            let backup_opt = verify_stock_backup(stock_backup).then_some(stock_backup);
            let args = build_usb_try_args(&req.bundle.bundle_dir, backup_opt);
            if let Err(e) = spawn_and_wait_logged(MZD_BOOT_BIN, &args) {
                eprintln!("mzdd: WARNING: USB Try mzd-boot invocation failed: {e}");
                flight.record(now_ms, "lifecycle", &format!("usb_try failed ({e})"));
            }
        }
        UsbUpdateMode::Install => {
            if path_a_p4_has_os_meta() {
                if let Err(e) =
                    request_path_a_next_action("confirm-install", flight, now_ms, before_reboot)
                {
                    eprintln!(
                        "mzdd: Two-Stage confirm-install handoff failed (refusing inline fallback): {e}"
                    );
                    flight.record(
                        now_ms,
                        "lifecycle",
                        &format!("reboot_handoff confirm-install failed ({e})"),
                    );
                }
                return;
            }
            eprintln!(
                "mzdd: refusing USB Install — Two-Stage /dev/mmcblk0p4 not installed (install from Stock Mazda Connect)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_and_wait_logged_reports_success_missing_and_stderr_failure() {
        // 1. Missing binary fails loudly (never silent Ok).
        let missing = spawn_and_wait_logged("/nonexistent/mzd-helper-missing", &[]);
        assert!(missing.is_err());
        assert!(missing.unwrap_err().contains("not found"));

        // 2. Zero-exit binary succeeds cleanly.
        let ok = spawn_and_wait_logged("/bin/sh", &["-c".to_owned(), "exit 0".to_owned()]);
        assert!(ok.is_ok(), "expected /bin/sh exit 0 Ok, got {ok:?}");

        // 3. Non-zero exit captures stderr + exit status loudly.
        let err = spawn_and_wait_logged(
            "/bin/sh",
            &[
                "-c".to_owned(),
                "echo 'mzd-helper boom detail' >&2; exit 7".to_owned(),
            ],
        )
        .expect_err("non-zero exit must return Err");
        assert!(err.contains("mzd-helper boom detail"), "err={err}");
        assert!(err.contains('7'), "err={err}");

        // 4. Oversized stderr (> 4 KiB) drains cleanly without pipe deadlock and marks truncation.
        let trunc = spawn_and_wait_logged(
            "/bin/sh",
            &[
                "-c".to_owned(),
                "i=0; while [ $i -lt 200 ]; do echo '0123456789abcdef0123456789abcdef' >&2; i=$((i+1)); done; exit 3".to_owned(),
            ],
        )
        .expect_err("oversized stderr non-zero exit must return Err");
        assert!(trunc.contains("[truncated]"), "trunc={trunc}");
    }

    #[test]
    fn lifecycle_cli_builders_match_frozen_mzd_boot_and_carrier_contract() {
        let backup = Path::new("/lib/stock/ffx00-stock.bin");
        assert_eq!(
            build_boot_menu_args(
                backup,
                Some("Greenlight 0.4.0"),
                Some(Path::new("/dev/dri/card1"))
            ),
            vec![
                "menu",
                "--stock-toob",
                "/lib/stock/ffx00-stock.bin",
                "--installed-name",
                "Greenlight 0.4.0",
                "--drm-device",
                "/dev/dri/card1",
            ]
        );
        assert_eq!(
            build_boot_menu_args(backup, None, None),
            vec!["menu", "--stock-toob", "/lib/stock/ffx00-stock.bin"]
        );
        assert!(cmdline_requests_skip_menu(
            "console=ttymxc0,115200 mzd_boot.skip_menu=1 quiet"
        ));
        assert!(!cmdline_requests_skip_menu(
            "console=ttymxc0,115200 mzd_boot.skip_menu=0"
        ));
        assert_eq!(
            build_usb_try_args("/run/mzd/usb-bundle/sda1", Some(backup)),
            vec![
                "live-usb-boot",
                "--usb-dir",
                "/run/mzd/usb-bundle/sda1",
                "--stock-toob",
                "/lib/stock/ffx00-stock.bin",
                "--cmdline-file",
                "/dev/null",
                "--no-evdev",
            ]
        );
        assert_eq!(
            build_usb_try_args("/run/mzd/usb-bundle/sda1", None),
            vec![
                "live-usb-boot",
                "--usb-dir",
                "/run/mzd/usb-bundle/sda1",
                "--cmdline-file",
                "/dev/null",
                "--no-evdev",
            ]
        );
    }

    #[test]
    fn path_a_next_action_validation_and_atomic_write_guards() {
        assert_eq!(validate_path_a_next_action("menu").unwrap(), "menu");
        assert_eq!(
            validate_path_a_next_action("confirm-install").unwrap(),
            "confirm-install"
        );
        assert_eq!(
            validate_path_a_next_action("confirm-restore").unwrap(),
            "confirm-restore"
        );
        assert_eq!(
            validate_path_a_next_action("boot-stock").unwrap(),
            "boot-stock"
        );
        assert!(validate_path_a_next_action("").is_err());
        assert!(validate_path_a_next_action("reboot").is_err());
        assert!(validate_path_a_next_action("confirm-install\n").is_err());
        assert!(validate_path_a_next_action("../menu").is_err());

        let base = std::env::temp_dir().join(format!(
            "mzdd-next-action-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        // Missing `mzd-boot/` dir fails closed (never creates directories on an uninitialized mount)
        assert!(write_path_a_next_action_atomic(&base, "confirm-install").is_err());

        // Valid write creates exact `"confirm-install\n"` atomically with zero leftover temp files
        let mb_dir = base.join("mzd-boot");
        std::fs::create_dir_all(&mb_dir).unwrap();
        let dst = write_path_a_next_action_atomic(&base, "confirm-install").unwrap();
        assert_eq!(dst, mb_dir.join("next-action"));
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "confirm-install\n");
        let entries: Vec<_> = std::fs::read_dir(&mb_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["next-action"]);

        // Overwrite with `"confirm-restore"` and `"boot-stock"` replaces cleanly
        let dst2 = write_path_a_next_action_atomic(&base, "confirm-restore").unwrap();
        assert_eq!(std::fs::read_to_string(&dst2).unwrap(), "confirm-restore\n");
        let dst3 = write_path_a_next_action_atomic(&base, "boot-stock").unwrap();
        assert_eq!(std::fs::read_to_string(&dst3).unwrap(), "boot-stock\n");

        // Symlinked target file fails closed
        #[cfg(unix)]
        {
            let outside = base.join("outside.txt");
            std::fs::write(&outside, b"untouched").unwrap();
            std::fs::remove_file(&dst).unwrap();
            std::os::unix::fs::symlink(&outside, &dst).unwrap();
            assert!(write_path_a_next_action_atomic(&base, "menu").is_err());
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cmdline_live_usb_and_reboot_stock_plan_cover_all_boot_modes() {
        assert!(cmdline_has_live_usb(
            "console=ttymxc1,115200 mzd_boot.live_usb=1 direct_ibc=1"
        ));
        assert!(cmdline_has_live_usb("mzd_boot.live_usb=1"));
        assert!(!cmdline_has_live_usb("mzd_boot.live_usb=0"));
        assert!(!cmdline_has_live_usb("mzd_boot.live_usb=10"));
        assert!(!cmdline_has_live_usb("xmzd_boot.live_usb=1"));
        assert!(!cmdline_has_live_usb(""));

        // Two-Stage p4 takes priority even while running Live-USB Try on an installed car.
        assert_eq!(
            choose_reboot_stock_plan(true, true),
            RebootStockPlan::PathANextAction
        );
        assert_eq!(
            choose_reboot_stock_plan(true, false),
            RebootStockPlan::PathANextAction
        );
        // Bone-Stock car running Live-USB Try (no p4): clean hardware restart.
        assert_eq!(
            choose_reboot_stock_plan(false, true),
            RebootStockPlan::LiveUsbHardwareRestart
        );
        // Neither installed p4 nor Live-USB Try: explicit Unavailable (legacy Split-TOOB retired!).
        assert_eq!(
            choose_reboot_stock_plan(false, false),
            RebootStockPlan::Unavailable
        );

        // `path_a_p4_root_has_os_meta` returns true ONLY for regular non-symlink
        // `mzd-boot/os/meta.toml` (empty/partial p4 partition or symlinked os/ fails closed).
        let base = std::env::temp_dir().join(format!(
            "mzdd-p4-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        let mb = base.join("mzd-boot");
        std::fs::create_dir_all(&mb).unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        // Legacy `boot-state.toml` alone MUST NOT pass!
        std::fs::write(mb.join("boot-state.toml"), b"schema = 1\n").unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        let os_dir = mb.join("os");
        #[cfg(unix)]
        {
            let outside_dir = base.join("outside-os");
            std::fs::create_dir_all(&outside_dir).unwrap();
            std::fs::write(outside_dir.join("meta.toml"), b"schema = 1\n").unwrap();
            std::os::unix::fs::symlink(&outside_dir, &os_dir).unwrap();
            assert!(!path_a_p4_root_has_os_meta(&base));
            std::fs::remove_file(&os_dir).unwrap();
        }
        std::fs::create_dir_all(&os_dir).unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        #[cfg(unix)]
        {
            let target = base.join("outside.toml");
            std::fs::write(&target, b"schema = 1\n").unwrap();
            std::os::unix::fs::symlink(&target, os_dir.join("meta.toml")).unwrap();
            assert!(!path_a_p4_root_has_os_meta(&base));
            std::fs::remove_file(os_dir.join("meta.toml")).unwrap();
        }
        std::fs::write(
            os_dir.join("meta.toml"),
            b"schema = 1\nname = \"Greenlight\"\n",
        )
        .unwrap();
        assert!(path_a_p4_root_has_os_meta(&base));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proc_mounts_has_ext4_rw_and_syncfs_dir_enforce_strict_guards() {
        let sample = "\
/dev/mmcblk0p3 / ext4 ro,noatime,nodiratime 0 0
tmpfs /var tmpfs rw,relatime,size=65536k 0 0
/dev/mmcblk0p3 /mnt/p3-persist ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 /mnt/p3-wrong-dev ext4 rw,nosuid,nodev,noexec,noatime 0 0
/dev/mmcblk0p3 /mnt/p3-ro ext4 ro,nosuid,nodev,noexec,noatime 0 0
/dev/sda1 /mnt/p3-vfat vfat rw,noatime 0 0
";
        // `proc_mounts_has_ext4` matches BOTH RO (early async boot promotion) and RW ext4 mounts
        // while still strictly enforcing exact backing block device + fstype!
        assert!(proc_mounts_has_ext4(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-persist"
        ));
        assert!(proc_mounts_has_ext4(sample, "/dev/mmcblk0p3", "/mnt/p3-ro"));
        assert!(proc_mounts_has_ext4(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-ro/"
        ));
        assert!(!proc_mounts_has_ext4(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-wrong-dev"
        ));
        assert!(!proc_mounts_has_ext4(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-vfat"
        ));
        assert!(!proc_mounts_has_ext4(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/missing"
        ));

        assert!(proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-persist"
        ));
        assert!(proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-persist/"
        ));
        // Wrong backing block device MUST be rejected fail-closed!
        assert!(!proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-wrong-dev"
        ));
        assert!(!proc_mounts_has_ext4_rw(sample, "/dev/mmcblk0p3", "/"));
        assert!(!proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-ro"
        ));
        assert!(!proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/p3-vfat"
        ));
        assert!(!proc_mounts_has_ext4_rw(sample, "/dev/mmcblk0p3", "/var"));
        assert!(!proc_mounts_has_ext4_rw(
            sample,
            "/dev/mmcblk0p3",
            "/mnt/missing"
        ));
        assert!(!proc_mounts_has_ext4_rw(
            "",
            "/dev/mmcblk0p3",
            "/mnt/p3-persist"
        ));
        // Substring option like `erw` or `norw` must NOT falsely match `rw`!
        assert!(!proc_mounts_has_ext4_rw(
            "/dev/mmcblk0p3 /mnt/p3-persist ext4 ro,norw,errors=remount-ro 0 0\n",
            "/dev/mmcblk0p3",
            "/mnt/p3-persist"
        ));

        let base = std::env::temp_dir().join(format!(
            "mzdd-syncfs-dir-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        syncfs_dir(&real).expect("syncfs_dir on regular directory");

        let file_p = base.join("not-a-dir");
        std::fs::write(&file_p, b"x").unwrap();
        assert!(syncfs_dir(&file_p).is_err());

        #[cfg(unix)]
        {
            let link_p = base.join("sym-dir");
            std::os::unix::fs::symlink(&real, &link_p).unwrap();
            assert!(syncfs_dir(&link_p).is_err());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn two_stage_p4_device_selection_and_mzb1_handoff_plan_are_exact() {
        assert_eq!(select_path_a_data_dev(true), Some("/dev/mmcblk0p4"));
        assert_eq!(select_path_a_data_dev(false), None);

        assert_eq!(
            plan_mzb1_next_action("menu").unwrap(),
            Mzb1HandoffPlan {
                mzb1_action: "boot-menu",
                write_data_file_action: None,
            }
        );
        assert_eq!(
            plan_mzb1_next_action("boot-stock").unwrap(),
            Mzb1HandoffPlan {
                mzb1_action: "boot-stock",
                write_data_file_action: None,
            }
        );
        assert_eq!(
            plan_mzb1_next_action("confirm-install").unwrap(),
            Mzb1HandoffPlan {
                mzb1_action: "boot-menu",
                write_data_file_action: Some("confirm-install"),
            }
        );
        assert_eq!(
            plan_mzb1_next_action("confirm-restore").unwrap(),
            Mzb1HandoffPlan {
                mzb1_action: "boot-menu",
                write_data_file_action: Some("confirm-restore"),
            }
        );
        assert!(plan_mzb1_next_action("bogus").is_err());
        assert!(proc_mounts_has_ext4_rw(
            "/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,nosuid,nodev,noexec,noatime,commit=1 0 0\n",
            "/dev/mmcblk0p4",
            "/mnt/p3-persist"
        ));

        // Pre-reboot LVDS sleep hook must NEVER run when next-action validation fails or
        // Two-Stage p4/MZB1 handoff is unavailable (screen stays alive on rejected handoff).
        let mut hook_calls = 0usize;
        let mut flight = mzdd_core::flight::FlightRecorder::default();
        assert!(
            request_path_a_next_action("invalid-action", &mut flight, 500, || hook_calls += 1)
                .is_err()
        );
        assert_eq!(hook_calls, 0);
        invoke_reboot_stock(false, &mut flight, 1_000, || hook_calls += 1);
        assert_eq!(hook_calls, 0);
    }

    #[test]
    fn wave17c_pid_file_usb_mount_parser_flight_dump_and_diag_flush_wait() {
        let base = std::env::temp_dir().join(format!(
            "mzdd-w17c-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        // 1. Symlink-safe PID reader rejects missing, symlink, <= 1, own PID, and garbage.
        assert_eq!(read_pid_file_safe(&base.join("missing.pid")), None);
        let pid_valid = base.join("valid.pid");
        std::fs::write(&pid_valid, b"999999\n").unwrap();
        assert_eq!(read_pid_file_safe(&pid_valid), Some(999_999));

        let pid_one = base.join("one.pid");
        std::fs::write(&pid_one, b"1\n").unwrap();
        assert_eq!(read_pid_file_safe(&pid_one), None);

        let pid_self = base.join("self.pid");
        std::fs::write(&pid_self, format!("{}\n", std::process::id())).unwrap();
        assert_eq!(read_pid_file_safe(&pid_self), None);

        let pid_sym = base.join("sym.pid");
        std::os::unix::fs::symlink(&pid_valid, &pid_sym).unwrap();
        assert_eq!(read_pid_file_safe(&pid_sym), None);

        // 2. `/proc/mounts` USB bundle mountpoint parser filters strictly `/run/mzd/usb-bundle*`,
        //    unescapes `\040`, and sorts deepest-first.
        let sample_mounts = "\
/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime 0 0\n\
/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,noatime 0 0\n\
/dev/sdb1 /run/mzd/usb-bundle/sdb1/sub\\040dir vfat ro 0 0\n\
/dev/sdc1 /run/mzd/usb-bundle-other vfat ro 0 0\n\
/dev/sdd1 /run/mzd/usb-bundle vfat ro 0 0\n";
        assert_eq!(
            parse_usb_bundle_mountpoints(sample_mounts),
            vec![
                "/run/mzd/usb-bundle/sdb1/sub dir".to_owned(),
                "/run/mzd/usb-bundle/sda1".to_owned(),
                "/run/mzd/usb-bundle".to_owned(),
            ]
        );

        // 3. Atomic flight-recorder tmpfs dump writes regular file & rejects symlinks.
        let mut flight = mzdd_core::flight::FlightRecorder::default();
        flight.record(1_234, "lifecycle", "reboot_handoff begin reason=menu");
        let fr_path = base.join("mzdd-flight-recorder.txt");
        assert!(dump_flight_recorder_to_tmp(&flight, &fr_path));
        let fr_txt = std::fs::read_to_string(&fr_path).unwrap();
        assert!(
            fr_txt.contains("reboot_handoff begin reason=menu"),
            "{fr_txt}"
        );
        let fr_sym = base.join("fr-sym.txt");
        std::os::unix::fs::symlink(base.join("fr-target.txt"), &fr_sym).unwrap();
        assert!(!dump_flight_recorder_to_tmp(&flight, &fr_sym));
        assert!(!base.join("fr-target.txt").exists());

        // 4. `signal_drive_diag_for_quiesce` (SIGUSR1) clears stale marker, flushes, & keeps
        //    child ALIVE for road-trip continuity; `signal_drive_diag_for_shutdown` (SIGTERM)
        //    clears stale marker, flushes, & exits cleanly well inside 800 ms!
        let flushed = base.join("drive-diag-flushed");
        assert!(wait_drive_diag_flushed(None, &flushed, 800));
        std::fs::write(&flushed, b"stale\n").unwrap();

        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "stop=0; fl=0; sp=''; \
                 trap 'fl=1; [ -n \"$sp\" ] && kill $sp 2>/dev/null' USR1; \
                 trap 'stop=1; [ -n \"$sp\" ] && kill $sp 2>/dev/null' TERM; \
                 while [ \"$stop\" -eq 0 ]; do \
                   sleep 10 & sp=$!; wait $sp 2>/dev/null || true; sp=''; \
                   if [ \"$fl\" -eq 1 ] && [ \"$stop\" -eq 0 ]; then \
                     fl=0; printf usr1 > \"$1\"; \
                   fi; \
                 done; \
                 printf term > \"$1\"; exit 0",
                "sh",
                flushed.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mock diag child");
        let cpid = child.id() as libc::pid_t;
        let child_pid_file = base.join("child.pid");
        std::fs::write(&child_pid_file, format!("{cpid}\n")).unwrap();
        // Give sh ~40 ms to install traps before SIGUSR1
        std::thread::sleep(Duration::from_millis(40));

        let usr1_pid = signal_drive_diag_for_quiesce(&child_pid_file, &flushed);
        assert_eq!(usr1_pid, Some(cpid));
        let t0 = Instant::now();
        let ok_usr1 = wait_drive_diag_flushed(usr1_pid, &flushed, 800);
        assert!(ok_usr1, "SIGUSR1 quiesce flush must stamp fresh marker");
        assert!(
            t0.elapsed() < Duration::from_millis(700),
            "SIGUSR1 flush wait took {:?}",
            t0.elapsed()
        );
        assert_eq!(std::fs::read_to_string(&flushed).unwrap(), "usr1");
        assert!(
            !is_pid_gone_or_zombie(cpid),
            "drive-diag child must STAY ALIVE across SIGUSR1 cancelled ACC-OFF!"
        );

        let term_pid = signal_drive_diag_for_shutdown(&child_pid_file, &flushed);
        assert_eq!(term_pid, Some(cpid));
        let t1 = Instant::now();
        let ok_term = wait_drive_diag_flushed(term_pid, &flushed, 800);
        let _ = child.wait();
        assert!(ok_term, "SIGTERM shutdown flush must observe exit/marker");
        assert!(
            t1.elapsed() < Duration::from_millis(700),
            "SIGTERM flush wait took {:?}",
            t1.elapsed()
        );
        assert_eq!(std::fs::read_to_string(&flushed).unwrap(), "term");

        let _ = std::fs::remove_dir_all(&base);
    }
}
