// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdd` — Lean ARMv7 Mazda Connect Gen-1 Hardware & Safety Daemon.
//!
//! Startup order (`< 20 ms`, target `< 5 ms`):
//! 1. Synchronously probe `GPIO43` (`DI_VIP_SHIFTR`) + `GPIO106` (`DI_ACC_SENSE`) + stock backup.
//! 2. Immediately create & map `/run/mzd/state.shm` (`MZDS` 64 B seqlock, `0640`) and bind
//!    `/run/mzd/input.sock` (`0660`, 16 B binary) + `/run/mzd/hal.sock` (`0660`, binary C-ABI + TLV)
//!    BEFORE VIP SPI or LVDS UART1 settle.
//! 3. Spawn background hardware threads (`mzd-rev-gpio` zero-alloc `pread`, `mzd-vip` SPI +
//!    `400 ms DO_WDI` + cold-boot handshake + `5 s` ATOD battery poll `0x0080 [0x03]`, `mzd-lvds`
//!    100 Hz RT UART1, `mzd-alsa` coalescing worker, `mzd-rds` UART5 RS-485, dormant
//!    `mzd-drm-failover`) waking the persistent 1-syscall `epoll` reactor via `eventfd`.
//! 4. `0x0F00 CmdSimInject` ALWAYS fails closed with `AckStatus::Unsupported`.

mod bluez_dbus;
mod boot_prompt;
mod bt_worker;
mod drm_failover;
mod inbox;
mod path_a;
mod usb_probe;
mod workers;

use boot_prompt::BootPromptHost;
use bt_worker::resolve_bt_adapter_name;
use drm_failover::{CamDemandDriver, DrmFailoverController};
#[cfg(target_os = "linux")]
use inbox::push_hw_event;
use inbox::{should_log_drop, HwEvent, PriorityHwInbox, VIP_TX_QUEUE_CAP};
use mzd_hal_mazda_gen1::vip::{
    encode_hw_command, format_hw_command_wire_hex, VipLinkState, VipMessage,
};
use mzd_hal_mazda_gen1::vip_capture::{
    VipCaptureConfig, VipUnthrottledFilter, DEFAULT_VIP_CAPTURE_MAX_BYTES,
    DEFAULT_VIP_CAPTURE_THROTTLE_MS,
};
use mzd_protocol::{
    runtime_dir, GuestStorageBacking, VehicleRegion, CAM_SHM_FILE, ENV_GUEST_DIR, MAX_POWER_HOLD_MS,
};
use mzdd_core::engine::{BootPromptOutcome, DrmFailoverMode, EngineConfig, MzdCoreEngine};
use mzdd_core::power::{
    verify_stock_backup, PowerConfig, DEFAULT_STOCK_BACKUP_PATH, PREWAKE_DEFAULT_HOLD_MS,
};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer};
use mzdd_core::tuner::OemBusTxPolicy;
use path_a::{
    bring_wlan0_down_ioctl, cmdline_has_live_usb, cmdline_requests_skip_menu,
    dump_flight_recorder_to_tmp, invoke_boot_menu, invoke_reboot_stock, invoke_uninstall,
    invoke_usb_update, is_p3_persist_active, is_p3_persist_rw_ready, path_a_p4_has_os_meta,
    query_p3_persist_avail_bytes, quiesce_p3_persist_ro_for_powerdown, read_pid_file_safe,
    resume_p3_persist_rw_after_cancelled_powerdown, signal_drive_diag_for_quiesce,
    spawn_wifi_ap_recovery_after_cancelled_acc_off, stop_hostapd_for_acc_off,
    wait_drive_diag_flushed, wait_pid_gone, BOOT_MENU_RAN_MARKER, DRIVE_DIAG_FLUSHED_PATH,
    DRIVE_DIAG_FLUSH_WAIT_MS, DRIVE_DIAG_PID_PATH, FLIGHT_RECORDER_TMP_PATH,
    PATH_A_P4_RW_READY_MARKER, PATH_A_PERSIST_MNT,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use workers::{spawn_linux_workers, LinuxWorkerArgs};

const RUNTIME_STOCK_BACKUP_FALLBACK: &str = "/run/mzd-boot/ffx00-stock.bin";
const P3_GUEST_QUOTA_CAP_BYTES: u64 = 256 * 1024 * 1024;
const P3_GUEST_QUOTA_FALLBACK_BYTES: u64 = 64 * 1024 * 1024;

/// System side-effect seam for [`PowerTeardownController`] so ACC-OFF teardown, final powerdown,
/// and cancelled-ACC-OFF / starter-crank-sag recovery symmetry are exhaustively unit-tested.
trait PowerTeardownOps {
    fn stop_hostapd(&mut self) -> Option<libc::pid_t>;
    fn bring_wlan0_down(&mut self) -> Result<bool, String>;
    fn recover_wifi_ap_async(
        &mut self,
        prev_hostapd_pid: Option<libc::pid_t>,
        recover_gen: Arc<AtomicU64>,
        expected_gen: u64,
    ) -> bool;
    fn has_drive_diag_pid(&mut self) -> bool;
    fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool;
    fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t>;
    fn wait_drive_diag_flushed(&mut self, pid: Option<libc::pid_t>) -> bool;
    fn quiesce_p3_persist_ro(&mut self) -> bool;
    fn resume_p3_persist_rw(&mut self) -> bool;
}

struct RealPowerTeardownOps;

impl PowerTeardownOps for RealPowerTeardownOps {
    fn stop_hostapd(&mut self) -> Option<libc::pid_t> {
        stop_hostapd_for_acc_off()
    }

    fn bring_wlan0_down(&mut self) -> Result<bool, String> {
        bring_wlan0_down_ioctl()
    }

    fn recover_wifi_ap_async(
        &mut self,
        prev_hostapd_pid: Option<libc::pid_t>,
        recover_gen: Arc<AtomicU64>,
        expected_gen: u64,
    ) -> bool {
        spawn_wifi_ap_recovery_after_cancelled_acc_off(prev_hostapd_pid, recover_gen, expected_gen)
    }

    fn has_drive_diag_pid(&mut self) -> bool {
        read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some()
    }

    fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool {
        dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH))
    }

    fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t> {
        signal_drive_diag_for_quiesce(
            Path::new(DRIVE_DIAG_PID_PATH),
            Path::new(DRIVE_DIAG_FLUSHED_PATH),
        )
    }

    fn wait_drive_diag_flushed(&mut self, pid: Option<libc::pid_t>) -> bool {
        wait_drive_diag_flushed(
            pid,
            Path::new(DRIVE_DIAG_FLUSHED_PATH),
            DRIVE_DIAG_FLUSH_WAIT_MS,
        )
    }

    fn quiesce_p3_persist_ro(&mut self) -> bool {
        quiesce_p3_persist_ro_for_powerdown()
    }

    fn resume_p3_persist_rw(&mut self) -> bool {
        resume_p3_persist_rw_after_cancelled_powerdown()
    }
}

/// Coordinates all stateful ACC-OFF teardown & recovery resources (`hostapd`/`wlan0`, `drive-diag.sh`
/// non-exiting `SIGUSR1` fast USB flush, and `p3` ext4 RO quiesce) through explicit, symmetrical
/// transitions so cancelled ACC-OFF / starter crank-sag (> 500 ms) can NEVER leave Wi-Fi AP,
/// road-trip USB logging, or `p3` persistence stranded!
struct PowerTeardownController<O: PowerTeardownOps = RealPowerTeardownOps> {
    ops: O,
    quiesced: bool,
    ap_torn_down: bool,
    stopped_hostapd_pid: Option<libc::pid_t>,
    pending_diag_pid: Option<libc::pid_t>,
    p3_quiesced_ro: bool,
    ap_recover_gen: Arc<AtomicU64>,
}

impl PowerTeardownController<RealPowerTeardownOps> {
    fn new() -> Self {
        Self::with_ops(RealPowerTeardownOps)
    }
}

