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
mod usb_probe;

use boot_prompt::{detect_installed_os_name, BootPromptHost};
use bt_worker::resolve_bt_adapter_name;
use drm_failover::{CamDemandDriver, DrmFailoverController};
use mzd_hal_mazda_gen1::vip::{encode_hw_command, VipLinkState, VipMessage};
use mzd_hal_mazda_gen1::vip_capture::{
    VipCaptureConfig, VipUnthrottledFilter, DEFAULT_VIP_CAPTURE_MAX_BYTES,
    DEFAULT_VIP_CAPTURE_THROTTLE_MS,
};
use mzd_protocol::{
    runtime_dir, GuestStorageBacking, InputPhase, MzdInputEvent, UsbUpdateMode, VehicleRegion,
    CAM_SHM_FILE, ENV_DRM_DEVICE, ENV_GUEST_DIR,
};
use mzdd_core::engine::{
    BootPromptOutcome, BtBackendUpdate, DrmFailoverMode, EngineConfig, MzdCoreEngine,
    UsbUpdateRequest,
};
use mzdd_core::power::{
    verify_stock_backup, PowerConfig, DEFAULT_STOCK_BACKUP_PATH, PREWAKE_DEFAULT_HOLD_MS,
};
use mzdd_core::rds::RdsRawGroup;
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer};
use mzdd_core::tuner::OemBusTxPolicy;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usb_probe::{stage_spliced_install_kernel, StagedInstallBundle, VerifiedUsbBundle};

const BOOT_MENU_RAN_MARKER: &str = "/run/mzd-boot/menu-ran";
const RUNTIME_STOCK_BACKUP_FALLBACK: &str = "/run/mzd-boot/ffx00-stock.bin";
const MZD_BOOT_BIN: &str = "/bin/mzd-boot";
const MZD_CARRIER_BIN: &str = "/bin/mzd-carrier";
const OPTION_A2_BIN: &str = "/bin/option-a2-ffx00";
const INSTALL_STAGE_DIR: &str = "/tmp";

