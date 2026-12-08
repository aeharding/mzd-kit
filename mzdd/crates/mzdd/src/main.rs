// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdd` — Lean ARMv7 Mazda Connect Gen-1 Hardware & Safety Daemon.
//!
//! Startup order (`< 20 ms`, target `< 5 ms`):
//! 1. Synchronously probe `GPIO43` (`DI_VIP_SHIFTR`) + `GPIO106` (`DI_ACC_SENSE`) + stock backup.
//! 2. Immediately create & map `/run/mzd/state.shm` (`MZDS` 64 B seqlock) and bind
//!    `/run/mzd/input.sock` (16 B binary) + `/run/mzd/hal.sock` (binary C-ABI + TLV) BEFORE
//!    VIP SPI or LVDS UART1 settle.
//! 3. Spawn background hardware threads (`mzd-rev-gpio`, `mzd-vip`, `mzd-lvds`, `mzd-alsa`,
//!    `mzd-rds`, dormant `mzd-drm-failover`) waking the `epoll` reactor via `eventfd`.
//! 4. `0x0F00 CmdSimInject` ALWAYS fails closed with `AckStatus::Unsupported`.

mod drm_failover;

use drm_failover::DrmFailoverController;
use mzd_hal_mazda_gen1::engine::{EngineConfig, MzdCoreEngine};
use mzd_hal_mazda_gen1::power::{
    verify_stock_backup, PowerConfig, DEFAULT_STOCK_BACKUP_PATH, PREWAKE_DEFAULT_HOLD_MS,
};
use mzd_hal_mazda_gen1::reverse::DualSourceReverse;
use mzd_hal_mazda_gen1::server::{merge_step, MzdRuntimeServer};
use mzd_hal_mazda_gen1::tuner::OemBusTxPolicy;
use mzd_hal_mazda_gen1::vip::VipMessage;
use mzd_protocol::{runtime_dir, GuestStorageBacking, MzdInputEvent, ENV_GUEST_DIR};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
enum HwEvent {
    Gpio43Reverse(bool),
    VipRx(VipMessage),
    VipBusReady,
    WdiTick(u32),
    LvdsTouch(MzdInputEvent),
    RdsPairs(Vec<(String, String)>),
}

struct CliArgs {
    run_dir: PathBuf,
    guest_dir: PathBuf,
    bose_amp: bool,
    prewake: bool,
    stock_backup: PathBuf,
}

fn parse_args() -> CliArgs {
    let mut run_dir = runtime_dir();
    let mut guest_dir = std::env::var_os(ENV_GUEST_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/mzd/guest/default"));
    let mut bose_amp = std::env::var("MZD_BOSE_AMP")
        .map(|v| v != "0")
        .unwrap_or(true);
    let mut prewake = std::env::var("MZD_ENABLE_PREWAKE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mut stock_backup = PathBuf::from(DEFAULT_STOCK_BACKUP_PATH);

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
            "--bose" => bose_amp = true,
            "--standard" => bose_amp = false,
            "--enable-prewake" => prewake = true,
            "--stock-backup" => {
                if let Some(v) = it.next() {
                    stock_backup = PathBuf::from(v);
                }
            }
            _ => {}
        }
    }

    CliArgs {
        run_dir,
        guest_dir,
        bose_amp,
        prewake,
        stock_backup,
    }
}