impl<O: PowerTeardownOps> PowerTeardownController<O> {
    fn with_ops(ops: O) -> Self {
        Self {
            ops,
            quiesced: false,
            ap_torn_down: false,
            stopped_hostapd_pid: None,
            pending_diag_pid: None,
            p3_quiesced_ro: false,
            ap_recover_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Trigger immediate ACC-OFF AP teardown (`hostapd` SIGTERM + `wlan0` down) and non-exiting
    /// `drive-diag.sh` `SIGUSR1` fast flush (keeping `drive-diag.sh` alive for crank-sag recovery!).
    /// Returns `true` if quiesce freshly ran on this call (idempotent if already quiesced).
    fn enter_quiesce(
        &mut self,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        if self.quiesced {
            return false;
        }
        self.quiesced = true;
        // Invalidate any in-flight `mzd-ap-recover` thread from a prior OFF->ON bounce!
        self.ap_recover_gen.fetch_add(1, Ordering::AcqRel);

        let hostapd_pid = self.ops.stop_hostapd();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_hostapd_stop pid={hostapd_pid:?}"),
        );
        let wlan_res = self.ops.bring_wlan0_down();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_wlan0_down res={wlan_res:?}"),
        );
        self.stopped_hostapd_pid = hostapd_pid;
        self.ap_torn_down = hostapd_pid.is_some() || matches!(wlan_res, Ok(true));

        let has_diag_pid = self.ops.has_drive_diag_pid();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_diag_flush sigusr1 has_pid={has_diag_pid}"),
        );
        if has_diag_pid && !self.ops.dump_flight_recorder(flight) {
            eprintln!(
                "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} on ACC-OFF quiesce"
            );
        }
        self.pending_diag_pid = if has_diag_pid {
            self.ops.signal_drive_diag_quiesce()
        } else {
            None
        };
        true
    }

    /// Symmetrically restore Wi-Fi AP (`hostapd` + `wlan0`) and `p3` ext4 RW whenever ACC-OFF
    /// shutdown is cancelled (starter crank-sag > 500 ms, ignition OFF->ON, or late ACC-ON after
    /// Stealth Pre-Wake). `drive-diag.sh` received `SIGUSR1` (not `SIGTERM`), so it stays alive!
    fn recover_on_acc_on(
        &mut self,
        acc_active: bool,
        should_resume_p3: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) {
        if acc_active && self.quiesced {
            self.quiesced = false;
            self.pending_diag_pid = None;
            let prev_pid = self.stopped_hostapd_pid.take();
            let need_ap = self.ap_torn_down;
            self.ap_torn_down = false;
            if need_ap {
                let expected_gen = self.ap_recover_gen.fetch_add(1, Ordering::AcqRel) + 1;
                let spawned = self.ops.recover_wifi_ap_async(
                    prev_pid,
                    Arc::clone(&self.ap_recover_gen),
                    expected_gen,
                );
                flight.record(
                    now_ms,
                    "power",
                    &format!("acc_off_ap_recover spawned={spawned} gen={expected_gen}"),
                );
            }
        }
        if self.p3_quiesced_ro && should_resume_p3 && self.ops.resume_p3_persist_rw() {
            self.p3_quiesced_ro = false;
            flight.record(now_ms, "power", "acc_off_p3_rw_resumed");
        }
    }

    /// Step 1 of final pre-powerdown durability barrier: ensures AP teardown ran, dumps the real
    /// flight recorder & flushes final Guest/cprxd logs to USB (`<= 800 ms` via non-exiting
    /// `SIGUSR1` so even late ACC-ON after `PowerHold(false)` keeps logging alive!).
    fn prepare_powerdown_diag(
        &mut self,
        quiesced_this_tick: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) {
        let just_quiesced = self.enter_quiesce(flight, now_ms) || quiesced_this_tick;
        let wait_pid = if just_quiesced {
            self.pending_diag_pid.take()
        } else if self.ops.has_drive_diag_pid() {
            // Re-dump flight recorder & send fresh SIGUSR1 to capture final Guest/cprxd shutdown
            // logs emitted between `T=500 ms` quiesce and `PowerdownReady`!
            if !self.ops.dump_flight_recorder(flight) {
                eprintln!(
                    "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} before powerdown"
                );
            }
            self.pending_diag_pid = None;
            self.ops.signal_drive_diag_quiesce()
        } else {
            self.pending_diag_pid.take()
        };

        if let Some(dpid) = wait_pid {
            let flushed = self.ops.wait_drive_diag_flushed(Some(dpid));
            flight.record(
                now_ms,
                "power",
                &format!("acc_off_diag_flush done={flushed} pid={dpid}"),
            );
        }
    }

    /// Step 2 of final pre-powerdown durability barrier (strictly after `flush_persistence()` and
    /// strictly before VIP `PowerdownReady` / `PowerHold(false)`): remounts `p3` ext4 RO.
    fn quiesce_p3_for_powerdown(&mut self, live_usb: bool) {
        if !live_usb && !self.p3_quiesced_ro && self.ops.quiesce_p3_persist_ro() {
            self.p3_quiesced_ro = true;
        }
    }
}
#[cfg(test)]
const GUEST_READY_MARKER_NAME: &str = "guest-ready";
const REVERSE_EARLY_MARKER_NAME: &str = "reverse-early";
const P3_DEFERRED_HW_PREFS_TIMEOUT_MS: u64 = 10_000;

/// Atomically stamp a 0-byte marker file inside `run_dir` (rejecting symlinked `run_dir` or
/// symlink/non-regular destination paths) so `/init` can gate background services behind Guest
/// Frame-1 (`CmdGuestReady`) or cold-boot Reverse (`FMVSS 111`) with zero IPC overhead.
fn write_runtime_marker_atomic(run_dir: &Path, name: &str) -> std::io::Result<()> {
    let dir_meta = std::fs::symlink_metadata(run_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "refusing non-directory run_dir {}",
            run_dir.display()
        )));
    }
    let dst = run_dir.join(name);
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if m.file_type().is_symlink() || !m.file_type().is_file() {
            return Err(std::io::Error::other(format!(
                "refusing non-regular marker path {}",
                dst.display()
            )));
        }
    }
    let tmp = run_dir.join(format!(".{name}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Remove a stale regular non-symlink marker from `run_dir` on daemon startup.
fn clear_runtime_marker_if_regular(run_dir: &Path, name: &str) {
    let dst = run_dir.join(name);
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if !m.file_type().is_symlink() && m.file_type().is_file() {
            if let Err(e) = std::fs::remove_file(&dst) {
                eprintln!("mzdd: failed to clear stale marker {}: {e}", dst.display());
            }
        }
    }
}
const DEFAULT_GUEST_QUOTA_BYTES: u64 = 16 * 1024 * 1024;

/// Resolve honest `GuestStorageInfo` backing & quota bytes:
/// - Installed Two-Stage `mmcblk0p4` ext4 persistence (`!live_usb && p3_persist_active`):
///   internal persistent eMMC (`Boot1` wire variant, preserving Protocol v1 ABI) with live
///   `statvfs` available bytes capped at `256 MiB`.
/// - Live-USB Try (`live_usb == true`) or missing `p4` persistence: strictly volatile `Memory`
///   (legacy `boot1` guest-vault persistence is retired).
fn resolve_guest_storage_config(
    live_usb: bool,
    p3_persist_active: bool,
    p3_avail_bytes: Option<u64>,
) -> (GuestStorageBacking, u64) {
    if !live_usb && p3_persist_active {
        let quota = p3_avail_bytes
            .map(|b| b.min(P3_GUEST_QUOTA_CAP_BYTES))
            .unwrap_or(P3_GUEST_QUOTA_FALLBACK_BYTES);
        return (GuestStorageBacking::Boot1, quota);
    }
    (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
}

/// Resolve `(stock_backup_verified, can_reboot_stock)` for Two-Stage cars:
/// - On installed Two-Stage cars (`!live_usb && path_a_installed`), factory Mazda Connect is
///   permanently preserved on kernel-RO `p3:/mzd-boot/factory/` (verified by Stage 2 on install
///   and locked `BD_READ_ONLY` by kernel patch `0010`), so `stock_backup_verified = true` even
///   when legacy Split-TOOB `/lib/stock/ffx00-stock.bin` is absent!
/// - In Live-USB Try mode (`live_usb == true`), `stock_backup_verified` stays `false` (unless a
///   standalone backup file was explicitly supplied) so Try mode never advertises destructive
///   uninstall/install actions, while `can_reboot_stock` stays `true`.
fn resolve_two_stage_lifecycle_caps(
    live_usb: bool,
    path_a_installed: bool,
    file_stock_backup_ok: bool,
) -> (bool, bool) {
    let stock_backup_verified = file_stock_backup_ok || (!live_usb && path_a_installed);
    let can_reboot_stock = live_usb || path_a_installed || file_stock_backup_ok;
    (stock_backup_verified, can_reboot_stock)
}

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
}

struct CliArgs {
    run_dir: PathBuf,
    guest_dir: PathBuf,
    prefs_file: PathBuf,
    bose_amp: bool,
    prewake: bool,
    prewake_timeout_ms: u64,
    region: VehicleRegion,
    stock_backup: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    gnss_dev: Option<PathBuf>,
    vip_capture: Option<VipCaptureConfig>,
    bt_adapter_name: String,
    hud_live_tx_override: bool,
    bcm_live_tx: bool,
}

fn parse_clamped_prewake_timeout_ms(source: &str, raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    match trimmed.parse::<u64>() {
        Ok(ms) if ms > 0 => {
            let max_ms = u64::from(MAX_POWER_HOLD_MS);
            if ms > max_ms {
                eprintln!("mzdd: clamping {source}={ms} ms to MAX_POWER_HOLD_MS={max_ms} ms");
                Some(max_ms)
            } else {
                Some(ms)
            }
        }
        _ => {
            eprintln!(
                "mzdd: ignoring invalid {source}='{raw}' (expected positive ms; keeping {PREWAKE_DEFAULT_HOLD_MS} ms)"
            );
            None
        }
    }
}

/// Resolve `(prewake_enabled, prewake_timeout_ms)` from env vars and CLI overrides.
///
/// Door-Open Stealth Pre-Wake defaults ON (`45_000 ms`, strictly inside `50_000 ms` `MAX_POWER_HOLD_MS`
/// & Mazda Gen-1's `53 s` VIP power-cut ceiling) so cars with `GPIO106 == 1` (`ACC OFF`) warm up
/// silently in the dark, while `init_acc_on == true` boots (normal key-on & bench CMUs) stay
/// completely unaffected (`prewake_boot == false`).
fn resolve_prewake_config(
    env_enable: Option<&str>,
    env_timeout: Option<&str>,
    cli_enable_override: Option<bool>,
    cli_timeout_override: Option<&str>,
) -> (bool, u64) {
    let mut enabled = env_enable.map(|v| v.trim() != "0").unwrap_or(true);
    if let Some(ov) = cli_enable_override {
        enabled = ov;
    }
    let mut timeout_ms = PREWAKE_DEFAULT_HOLD_MS;
    if let Some(raw) = env_timeout.filter(|v| !v.trim().is_empty()) {
        if let Some(ms) = parse_clamped_prewake_timeout_ms("MZD_PREWAKE_TIMEOUT_MS", raw) {
            timeout_ms = ms;
        }
    }
    if let Some(raw) = cli_timeout_override.filter(|v| !v.trim().is_empty()) {
        if let Some(ms) = parse_clamped_prewake_timeout_ms("--prewake-timeout-ms", raw) {
            timeout_ms = ms;
        }
    }
    (enabled, timeout_ms)
}

fn build_vip_capture_config(
    path: Option<PathBuf>,
    unthrottled_spec: Option<&str>,
    max_bytes: Option<u64>,
    throttle_ms: Option<u64>,
) -> Option<VipCaptureConfig> {
    let path = path?;
    let mut cfg = VipCaptureConfig::new(path);
    if let Some(spec) = unthrottled_spec {
        match VipUnthrottledFilter::parse(spec) {
            Ok(filter) => cfg.unthrottled = filter,
            Err(e) => eprintln!("mzdd: ignoring invalid vip-capture-unthrottled '{spec}': {e}"),
        }
    }
    if let Some(bytes) = max_bytes {
        cfg.max_bytes = bytes;
    } else {
        cfg.max_bytes = DEFAULT_VIP_CAPTURE_MAX_BYTES;
    }
    cfg.throttle_ms = throttle_ms.unwrap_or(DEFAULT_VIP_CAPTURE_THROTTLE_MS);
    Some(cfg)
}

fn parse_region_str(raw: &str) -> VehicleRegion {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NA" | "US" | "NORTH_AMERICA" => VehicleRegion::NorthAmerica,
        "EU" | "EUROPE" => VehicleRegion::Europe,
        "JP" | "JAPAN" => VehicleRegion::Japan,
        _ => VehicleRegion::Unknown,
    }
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

/// Resolve the Stock TOOB backup path when `--stock-backup` is omitted: prefer `default_path`
/// (`/lib/stock/ffx00-stock.bin`), falling back to `runtime_fallback`
/// (`/run/mzd-boot/ffx00-stock.bin`, preserved across Path A `switch_root`) when `default_path`
/// is absent and `runtime_fallback` is a regular non-symlink file. Explicit `--stock-backup`
/// always wins verbatim.
fn resolve_stock_backup_path(
    explicit: Option<PathBuf>,
    default_path: &Path,
    runtime_fallback: &Path,
) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if is_regular_non_symlink(default_path) {
        return default_path.to_path_buf();
    }
    if is_regular_non_symlink(runtime_fallback) {
        return runtime_fallback.to_path_buf();
    }
    default_path.to_path_buf()
}

