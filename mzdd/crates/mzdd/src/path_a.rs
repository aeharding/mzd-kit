// SPDX-License-Identifier: GPL-3.0-or-later
//! Path A (`mmcblk0p3:/mzd-boot/next-action`) and legacy Split-TOOB lifecycle handoff helpers:
//! boot menu, reboot-to-stock, factory restore, USB Try/Install, and bounded-stderr helper reaping.

use crate::boot_prompt::detect_installed_os_name;
use crate::usb_probe::{stage_spliced_install_kernel, StagedInstallBundle, VerifiedUsbBundle};
use mzd_protocol::{UsbUpdateMode, ENV_DRM_DEVICE};
use mzdd_core::engine::UsbUpdateRequest;
use mzdd_core::power::verify_stock_backup;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const BOOT_MENU_RAN_MARKER: &str = "/run/mzd-boot/menu-ran";
const MZD_BOOT_BIN: &str = "/bin/mzd-boot";
const MZD_CARRIER_BIN: &str = "/bin/mzd-carrier";
const OPTION_A2_BIN: &str = "/bin/option-a2-ffx00";
const INSTALL_STAGE_DIR: &str = "/tmp";
const MAX_HELPER_STDERR_BYTES: usize = 4096;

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

pub(crate) fn build_uninstall_args(
    stock_backup: &Path,
    installed_name: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "kexec-stock".to_owned(),
        "--ffx00-image".to_owned(),
        stock_backup.to_string_lossy().into_owned(),
        "--flash-helper-action".to_owned(),
        "uninstall".to_owned(),
        "--restore-erased-fill".to_owned(),
        "--scrub-boot1".to_owned(),
        "--option-a2-bin".to_owned(),
        OPTION_A2_BIN.to_owned(),
    ];
    if let Some(name) = installed_name.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--os-name".to_owned());
        args.push(name.to_owned());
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