fn invoke_reboot_stock(stock_backup: &Path) {
    if !verify_stock_backup(stock_backup) {
        return;
    }
    let backup_str = stock_backup.to_string_lossy().into_owned();
    let candidates: [(&str, [&str; 3]); 2] = [
        (
            "/bin/mzd-boot",
            ["reboot-stock", "--stock-toob", &backup_str],
        ),
        (
            "/bin/greenlight-boot",
            ["kexec-stock", "--ffx00-image", &backup_str],
        ),
    ];
    for (bin, args) in candidates {
        if Path::new(bin).is_file() {
            if let Ok(mut child) = Command::new(bin)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = child.wait();
                return;
            }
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

    // Step 1 (< 1 ms): synchronous hardware GPIO43 Reverse + GPIO106 ACC probe
    #[cfg(target_os = "linux")]
    let (init_rev, init_acc) = (
        mzd_hal_mazda_gen1::vip::linux::probe_reverse_gpio(),
        mzd_hal_mazda_gen1::vip::linux::probe_acc_on(),
    );
    #[cfg(not(target_os = "linux"))]
    let (init_rev, init_acc) = (false, true);

    let dual_rev = Arc::new(DualSourceReverse::new());
    if init_rev {
        dual_rev.set_gpio(true);
    }

    let stock_ok = verify_stock_backup(&cli.stock_backup);
    let cfg = EngineConfig {
        board_id: "mazda-gen1-cmu".to_string(),
        bose_amp: cli.bose_amp,
        allow_sim_inject: false, // STRICT: 0x0F00 ALWAYS returns AckStatus::Unsupported on hardware!
        guest_storage_path: cli.guest_dir.to_string_lossy().into_owned(),
        guest_storage_backing: GuestStorageBacking::Boot1,
        guest_storage_quota_bytes: 16 * 1024 * 1024,
        power: PowerConfig {
            prewake_enabled: cli.prewake,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: init_acc,
        },
        oem_policy: OemBusTxPolicy::default(),
        stock_backup_verified: stock_ok,
    };

    // Step 2 (< 5 ms): map state.shm + bind input.sock + hal.sock BEFORE VIP/LVDS settle!
    let engine = MzdCoreEngine::new(cfg, Arc::clone(&dual_rev));
    let desired_pwm = Arc::new(AtomicU16::new(engine.desired_backlight_pwm()));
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
    let alsa_worker = mzd_hal_mazda_gen1::audio::linux::AsyncAlsaWorker::spawn();

    #[cfg(target_os = "linux")]
    spawn_linux_workers(
        Arc::clone(&dual_rev),
        Arc::clone(&desired_pwm),
        Arc::clone(&hw_inbox),
        Arc::clone(&vip_tx_queue),
        Arc::clone(&stop_workers),
        wake,
    );
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&wake, &vip_tx_queue);
        server.engine.set_hal_ready(true);
        server.publish_shm();
    }

    let mut drm_failover = DrmFailoverController::default();

    // Step 4: zero-polling-sleep epoll/poll main reactor loop
    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let timeout_ms = if server.engine.backlight.is_ramping() {
            16
        } else {
            100
        };
        server.wait_readable(timeout_ms);

        let mut agg = server.poll_sockets();

        // Drain hardware thread inbox
        let mut batch = Vec::new();
        if let Ok(mut q) = hw_inbox.lock() {
            while let Some(ev) = q.pop_front() {
                batch.push(ev);
            }
        }
        let now_ms = server.monotonic_ms();
        for ev in batch {
            match ev {
                HwEvent::Gpio43Reverse(engaged) => {
                    merge_step(&mut agg, server.engine.on_gpio43_edge(engaged, now_ms));
                }
                HwEvent::VipRx(msg) => {
                    merge_step(&mut agg, server.engine.on_vip_message(msg, now_ms));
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
                HwEvent::RdsPairs(pairs) => {
                    if let Some(evt) = server.engine.on_rds_pairs(&pairs) {
                        agg.hal_events.push(evt);
                    }
                }
            }
        }

        let tick_out = server.engine.tick(now_ms);
        merge_step(&mut agg, tick_out);

        if let Some(pwm) = agg.desired_pwm {
            desired_pwm.store(pwm, Ordering::Release);
        }
        if !agg.vip_tx.is_empty() {
            if let Ok(mut txq) = vip_tx_queue.lock() {
                for m in agg.vip_tx.drain(..) {
                    if txq.len() < 64 {
                        txq.push_back(m);
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(hw) = agg.audio_hw {
            alsa_worker.submit(hw);
        }
        if let Some(active) = agg.drm_failover_changed {
            drm_failover.set_active(active);
        }

        server.dispatch_outputs(&agg);

        if agg.request_reboot_stock {
            drm_failover.stop();
            invoke_reboot_stock(&cli.stock_backup);
        }
    }

    stop_workers.store(true, Ordering::Release);
    drm_failover.stop();
}

#[cfg(target_os = "linux")]
fn spawn_linux_workers(
    dual_rev: Arc<DualSourceReverse>,
    desired_pwm: Arc<AtomicU16>,
    inbox: Arc<Mutex<VecDeque<HwEvent>>>,
    vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    stop: Arc<AtomicBool>,
    wake: mzd_hal_mazda_gen1::server::WakeupHandle,
) {
    use mzd_hal_mazda_gen1::lvds_uart::{linux::LvdsUart, LVDS_UART_DEV};
    use mzd_hal_mazda_gen1::reverse::{linux::LinuxReverseGpio, GPIO43_POLL_INTERVAL_MS};
    use mzd_hal_mazda_gen1::tuner::linux::Rs485RdsPort;
    use mzd_hal_mazda_gen1::vip::{
        linux::{VipSpiBus, WdiKicker},
        VipFrame, FRAME_ACK, FRAME_IDLE, MSG_HB_RESP, VIP_IRQ_GPIO, VIP_SPI_DEV,
    };
    use std::thread;
    use std::time::{Duration, Instant};

    let push_event = |q: &Arc<Mutex<VecDeque<HwEvent>>>,
                      w: &mzd_hal_mazda_gen1::server::WakeupHandle,
                      ev: HwEvent| {
        if let Ok(mut g) = q.lock() {
            if g.len() < 256 {
                g.push_back(ev);
            }
        }
        w.wake();
    };

    // 1. GPIO43 Reverse 5 ms hardware poller (0 ms edge -> atomic OR + eventfd wake)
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

    // 2. Renesas VIP SPI + 400 ms DO_WDI watchdog thread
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
                let mut last_hb = Instant::now();
                while !stop_bg.load(Ordering::Relaxed) {
                    if let Some(seq) = wdi.kick_if_due() {
                        push_event(&inbox_bg, &wake_bg, HwEvent::WdiTick(seq));
                    }
                    let Some(ref mut spi) = bus else {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    let mut tx_msg = if let Ok(mut q) = vip_tx_queue.lock() {
                        q.pop_front()
                    } else {
                        None
                    };
                    if tx_msg.is_none() && last_hb.elapsed() >= Duration::from_millis(900) {
                        last_hb = Instant::now();
                        tx_msg = Some(VipMessage::new(MSG_HB_RESP, &[]));
                    }
                    if spi.is_irq_low() || tx_msg.is_some() {
                        let wire = tx_msg.map_or(FRAME_IDLE, |m| m.encode());
                        if let Ok(rx) = spi.transfer(&wire) {
                            if let VipFrame::Data(msg) = VipFrame::decode(&rx) {
                                let _ = spi.transfer(&FRAME_ACK);
                                push_event(&inbox_bg, &wake_bg, HwEvent::VipRx(msg));
                            }
                        }
                    } else {
                        thread::sleep(Duration::from_millis(4));
                    }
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
                lvds.send_cold_wake();
                let mut last_pwm: Option<u16> = None;
                let mut seq = 0u32;
                let started = Instant::now();
                while !stop_bg.load(Ordering::Relaxed) {
                    lvds.wait_next_poll_slot();
                    let cur = desired_pwm.load(Ordering::Acquire);
                    if last_pwm != Some(cur) && lvds.set_brightness(cur).is_ok() {
                        last_pwm = Some(cur);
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

    // 4. UART5 RS-485 RDS background reader (optional when /dev/ttymxc4 is present)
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
                while !stop_bg.load(Ordering::Relaxed) {
                    let pairs = port.poll_pairs();
                    if !pairs.is_empty() {
                        push_event(&inbox_bg, &wake_bg, HwEvent::RdsPairs(pairs));
                    }
                    thread::sleep(Duration::from_millis(50));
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

        // Real mzdd MUST ALWAYS reject 0x0F00 CmdSimInject with AckStatus::Unsupported!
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
}