/// Resolve the read-only GNSS UART device path (`--gnss-dev` / `MZD_GNSS_DEV`).
///
/// - Explicit `"none"` / `"off"` / `"disabled"` (case-insensitive) disables the `mzd-gnss` worker.
/// - Any other non-empty explicit value overrides the default path (e.g. PTY or USB GNSS).
/// - When omitted, defaults to Mazda Gen-1 `UART3_GNSS_DEV` on Linux and `None` on non-Linux hosts.
fn resolve_gnss_dev_path(raw: Option<&str>) -> Option<PathBuf> {
    if let Some(v) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        if matches!(
            v.to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled" | "false" | "0"
        ) {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    #[cfg(target_os = "linux")]
    {
        Some(PathBuf::from(mzd_hal_mazda_gen1::linux_hw::UART3_GNSS_DEV))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn parse_args() -> CliArgs {
    let mut run_dir = runtime_dir();
    let mut guest_dir = std::env::var_os(ENV_GUEST_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/mzd/guest/default"));
    let mut prefs_file = std::env::var_os("MZD_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("hw-prefs.cfg"))
        .unwrap_or_else(|| PathBuf::from("/var/lib/mzd/system/hw-prefs.cfg"));
    let mut bose_amp = std::env::var("MZD_BOSE_AMP")
        .map(|v| v != "0")
        .unwrap_or(true);
    let env_prewake = std::env::var("MZD_ENABLE_PREWAKE")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let env_prewake_timeout = std::env::var("MZD_PREWAKE_TIMEOUT_MS")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut cli_prewake_override: Option<bool> = None;
    let mut cli_prewake_timeout: Option<String> = None;
    let mut region = std::env::var("MZD_REGION")
        .map(|v| parse_region_str(&v))
        .unwrap_or(VehicleRegion::Unknown);
    let mut stock_backup_explicit: Option<PathBuf> = None;
    let mut gnss_dev_raw = std::env::var("MZD_GNSS_DEV")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut vip_capture_path = std::env::var_os("MZD_VIP_CAPTURE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut vip_capture_unthrottled = std::env::var("MZD_VIP_CAPTURE_UNTHROTTLED")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut vip_capture_max_bytes = std::env::var("MZD_VIP_CAPTURE_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut vip_capture_throttle_ms = std::env::var("MZD_VIP_CAPTURE_THROTTLE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut bt_name_cli: Option<String> = None;
    let hud_live_tx_override = std::env::var("MZD_HUD_LIVE_TX")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
        .unwrap_or(false);
    let bcm_live_tx = !std::env::var("MZD_BCM_LIVE_TX")
        .map(|v| matches!(v.trim(), "0" | "false" | "FALSE"))
        .unwrap_or(false);

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--run-dir" => {
                if let Some(v) = it.next() {
                    run_dir = PathBuf::from(v);
                }
            }
            "--guest-dir" | "--data-dir" => {
                if let Some(v) = it.next() {
                    guest_dir = PathBuf::from(v);
                }
            }
            "--prefs-file" => {
                if let Some(v) = it.next() {
                    prefs_file = PathBuf::from(v);
                }
            }
            "--bose" => bose_amp = true,
            "--standard" => bose_amp = false,
            "--enable-prewake" => cli_prewake_override = Some(true),
            "--disable-prewake" => cli_prewake_override = Some(false),
            "--prewake-timeout-ms" => {
                if let Some(v) = it.next() {
                    cli_prewake_timeout = Some(v);
                }
            }
            "--region" => {
                if let Some(v) = it.next() {
                    region = parse_region_str(&v);
                }
            }
            "--stock-backup" => {
                if let Some(v) = it.next() {
                    if !v.is_empty() {
                        stock_backup_explicit = Some(PathBuf::from(v));
                    }
                }
            }
            "--gnss-dev" => {
                if let Some(v) = it.next() {
                    if !v.trim().is_empty() {
                        gnss_dev_raw = Some(v);
                    }
                }
            }
            "--vip-capture" => {
                if let Some(v) = it.next() {
                    if !v.is_empty() {
                        vip_capture_path = Some(PathBuf::from(v));
                    }
                }
            }
            "--vip-capture-unthrottled" => {
                if let Some(v) = it.next() {
                    vip_capture_unthrottled = Some(v);
                }
            }
            "--vip-capture-max-bytes" => {
                if let Some(v) = it.next() {
                    if let Ok(n) = v.trim().parse::<u64>() {
                        vip_capture_max_bytes = Some(n);
                    }
                }
            }
            "--vip-capture-throttle-ms" => {
                if let Some(v) = it.next() {
                    if let Ok(ms) = v.trim().parse::<u64>() {
                        vip_capture_throttle_ms = Some(ms);
                    }
                }
            }
            "--bt-name" => {
                if let Some(v) = it.next() {
                    if !v.trim().is_empty() {
                        bt_name_cli = Some(v);
                    }
                }
            }
            _ => {}
        }
    }

    let stock_backup = resolve_stock_backup_path(
        stock_backup_explicit,
        Path::new(DEFAULT_STOCK_BACKUP_PATH),
        Path::new(RUNTIME_STOCK_BACKUP_FALLBACK),
    );
    let gnss_dev = resolve_gnss_dev_path(gnss_dev_raw.as_deref());
    let vip_capture = build_vip_capture_config(
        vip_capture_path,
        vip_capture_unthrottled.as_deref(),
        vip_capture_max_bytes,
        vip_capture_throttle_ms,
    );
    let bt_adapter_name = resolve_bt_adapter_name(bt_name_cli.as_deref());
    let (prewake, prewake_timeout_ms) = resolve_prewake_config(
        env_prewake.as_deref(),
        env_prewake_timeout.as_deref(),
        cli_prewake_override,
        cli_prewake_timeout.as_deref(),
    );

    CliArgs {
        run_dir,
        guest_dir,
        prefs_file,
        bose_amp,
        prewake,
        prewake_timeout_ms,
        region,
        stock_backup,
        gnss_dev,
        vip_capture,
        bt_adapter_name,
        hud_live_tx_override,
        bcm_live_tx,
    }
}

fn main() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let cli = parse_args();

    // Step 1 (< 1 ms): synchronous hardware GPIO43 Reverse + GPIO106 ACC probe + boot1 size + best-effort coex reset.
    // Note: `wl12xx.0.auto` typically probes ~0.8–1.2 s after `mzdd` starts; if unavailable at T=0,
    // the reactor lazily syncs `bt_coex_state` as soon as the sysfs node appears.
    #[cfg(target_os = "linux")]
    let (init_rev, init_acc, boot1_bytes, mut bt_coex_synced) = {
        let coex_ok = mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(false);
        (
            mzd_hal_mazda_gen1::vip::linux::probe_reverse_gpio(),
            mzd_hal_mazda_gen1::vip::linux::probe_acc_on(),
            mzd_hal_mazda_gen1::linux_hw::detect_boot1_bytes(),
            coex_ok,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let (init_rev, init_acc, boot1_bytes) = (false, true, 0u64);
    #[cfg(target_os = "linux")]
    let mut bt_coex_last_retry_ms: u64 = 0;
    #[cfg(target_os = "linux")]
    let mut bt_coex_missing_logged = false;
    #[cfg(target_os = "linux")]
    let wifi_sta_cleaner = mzd_hal_mazda_gen1::linux_hw::AsyncWifiStaCleaner::spawn_default();
    #[cfg(target_os = "linux")]
    let mut wifi_sta_next_sweep_ms: Option<u64> = None;

    let dual_rev = Arc::new(DualSourceReverse::new());
    if init_rev {
        dual_rev.set_gpio(true);
    }

    let proc_cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let live_usb = cmdline_has_live_usb(&proc_cmdline);
    let p3_persist_active = !live_usb && is_p3_persist_active();
    let p3_avail_bytes = if p3_persist_active {
        query_p3_persist_avail_bytes()
    } else {
        None
    };
    let (guest_storage_backing, guest_storage_quota_bytes) =
        resolve_guest_storage_config(live_usb, p3_persist_active, p3_avail_bytes);
    let path_a_installed = path_a_p4_has_os_meta();
    let (stock_ok, can_reboot_stock) = resolve_two_stage_lifecycle_caps(
        live_usb,
        path_a_installed,
        verify_stock_backup(&cli.stock_backup),
    );
    let menu_already_ran =
        Path::new(BOOT_MENU_RAN_MARKER).exists() || cmdline_requests_skip_menu(&proc_cmdline);
    if live_usb {
        eprintln!(
            "mzdd: Live-USB Try mode active (MzdFlags::LIVE_USB=1; RAM-only zero-write; USB bundle probe suppressed)"
        );
    } else if p3_persist_active {
        eprintln!(
            "mzdd: Path A mmcblk0p3 ext4 persistence active at {PATH_A_PERSIST_MNT} (quota={} MiB)",
            guest_storage_quota_bytes / (1024 * 1024)
        );
    }
    if !cli.bcm_live_tx {
        eprintln!("mzdd: MZD_BCM_LIVE_TX=0 kill-switch active (vehicle settings read-only)");
    }
    let oem_policy = if cli.hud_live_tx_override {
        eprintln!("mzdd: MZD_HUD_LIVE_TX=1 opt-in bench/test override active");
        OemBusTxPolicy {
            hud_support: mzd_protocol::CapabilitySupport::Verified,
            hud_live_tx: true,
            bcm_live_tx: cli.bcm_live_tx,
        }
    } else {
        OemBusTxPolicy {
            bcm_live_tx: cli.bcm_live_tx,
            ..OemBusTxPolicy::default()
        }
    };
    let cfg = EngineConfig {
        board_id: "mazda-gen1-cmu".to_string(),
        bt_adapter_name: cli.bt_adapter_name.clone(),
        bose_amp: cli.bose_amp,
        has_backup_camera: true,
        has_hud: cli.hud_live_tx_override,
        hud_live_tx_forced: cli.hud_live_tx_override,
        region: cli.region,
        boot1_bytes,
        allow_sim_inject: false, // STRICT: 0x0F00 ALWAYS returns AckStatus::Unsupported on hardware!
        guest_storage_path: cli.guest_dir.to_string_lossy().into_owned(),
        guest_storage_backing,
        guest_storage_quota_bytes,
        hw_prefs_path: Some(cli.prefs_file.clone()),
        power: PowerConfig {
            prewake_enabled: cli.prewake,
            prewake_timeout_ms: cli.prewake_timeout_ms,
            init_acc_on: init_acc,
        },
        oem_policy,
        stock_backup_verified: stock_ok,
        can_reboot_stock,
        live_usb,
        two_stage_installed: Some(path_a_installed),
        boot_menu_already_ran: menu_already_ran,
        bus_tx_wire_fmt: Some(format_hw_command_wire_hex),
    };

    // Export canonical BT alias BEFORE binding state.shm/hal.sock so `/etc/mzd/init` readiness
    // barrier guarantees `/run/mzd-init/bt-name` exists before optional sidecars (`cprxd.sh`) start.
    #[cfg(target_os = "linux")]
    if let Err(e) = bt_worker::export_bt_adapter_name_atomic(
        Path::new(bt_worker::RUNTIME_BT_NAME_FILE),
        &cli.bt_adapter_name,
    ) {
        eprintln!(
            "mzdd: failed to export canonical BT alias '{}' to {}: {e}",
            cli.bt_adapter_name,
            bt_worker::RUNTIME_BT_NAME_FILE
        );
    }

    // Step 2 (< 5 ms): map state.shm (0640) + bind input.sock + hal.sock BEFORE VIP/LVDS settle!
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut engine = MzdCoreEngine::new(cfg, Arc::clone(&dual_rev));
    #[cfg(target_os = "linux")]
    if let Some(rtc_obs) = mzd_hal_mazda_gen1::linux_hw::read_rtc0_observation(0) {
        engine.flight.record(
            0,
            "time",
            &format!(
                "rtc0_boot valid={} utc_ms={:?}",
                rtc_obs.valid, rtc_obs.utc_ms
            ),
        );
        let _ = engine.time_sources.record(rtc_obs);
    }
    // Keep LVDS dark (0) at boot until DRM modeset completes (`CmdGuestReady` or `DRM_FAILOVER`).
    if engine.power.prewake_active {
        eprintln!(
            "mzdd: Door-Open Stealth Pre-Wake active (GPIO106 ACC=OFF, timeout={}ms, LVDS sleep mode 6)",
            cli.prewake_timeout_ms
        );
    }
    let desired_pwm = Arc::new(AtomicU16::new(engine.effective_lvds_pwm()));
    let stealth_dark = Arc::new(AtomicBool::new(engine.power.stealth_dark));
    let lvds_wake_gen = Arc::new(AtomicU32::new(0));
    let lvds_sleep_on_stop = Arc::new(AtomicBool::new(false));
    let mut server = match MzdRuntimeServer::bind(&cli.run_dir, cli.guest_dir.clone(), engine) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mzdd: failed to bind runtime endpoints: {e}");
            std::process::exit(1);
        }
    };

    let hw_inbox = Arc::new(PriorityHwInbox::new());
    let vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(VIP_TX_QUEUE_CAP)));
    let mut vip_tx_drops: u64 = 0;
    let mut power_teardown = PowerTeardownController::new();
    let mut p3_rw_ready = !p3_persist_active || is_p3_persist_rw_ready();
    server.set_defer_hw_prefs(!p3_rw_ready);
    let mut last_rw_ready_check_ms: u64 = 0;
    // Note: `/run/mzd/guest-ready` is cleared in `MzdRuntimeServer::bind()` and stamped strictly
    // BEFORE `/run/mzd/healthy` inside `MzdRuntimeServer` on `CmdGuestReady`.
    clear_runtime_marker_if_regular(&cli.run_dir, REVERSE_EARLY_MARKER_NAME);
    let mut reverse_early_marker_written = false;
    if server.engine.dual_rev.is_effective_reverse() {
        reverse_early_marker_written = true;
        if let Err(e) = write_runtime_marker_atomic(&cli.run_dir, REVERSE_EARLY_MARKER_NAME) {
            eprintln!(
                "mzdd: failed to stamp {}/{REVERSE_EARLY_MARKER_NAME}: {e}",
                cli.run_dir.display()
            );
        }
    }
    let stop_workers = Arc::new(AtomicBool::new(false));
    let wake = server.wakeup_handle();

    // Step 3: spawn lean Linux hardware worker threads
    #[cfg(target_os = "linux")]
    let alsa_worker = mzd_hal_mazda_gen1::linux_hw::AsyncAlsaWorker::spawn();

    #[cfg(target_os = "linux")]
    let stop_bt = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let (bt_worker, bt_thread) = {
        let inbox_bt = Arc::clone(&hw_inbox);
        let wake_bt = wake.clone();
        match bt_worker::linux::spawn_bt_worker(
            cli.bt_adapter_name.clone(),
            !live_usb,
            Arc::clone(&stop_bt),
            move |update| push_hw_event(&inbox_bt, &wake_bt, HwEvent::BtUpdate(update)),
        ) {
            Ok((handle, thread)) => (Some(handle), Some(thread)),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-bt worker: {e}");
                server
                    .engine
                    .flight
                    .record(0, "bt", &format!("spawn mzd-bt failed: {e}"));
                server
                    .engine
                    .mark_bt_worker_unavailable(&format!("Bluetooth worker unavailable: {e}"));
                (None, None)
            }
        }
    };

    #[cfg(target_os = "linux")]
    let mut worker_handles = spawn_linux_workers(LinuxWorkerArgs {
        dual_rev: Arc::clone(&dual_rev),
        init_acc,
        desired_pwm: Arc::clone(&desired_pwm),
        stealth_dark: Arc::clone(&stealth_dark),
        lvds_wake_gen: Arc::clone(&lvds_wake_gen),
        lvds_sleep_on_stop: Arc::clone(&lvds_sleep_on_stop),
        inbox: Arc::clone(&hw_inbox),
        vip_tx_queue: Arc::clone(&vip_tx_queue),
        vip_capture: cli.vip_capture.clone(),
        stock_backup: cli.stock_backup.clone(),
        gnss_dev: cli.gnss_dev.clone(),
        path_a_installed,
        live_usb,
        stop: Arc::clone(&stop_workers),
        wake: wake.clone(),
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&wake, &vip_tx_queue, &cli.vip_capture, &lvds_sleep_on_stop);
        server.engine.set_hal_ready(true);
        server.publish_shm();
    }

    let mut vip_link = VipLinkState::new();
    let cam_shm_path = cli.run_dir.join(CAM_SHM_FILE);
    let mut cam_demand = CamDemandDriver::new(cam_shm_path.clone());
    let _ = cam_demand.sync(server.engine.dual_rev.is_effective_reverse());
    let mut drm_failover = DrmFailoverController::new(Arc::clone(&lvds_wake_gen), cam_shm_path);
    let mut boot_prompt = BootPromptHost::default();

    // The first amp level can arrive before trim discovery. Use the configured
    // Bose setting at startup, then honor the controller's live trim.
    match std::env::var("MZD_AMP_VOLUME_SLOT") {
        Ok(raw) => match raw.trim() {
            "" | "11" => {}
            "10" if live_usb && cli.bose_amp => {
                vip_link.enable_slot10_amp_volume();
                eprintln!("mzdd: Live USB Try enabled Bose slot 10 volume feedback");
            }
            "10" => eprintln!("mzdd: ignoring MZD_AMP_VOLUME_SLOT=10 outside Bose Live USB Try"),
            _ => eprintln!("mzdd: invalid MZD_AMP_VOLUME_SLOT, using slot 11"),
        },
        Err(std::env::VarError::NotPresent) => {}
        Err(std::env::VarError::NotUnicode(_)) => {
            eprintln!("mzdd: invalid MZD_AMP_VOLUME_SLOT, using slot 11");
        }
    }

    // Elevate the main epoll/poll reactor thread after spawning background workers so 100 Hz
    // LVDS touch & Commander frames never stall behind CPU0 background tasks while low-priority
    // threads (`mzd-rds`, `mzd-gnss`, `mzd-usb-probe`, `mzd-bt`) remain at nice 0.
    #[cfg(target_os = "linux")]
    workers::set_current_thread_nice("mzdd-reactor", -10);

    // Step 4: zero-polling-sleep persistent epoll/poll main reactor loop
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let rev_now = server.engine.dual_rev.is_effective_reverse();
        let mut timeout_ms = server.engine.next_poll_timeout_ms(server.monotonic_ms());
        if (rev_now && !cam_demand.is_synced(true))
            || boot_prompt.is_running()
            || (!p3_rw_ready && server.has_deferred_hw_prefs())
        {
            // Wake promptly for late-boot `camera.shm`, hosted `mzd-boot usb-prompt` exit codes,
            // or flushing deferred `hw-prefs.cfg` as soon as `/run/mzd-init/p4-rw-ready` lands.
            timeout_ms = timeout_ms.min(25);
        }
        server.wait_readable(timeout_ms);

        // `poll_sockets_with()` drops DRM master (both hosted prompt and DRM failover)
        // synchronously BEFORE clearing `DRM_FAILOVER` in `state.shm` or sending `Ack::Ok`.
        let mut agg = server.poll_sockets_with(|| {
            boot_prompt.preempt_now();
            drm_failover.stop();
        });

        let now_ms = server.monotonic_ms();
        if let Some(outcome) = boot_prompt.poll_exit() {
            merge_step(
                &mut agg,
                server.engine.on_boot_prompt_finished(outcome, now_ms),
            );
        }

        let mut batch = Vec::new();
        hw_inbox.drain_prioritized(&mut batch);
        let mut vip_direct_tx = Vec::new();
        for ev in batch {
            match ev {
                HwEvent::Gpio43Reverse(engaged) => {
                    merge_step(&mut agg, server.engine.on_gpio43_edge(engaged, now_ms));
                }
                HwEvent::Gpio106Acc(acc_on) => {
                    merge_step(&mut agg, server.engine.on_gpio106_acc(acc_on, now_ms));
                }
                HwEvent::VipRx(msg) => {
                    if server.engine.input_client_count() == 0 {
                        server.sync_input_clients();
                    }
                    let bus_events = vip_link.handle_rx(msg, now_ms);
                    while let Some(reply) = vip_link.next_tx_frame() {
                        vip_direct_tx.push(reply);
                    }
                    merge_step(&mut agg, server.engine.on_bus_events(&bus_events, now_ms));
                }
                HwEvent::VipAlive => {
                    merge_step(&mut agg, server.engine.on_bus_alive(now_ms));
                }
                HwEvent::VipBusReady => {
                    server.engine.set_hal_ready(true);
                }
                HwEvent::WdiTick(seq) => {
                    let evt = server.engine.on_wdi_kick(seq, now_ms);
                    agg.hal_events.push(evt);
                }
                HwEvent::LvdsTouch(inp) => {
                    server.engine.process_input(inp, now_ms, &mut agg);
                }
                HwEvent::RdsGroups(groups) => {
                    if let Some(evt) = server.engine.on_rds_groups(&groups) {
                        agg.hal_events.push(evt);
                    }
                }
                HwEvent::GnssEpoch(mut ep) => {
                    // Stamp monotonic RX using the reactor's unified clock base.
                    ep.fix.observed_mono_ms = now_ms;
                    if let Some(ref mut obs) = ep.time_obs {
                        obs.observed_mono_ms = now_ms;
                    }
                    merge_step(&mut agg, server.engine.on_gnss_epoch(ep.fix, ep.time_obs));
                }
                HwEvent::UsbBundleChanged(verified) => {
                    if !live_usb {
                        merge_step(
                            &mut agg,
                            server
                                .engine
                                .on_usb_bundle_changed(verified.map(|v| v.info), now_ms),
                        );
                    }
                }
                HwEvent::BtUpdate(update) => {
                    merge_step(&mut agg, server.engine.on_bt_backend_update(update, now_ms));
                }
                HwEvent::HwFault(tag, detail) => {
                    server.engine.flight.record(now_ms, tag, &detail);
                }
            }
        }

        let tick_out = server.engine.tick(now_ms);
        merge_step(&mut agg, tick_out);

        if let Some(rec) = agg.first_commander_rx.take() {
            eprintln!(
                "MZDD_FIRST_COMMANDER_RX: t_mono_ms={} {}",
                rec.mono_ms,
                rec.format_summary()
            );
        }

        if !agg.boot_prompt_keys.is_empty() {
            boot_prompt.send_keys(&agg.boot_prompt_keys);
            agg.boot_prompt_keys.clear();
        }

        // Drive `/run/mzd/camera.shm` `demand` directly from fused `REVERSE_ACTIVE`, independent
        // of `drm_failover` mode, so `CAP_REVERSE_RENDER=1` Guests receive zero-copy DMABUF frames
        // immediately while `mzd-cam` stays at 0% idle outside Reverse. Also feed live ADV7182 lock
        // transitions back into `MzdCoreEngine` so `camera_ever_detected` latches & persists!
        let eff_reverse = server.engine.dual_rev.is_effective_reverse();
        let _ = cam_demand.sync(eff_reverse);
        if let Some(cam_sig) = cam_demand.poll_signal_state() {
            merge_step(
                &mut agg,
                server.engine.on_camera_signal_state(cam_sig, now_ms),
            );
        }

        // One-shot `/init` cold-boot Reverse early gate release marker (`FMVSS 111`);
        // `guest-ready` is stamped synchronously inside `MzdRuntimeServer` strictly before `healthy`.
        if !reverse_early_marker_written && eff_reverse {
            reverse_early_marker_written = true;
            if let Err(e) = write_runtime_marker_atomic(&cli.run_dir, REVERSE_EARLY_MARKER_NAME) {
                eprintln!(
                    "mzdd: failed to stamp {}/{REVERSE_EARLY_MARKER_NAME}: {e}",
                    cli.run_dir.display()
                );
            }
        }

        // Store `stealth_dark` (including ACC-OFF / LowVoltage quiesce blanking!) and post-DRM-gated
        // PWM BEFORE bumping `lvds_wake_gen` so `mzd-lvds` observes both via Release-Acquire ordering
        // and immediately sends `PWM=0 + SleepMode 6` on ACC-OFF!
        let lvds_sleep_dark =
            (server.engine.power.stealth_dark || server.engine.power.quiescing) && !eff_reverse;
        stealth_dark.store(lvds_sleep_dark, Ordering::Release);
        desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);
        if agg.lvds_wake_requested {
            lvds_wake_gen.fetch_add(1, Ordering::Release);
        }
        // Offload normal `hw-prefs.cfg` detents asynchronously (0 us reactor stall!).
        // Coordinate ACC-OFF AP teardown (`hostapd`/`wlan0`), non-exiting `drive-diag.sh` SIGUSR1
        // USB flush, cancelled-ACC-OFF / starter crank-sag recovery, and pre-powerdown `p3` ext4 RO
        // quiesce symmetrically through `PowerTeardownController` strictly BEFORE enqueuing VIP
        // `PowerdownReady` / `PowerHold(false)` frames!
        let shutdown_requested = agg
            .hal_events
            .iter()
            .any(|e| matches!(e, mzd_protocol::HalEvent::ShutdownRequested { .. }));
        let powerdown_pending = agg.bus_tx.iter().any(|c| {
            matches!(
                c,
                mzdd_core::bus::HwBusCommand::PowerdownReady
                    | mzdd_core::bus::HwBusCommand::PowerHold(false)
            )
        });
        let power_hold_resumed = agg
            .bus_tx
            .iter()
            .any(|c| matches!(c, mzdd_core::bus::HwBusCommand::PowerHold(true)));
        let acc_active = !server.engine.power.quiescing && server.engine.power.acc_on;
        if !powerdown_pending {
            power_teardown.recover_on_acc_on(
                acc_active,
                power_hold_resumed || agg.persist_hw_prefs || agg.sync_guest_storage,
                &mut server.engine.flight,
                now_ms,
            );
        }
        let quiesced_this_tick = if shutdown_requested {
            power_teardown.enter_quiesce(&mut server.engine.flight, now_ms)
        } else {
            false
        };
        // On steady-state Path A RO-boot, `MzdRuntimeServer` defers early `hw-prefs.cfg` writes in
        // RAM (covering BOTH HAL-socket commands and VIP/SWC bus updates) while `/init` finishes
        // background `p4` RO -> RW promotion so startup `SetBrightness`/`SetNightMode` commands
        // never emit spurious `EROFS`, then flushes the single coalesced snapshot immediately once
        // `/run/mzd-init/p4-rw-ready` appears (bounded to 10 s fail-loud ceiling).
        if !p3_rw_ready {
            let check_due = server.has_deferred_hw_prefs()
                && now_ms.saturating_sub(last_rw_ready_check_ms) >= 50;
            if agg.persist_hw_prefs || check_due || agg.sync_guest_storage || powerdown_pending {
                last_rw_ready_check_ms = now_ms;
                if is_p3_persist_rw_ready() {
                    p3_rw_ready = true;
                    server.set_defer_hw_prefs(false);
                } else if now_ms >= P3_DEFERRED_HW_PREFS_TIMEOUT_MS
                    || agg.sync_guest_storage
                    || powerdown_pending
                {
                    p3_rw_ready = true;
                    eprintln!(
                        "mzdd: WARNING: {PATH_A_P4_RW_READY_MARKER} not present at {now_ms}ms; attempting hw-prefs write without deferral"
                    );
                    server.set_defer_hw_prefs(false);
                }
            }
        }
        if powerdown_pending {
            power_teardown.prepare_powerdown_diag(
                quiesced_this_tick,
                &mut server.engine.flight,
                now_ms,
            );
            server.flush_persistence(&mut agg);
            power_teardown.quiesce_p3_for_powerdown(live_usb);
        } else if agg.sync_guest_storage {
            server.flush_persistence(&mut agg);
        } else if agg.persist_hw_prefs {
            server.submit_hw_prefs_async(&mut agg);
        }
        if !agg.bus_tx.is_empty() || !vip_direct_tx.is_empty() {
            if let Ok(mut txq) = vip_tx_queue.lock() {
                for m in vip_direct_tx {
                    if txq.len() < VIP_TX_QUEUE_CAP {
                        txq.push_back(m);
                    } else {
                        vip_tx_drops = vip_tx_drops.saturating_add(1);
                        if should_log_drop(vip_tx_drops) {
                            eprintln!(
                                "mzdd: vip_tx_queue full (cap={VIP_TX_QUEUE_CAP}, drops={vip_tx_drops}); dropped direct VIP reply 0x{:04x}",
                                m.msg_id
                            );
                            server.engine.flight.record(
                                now_ms,
                                "vip",
                                &format!(
                                    "vip_tx_queue overflow drops={vip_tx_drops} msg=0x{:04x}",
                                    m.msg_id
                                ),
                            );
                        }
                    }
                }
                for cmd in agg.bus_tx.drain(..) {
                    let encoded = encode_hw_command(cmd);
                    if txq.len() < VIP_TX_QUEUE_CAP {
                        txq.push_back(encoded);
                    } else {
                        vip_tx_drops = vip_tx_drops.saturating_add(1);
                        if should_log_drop(vip_tx_drops) {
                            eprintln!(
                                "mzdd: vip_tx_queue full (cap={VIP_TX_QUEUE_CAP}, drops={vip_tx_drops}); dropped VIP cmd 0x{:04x}",
                                encoded.msg_id
                            );
                            server.engine.flight.record(
                                now_ms,
                                "vip",
                                &format!(
                                    "vip_tx_queue overflow drops={vip_tx_drops} cmd=0x{:04x}",
                                    encoded.msg_id
                                ),
                            );
                        }
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(hw) = agg.audio_hw {
            alsa_worker.submit(hw);
        }
        #[cfg(target_os = "linux")]
        if !agg.bt_commands.is_empty() {
            if let Some(ref bt) = bt_worker {
                for cmd in agg.bt_commands.drain(..) {
                    bt.submit(cmd);
                }
            } else {
                let had_start_pairing = agg
                    .bt_commands
                    .iter()
                    .any(|c| matches!(c, mzdd_core::engine::BtHwCommand::StartPairing { .. }));
                eprintln!(
                    "mzdd: dropping {} BT command(s) because mzd-bt worker is unavailable",
                    agg.bt_commands.len()
                );
                agg.bt_commands.clear();
                if had_start_pairing {
                    merge_step(
                        &mut agg,
                        server.engine.on_bt_backend_update(
                            mzdd_core::engine::BtBackendUpdate::Fault(Some(
                                "Bluetooth worker unavailable".to_string(),
                            )),
                            now_ms,
                        ),
                    );
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(wifi_priority) = agg.radio_coex_wifi_priority.take() {
            if wifi_priority {
                // Schedule displaced/idle dual-STA cleanup on `wlan0` (+5 s after Wi-Fi priority
                // asserts, then every 10 s while active) so switching phones never leaves a
                // sleeping second STA holding `wl1285q` in dual-STA PS arbitration (`0x0c`).
                wifi_sta_next_sweep_ms = Some(now_ms.saturating_add(5_000));
            } else {
                wifi_sta_next_sweep_ms = None;
            }
            if mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(wifi_priority) {
                bt_coex_synced = true;
                bt_coex_missing_logged = false;
            } else {
                bt_coex_synced = false;
                bt_coex_last_retry_ms = now_ms;
                eprintln!(
                    "mzdd: deferred wl12xx bt_coex_state={} (wifi_priority={wifi_priority}; node unavailable, will retry)",
                    u8::from(!wifi_priority)
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!("deferred bt_coex_state write wifi_priority={wifi_priority}"),
                );
            }
        } else if !bt_coex_synced && now_ms.saturating_sub(bt_coex_last_retry_ms) >= 500 {
            bt_coex_last_retry_ms = now_ms;
            let want_wifi_priority = server.engine.effective_wifi_priority();
            if mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(want_wifi_priority) {
                bt_coex_synced = true;
                bt_coex_missing_logged = false;
                eprintln!(
                    "mzdd: lazy wl12xx bt_coex_state={} synced (wifi_priority={want_wifi_priority})",
                    u8::from(!want_wifi_priority)
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!(
                        "lazy synced bt_coex_state={} wifi_priority={want_wifi_priority}",
                        u8::from(!want_wifi_priority)
                    ),
                );
            } else if !bt_coex_missing_logged && now_ms >= 15_000 {
                bt_coex_missing_logged = true;
                eprintln!(
                    "mzdd: wl12xx bt_coex_state node still unavailable after 15s (wifi_priority={want_wifi_priority})"
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    "wl12xx bt_coex_state node unavailable after 15s",
                );
            }
        }
        #[cfg(target_os = "linux")]
        {
            if server.engine.effective_wifi_priority() {
                if wifi_sta_next_sweep_ms.is_some_and(|due| now_ms >= due) {
                    wifi_sta_cleaner.request_sweep();
                    wifi_sta_next_sweep_ms = Some(now_ms.saturating_add(10_000));
                }
            } else {
                wifi_sta_next_sweep_ms = None;
            }
            for mac in wifi_sta_cleaner.drain_evicted() {
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!("evicted idle wlan0 STA {mac}"),
                );
            }
        }
        if let Some(pid) = agg.evict_guest_pid.take() {
            let own_pid = unsafe { libc::getpid() };
            if pid > 1 && pid != own_pid {
                unsafe {
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
                server.drop_clients_by_pid(pid);
                if agg.request_boot_menu {
                    // Ensure kernel finishes closing the evicted Guest's DRM FD before
                    // `/bin/mzd-boot menu` opens KMS and calls `drmModeSetCrtc`.
                    wait_pid_gone(pid, 100);
                }
            }
        }

        // Preempt hosted `mzd-boot usb-prompt` BEFORE `drm_failover` claims DRM (Reverse
        // preemption) AND before publishing `DRM_FAILOVER -> 0` in `state.shm`!
        if server.engine.drm_failover_mode() != DrmFailoverMode::BootPrompt {
            boot_prompt.preempt_now();
        }
        if !server.engine.is_drm_failover_active() {
            drm_failover.stop();
        }

        // Dispatch HW/tick outputs once (dead clients evicted here also update DRM failover state).
        server.dispatch_outputs(&mut agg);

        // Re-sync post-DRM-gated PWM & stealth state before spawning failover in case dead-client
        // eviction above just armed `DRM_FAILOVER` on a cold-boot Reverse transition or crash-loop.
        stealth_dark.store(server.engine.power.stealth_dark, Ordering::Release);
        desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);

        // Level-triggered sync guarantees zero DRM master contention between `DrmFailoverController`
        // (`ReverseCamera`/`CrashLoopBanner`) and `BootPromptHost` (`mzd-boot usb-prompt`).
        let final_mode = server.engine.drm_failover_mode();
        if final_mode == DrmFailoverMode::BootPrompt {
            drm_failover.stop();
            if !boot_prompt.is_running() {
                if let Some(bundle) = server.engine.current_usb_bundle().cloned() {
                    let allow_install = server.engine.can_install_active_bundle();
                    if let Err(e) = boot_prompt.start(&bundle, allow_install) {
                        eprintln!("mzdd: failed to start mzd-boot usb-prompt: {e}");
                        let mut err_out = server.engine.on_boot_prompt_finished(
                            BootPromptOutcome::Error,
                            server.monotonic_ms(),
                        );
                        server.dispatch_outputs(&mut err_out);
                    } else {
                        lvds_wake_gen.fetch_add(1, Ordering::Release);
                    }
                }
            }
        } else {
            boot_prompt.preempt_now();
            drm_failover.set_mode(final_mode);
        }

        if server.has_deferred_hw_prefs()
            && (agg.request_boot_menu
                || agg.request_reboot_stock
                || agg.request_uninstall
                || agg.request_usb_update.is_some())
            && is_p3_persist_rw_ready()
        {
            p3_rw_ready = true;
            server.set_defer_hw_prefs(false);
        }

        if agg.request_boot_menu
            || agg.request_reboot_stock
            || agg.request_uninstall
            || agg.request_usb_update.is_some()
        {
            server.flush_hw_prefs_blocking();
            boot_prompt.preempt_now();
            drm_failover.stop();

            // Inline non-Path-A boot menu hands DRM/LVDS directly to `mzd-boot menu` without a
            // hardware reboot, so stop workers cleanly WITHOUT sleeping the Display MCU first.
            #[cfg(target_os = "linux")]
            if agg.request_boot_menu && !path_a_p4_has_os_meta() {
                lvds_sleep_on_stop.store(false, Ordering::Release);
                stop_workers.store(true, Ordering::Release);
                for h in worker_handles.drain(..) {
                    let _ = h.join();
                }
            }

            // Helper invoked strictly after reboot prep succeeds and immediately before
            // `libc::reboot(LINUX_REBOOT_CMD_RESTART)`: puts the Display MCU into Stock SleepMode
            // (`PWM=0` + 8 ms + mode 6) and cleanly joins `mzd-lvds` + all workers so warm reboots
            // enter Stock / Stage 2 cleanly dark with zero restart static!
            let mut sleep_lvds_before_reboot = || {
                stealth_dark.store(true, Ordering::Release);
                desired_pwm.store(0, Ordering::Release);
                lvds_sleep_on_stop.store(true, Ordering::Release);
                stop_workers.store(true, Ordering::Release);
                #[cfg(target_os = "linux")]
                for h in worker_handles.drain(..) {
                    let _ = h.join();
                }
            };

            let ts_ms = server.monotonic_ms();
            if agg.request_boot_menu {
                invoke_boot_menu(
                    &cli.stock_backup,
                    &mut server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
                let mut done_out = server
                    .engine
                    .finish_boot_menu_handover(server.monotonic_ms());
                server.dispatch_outputs(&mut done_out);
            } else if agg.request_reboot_stock {
                invoke_reboot_stock(
                    live_usb,
                    &mut server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            } else if agg.request_uninstall {
                invoke_uninstall(
                    &mut server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            } else if let Some(ref req) = agg.request_usb_update {
                invoke_usb_update(
                    req,
                    &cli.stock_backup,
                    &mut server.engine.flight,
                    ts_ms,
                    &mut sleep_lvds_before_reboot,
                );
            }

            // If a reboot returned (e.g. error or inline non-Path-A boot menu), restore worker
            // threads & LVDS brightness state cleanly so the UI never stays stranded dark.
            lvds_sleep_on_stop.store(false, Ordering::Release);
            stealth_dark.store(server.engine.power.stealth_dark, Ordering::Release);
            desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);
            #[cfg(target_os = "linux")]
            if !SHUTDOWN_FLAG.load(Ordering::Relaxed) && worker_handles.is_empty() {
                stop_workers.store(false, Ordering::Release);
                worker_handles = spawn_linux_workers(LinuxWorkerArgs {
                    dual_rev: Arc::clone(&dual_rev),
                    init_acc: server.engine.power.acc_on,
                    desired_pwm: Arc::clone(&desired_pwm),
                    stealth_dark: Arc::clone(&stealth_dark),
                    lvds_wake_gen: Arc::clone(&lvds_wake_gen),
                    lvds_sleep_on_stop: Arc::clone(&lvds_sleep_on_stop),
                    inbox: Arc::clone(&hw_inbox),
                    vip_tx_queue: Arc::clone(&vip_tx_queue),
                    vip_capture: cli.vip_capture.clone(),
                    stock_backup: cli.stock_backup.clone(),
                    gnss_dev: cli.gnss_dev.clone(),
                    path_a_installed,
                    live_usb,
                    stop: Arc::clone(&stop_workers),
                    wake: wake.clone(),
                });
            }
        }
    }

    if server.has_deferred_hw_prefs() && is_p3_persist_rw_ready() {
        server.set_defer_hw_prefs(false);
    }
    server.flush_hw_prefs_blocking();
    stop_workers.store(true, Ordering::Release);
    #[cfg(target_os = "linux")]
    {
        stop_bt.store(true, Ordering::Release);
        drop(bt_worker);
        if let Some(h) = bt_thread {
            let _ = h.join();
        }
        for h in worker_handles {
            let _ = h.join();
        }
    }
    let _ = cam_demand.sync(false);
    boot_prompt.preempt_now();
    drm_failover.stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        AckStatus, HalClient, HalCommand, HalFrame, ReverseSource, SimInject, StateShmReader,
        HAL_SOCK_FILE, STATE_SHM_FILE,
    };
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn mzdd_startup_to_socket_under_20ms_and_sim_inject_fails_closed() {
        let us = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
            % 1_000_000) as u32;
        let run_dir = PathBuf::from(format!("/tmp/mzdd-t-{}-{us}", std::process::id()));
        let guest_dir = run_dir.join("guest");

        let t0 = Instant::now();
        let dual_rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: false,
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let eng = MzdCoreEngine::new(cfg, dual_rev);
        let mut srv = MzdRuntimeServer::bind(&run_dir, guest_dir, eng).expect("bind mzdd");
        let startup_ms = t0.elapsed().as_millis();
        assert!(
            startup_ms < 20,
            "mzdd startup-to-socket exceeded 20 ms gate: {startup_ms} ms"
        );

        let shm = StateShmReader::open(&run_dir.join(STATE_SHM_FILE)).expect("shm");
        assert!(shm.try_read().is_some());

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let h = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                srv.wait_readable(5);
                let _ = srv.poll_sockets();
            }
        });

        let mut cli = HalClient::connect(&run_dir.join(HAL_SOCK_FILE)).expect("connect");
        assert!(matches!(cli.recv().expect("hello"), HalFrame::Hello(_)));
        for _ in 0..9 {
            assert!(matches!(cli.recv().expect("evt"), HalFrame::Event(_)));
        }

        cli.send_cmd(
            99,
            true,
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
        )
        .expect("send");
        let ack = match cli.recv().expect("ack") {
            HalFrame::Ack { id: 99, ack } => ack,
            other => panic!("expected ack, got {other:?}"),
        };
        assert_eq!(ack.status, AckStatus::Unsupported);
        assert!(!shm.read().is_reverse());

        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn vip_capture_cli_builder_handles_defaults_targeted_ids_and_invalid_specs() {
        assert!(build_vip_capture_config(None, Some("all"), None, None).is_none());

        let cfg = build_vip_capture_config(
            Some(PathBuf::from("/tmp/vip.jsonl")),
            Some("0x0176,0x0131,0x0123"),
            Some(2 * 1024 * 1024),
            Some(1_000),
        )
        .expect("capture config");
        assert!(cfg.unthrottled.is_unthrottled(0x0176));
        assert!(cfg.unthrottled.is_unthrottled(0x0131));
        assert!(cfg.unthrottled.is_unthrottled(0x0123));
        assert!(!cfg.unthrottled.is_unthrottled(0x0100));
        assert_eq!(cfg.effective_max_bytes(), 2 * 1024 * 1024);

        // Invalid unthrottled spec falls back cleanly to default throttled capture (fail-safe).
        let fallback = build_vip_capture_config(
            Some(PathBuf::from("/tmp/vip.jsonl")),
            Some("0x9999"),
            None,
            None,
        )
        .expect("fallback config");
        assert!(!fallback.unthrottled.all);
        assert!(fallback.unthrottled.ids.is_empty());
        assert_eq!(
            fallback.effective_max_bytes(),
            DEFAULT_VIP_CAPTURE_MAX_BYTES
        );
    }

    #[test]
    fn resolve_stock_backup_path_prefers_explicit_then_default_then_runtime_fallback() {
        let base = std::env::temp_dir().join(format!(
            "mzdd-stock-backup-resolve-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let default_p = base.join("lib-stock.bin");
        let fallback_p = base.join("run-stock.bin");
        let explicit_p = base.join("custom-stock.bin");
        let link_p = base.join("symlink-stock.bin");

        // Neither exists -> returns default path cleanly.
        assert_eq!(
            resolve_stock_backup_path(None, &default_p, &fallback_p),
            default_p
        );

        // Runtime fallback exists (Path A switch_root case) -> selects fallback.
        std::fs::write(&fallback_p, b"TOOB").unwrap();
        assert_eq!(
            resolve_stock_backup_path(None, &default_p, &fallback_p),
            fallback_p
        );

        // Explicit --stock-backup always wins verbatim, even if non-existent.
        assert_eq!(
            resolve_stock_backup_path(Some(explicit_p.clone()), &default_p, &fallback_p),
            explicit_p
        );

        // Symlinked runtime fallback is rejected fail-closed.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&fallback_p, &link_p).unwrap();
            assert_eq!(
                resolve_stock_backup_path(None, &default_p, &link_p),
                default_p
            );
        }

        // Default exists -> default wins over runtime fallback.
        std::fs::write(&default_p, b"TOOB").unwrap();
        assert_eq!(
            resolve_stock_backup_path(None, &default_p, &fallback_p),
            default_p
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_guest_storage_config_distinguishes_two_stage_p4_and_volatile_memory() {
        // 1. Live-USB Try ALWAYS reports volatile Memory (even if p4 exists!).
        assert_eq!(
            resolve_guest_storage_config(true, true, Some(1024 * 1024 * 1024)),
            (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
        );
        // 2. Installed Two-Stage p4 persistence caps statvfs available bytes at 256 MiB.
        assert_eq!(
            resolve_guest_storage_config(false, true, Some(900 * 1024 * 1024)),
            (GuestStorageBacking::Boot1, P3_GUEST_QUOTA_CAP_BYTES)
        );
        // 3. Installed Two-Stage p4 persistence reports exact lower free space honestly.
        assert_eq!(
            resolve_guest_storage_config(false, true, Some(12 * 1024 * 1024)),
            (GuestStorageBacking::Boot1, 12 * 1024 * 1024)
        );
        // 4. Installed Two-Stage p4 persistence falls back to 64 MiB if statvfs unavailable.
        assert_eq!(
            resolve_guest_storage_config(false, true, None),
            (GuestStorageBacking::Boot1, P3_GUEST_QUOTA_FALLBACK_BYTES)
        );
        // 5. Missing Two-Stage p4 persistence reports volatile Memory (legacy boot1 vault retired).
        assert_eq!(
            resolve_guest_storage_config(false, false, None),
            (GuestStorageBacking::Memory, DEFAULT_GUEST_QUOTA_BYTES)
        );
    }

    #[test]
    fn two_stage_lifecycle_caps_enables_install_and_uninstall_without_split_toob_backup() {
        // 1. Installed Two-Stage car without Split-TOOB `/lib/stock/ffx00-stock.bin`:
        //    factory Stock lives on kernel-RO p3:/mzd-boot/factory/ -> both caps enabled!
        assert_eq!(
            resolve_two_stage_lifecycle_caps(false, true, false),
            (true, true)
        );
        // 2. Live-USB Try on Bone-Stock car: zero-write Try (stock_backup_verified=false)
        //    with clean RebootStock enabled.
        assert_eq!(
            resolve_two_stage_lifecycle_caps(true, false, false),
            (false, true)
        );
        // 3. Live-USB Try on an already-installed Two-Stage car: keeps destructive
        //    stock_backup_verified=false in Try mode while RebootStock stays enabled.
        assert_eq!(
            resolve_two_stage_lifecycle_caps(true, true, false),
            (false, true)
        );
        // 4. Neither installed Two-Stage nor Live-USB nor backup file: fails closed.
        assert_eq!(
            resolve_two_stage_lifecycle_caps(false, false, false),
            (false, false)
        );
        // 5. Explicit verified stock backup file still satisfies both caps.
        assert_eq!(
            resolve_two_stage_lifecycle_caps(false, false, true),
            (true, true)
        );
    }

    #[test]
    fn runtime_marker_atomic_creates_clears_and_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "mzdd-marker-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).expect("write marker");
        assert!(base.join(GUEST_READY_MARKER_NAME).is_file());
        // Overwriting existing regular marker succeeds atomically.
        write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).expect("rewrite marker");

        clear_runtime_marker_if_regular(&base, GUEST_READY_MARKER_NAME);
        assert!(!base.join(GUEST_READY_MARKER_NAME).exists());

        #[cfg(unix)]
        {
            let decoy = base.join("decoy");
            std::fs::write(&decoy, b"keep").unwrap();
            let sym = base.join(GUEST_READY_MARKER_NAME);
            std::os::unix::fs::symlink(&decoy, &sym).unwrap();
            assert!(
                write_runtime_marker_atomic(&base, GUEST_READY_MARKER_NAME).is_err(),
                "must refuse symlink destination"
            );
            clear_runtime_marker_if_regular(&base, GUEST_READY_MARKER_NAME);
            assert!(
                std::fs::symlink_metadata(&sym).is_ok(),
                "must refuse to unlink symlink"
            );
            assert_eq!(std::fs::read(&decoy).unwrap(), b"keep");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn prewake_config_defaults_on_45s_and_honors_env_cli_overrides_and_clamps() {
        // Default: Door-Open Stealth Pre-Wake enabled with 45 s timeout.
        assert_eq!(
            resolve_prewake_config(None, None, None, None),
            (true, PREWAKE_DEFAULT_HOLD_MS)
        );
        assert_eq!(PREWAKE_DEFAULT_HOLD_MS, 45_000);

        // MZD_ENABLE_PREWAKE=0 disables; any other value keeps enabled.
        assert_eq!(
            resolve_prewake_config(Some("0"), None, None, None),
            (false, 45_000)
        );
        assert_eq!(
            resolve_prewake_config(Some(" 0 "), None, None, None),
            (false, 45_000)
        );
        assert_eq!(
            resolve_prewake_config(Some("1"), None, None, None),
            (true, 45_000)
        );

        // CLI --disable-prewake / --enable-prewake overrides env var.
        assert_eq!(
            resolve_prewake_config(Some("1"), None, Some(false), None),
            (false, 45_000)
        );
        assert_eq!(
            resolve_prewake_config(Some("0"), None, Some(true), None),
            (true, 45_000)
        );

        // MZD_PREWAKE_TIMEOUT_MS & --prewake-timeout-ms parse positive ms, clamp > MAX_POWER_HOLD_MS,
        // and ignore invalid/zero values cleanly.
        assert_eq!(
            resolve_prewake_config(None, Some("35000"), None, None),
            (true, 35_000)
        );
        assert_eq!(
            resolve_prewake_config(None, Some("35000"), None, Some("20000")),
            (true, 20_000)
        );
        assert_eq!(
            resolve_prewake_config(None, Some("90000"), None, None),
            (true, u64::from(MAX_POWER_HOLD_MS))
        );
        assert_eq!(
            resolve_prewake_config(None, Some("0"), None, Some("not-a-number")),
            (true, 45_000)
        );
    }

    #[test]
    fn resolve_gnss_dev_path_supports_default_explicit_and_disabled() {
        assert_eq!(resolve_gnss_dev_path(Some("none")), None);
        assert_eq!(resolve_gnss_dev_path(Some(" OFF ")), None);
        assert_eq!(resolve_gnss_dev_path(Some("disabled")), None);
        assert_eq!(resolve_gnss_dev_path(Some("0")), None);
        assert_eq!(
            resolve_gnss_dev_path(Some("/dev/pts/42")),
            Some(PathBuf::from("/dev/pts/42"))
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            resolve_gnss_dev_path(None),
            Some(PathBuf::from(mzd_hal_mazda_gen1::linux_hw::UART3_GNSS_DEV))
        );
        #[cfg(not(target_os = "linux"))]
        assert_eq!(resolve_gnss_dev_path(None), None);
    }

    #[derive(Default)]
    struct MockPowerTeardownOps {
        hostapd_pid: Option<libc::pid_t>,
        wlan0_was_up: bool,
        diag_pid: Option<libc::pid_t>,
        dump_ok: bool,
        events: Vec<String>,
        last_recover_gen: Option<(Arc<AtomicU64>, u64)>,
        last_dump_contents: Option<String>,
    }

    impl PowerTeardownOps for MockPowerTeardownOps {
        fn stop_hostapd(&mut self) -> Option<libc::pid_t> {
            self.events
                .push(format!("stop_hostapd:{:?}", self.hostapd_pid));
            self.hostapd_pid
        }

        fn bring_wlan0_down(&mut self) -> Result<bool, String> {
            self.events
                .push(format!("wlan0_down:{}", self.wlan0_was_up));
            Ok(self.wlan0_was_up)
        }

        fn recover_wifi_ap_async(
            &mut self,
            prev_hostapd_pid: Option<libc::pid_t>,
            recover_gen: Arc<AtomicU64>,
            expected_gen: u64,
        ) -> bool {
            self.events.push(format!(
                "recover_ap:prev={prev_hostapd_pid:?}:gen={expected_gen}"
            ));
            self.last_recover_gen = Some((recover_gen, expected_gen));
            true
        }

        fn has_drive_diag_pid(&mut self) -> bool {
            self.diag_pid.is_some()
        }

        fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool {
            self.events.push(format!("dump_flight:{}", self.dump_ok));
            self.last_dump_contents = Some(flight.dump_text());
            self.dump_ok
        }

        fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t> {
            self.events
                .push(format!("diag_sigusr1:{:?}", self.diag_pid));
            self.diag_pid
        }

        fn wait_drive_diag_flushed(&mut self, pid: Option<libc::pid_t>) -> bool {
            self.events.push(format!("diag_wait:{pid:?}"));
            true
        }

        fn quiesce_p3_persist_ro(&mut self) -> bool {
            self.events.push("p3_ro".to_owned());
            true
        }

        fn resume_p3_persist_rw(&mut self) -> bool {
            self.events.push("p3_rw".to_owned());
            true
        }
    }

    #[test]
    fn power_teardown_controller_recovers_wifi_ap_and_keeps_diag_alive_on_cancelled_acc_off() {
        let ops = MockPowerTeardownOps {
            hostapd_pid: Some(412),
            wlan0_was_up: true,
            diag_pid: Some(508),
            dump_ok: true,
            ..Default::default()
        };
        let mut ctrl = PowerTeardownController::with_ops(ops);
        let mut flight = mzdd_core::flight::FlightRecorder::default();

        // 1. Starter crank-sag > 500 ms -> ShutdownRequested triggers AP teardown + non-exiting SIGUSR1.
        assert!(ctrl.enter_quiesce(&mut flight, 500));
        assert!(
            !ctrl.enter_quiesce(&mut flight, 600),
            "enter_quiesce must be idempotent"
        );
        assert_eq!(
            ctrl.ops.events,
            vec![
                "stop_hostapd:Some(412)",
                "wlan0_down:true",
                "dump_flight:true",
                "diag_sigusr1:Some(508)",
            ]
        );

        // 2. ACC returns ON at T=900 ms -> Wi-Fi AP recovers symmetrically; drive-diag stays alive!
        ctrl.ops.events.clear();
        ctrl.recover_on_acc_on(true, true, &mut flight, 900);
        assert_eq!(ctrl.ops.events, vec!["recover_ap:prev=Some(412):gen=2"]);
        let (gen_arc, expected_gen) = ctrl.ops.last_recover_gen.clone().unwrap();
        assert_eq!(gen_arc.load(Ordering::Acquire), expected_gen);

        // 3. Rapid double-bounce OFF again -> increments recover_gen, invalidating in-flight AP thread!
        ctrl.ops.events.clear();
        assert!(ctrl.enter_quiesce(&mut flight, 1_400));
        assert_ne!(
            gen_arc.load(Ordering::Acquire),
            expected_gen,
            "second ACC-OFF must invalidate prior in-flight AP recovery generation"
        );

        // 4. Guest emits shutdown log between T=1400 and T=2400 -> powerdown_pending re-dumps real
        //    flight recorder, triggers fresh SIGUSR1, waits, & quiesces p3 RO!
        flight.record(2_000, "guest", "guest_shutdown_ack");
        ctrl.ops.events.clear();
        ctrl.prepare_powerdown_diag(false, &mut flight, 2_400);
        ctrl.quiesce_p3_for_powerdown(false);
        assert_eq!(
            ctrl.ops.events,
            vec![
                "dump_flight:true",
                "diag_sigusr1:Some(508)",
                "diag_wait:Some(508)",
                "p3_ro",
            ]
        );
        assert!(
            ctrl.ops
                .last_dump_contents
                .as_deref()
                .unwrap_or("")
                .contains("guest_shutdown_ack"),
            "final pre-powerdown dump must contain real flight recorder events"
        );

        // 5. Late ACC-ON even AFTER PowerHold(false) restores BOTH Wi-Fi AP and p3 RW!
        ctrl.ops.events.clear();
        ctrl.recover_on_acc_on(true, true, &mut flight, 2_900);
        assert_eq!(
            ctrl.ops.events,
            vec!["recover_ap:prev=Some(412):gen=4", "p3_rw"]
        );
    }

    #[test]
    fn power_teardown_controller_skips_ap_recovery_when_hostapd_never_started() {
        let ops = MockPowerTeardownOps {
            hostapd_pid: None,
            wlan0_was_up: false,
            diag_pid: None,
            dump_ok: true,
            ..Default::default()
        };
        let mut ctrl = PowerTeardownController::with_ops(ops);
        let mut flight = mzdd_core::flight::FlightRecorder::default();

        assert!(ctrl.enter_quiesce(&mut flight, 400));
        ctrl.ops.events.clear();
        ctrl.recover_on_acc_on(true, false, &mut flight, 800);
        assert!(
            ctrl.ops.events.is_empty(),
            "must not race /init to launch hostapd when AP was never up: {:?}",
            ctrl.ops.events
        );
    }
}