/// Post-DRM LVDS cold-wake & brightness synchronization state used by `mzd-lvds`.
///
/// The Mazda3 7" LVDS Display MCU ignores UART1 wake & PWM commands received before the i.MX6Q
/// LDB pixel clock is locked by `drmModeSetCrtc`. Gating `send_cold_wake()` + initial PWM on
/// `wake_gen` bumps (emitted strictly after `CmdGuestReady` or `DRM_FAILOVER` `SETCRTC`)
/// guarantees zero pre-Frame-0 flashes and deterministic bright-from-cold-boot illumination!
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
struct LvdsSyncState {
    seen_wake_gen: u32,
    has_modeset: bool,
    pending_wake: bool,
    last_pwm: Option<u16>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LvdsSyncAction {
    None,
    ColdWakeAndSetBrightness(u16),
    SetBrightness(u16),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl LvdsSyncState {
    fn next_action(&mut self, target_pwm: u16, wake_gen: u32) -> LvdsSyncAction {
        if wake_gen != self.seen_wake_gen {
            self.seen_wake_gen = wake_gen;
            self.has_modeset = true;
            self.pending_wake = true;
        }
        if !self.has_modeset {
            return LvdsSyncAction::None;
        }
        if target_pwm > 0 && (self.pending_wake || self.last_pwm.unwrap_or(0) == 0) {
            return LvdsSyncAction::ColdWakeAndSetBrightness(target_pwm);
        }
        if self.last_pwm != Some(target_pwm) && (target_pwm > 0 || self.last_pwm.is_some()) {
            return LvdsSyncAction::SetBrightness(target_pwm);
        }
        LvdsSyncAction::None
    }

    fn record_brightness_applied(&mut self, pwm: u16) {
        self.last_pwm = Some(pwm);
        if pwm > 0 {
            self.pending_wake = false;
        }
    }
}

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
enum HwEvent {
    Gpio43Reverse(bool),
    VipRx(VipMessage),
    VipAlive,
    VipBusReady,
    WdiTick(u32),
    LvdsTouch(MzdInputEvent),
    RdsGroups(Vec<RdsRawGroup>),
    UsbBundleChanged(Option<Box<VerifiedUsbBundle>>),
    BtUpdate(BtBackendUpdate),
    HwFault(&'static str, String),
}

const BT_UPDATE_QUEUE_CAP: usize = 64;
const HW_FAULT_QUEUE_CAP: usize = 32;
const VIP_RX_QUEUE_CAP: usize = 256;
const LVDS_TOUCH_QUEUE_CAP: usize = 128;
const RDS_GROUP_QUEUE_CAP: usize = 64;
const VIP_TX_QUEUE_CAP: usize = 64;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Default)]
struct PriorityHwInboxState {
    // Lane 0 (Safety / Lifecycle — NEVER dropped; coalesced latest-wins slots + bounded critical queues)
    gpio43_reverse: Option<bool>,
    wdi_tick: Option<u32>,
    vip_bus_ready: bool,
    usb_bundle: Option<Option<Box<VerifiedUsbBundle>>>,
    bt_updates: VecDeque<BtBackendUpdate>,
    hw_faults: VecDeque<(&'static str, String)>,
    // Lane 1 (VIP Bus — bounded FIFO + coalesced liveness)
    vip_rx: VecDeque<VipMessage>,
    vip_alive: bool,
    // Lane 2 (Input / Best-Effort — touch prefers dropping Move while preserving Down/Up/Cancel)
    lvds_touch: VecDeque<MzdInputEvent>,
    rds_groups: VecDeque<RdsRawGroup>,
    // Overflow telemetry counters (rate-limited loud logging)
    bt_drops: u64,
    vip_rx_drops: u64,
    touch_move_drops: u64,
    touch_critical_drops: u64,
    rds_drops: u64,
}

/// Three-lane priority hardware inbox separating safety/lifecycle events (Lane 0) from VIP bus
/// frames (Lane 1) and high-rate touch/RDS input (Lane 2) so bursts of 100 Hz touch or RDS data
/// can NEVER silently drop Reverse GPIO edges, DO_WDI ticks, BlueZ updates, or USB bundle state.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Default)]
struct PriorityHwInbox {
    inner: Mutex<PriorityHwInboxState>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[inline]
fn should_log_drop(count: u64) -> bool {
    count == 1 || count.is_power_of_two() || count % 64 == 0
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl PriorityHwInbox {
    fn new() -> Self {
        Self::default()
    }

    fn push(&self, ev: HwEvent) {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => {
                eprintln!("mzdd: PriorityHwInbox mutex poisoned; recovering");
                poisoned.into_inner()
            }
        };
        match ev {
            HwEvent::Gpio43Reverse(engaged) => {
                g.gpio43_reverse = Some(engaged);
            }
            HwEvent::WdiTick(seq) => {
                g.wdi_tick = Some(seq);
            }
            HwEvent::VipBusReady => {
                g.vip_bus_ready = true;
            }
            HwEvent::UsbBundleChanged(bundle) => {
                g.usb_bundle = Some(bundle);
            }
            HwEvent::BtUpdate(update) => {
                if g.bt_updates.len() >= BT_UPDATE_QUEUE_CAP {
                    g.bt_updates.pop_front();
                    g.bt_drops = g.bt_drops.saturating_add(1);
                    if should_log_drop(g.bt_drops) {
                        eprintln!(
                            "mzdd: Lane-0 BtUpdate queue overflow (cap={BT_UPDATE_QUEUE_CAP}, drops={})",
                            g.bt_drops
                        );
                    }
                }
                g.bt_updates.push_back(update);
            }
            HwEvent::HwFault(tag, detail) => {
                if g.hw_faults.len() >= HW_FAULT_QUEUE_CAP {
                    g.hw_faults.pop_front();
                }
                g.hw_faults.push_back((tag, detail));
            }
            HwEvent::VipRx(msg) => {
                if g.vip_rx.len() >= VIP_RX_QUEUE_CAP {
                    g.vip_rx.pop_front();
                    g.vip_rx_drops = g.vip_rx_drops.saturating_add(1);
                    if should_log_drop(g.vip_rx_drops) {
                        eprintln!(
                            "mzdd: Lane-1 VipRx queue overflow (cap={VIP_RX_QUEUE_CAP}, drops={})",
                            g.vip_rx_drops
                        );
                    }
                }
                g.vip_rx.push_back(msg);
            }
            HwEvent::VipAlive => {
                g.vip_alive = true;
            }
            HwEvent::LvdsTouch(inp) => {
                let is_move = inp.phase == InputPhase::Move as u8;
                if g.lvds_touch.len() >= LVDS_TOUCH_QUEUE_CAP {
                    if is_move {
                        g.touch_move_drops = g.touch_move_drops.saturating_add(1);
                        if should_log_drop(g.touch_move_drops) {
                            eprintln!(
                                "mzdd: Lane-2 LvdsTouch Move dropped under saturation (cap={LVDS_TOUCH_QUEUE_CAP}, move_drops={})",
                                g.touch_move_drops
                            );
                        }
                        return;
                    }
                    // Critical Down/Up/Cancel transition: evict oldest redundant Move to preserve lift/tap!
                    if let Some(move_idx) = g
                        .lvds_touch
                        .iter()
                        .position(|e| e.phase == InputPhase::Move as u8)
                    {
                        g.lvds_touch.remove(move_idx);
                        g.touch_move_drops = g.touch_move_drops.saturating_add(1);
                    } else {
                        g.lvds_touch.pop_front();
                        g.touch_critical_drops = g.touch_critical_drops.saturating_add(1);
                        if should_log_drop(g.touch_critical_drops) {
                            eprintln!(
                                "mzdd: Lane-2 LvdsTouch critical transition evicted (cap={LVDS_TOUCH_QUEUE_CAP}, critical_drops={})",
                                g.touch_critical_drops
                            );
                        }
                    }
                }
                g.lvds_touch.push_back(inp);
            }
            HwEvent::RdsGroups(groups) => {
                for grp in groups {
                    if g.rds_groups.len() >= RDS_GROUP_QUEUE_CAP {
                        g.rds_groups.pop_front();
                        g.rds_drops = g.rds_drops.saturating_add(1);
                    }
                    g.rds_groups.push_back(grp);
                }
            }
        }
    }

    fn drain_prioritized(&self, out: &mut Vec<HwEvent>) {
        let mut g = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Lane 0: Safety / Lifecycle strictly first
        if let Some(engaged) = g.gpio43_reverse.take() {
            out.push(HwEvent::Gpio43Reverse(engaged));
        }
        if let Some(seq) = g.wdi_tick.take() {
            out.push(HwEvent::WdiTick(seq));
        }
        if g.vip_bus_ready {
            g.vip_bus_ready = false;
            out.push(HwEvent::VipBusReady);
        }
        if let Some(bundle) = g.usb_bundle.take() {
            out.push(HwEvent::UsbBundleChanged(bundle));
        }
        while let Some(u) = g.bt_updates.pop_front() {
            out.push(HwEvent::BtUpdate(u));
        }
        while let Some((tag, detail)) = g.hw_faults.pop_front() {
            out.push(HwEvent::HwFault(tag, detail));
        }
        // Lane 1: VIP Bus
        while let Some(msg) = g.vip_rx.pop_front() {
            out.push(HwEvent::VipRx(msg));
        }
        if g.vip_alive {
            g.vip_alive = false;
            out.push(HwEvent::VipAlive);
        }
        // Lane 2: Input / Best-Effort
        while let Some(inp) = g.lvds_touch.pop_front() {
            out.push(HwEvent::LvdsTouch(inp));
        }
        if !g.rds_groups.is_empty() {
            let groups: Vec<RdsRawGroup> = g.rds_groups.drain(..).collect();
            out.push(HwEvent::RdsGroups(groups));
        }
    }
}

struct CliArgs {
    run_dir: PathBuf,
    guest_dir: PathBuf,
    prefs_file: PathBuf,
    bose_amp: bool,
    prewake: bool,
    region: VehicleRegion,
    stock_backup: PathBuf,
    vip_capture: Option<VipCaptureConfig>,
    bt_adapter_name: String,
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
    let mut prewake = std::env::var("MZD_ENABLE_PREWAKE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mut region = std::env::var("MZD_REGION")
        .map(|v| parse_region_str(&v))
        .unwrap_or(VehicleRegion::Unknown);
    let mut stock_backup_explicit: Option<PathBuf> = None;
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
            "--enable-prewake" => prewake = true,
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
    let vip_capture = build_vip_capture_config(
        vip_capture_path,
        vip_capture_unthrottled.as_deref(),
        vip_capture_max_bytes,
        vip_capture_throttle_ms,
    );
    let bt_adapter_name = resolve_bt_adapter_name(bt_name_cli.as_deref());

    CliArgs {
        run_dir,
        guest_dir,
        prefs_file,
        bose_amp,
        prewake,
        region,
        stock_backup,
        vip_capture,
        bt_adapter_name,
    }
}

fn spawn_and_wait_quiet(bin: &str, args: &[String]) {
    if !Path::new(bin).is_file() {
        eprintln!("mzdd: lifecycle helper not found: {bin}");
        return;
    }
    match Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            let _ = child.wait();
        }
        Err(e) => eprintln!("mzdd: failed to spawn {bin}: {e}"),
    }
}

fn cmdline_requests_skip_menu(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.skip_menu=1")
}

fn cmdline_has_live_usb(cmdline: &str) -> bool {
    cmdline
        .split_ascii_whitespace()
        .any(|tok| tok == "mzd_boot.live_usb=1")
}

fn build_boot_menu_args(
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

fn build_uninstall_args(stock_backup: &Path, installed_name: Option<&str>) -> Vec<String> {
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

fn build_usb_try_args(bundle_dir: &str, stock_backup: Option<&Path>) -> Vec<String> {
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

fn build_usb_install_args(staged: &StagedInstallBundle, stock_backup: &Path) -> Vec<String> {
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

fn wait_pid_gone(pid: libc::pid_t, timeout_ms: u64) {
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
const PATH_A_P3_DEV: &str = "/dev/mmcblk0p3";
#[cfg(target_os = "linux")]
const PATH_A_INTENT_MNT: &str = "/run/mzd-boot/p3-intent";
#[cfg(target_os = "linux")]
const PATH_A_P3_BOOTED_MARKER: &str = "/run/mzd-boot/p3-booted";
#[cfg(target_os = "linux")]
const PATH_A_PROBE_MNT: &str = "/run/mzd-boot/p3-probe";

#[cfg(target_os = "linux")]
fn is_path_a_p3_active() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(PATH_A_P3_DEV)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
}

#[cfg(any(target_os = "linux", test))]
fn path_a_p3_root_has_boot_state(p3_root: &Path) -> bool {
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

fn path_a_p3_has_boot_state() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        if !is_path_a_p3_active() {
            return false;
        }
        // Fast 0-ms check when already booted from internal Path A `mmcblk0p3`.
        if std::fs::symlink_metadata(PATH_A_P3_BOOTED_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return true;
        }
        // Live-USB Try mode on a Path A car: briefly mount `/dev/mmcblk0p3` strictly read-only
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
        let Ok(cdev) = CString::new(PATH_A_P3_DEV) else {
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

fn validate_path_a_next_action(action: &str) -> Result<&'static str, String> {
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
fn write_path_a_next_action_atomic(p3_root: &Path, action: &str) -> Result<PathBuf, String> {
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
fn request_path_a_next_action(action: &str) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::fs::FileTypeExt;

    let valid = validate_path_a_next_action(action)?;
    let dev_meta = std::fs::symlink_metadata(PATH_A_P3_DEV)
        .map_err(|e| format!("stat {PATH_A_P3_DEV}: {e}"))?;
    if dev_meta.file_type().is_symlink() || !dev_meta.file_type().is_block_device() {
        return Err(format!("{PATH_A_P3_DEV} is not a non-symlink block device"));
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

    let cdev = CString::new(PATH_A_P3_DEV).map_err(|e| e.to_string())?;
    let cmnt = CString::new(PATH_A_INTENT_MNT).map_err(|e| e.to_string())?;
    let cfs = CString::new("ext4").map_err(|e| e.to_string())?;
    let base_flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let rw_flags = base_flags | libc::MS_SYNCHRONOUS;
    let ro_flags = base_flags | libc::MS_RDONLY;

    // Mount the true root of `/dev/mmcblk0p3` at `/run/mzd-boot/p3-intent`. After Path A
    // `switch_root`, `/` is a `ro,bind` mount of `slots/<slot>/rootfs` with `SB_RDONLY`, so a
    // direct RW mount returns `-EBUSY`. Falling back to `ro` mount -> `MS_REMOUNT` RW exposes
    // the real `mmcblk0p3:/mzd-boot/` while keeping `/` strictly `MNT_READONLY`.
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
            return Err(format!("mount {PATH_A_P3_DEV} rw: {err}"));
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
            return Err(format!("mount {PATH_A_P3_DEV} ro fallback: {ro_err}"));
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

    eprintln!("mzdd: wrote /mzd-boot/next-action={valid}; rebooting into standalone mzd-boot");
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
fn request_path_a_next_action(action: &str) -> Result<(), String> {
    let _ = validate_path_a_next_action(action)?;
    Err("Path A next-action reboot requires Linux".to_owned())
}

fn invoke_boot_menu(stock_backup: &Path) {
    if path_a_p3_has_boot_state() {
        if let Err(e) = request_path_a_next_action("menu") {
            eprintln!("mzdd: Path A boot menu handoff failed (refusing inline fallback): {e}");
        }
        return;
    }
    if let Some(parent) = Path::new(BOOT_MENU_RAN_MARKER).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(BOOT_MENU_RAN_MARKER, b"1\n");
    let installed = detect_installed_os_name();
    let drm_device = std::env::var_os(ENV_DRM_DEVICE)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let args = build_boot_menu_args(stock_backup, installed.as_deref(), drm_device.as_deref());
    spawn_and_wait_quiet(MZD_BOOT_BIN, &args);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebootStockPlan {
    PathANextAction,
    LiveUsbHardwareRestart,
    LegacySplitToob,
    Unavailable,
}

fn choose_reboot_stock_plan(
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

fn invoke_reboot_stock(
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
                        spawn_and_wait_quiet(MZD_BOOT_BIN, &args);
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
            spawn_and_wait_quiet(MZD_BOOT_BIN, &args);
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

fn invoke_uninstall(stock_backup: &Path) {
    if path_a_p3_has_boot_state() {
        if let Err(e) = request_path_a_next_action("confirm-restore") {
            eprintln!(
                "mzdd: Path A restore-factory handoff failed (refusing inline fallback): {e}"
            );
        }
        return;
    }
    if !verify_stock_backup(stock_backup) {
        return;
    }
    let installed = detect_installed_os_name();
    let args = build_uninstall_args(stock_backup, installed.as_deref());
    spawn_and_wait_quiet(MZD_CARRIER_BIN, &args);
}

fn invoke_usb_update(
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
            spawn_and_wait_quiet(MZD_BOOT_BIN, &args);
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
            spawn_and_wait_quiet(MZD_CARRIER_BIN, &args);
            drop(staged);
        }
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

    // Step 1 (< 1 ms): synchronous hardware GPIO43 Reverse + GPIO106 ACC probe + boot1 size + coex reset
    #[cfg(target_os = "linux")]
    let (init_rev, init_acc, boot1_bytes) = {
        if !mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(false) {
            eprintln!("mzdd: startup wl12xx bt_coex_state=1 reset failed (node unavailable)");
        }
        (
            mzd_hal_mazda_gen1::vip::linux::probe_reverse_gpio(),
            mzd_hal_mazda_gen1::vip::linux::probe_acc_on(),
            mzd_hal_mazda_gen1::linux_hw::detect_boot1_bytes(),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let (init_rev, init_acc, boot1_bytes) = (false, true, 0u64);

    let dual_rev = Arc::new(DualSourceReverse::new());
    if init_rev {
        dual_rev.set_gpio(true);
    }

    let proc_cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let live_usb = cmdline_has_live_usb(&proc_cmdline);
    let stock_ok = verify_stock_backup(&cli.stock_backup);
    let can_reboot_stock = live_usb || path_a_p3_has_boot_state() || stock_ok;
    let menu_already_ran =
        Path::new(BOOT_MENU_RAN_MARKER).exists() || cmdline_requests_skip_menu(&proc_cmdline);
    if live_usb {
        eprintln!(
            "mzdd: Live-USB Try mode active (MzdFlags::LIVE_USB=1; USB bundle probe suppressed)"
        );
    }
    let cfg = EngineConfig {
        board_id: "mazda-gen1-cmu".to_string(),
        bt_adapter_name: cli.bt_adapter_name.clone(),
        bose_amp: cli.bose_amp,
        has_backup_camera: true,
        has_hud: false,
        region: cli.region,
        boot1_bytes,
        allow_sim_inject: false, // STRICT: 0x0F00 ALWAYS returns AckStatus::Unsupported on hardware!
        guest_storage_path: cli.guest_dir.to_string_lossy().into_owned(),
        guest_storage_backing: GuestStorageBacking::Boot1,
        guest_storage_quota_bytes: if boot1_bytes > 0 {
            boot1_bytes
        } else {
            16 * 1024 * 1024
        },
        hw_prefs_path: Some(cli.prefs_file.clone()),
        power: PowerConfig {
            prewake_enabled: cli.prewake,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: init_acc,
        },
        oem_policy: OemBusTxPolicy::default(),
        stock_backup_verified: stock_ok,
        can_reboot_stock,
        live_usb,
        boot_menu_already_ran: menu_already_ran,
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
        let _ = engine.time_sources.record(rtc_obs);
    }
    // Keep LVDS dark (0) at boot until DRM modeset completes (`CmdGuestReady` or `DRM_FAILOVER`).
    let desired_pwm = Arc::new(AtomicU16::new(engine.effective_lvds_pwm()));
    let lvds_wake_gen = Arc::new(AtomicU32::new(0));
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
                (None, None)
            }
        }
    };

    #[cfg(target_os = "linux")]
    let mut worker_handles = spawn_linux_workers(LinuxWorkerArgs {
        dual_rev: Arc::clone(&dual_rev),
        desired_pwm: Arc::clone(&desired_pwm),
        lvds_wake_gen: Arc::clone(&lvds_wake_gen),
        inbox: Arc::clone(&hw_inbox),
        vip_tx_queue: Arc::clone(&vip_tx_queue),
        vip_capture: cli.vip_capture.clone(),
        stock_backup: cli.stock_backup.clone(),
        live_usb,
        stop: Arc::clone(&stop_workers),
        wake: wake.clone(),
    });
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&wake, &vip_tx_queue, &cli.vip_capture);
        server.engine.set_hal_ready(true);
        server.publish_shm();
    }

    let mut vip_link = VipLinkState::new();
    let cam_shm_path = cli.run_dir.join(CAM_SHM_FILE);
    let mut cam_demand = CamDemandDriver::new(cam_shm_path.clone());
    let _ = cam_demand.sync(server.engine.dual_rev.is_effective_reverse());
    let mut drm_failover = DrmFailoverController::new(Arc::clone(&lvds_wake_gen), cam_shm_path);
    let mut boot_prompt = BootPromptHost::default();
    let mut active_verified_bundle: Option<VerifiedUsbBundle> = None;

    // Step 4: zero-polling-sleep persistent epoll/poll main reactor loop
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let rev_now = server.engine.dual_rev.is_effective_reverse();
        let mut timeout_ms = server.engine.next_poll_timeout_ms(server.monotonic_ms());
        if (rev_now && !cam_demand.is_synced(true)) || boot_prompt.is_running() {
            // Wake promptly for late-boot `camera.shm` or hosted `mzd-boot usb-prompt` exit codes.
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
                HwEvent::VipRx(msg) => {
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
                HwEvent::UsbBundleChanged(verified) => {
                    if !live_usb {
                        active_verified_bundle = verified.as_deref().cloned();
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

        if !agg.boot_prompt_keys.is_empty() {
            boot_prompt.send_keys(&agg.boot_prompt_keys);
            agg.boot_prompt_keys.clear();
        }

        // Drive `/run/mzd/camera.shm` `demand` directly from fused `REVERSE_ACTIVE`, independent
        // of `drm_failover` mode, so `CAP_REVERSE_RENDER=1` Guests receive zero-copy DMABUF frames
        // immediately while `mzd-cam` stays at 0% idle outside Reverse.
        let _ = cam_demand.sync(server.engine.dual_rev.is_effective_reverse());

        // Store post-DRM-gated PWM BEFORE bumping `lvds_wake_gen` so `mzd-lvds` observes the
        // target PWM via Release-Acquire ordering on the very same wake transition.
        desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);
        if agg.lvds_wake_requested {
            lvds_wake_gen.fetch_add(1, Ordering::Release);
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
                eprintln!(
                    "mzdd: dropping {} BT command(s) because mzd-bt worker is unavailable",
                    agg.bt_commands.len()
                );
                agg.bt_commands.clear();
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(wifi_priority) = agg.radio_coex_wifi_priority.take() {
            if !mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(wifi_priority) {
                eprintln!(
                    "mzdd: failed to write wl12xx bt_coex_state for wifi_priority={wifi_priority}"
                );
                server.engine.flight.record(
                    now_ms,
                    "coex",
                    &format!("write bt_coex_state failed wifi_priority={wifi_priority}"),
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

        // Re-sync post-DRM-gated PWM before spawning failover in case dead-client eviction above
        // just armed `DRM_FAILOVER` on a cold-boot Reverse transition or crash-loop banner.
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

        if agg.request_boot_menu {
            boot_prompt.preempt_now();
            drm_failover.stop();
            #[cfg(target_os = "linux")]
            if !path_a_p3_has_boot_state() {
                stop_workers.store(true, Ordering::Release);
                for h in worker_handles.drain(..) {
                    let _ = h.join();
                }
            }
            invoke_boot_menu(&cli.stock_backup);
            let mut done_out = server
                .engine
                .finish_boot_menu_handover(server.monotonic_ms());
            server.dispatch_outputs(&mut done_out);
            desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);
            #[cfg(target_os = "linux")]
            if !SHUTDOWN_FLAG.load(Ordering::Relaxed) && worker_handles.is_empty() {
                stop_workers.store(false, Ordering::Release);
                worker_handles = spawn_linux_workers(LinuxWorkerArgs {
                    dual_rev: Arc::clone(&dual_rev),
                    desired_pwm: Arc::clone(&desired_pwm),
                    lvds_wake_gen: Arc::clone(&lvds_wake_gen),
                    inbox: Arc::clone(&hw_inbox),
                    vip_tx_queue: Arc::clone(&vip_tx_queue),
                    vip_capture: cli.vip_capture.clone(),
                    stock_backup: cli.stock_backup.clone(),
                    live_usb,
                    stop: Arc::clone(&stop_workers),
                    wake: wake.clone(),
                });
            }
        } else if agg.request_reboot_stock {
            boot_prompt.preempt_now();
            drm_failover.stop();
            let ts_ms = server.monotonic_ms();
            invoke_reboot_stock(
                &cli.stock_backup,
                live_usb,
                &mut server.engine.flight,
                ts_ms,
            );
        } else if agg.request_uninstall {
            boot_prompt.preempt_now();
            drm_failover.stop();
            invoke_uninstall(&cli.stock_backup);
        } else if let Some(ref req) = agg.request_usb_update {
            boot_prompt.preempt_now();
            drm_failover.stop();
            invoke_usb_update(req, active_verified_bundle.as_ref(), &cli.stock_backup);
        }
    }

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

#[cfg(target_os = "linux")]
fn push_hw_event(q: &Arc<PriorityHwInbox>, w: &mzdd_core::server::WakeupHandle, ev: HwEvent) {
    q.push(ev);
    w.wake();
}

#[cfg(target_os = "linux")]
fn push_hw_fault(
    q: &Arc<PriorityHwInbox>,
    w: &mzdd_core::server::WakeupHandle,
    tag: &'static str,
    detail: String,
) {
    push_hw_event(q, w, HwEvent::HwFault(tag, detail));
}

#[cfg(target_os = "linux")]
struct LinuxWorkerArgs {
    dual_rev: Arc<DualSourceReverse>,
    desired_pwm: Arc<AtomicU16>,
    lvds_wake_gen: Arc<AtomicU32>,
    inbox: Arc<PriorityHwInbox>,
    vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    vip_capture: Option<VipCaptureConfig>,
    stock_backup: PathBuf,
    live_usb: bool,
    stop: Arc<AtomicBool>,
    wake: mzdd_core::server::WakeupHandle,
}

#[cfg(target_os = "linux")]
fn spawn_linux_workers(args: LinuxWorkerArgs) -> Vec<std::thread::JoinHandle<()>> {
    let LinuxWorkerArgs {
        dual_rev,
        desired_pwm,
        lvds_wake_gen,
        inbox,
        vip_tx_queue,
        vip_capture,
        stock_backup,
        live_usb,
        stop,
        wake,
    } = args;
    use mzd_hal_mazda_gen1::linux_hw::{LinuxReverseGpio, Rs485RdsPort, UART5_RDS_DEV};
    use mzd_hal_mazda_gen1::lvds_uart::{linux::LvdsUart, LvdsTouchTracker, LVDS_UART_DEV};
    use mzd_hal_mazda_gen1::vip::{
        linux::{VipSpiBus, WdiKicker},
        VipFrame, VipSpiFramer, ATOD_BATTERY_CHANNEL, MSG_ATOD_REQUEST_1, MSG_HB_RESP,
        VIP_IRQ_GPIO, VIP_SPI_DEV,
    };
    use mzd_hal_mazda_gen1::vip_capture::{VipCaptureDir, VipCaptureWriter};
    use mzdd_core::reverse::GPIO43_POLL_INTERVAL_MS;
    use std::thread;
    use std::time::{Duration, Instant};

    let mut handles = Vec::with_capacity(5);

    // 1. GPIO43 Reverse 5 ms pre-opened FD `pread` poller (0 heap allocs/tick!)
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-rev-gpio".into())
            .spawn(move || {
                let mut gpio = LinuxReverseGpio::open_default();
                if !gpio.is_open() {
                    push_hw_fault(
                        &inbox_bg,
                        &wake_bg,
                        "reverse",
                        "GPIO43 open failed at startup (retrying)".to_owned(),
                    );
                }
                let mut last = dual_rev.is_gpio_reverse();
                while !stop_bg.load(Ordering::Relaxed) {
                    let cur = gpio.poll();
                    if cur != last {
                        last = cur;
                        let _ = dual_rev.set_gpio(cur);
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::Gpio43Reverse(cur));
                    }
                    thread::sleep(Duration::from_millis(GPIO43_POLL_INTERVAL_MS));
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-rev-gpio worker: {e}");
                push_hw_fault(
                    &inbox,
                    &wake,
                    "reverse",
                    format!("spawn mzd-rev-gpio failed: {e}"),
                );
            }
        }
    }

    // 2. Renesas VIP SPI + 400 ms DO_WDI watchdog + cold-boot handshake + 5 s `0x0080 [0x03]` ATOD poll
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-vip".into())
            .spawn(move || {
                let mut wdi = WdiKicker::open();
                let mut bus = match VipSpiBus::open(VIP_SPI_DEV, VIP_IRQ_GPIO) {
                    Ok(spi) => {
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::VipBusReady);
                        Some(spi)
                    }
                    Err(e) => {
                        eprintln!(
                            "mzdd: failed to open VIP SPI {VIP_SPI_DEV} / IRQ gpio{VIP_IRQ_GPIO}: {e} (HAL_READY remains 0; keeping DO_WDI alive)"
                        );
                        push_hw_fault(
                            &inbox_bg,
                            &wake_bg,
                            "vip",
                            format!("VipSpiBus::open({VIP_SPI_DEV}) failed: {e}"),
                        );
                        None
                    }
                };

                let mut framer = VipSpiFramer::new();
                framer.enqueue_startup_handshake();

                let mut capture =
                    vip_capture
                        .as_ref()
                        .and_then(|cfg| match VipCaptureWriter::open(cfg) {
                            Ok(w) => Some(w),
                            Err(e) => {
                                eprintln!(
                                    "mzdd: failed to open vip capture '{}': {e}",
                                    cfg.path.display()
                                );
                                None
                            }
                        });
                let vip_started = Instant::now();
                let mut initial_pending = bus.as_ref().is_some_and(|s| s.is_irq_low());
                let mut last_hb = Instant::now();
                let mut last_atod: Option<Instant> = None;
                let mut last_alive_push: Option<Instant> = None;
                let mut spi_err_count: u64 = 0;

                while !stop_bg.load(Ordering::Relaxed) {
                    if let Some(seq) = wdi.kick_if_due() {
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::WdiTick(seq));
                    }
                    let Some(ref mut spi) = bus else {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    };

                    if let Ok(mut q) = vip_tx_queue.lock() {
                        while let Some(msg) = q.pop_front() {
                            framer.enqueue(msg);
                        }
                    }

                    if last_hb.elapsed() >= Duration::from_millis(900) && framer.tx_queue_len() < 8
                    {
                        last_hb = Instant::now();
                        framer.enqueue(VipMessage::empty(MSG_HB_RESP));
                    }
                    if framer.is_link_ready()
                        && framer.tx_queue_len() < 8
                        && last_atod.map_or(true, |t| t.elapsed() >= Duration::from_secs(5))
                    {
                        last_atod = Some(Instant::now());
                        // Bench-verified Mazda Gen-1 12 V battery ADC channel poll: `0x0080 [0x03]`.
                        framer
                            .enqueue(VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]));
                    }

                    let got_irq = if initial_pending {
                        initial_pending = false;
                        true
                    } else {
                        spi.wait_irq(50)
                    };

                    if got_irq {
                        let (wire, sent_data) = framer.next_tx_frame();
                        match spi.transfer(&wire) {
                            Ok(rx) => {
                                let ts_ms = vip_started.elapsed().as_millis() as u64;
                                if sent_data {
                                    if let Some(ref mut cap) = capture {
                                        if let VipFrame::Data(tx_msg) = VipFrame::decode(&wire) {
                                            cap.record(ts_ms, VipCaptureDir::Tx, &tx_msg);
                                        }
                                    }
                                }
                                match framer.on_rx_frame(&rx, sent_data) {
                                    VipFrame::Data(msg) => {
                                        if let Some(ref mut cap) = capture {
                                            cap.record(ts_ms, VipCaptureDir::Rx, &msg);
                                        }
                                        last_alive_push = Some(Instant::now());
                                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::VipRx(msg));
                                    }
                                    VipFrame::Ack
                                        if last_alive_push.map_or(true, |t| {
                                            t.elapsed() >= Duration::from_secs(1)
                                        }) =>
                                    {
                                        last_alive_push = Some(Instant::now());
                                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::VipAlive);
                                    }
                                    _ => {}
                                }
                            }
                            Err(e) => {
                                spi_err_count = spi_err_count.saturating_add(1);
                                if should_log_drop(spi_err_count) {
                                    eprintln!(
                                        "mzdd: VIP SPI transfer failed (count={spi_err_count}): {e}"
                                    );
                                    push_hw_fault(
                                        &inbox_bg,
                                        &wake_bg,
                                        "vip",
                                        format!("SPI transfer failed count={spi_err_count}: {e}"),
                                    );
                                }
                            }
                        }
                    }
                }
                if let Some(ref mut cap) = capture {
                    cap.flush();
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-vip worker: {e}");
                push_hw_fault(&inbox, &wake, "vip", format!("spawn mzd-vip failed: {e}"));
            }
        }
    }

    // 3. LVDS UART1 100 Hz RT multi-touch & hardware brightness thread
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-lvds".into())
            .spawn(move || {
                let mut lvds = match LvdsUart::open(LVDS_UART_DEV) {
                    Ok(u) => u,
                    Err(e) => {
                        eprintln!(
                            "mzdd: failed to open LVDS UART {LVDS_UART_DEV}: {e} (touchscreen & backlight control unavailable)"
                        );
                        push_hw_fault(
                            &inbox_bg,
                            &wake_bg,
                            "lvds",
                            format!("LvdsUart::open({LVDS_UART_DEV}) failed: {e}"),
                        );
                        return;
                    }
                };
                lvds.enable_realtime_priority();
                // Do NOT call `send_cold_wake()` before DRM modeset (`drmModeSetCrtc`): the
                // Mazda3 Display MCU ignores wake/PWM frames received prior to LVDS pixel-clock
                // lock. `LvdsSyncState` waits for `lvds_wake_gen` (bumped on `CmdGuestReady` or
                // `DRM_FAILOVER` first `SETCRTC`) before running `send_cold_wake()` + PWM.
                let mut sync = LvdsSyncState::default();
                let mut touch_tracker = LvdsTouchTracker::new();
                let mut raw_seq = 0u32;
                let mut seq = 0u32;
                let mut pwm_err_count: u64 = 0;
                let started = Instant::now();
                while !stop_bg.load(Ordering::Relaxed) {
                    lvds.wait_next_poll_slot();
                    // Load `lvds_wake_gen` FIRST (Acquire) then `desired_pwm` (Acquire) to pair
                    // with reactor `desired_pwm.store(Release)` -> `lvds_wake_gen.fetch_add(Release)`.
                    let gen = lvds_wake_gen.load(Ordering::Acquire);
                    let cur = desired_pwm.load(Ordering::Acquire);
                    match sync.next_action(cur, gen) {
                        LvdsSyncAction::None => {}
                        LvdsSyncAction::ColdWakeAndSetBrightness(pwm) => {
                            lvds.send_cold_wake();
                            match lvds.set_brightness(pwm) {
                                Ok(()) => sync.record_brightness_applied(pwm),
                                Err(e) => {
                                    pwm_err_count = pwm_err_count.saturating_add(1);
                                    if should_log_drop(pwm_err_count) {
                                        eprintln!(
                                            "mzdd: LVDS set_brightness({pwm}) failed (count={pwm_err_count}): {e}"
                                        );
                                    }
                                }
                            }
                        }
                        LvdsSyncAction::SetBrightness(pwm) => match lvds.set_brightness(pwm) {
                            Ok(()) => sync.record_brightness_applied(pwm),
                            Err(e) => {
                                pwm_err_count = pwm_err_count.saturating_add(1);
                                if should_log_drop(pwm_err_count) {
                                    eprintln!(
                                        "mzdd: LVDS set_brightness({pwm}) failed (count={pwm_err_count}): {e}"
                                    );
                                }
                            }
                        },
                    }
                    let ts_ms = started.elapsed().as_millis() as u32;
                    let transitions = match lvds.poll_touch_frame(ts_ms, &mut raw_seq) {
                        Some(batch) => touch_tracker.process_frame(&batch, ts_ms, &mut seq),
                        None => touch_tracker.poll_timeout_release(ts_ms, &mut seq),
                    };
                    for &ev in transitions.as_slice() {
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::LvdsTouch(ev));
                    }
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-lvds worker: {e}");
                push_hw_fault(&inbox, &wake, "lvds", format!("spawn mzd-lvds failed: {e}"));
            }
        }
    }

    // 4. UART5 RS-485 `jciTds` SDLP background reader (optional when /dev/ttymxc4 is present)
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-rds".into())
            .spawn(move || {
                let mut port = match Rs485RdsPort::open_default_result() {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("mzdd: UART5 RS-485 RDS port {UART5_RDS_DEV} unavailable: {e}");
                        push_hw_fault(
                            &inbox_bg,
                            &wake_bg,
                            "rds",
                            format!("Rs485RdsPort::open({UART5_RDS_DEV}) failed: {e}"),
                        );
                        return;
                    }
                };
                let mut groups = Vec::with_capacity(16);
                while !stop_bg.load(Ordering::Relaxed) {
                    let read_bytes = port.poll_rds_groups_into(&mut groups);
                    if !groups.is_empty() {
                        push_hw_event(
                            &inbox_bg,
                            &wake_bg,
                            HwEvent::RdsGroups(std::mem::take(&mut groups)),
                        );
                    } else if read_bytes == 0 {
                        // Guard against tight busy-spin if the TTY returns immediate EOF/error.
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-rds worker: {e}");
                push_hw_fault(&inbox, &wake, "rds", format!("spawn mzd-rds failed: {e}"));
            }
        }
    }

    // 5. Removable-only `/dev/sd*` USB OS bundle probe (`verify-bundle --json`, zero mmcblk/mtd).
    //    Suppressed in Live-USB Try mode (`mzd_boot.live_usb=1`) so no OS ever prompts to Try or
    //    Install from the stick it is currently booted from.
    if !live_usb {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-usb-probe".into())
            .spawn(move || {
                let mut probe = usb_probe::UsbBundleProbe::new(stock_backup);
                while !stop_bg.load(Ordering::Relaxed) {
                    if let Some(change) = probe.poll_once() {
                        push_hw_event(
                            &inbox_bg,
                            &wake_bg,
                            HwEvent::UsbBundleChanged(change.map(Box::new)),
                        );
                    }
                    // Poll every 100 ms when an OS bundle is mounted (fast unplug preemption),
                    // or 500 ms when idle, waking every 50 ms on stop.
                    let steps = if probe.has_active_bundle() { 2 } else { 10 };
                    for _ in 0..steps {
                        if stop_bg.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-usb-probe worker: {e}");
                push_hw_fault(
                    &inbox,
                    &wake,
                    "usb",
                    format!("spawn mzd-usb-probe failed: {e}"),
                );
            }
        }
    }

    handles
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
    fn lvds_sync_state_waits_for_post_drm_wake_gen_and_forces_cold_wake() {
        let mut sync = LvdsSyncState::default();

        // Pre-modeset (wake_gen == 0): stay silent even if target_pwm is non-zero.
        assert_eq!(sync.next_action(0, 0), LvdsSyncAction::None);
        assert_eq!(sync.next_action(5_000, 0), LvdsSyncAction::None);

        // Post-DRM modeset (CmdGuestReady or DRM_FAILOVER SETCRTC bumps wake_gen 0 -> 1):
        // must trigger ColdWakeAndSetBrightness(5000)!
        assert_eq!(
            sync.next_action(5_000, 1),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);

        // Steady state sends nothing; subsequent brightness change sends SetBrightness only.
        assert_eq!(sync.next_action(5_000, 1), LvdsSyncAction::None);
        assert_eq!(
            sync.next_action(7_500, 1),
            LvdsSyncAction::SetBrightness(7_500)
        );
        sync.record_brightness_applied(7_500);

        // Screen off -> back on forces ColdWakeAndSetBrightness again.
        assert_eq!(sync.next_action(0, 1), LvdsSyncAction::SetBrightness(0));
        sync.record_brightness_applied(0);
        assert_eq!(
            sync.next_action(5_000, 1),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);

        // Guest restart / DRM failover bumping wake_gen 1 -> 2 forces ColdWakeAndSetBrightness
        // even when target_pwm is unchanged (5000 == last_pwm)!
        assert_eq!(
            sync.next_action(5_000, 2),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);
        assert_eq!(sync.next_action(5_000, 2), LvdsSyncAction::None);

        // Stealth pre-wake: wake_gen bumps while target_pwm == 0 -> stays dark, then wakes
        // with ColdWakeAndSetBrightness the moment ACC turns ON (target_pwm > 0)!
        let mut stealth = LvdsSyncState::default();
        assert_eq!(stealth.next_action(0, 1), LvdsSyncAction::None);
        assert_eq!(
            stealth.next_action(5_000, 1),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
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

        // P1-2: `path_a_p3_root_has_boot_state` returns true ONLY for regular non-symlink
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
    fn priority_hw_inbox_preserves_safety_lane_and_touch_lift_under_flood() {
        let inbox = PriorityHwInbox::new();

        // Saturate Lane 2 with 200 Touch Move events and Lane 1 with 300 VIP frames.
        for i in 0..200u32 {
            inbox.push(HwEvent::LvdsTouch(MzdInputEvent::touch(
                i,
                0,
                InputPhase::Move,
                (i as i16) % 800,
                200,
                i,
            )));
        }
        for i in 0..300u16 {
            inbox.push(HwEvent::VipRx(VipMessage::empty(0x0100 + (i % 16))));
        }
        // Push critical finger-lift Up event into the already-saturated Lane 2!
        inbox.push(HwEvent::LvdsTouch(MzdInputEvent::touch(
            999,
            0,
            InputPhase::Up,
            400,
            200,
            999,
        )));
        // Push Lane 0 safety/lifecycle events AFTER the floods.
        inbox.push(HwEvent::Gpio43Reverse(true));
        inbox.push(HwEvent::Gpio43Reverse(false));
        inbox.push(HwEvent::Gpio43Reverse(true));
        inbox.push(HwEvent::WdiTick(1));
        inbox.push(HwEvent::WdiTick(42));
        inbox.push(HwEvent::VipBusReady);
        inbox.push(HwEvent::BtUpdate(BtBackendUpdate::AdapterState {
            discoverable: false,
            pairable: false,
        }));
        inbox.push(HwEvent::HwFault("vip", "test fault".to_owned()));

        let mut drained = Vec::new();
        inbox.drain_prioritized(&mut drained);

        // Verify Lane 0 drained FIRST with coalesced latest state.
        assert!(matches!(drained[0], HwEvent::Gpio43Reverse(true)));
        assert!(matches!(drained[1], HwEvent::WdiTick(42)));
        assert!(matches!(drained[2], HwEvent::VipBusReady));
        assert!(matches!(
            drained[3],
            HwEvent::BtUpdate(BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false
            })
        ));
        assert!(matches!(drained[4], HwEvent::HwFault("vip", _)));

        // Lane 1 bounded at VIP_RX_QUEUE_CAP (256), strictly before Lane 2!
        let vip_count = drained
            .iter()
            .filter(|e| matches!(e, HwEvent::VipRx(_)))
            .count();
        assert_eq!(vip_count, VIP_RX_QUEUE_CAP);
        let first_touch_idx = drained
            .iter()
            .position(|e| matches!(e, HwEvent::LvdsTouch(_)))
            .expect("touch events present");
        let last_vip_idx = drained
            .iter()
            .rposition(|e| matches!(e, HwEvent::VipRx(_)))
            .expect("vip events present");
        assert!(last_vip_idx < first_touch_idx);

        // Critical Touch Up MUST have survived saturation by displacing a stale Move!
        let touch_events: Vec<MzdInputEvent> = drained
            .iter()
            .filter_map(|e| match e {
                HwEvent::LvdsTouch(ev) => Some(*ev),
                _ => None,
            })
            .collect();
        assert_eq!(touch_events.len(), LVDS_TOUCH_QUEUE_CAP);
        assert!(touch_events
            .iter()
            .any(|ev| ev.phase == InputPhase::Up as u8 && ev.seq == 999));

        // Drop counters accurately recorded overflows without dropping critical touch transitions.
        let st = inbox.inner.lock().unwrap();
        assert!(st.vip_rx_drops > 0);
        assert!(st.touch_move_drops > 0);
        assert_eq!(st.touch_critical_drops, 0);
    }
}