pub(crate) fn build_usb_install_args(
    staged: &StagedInstallBundle,
    stock_backup: &Path,
) -> Vec<String> {
    let mut args = vec![
        "kexec-stock".to_owned(),
        "--ffx00-image".to_owned(),
        stock_backup.to_string_lossy().into_owned(),
        "--flash-helper-action".to_owned(),
        "update".to_owned(),
        "--option-a2-bin".to_owned(),
        OPTION_A2_BIN.to_owned(),
        "--kernel".to_owned(),
        staged.kernel_guard.0.to_string_lossy().into_owned(),
        "--expected-kernel-sha256".to_owned(),
        staged.kernel_sha256.clone(),
    ];
    if let Some((ref initramfs_path, ref sha)) = staged.initramfs {
        args.push("--initramfs".to_owned());
        args.push(initramfs_path.to_string_lossy().into_owned());
        args.push("--expected-initramfs-sha256".to_owned());
        args.push(sha.clone());
    }
    if let Some(ref cmdline) = staged.cmdline {
        args.push("--cmdline".to_owned());
        args.push(cmdline.clone());
    }
    if !staged.display_name.is_empty() {
        args.push("--os-name".to_owned());
        args.push(staged.display_name.clone());
    }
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

#[cfg(target_os = "linux")]
const PATH_A_P4_DEV: &str = "/dev/mmcblk0p4";
#[cfg(target_os = "linux")]
const PATH_A_P3_DEV: &str = "/dev/mmcblk0p3";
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

/// Pure selector preferring two-stage 4-partition `/dev/mmcblk0p4` over legacy `/dev/mmcblk0p3`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const fn select_path_a_data_dev(
    p4_is_block: bool,
    p3_is_block: bool,
) -> Option<&'static str> {
    if p4_is_block {
        Some("/dev/mmcblk0p4")
    } else if p3_is_block {
        Some("/dev/mmcblk0p3")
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
    select_path_a_data_dev(
        is_non_symlink_block_dev(PATH_A_P4_DEV),
        is_non_symlink_block_dev(PATH_A_P3_DEV),
    )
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
pub(crate) fn path_a_p3_root_has_boot_state(p3_root: &Path) -> bool {
    let mb_dir = p3_root.join("mzd-boot");
    if !std::fs::symlink_metadata(&mb_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return false;
    }
    let bs = mb_dir.join("boot-state.toml");
    std::fs::symlink_metadata(&bs)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

pub(crate) fn path_a_p3_has_boot_state() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let Some(data_dev) = resolve_active_path_a_dev() else {
            return false;
        };
        // Fast 0-ms check when Path A ext4 persistence is live (RO or RW) at `/mnt/p3-persist`.
        if is_p3_persist_mounted() {
            return path_a_p3_root_has_boot_state(Path::new(PATH_A_PERSIST_MNT));
        }
        // Fast 0-ms check when already booted from internal Path A `mmcblk0p4`/`mmcblk0p3`.
        if std::fs::symlink_metadata(PATH_A_P3_BOOTED_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return true;
        }
        // Two-Stage #38: valid MZB1 on boot1 confirms installed Path A / Stage 1 even in Try mode.
        if is_mzb1_active() {
            return true;
        }
        // Live-USB Try mode on a Path A car: briefly mount active data partition strictly read-only
        // to check for `/mzd-boot/boot-state.toml`, then unconditionally unmount.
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
        path_a_p3_root_has_boot_state(mnt_dir)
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
        if !path_a_p3_root_has_boot_state(persist_root) {
            return Err(format!(
                "live persist mount {PATH_A_PERSIST_MNT} is missing /mzd-boot/boot-state.toml"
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
fn request_path_a_next_action(action: &str) -> Result<(), String> {
    let valid = validate_path_a_next_action(action)?;
    let data_dev = resolve_active_path_a_dev().ok_or_else(|| {
        format!("neither {PATH_A_P4_DEV} nor {PATH_A_P3_DEV} block device is present")
    })?;

    // Two-Stage #38 Stage 1 path: when MZB1 is valid on boot1, use atomic `mzd-boot mzb1
    // set-next-action` (ZERO p4 remount for `menu` & `boot-stock`; writes `p4/mzd-boot/next-action`
    // + arms `MZB1.next_action = boot-menu` for `confirm-install` / `confirm-restore`).
    if is_mzb1_active() {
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
            "mzdd: armed MZB1 next-action={} (file_action={:?}); rebooting into Stage 1",
            plan.mzb1_action, plan.write_data_file_action
        );
        return hardware_reboot_restart();
    }

    // Legacy 3-partition Path A fallback (pre-Two-Stage installs without MZB1).
    write_next_action_on_data_partition(data_dev, valid)?;
    eprintln!(
        "mzdd: wrote /mzd-boot/next-action={valid} on {data_dev}; rebooting into standalone mzd-boot"
    );
    hardware_reboot_restart()
}

#[cfg(not(target_os = "linux"))]
fn request_path_a_next_action(action: &str) -> Result<(), String> {
    let _ = validate_path_a_next_action(action)?;
    Err("Path A next-action reboot requires Linux".to_owned())
}

pub(crate) fn invoke_boot_menu(stock_backup: &Path) {
    if path_a_p3_has_boot_state() {
        if let Err(e) = request_path_a_next_action("menu") {
            eprintln!("mzdd: Path A boot menu handoff failed (refusing inline fallback): {e}");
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
    let _ = spawn_and_wait_logged(MZD_BOOT_BIN, &args);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebootStockPlan {
    PathANextAction,
    LiveUsbHardwareRestart,
    LegacySplitToob,
    Unavailable,
}

pub(crate) fn choose_reboot_stock_plan(
    path_a_available: bool,
    live_usb: bool,
    stock_backup_ok: bool,
) -> RebootStockPlan {
    if path_a_available {
        RebootStockPlan::PathANextAction
    } else if live_usb {
        RebootStockPlan::LiveUsbHardwareRestart
    } else if stock_backup_ok {
        RebootStockPlan::LegacySplitToob
    } else {
        RebootStockPlan::Unavailable
    }
}

fn hardware_reboot_restart() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            libc::sync();
            let rc = libc::reboot(libc::LINUX_REBOOT_CMD_RESTART);
            if rc != 0 {
                return Err(format!(
                    "reboot(LINUX_REBOOT_CMD_RESTART) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("hardware reboot requires Linux".to_owned())
    }
}

pub(crate) fn invoke_reboot_stock(
    stock_backup: &Path,
    live_usb: bool,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
) {
    let p3_available = path_a_p3_has_boot_state();
    let stock_ok = verify_stock_backup(stock_backup);
    match choose_reboot_stock_plan(p3_available, live_usb, stock_ok) {
        RebootStockPlan::PathANextAction => {
            eprintln!("mzdd: reboot-stock via Path A next-action=boot-stock (live_usb={live_usb})");
            flight.record(
                now_ms,
                "lifecycle",
                "reboot-stock: path_a next-action=boot-stock",
            );
            match request_path_a_next_action("boot-stock") {
                Ok(()) => {}
                Err(e) => {
                    eprintln!("mzdd: Path A next-action=boot-stock failed: {e}");
                    flight.record(
                        now_ms,
                        "lifecycle",
                        &format!("reboot-stock: path_a failed ({e})"),
                    );
                    if stock_ok {
                        eprintln!(
                            "mzdd: falling back to mzd-boot reboot-stock --stock-toob {}",
                            stock_backup.display()
                        );
                        flight.record(now_ms, "lifecycle", "reboot-stock: fallback mzd-boot");
                        let args = vec![
                            "reboot-stock".to_owned(),
                            "--stock-toob".to_owned(),
                            stock_backup.to_string_lossy().into_owned(),
                        ];
                        if let Err(err) = spawn_and_wait_logged(MZD_BOOT_BIN, &args) {
                            flight.record(now_ms, "lifecycle", &err);
                        }
                        return;
                    }
                    if live_usb {
                        eprintln!(
                            "mzdd: Path A next-action failed in Live-USB Try mode; issuing hardware restart"
                        );
                        flight.record(
                            now_ms,
                            "lifecycle",
                            "reboot-stock: fallback live_usb hardware restart",
                        );
                        if let Err(re) = hardware_reboot_restart() {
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
            if let Err(e) = hardware_reboot_restart() {
                eprintln!("mzdd: Live-USB reboot-stock hardware restart failed: {e}");
                flight.record(
                    now_ms,
                    "lifecycle",
                    &format!("reboot-stock: live_usb restart failed ({e})"),
                );
            }
        }
        RebootStockPlan::LegacySplitToob => {
            eprintln!(
                "mzdd: reboot-stock via legacy Split-TOOB mzd-boot reboot-stock --stock-toob {}",
                stock_backup.display()
            );
            flight.record(now_ms, "lifecycle", "reboot-stock: legacy split-toob");
            let args = vec![
                "reboot-stock".to_owned(),
                "--stock-toob".to_owned(),
                stock_backup.to_string_lossy().into_owned(),
            ];
            if let Err(err) = spawn_and_wait_logged(MZD_BOOT_BIN, &args) {
                flight.record(now_ms, "lifecycle", &err);
            }
        }
        RebootStockPlan::Unavailable => {
            eprintln!(
                "mzdd: reboot-stock unavailable (no Path A p3, live_usb=false, unverified stock backup {})",
                stock_backup.display()
            );
            flight.record(now_ms, "lifecycle", "reboot-stock: unavailable");
        }
    }
}

pub(crate) fn invoke_uninstall(stock_backup: &Path) {
    if path_a_p3_has_boot_state() {
        if let Err(e) = request_path_a_next_action("confirm-restore") {
            eprintln!(
                "mzdd: Path A restore-factory handoff failed (refusing inline fallback): {e}"
            );
        }
        return;
    }
    if !verify_stock_backup(stock_backup) {
        eprintln!(
            "mzdd: refusing legacy uninstall — stock backup {} failed verification",
            stock_backup.display()
        );
        return;
    }
    let installed = detect_installed_os_name();
    let args = build_uninstall_args(stock_backup, installed.as_deref());
    let _ = spawn_and_wait_logged(MZD_CARRIER_BIN, &args);
}

pub(crate) fn invoke_usb_update(
    req: &UsbUpdateRequest,
    active_verified: Option<&VerifiedUsbBundle>,
    stock_backup: &Path,
) {
    if req.bundle.bundle_dir.is_empty() {
        return;
    }
    match req.mode {
        UsbUpdateMode::Try => {
            let backup_opt = verify_stock_backup(stock_backup).then_some(stock_backup);
            let args = build_usb_try_args(&req.bundle.bundle_dir, backup_opt);
            let _ = spawn_and_wait_logged(MZD_BOOT_BIN, &args);
        }
        UsbUpdateMode::Install => {
            if path_a_p3_has_boot_state() {
                if let Err(e) = request_path_a_next_action("confirm-install") {
                    eprintln!(
                        "mzdd: Path A confirm-install handoff failed (refusing inline fallback): {e}"
                    );
                }
                return;
            }
            if !verify_stock_backup(stock_backup) {
                eprintln!(
                    "mzdd: refusing legacy USB Install — stock backup {} failed verification",
                    stock_backup.display()
                );
                return;
            }
            let expected_ir_sha = active_verified
                .filter(|v| {
                    v.info.bundle_dir == req.bundle.bundle_dir && v.info.sha256 == req.bundle.sha256
                })
                .and_then(|v| v.install_initramfs_sha256());
            let staged = match stage_spliced_install_kernel(
                Path::new(MZD_BOOT_BIN),
                &req.bundle,
                expected_ir_sha,
                Path::new(INSTALL_STAGE_DIR),
            ) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("mzdd: refusing USB Install — {e}");
                    return;
                }
            };
            let args = build_usb_install_args(&staged, stock_backup);
            let _ = spawn_and_wait_logged(MZD_CARRIER_BIN, &args);
            drop(staged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb_probe;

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
            build_uninstall_args(backup, Some("Greenlight 0.4.0")),
            vec![
                "kexec-stock",
                "--ffx00-image",
                "/lib/stock/ffx00-stock.bin",
                "--flash-helper-action",
                "uninstall",
                "--restore-erased-fill",
                "--scrub-boot1",
                "--option-a2-bin",
                "/bin/option-a2-ffx00",
                "--os-name",
                "Greenlight 0.4.0",
            ]
        );
        assert_eq!(
            build_uninstall_args(backup, None),
            vec![
                "kexec-stock",
                "--ffx00-image",
                "/lib/stock/ffx00-stock.bin",
                "--flash-helper-action",
                "uninstall",
                "--restore-erased-fill",
                "--scrub-boot1",
                "--option-a2-bin",
                "/bin/option-a2-ffx00",
            ]
        );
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

        let sha_k = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let sha_i = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let staged = StagedInstallBundle {
            kernel_guard: usb_probe::TempFileGuard(PathBuf::from(
                "/tmp/mzd-install-kernel-test-nonexistent.dtb",
            )),
            kernel_sha256: sha_k.to_owned(),
            initramfs: Some((
                PathBuf::from("/run/mzd/usb-bundle/sda1/boot/initramfs.cpio.zst"),
                sha_i.to_owned(),
            )),
            cmdline: Some("console=ttymxc0,115200".to_owned()),
            display_name: "Greenlight 0.5.0".to_owned(),
        };
        assert_eq!(
            build_usb_install_args(&staged, backup),
            vec![
                "kexec-stock",
                "--ffx00-image",
                "/lib/stock/ffx00-stock.bin",
                "--flash-helper-action",
                "update",
                "--option-a2-bin",
                "/bin/option-a2-ffx00",
                "--kernel",
                "/tmp/mzd-install-kernel-test-nonexistent.dtb",
                "--expected-kernel-sha256",
                sha_k,
                "--initramfs",
                "/run/mzd/usb-bundle/sda1/boot/initramfs.cpio.zst",
                "--expected-initramfs-sha256",
                sha_i,
                "--cmdline",
                "console=ttymxc0,115200",
                "--os-name",
                "Greenlight 0.5.0",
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

        // Path A p3 takes priority even while running Live-USB Try on a Path A car.
        assert_eq!(
            choose_reboot_stock_plan(true, true, false),
            RebootStockPlan::PathANextAction
        );
        assert_eq!(
            choose_reboot_stock_plan(true, false, true),
            RebootStockPlan::PathANextAction
        );
        // Bone-Stock car running Live-USB Try (no p3, no stock backup): clean hardware restart.
        assert_eq!(
            choose_reboot_stock_plan(false, true, false),
            RebootStockPlan::LiveUsbHardwareRestart
        );
        // Legacy Split-TOOB (no p3, not live_usb, verified stock backup): mzd-boot reboot-stock.
        assert_eq!(
            choose_reboot_stock_plan(false, false, true),
            RebootStockPlan::LegacySplitToob
        );
        // None available: explicit Unavailable (never silent Ok).
        assert_eq!(
            choose_reboot_stock_plan(false, false, false),
            RebootStockPlan::Unavailable
        );

        // `path_a_p3_root_has_boot_state` returns true ONLY for regular non-symlink
        // `mzd-boot/boot-state.toml` (empty/partial p3 partition fails closed).
        let base = std::env::temp_dir().join(format!(
            "mzdd-p3-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        assert!(!path_a_p3_root_has_boot_state(&base));
        let mb = base.join("mzd-boot");
        std::fs::create_dir_all(&mb).unwrap();
        assert!(!path_a_p3_root_has_boot_state(&base));
        #[cfg(unix)]
        {
            let target = base.join("outside.toml");
            std::fs::write(&target, b"schema = 1\n").unwrap();
            std::os::unix::fs::symlink(&target, mb.join("boot-state.toml")).unwrap();
            assert!(!path_a_p3_root_has_boot_state(&base));
            std::fs::remove_file(mb.join("boot-state.toml")).unwrap();
        }
        std::fs::write(mb.join("boot-state.toml"), b"schema = 1\n").unwrap();
        assert!(path_a_p3_root_has_boot_state(&base));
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
        assert_eq!(select_path_a_data_dev(true, true), Some("/dev/mmcblk0p4"));
        assert_eq!(select_path_a_data_dev(true, false), Some("/dev/mmcblk0p4"));
        assert_eq!(select_path_a_data_dev(false, true), Some("/dev/mmcblk0p3"));
        assert_eq!(select_path_a_data_dev(false, false), None);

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
    }
}
