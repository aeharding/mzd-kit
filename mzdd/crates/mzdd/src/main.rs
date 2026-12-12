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

mod drm_failover;

use drm_failover::{CamDemandDriver, DrmFailoverController};
use mzd_hal_mazda_gen1::vip::{encode_hw_command, VipLinkState, VipMessage};
use mzd_hal_mazda_gen1::vip_capture::{
    VipCaptureConfig, VipUnthrottledFilter, DEFAULT_VIP_CAPTURE_MAX_BYTES,
    DEFAULT_VIP_CAPTURE_THROTTLE_MS,
};
use mzd_protocol::{
    runtime_dir, GuestStorageBacking, MzdInputEvent, VehicleRegion, CAM_SHM_FILE, ENV_GUEST_DIR,
};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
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
    let mut stock_backup = PathBuf::from(DEFAULT_STOCK_BACKUP_PATH);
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
                    stock_backup = PathBuf::from(v);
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
            _ => {}
        }
    }

    let vip_capture = build_vip_capture_config(
        vip_capture_path,
        vip_capture_unthrottled.as_deref(),
        vip_capture_max_bytes,
        vip_capture_throttle_ms,
    );

    CliArgs {
        run_dir,
        guest_dir,
        prefs_file,
        bose_amp,
        prewake,
        region,
        stock_backup,
        vip_capture,
    }
}

fn invoke_reboot_stock(stock_backup: &Path) {
    if !verify_stock_backup(stock_backup) {
        return;
    }
    let backup_str = stock_backup.to_string_lossy().into_owned();
    let bin = "/bin/mzd-boot";
    if Path::new(bin).is_file() {
        if let Ok(mut child) = Command::new(bin)
            .args(["reboot-stock", "--stock-toob", &backup_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            let _ = child.wait();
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
        let _ = mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(false);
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

    let stock_ok = verify_stock_backup(&cli.stock_backup);
    let cfg = EngineConfig {
        board_id: "mazda-gen1-cmu".to_string(),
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
    };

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

    let hw_inbox: Arc<Mutex<VecDeque<HwEvent>>> = Arc::new(Mutex::new(VecDeque::with_capacity(64)));
    let vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>> =
        Arc::new(Mutex::new(VecDeque::with_capacity(64)));
    let stop_workers = Arc::new(AtomicBool::new(false));
    let wake = server.wakeup_handle();

    // Step 3: spawn lean Linux hardware worker threads
    #[cfg(target_os = "linux")]
    let alsa_worker = mzd_hal_mazda_gen1::linux_hw::AsyncAlsaWorker::spawn();

    #[cfg(target_os = "linux")]
    spawn_linux_workers(LinuxWorkerArgs {
        dual_rev: Arc::clone(&dual_rev),
        desired_pwm: Arc::clone(&desired_pwm),
        lvds_wake_gen: Arc::clone(&lvds_wake_gen),
        inbox: Arc::clone(&hw_inbox),
        vip_tx_queue: Arc::clone(&vip_tx_queue),
        vip_capture: cli.vip_capture.clone(),
        stop: Arc::clone(&stop_workers),
        wake,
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

    // Step 4: zero-polling-sleep persistent epoll/poll main reactor loop
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let rev_now = server.engine.dual_rev.is_effective_reverse();
        let mut timeout_ms = server.engine.next_poll_timeout_ms(server.monotonic_ms());
        if rev_now && !cam_demand.is_synced(true) {
            // Retry promptly until `mzd-cam` creates `/run/mzd/camera.shm` after late boot.
            timeout_ms = timeout_ms.min(25);
        }
        server.wait_readable(timeout_ms);

        // `poll_sockets_with()` drops DRM master synchronously BEFORE clearing `DRM_FAILOVER`
        // in `state.shm` or sending `Ack::Ok` to `CmdClaimDrmMaster`, and drains IPC events once.
        let mut agg = server.poll_sockets_with(|| drm_failover.stop());

        let mut batch = Vec::new();
        if let Ok(mut q) = hw_inbox.lock() {
            while let Some(ev) = q.pop_front() {
                batch.push(ev);
            }
        }
        let now_ms = server.monotonic_ms();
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
            }
        }

        let tick_out = server.engine.tick(now_ms);
        merge_step(&mut agg, tick_out);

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
                    if txq.len() < 64 {
                        txq.push_back(m);
                    }
                }
                for cmd in agg.bus_tx.drain(..) {
                    if txq.len() < 64 {
                        txq.push_back(encode_hw_command(cmd));
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(hw) = agg.audio_hw {
            alsa_worker.submit(hw);
        }
        #[cfg(target_os = "linux")]
        if let Some(wifi_priority) = agg.radio_coex_wifi_priority.take() {
            let _ = mzd_hal_mazda_gen1::linux_hw::write_wl12xx_bt_coex(wifi_priority);
        }
        if let Some(pid) = agg.evict_guest_pid.take() {
            let own_pid = unsafe { libc::getpid() };
            if pid > 1 && pid != own_pid {
                unsafe {
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
                server.drop_clients_by_pid(pid);
            }
        }

        // If HW/tick transitions disarmed failover (e.g., Reverse exit), drop DRM master BEFORE
        // publishing `DRM_FAILOVER -> 0` in `state.shm` / broadcasting events.
        if !server.engine.is_drm_failover_active() {
            drm_failover.stop();
        }

        // Dispatch HW/tick outputs once (dead clients evicted here also update DRM failover state).
        server.dispatch_outputs(&mut agg);

        // Re-sync post-DRM-gated PWM before spawning failover in case dead-client eviction above
        // just armed `DRM_FAILOVER` on a cold-boot Reverse transition or crash-loop banner.
        desired_pwm.store(server.engine.effective_lvds_pwm(), Ordering::Release);

        // Level-triggered sync guarantees DRM failover can NEVER miss a Guest crash, recovery,
        // or CrashLoopBanner <-> ReverseCamera mode switch!
        drm_failover.set_mode(server.engine.drm_failover_mode());

        if agg.request_reboot_stock {
            drm_failover.stop();
            invoke_reboot_stock(&cli.stock_backup);
        }
    }

    stop_workers.store(true, Ordering::Release);
    let _ = cam_demand.sync(false);
    drm_failover.stop();
}

#[cfg(target_os = "linux")]
struct LinuxWorkerArgs {
    dual_rev: Arc<DualSourceReverse>,
    desired_pwm: Arc<AtomicU16>,
    lvds_wake_gen: Arc<AtomicU32>,
    inbox: Arc<Mutex<VecDeque<HwEvent>>>,
    vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    vip_capture: Option<VipCaptureConfig>,
    stop: Arc<AtomicBool>,
    wake: mzdd_core::server::WakeupHandle,
}

#[cfg(target_os = "linux")]
fn spawn_linux_workers(args: LinuxWorkerArgs) {
    let LinuxWorkerArgs {
        dual_rev,
        desired_pwm,
        lvds_wake_gen,
        inbox,
        vip_tx_queue,
        vip_capture,
        stop,
        wake,
    } = args;
    use mzd_hal_mazda_gen1::linux_hw::{LinuxReverseGpio, Rs485RdsPort};
    use mzd_hal_mazda_gen1::lvds_uart::{linux::LvdsUart, LVDS_UART_DEV};
    use mzd_hal_mazda_gen1::vip::{
        linux::{VipSpiBus, WdiKicker},
        VipFrame, VipSpiFramer, ATOD_BATTERY_CHANNEL, MSG_ATOD_REQUEST_1, MSG_HB_RESP,
        VIP_IRQ_GPIO, VIP_SPI_DEV,
    };
    use mzd_hal_mazda_gen1::vip_capture::{VipCaptureDir, VipCaptureWriter};
    use mzdd_core::reverse::GPIO43_POLL_INTERVAL_MS;
    use std::thread;
    use std::time::{Duration, Instant};

    let push_event =
        |q: &Arc<Mutex<VecDeque<HwEvent>>>, w: &mzdd_core::server::WakeupHandle, ev: HwEvent| {
            if let Ok(mut g) = q.lock() {
                if g.len() < 256 {
                    g.push_back(ev);
                }
            }
            w.wake();
        };

    // 1. GPIO43 Reverse 5 ms pre-opened FD `pread` poller (0 heap allocs/tick!)
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        let _ = thread::Builder::new()
            .name("mzd-rev-gpio".into())
            .spawn(move || {
                let mut gpio = LinuxReverseGpio::open_default();
                let mut last = dual_rev.is_gpio_reverse();
                while !stop_bg.load(Ordering::Relaxed) {
                    let cur = gpio.poll();
                    if cur != last {
                        last = cur;
                        let _ = dual_rev.set_gpio(cur);
                        push_event(&inbox_bg, &wake_bg, HwEvent::Gpio43Reverse(cur));
                    }
                    thread::sleep(Duration::from_millis(GPIO43_POLL_INTERVAL_MS));
                }
            });
    }

    // 2. Renesas VIP SPI + 400 ms DO_WDI watchdog + cold-boot handshake + 5 s `0x0080 [0x03]` ATOD poll
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        let _ = thread::Builder::new()
            .name("mzd-vip".into())
            .spawn(move || {
                let mut wdi = WdiKicker::open();
                let mut bus = VipSpiBus::open(VIP_SPI_DEV, VIP_IRQ_GPIO).ok();
                push_event(&inbox_bg, &wake_bg, HwEvent::VipBusReady);

                let mut framer = VipSpiFramer::new();
                framer.enqueue_startup_handshake();

                let mut capture = vip_capture
                    .as_ref()
                    .and_then(|cfg| VipCaptureWriter::open(cfg).ok());
                let vip_started = Instant::now();
                let mut initial_pending = bus.as_ref().is_some_and(|s| s.is_irq_low());
                let mut last_hb = Instant::now();
                let mut last_atod: Option<Instant> = None;
                let mut last_alive_push: Option<Instant> = None;

                while !stop_bg.load(Ordering::Relaxed) {
                    if let Some(seq) = wdi.kick_if_due() {
                        push_event(&inbox_bg, &wake_bg, HwEvent::WdiTick(seq));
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
                        if let Ok(rx) = spi.transfer(&wire) {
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
                                    push_event(&inbox_bg, &wake_bg, HwEvent::VipRx(msg));
                                }
                                VipFrame::Ack
                                    if last_alive_push.map_or(true, |t| {
                                        t.elapsed() >= Duration::from_secs(1)
                                    }) =>
                                {
                                    last_alive_push = Some(Instant::now());
                                    push_event(&inbox_bg, &wake_bg, HwEvent::VipAlive);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if let Some(ref mut cap) = capture {
                    cap.flush();
                }
            });
    }

    // 3. LVDS UART1 100 Hz RT multi-touch & hardware brightness thread
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        let _ = thread::Builder::new()
            .name("mzd-lvds".into())
            .spawn(move || {
                let Ok(mut lvds) = LvdsUart::open(LVDS_UART_DEV) else {
                    return;
                };
                lvds.enable_realtime_priority();
                // Do NOT call `send_cold_wake()` before DRM modeset (`drmModeSetCrtc`): the
                // Mazda3 Display MCU ignores wake/PWM frames received prior to LVDS pixel-clock
                // lock. `LvdsSyncState` waits for `lvds_wake_gen` (bumped on `CmdGuestReady` or
                // `DRM_FAILOVER` first `SETCRTC`) before running `send_cold_wake()` + PWM.
                let mut sync = LvdsSyncState::default();
                let mut seq = 0u32;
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
                            if lvds.set_brightness(pwm).is_ok() {
                                sync.record_brightness_applied(pwm);
                            }
                        }
                        LvdsSyncAction::SetBrightness(pwm) => {
                            if lvds.set_brightness(pwm).is_ok() {
                                sync.record_brightness_applied(pwm);
                            }
                        }
                    }
                    let ts_ms = started.elapsed().as_millis() as u32;
                    if let Some(batch) = lvds.poll_touch_frame(ts_ms, &mut seq) {
                        for &ev in batch.as_slice() {
                            push_event(&inbox_bg, &wake_bg, HwEvent::LvdsTouch(ev));
                        }
                    }
                }
            });
    }

    // 4. UART5 RS-485 `jciTds` SDLP background reader (optional when /dev/ttymxc4 is present)
    {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake;
        let _ = thread::Builder::new()
            .name("mzd-rds".into())
            .spawn(move || {
                let Some(mut port) = Rs485RdsPort::open_default() else {
                    return;
                };
                let mut groups = Vec::with_capacity(16);
                while !stop_bg.load(Ordering::Relaxed) {
                    let read_bytes = port.poll_rds_groups_into(&mut groups);
                    if !groups.is_empty() {
                        push_event(
                            &inbox_bg,
                            &wake_bg,
                            HwEvent::RdsGroups(std::mem::take(&mut groups)),
                        );
                    } else if read_bytes == 0 {
                        // Guard against tight busy-spin if the TTY returns immediate EOF/error.
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            });
    }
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
}
