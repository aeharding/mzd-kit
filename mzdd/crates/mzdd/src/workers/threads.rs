// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux hardware worker thread implementations spawned by `mzdd`.

use super::{set_current_thread_nice, LinuxWorkerArgs, LvdsSyncAction, LvdsSyncState};
use crate::inbox::{push_hw_event, push_hw_fault, should_log_drop, HwEvent, PriorityHwInbox};
use crate::usb_probe;
use mzd_hal_mazda_gen1::linux_hw::{
    GnssUartPort, LinuxAccGpio, LinuxReverseGpio, Rs485RdsPort, UART5_RDS_DEV,
};
use mzd_hal_mazda_gen1::lvds_uart::{linux::LvdsUart, LvdsTouchTracker, LVDS_UART_DEV};
use mzd_hal_mazda_gen1::vip::{
    linux::{VipSpiBus, WdiKicker},
    VipFrame, VipMessage, VipSpiFramer, ATOD_BATTERY_CHANNEL, MSG_ATOD_REQUEST_1, MSG_HB_RESP,
    VIP_IRQ_GPIO, VIP_SPI_DEV,
};
use mzd_hal_mazda_gen1::vip_capture::{VipCaptureConfig, VipCaptureDir, VipCaptureWriter};
use mzdd_core::reverse::{DualSourceReverse, GPIO43_POLL_INTERVAL_MS};
use mzdd_core::server::WakeupHandle;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct WorkerBusCtx {
    stop: Arc<AtomicBool>,
    inbox: Arc<PriorityHwInbox>,
    wake: WakeupHandle,
}

impl WorkerBusCtx {
    fn clone_ctx(&self) -> Self {
        Self {
            stop: Arc::clone(&self.stop),
            inbox: Arc::clone(&self.inbox),
            wake: self.wake.clone(),
        }
    }
}

struct LvdsWorkerConfig {
    desired_pwm: Arc<AtomicU16>,
    stealth_dark: Arc<AtomicBool>,
    lvds_wake_gen: Arc<AtomicU32>,
    lvds_sleep_on_stop: Arc<AtomicBool>,
}

fn spawn_named(
    handles: &mut Vec<JoinHandle<()>>,
    name: &'static str,
    fault_domain: &'static str,
    ctx: &WorkerBusCtx,
    f: impl FnOnce() + Send + 'static,
) {
    match thread::Builder::new().name(name.into()).spawn(f) {
        Ok(h) => handles.push(h),
        Err(e) => {
            eprintln!("mzdd: failed to spawn {name} worker: {e}");
            push_hw_fault(
                &ctx.inbox,
                &ctx.wake,
                fault_domain,
                format!("spawn {name} failed: {e}"),
            );
        }
    }
}

pub(super) fn spawn_all(args: LinuxWorkerArgs) -> Vec<JoinHandle<()>> {
    let ctx = WorkerBusCtx {
        stop: args.stop,
        inbox: args.inbox,
        wake: args.wake,
    };
    let mut handles = Vec::with_capacity(6);

    spawn_rev_gpio_worker(&mut handles, ctx.clone_ctx(), args.dual_rev, args.init_acc);
    spawn_vip_worker(
        &mut handles,
        ctx.clone_ctx(),
        args.vip_tx_queue,
        args.vip_capture,
    );
    spawn_lvds_worker(
        &mut handles,
        ctx.clone_ctx(),
        LvdsWorkerConfig {
            desired_pwm: args.desired_pwm,
            stealth_dark: args.stealth_dark,
            lvds_wake_gen: args.lvds_wake_gen,
            lvds_sleep_on_stop: args.lvds_sleep_on_stop,
        },
    );
    spawn_rds_worker(&mut handles, ctx.clone_ctx());
    if let Some(gnss_path) = args.gnss_dev {
        spawn_gnss_worker(&mut handles, ctx.clone_ctx(), gnss_path);
    }
    if !args.live_usb {
        spawn_usb_probe_worker(
            &mut handles,
            ctx.clone_ctx(),
            args.stock_backup,
            args.path_a_installed,
        );
    }
    handles
}

/// 1. GPIO43 Reverse + GPIO106 ACC_Sense 5 ms pre-opened FD `pread` poller (0 heap allocs/tick!).
fn spawn_rev_gpio_worker(
    handles: &mut Vec<JoinHandle<()>>,
    ctx: WorkerBusCtx,
    dual_rev: Arc<DualSourceReverse>,
    init_acc: bool,
) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-rev-gpio", "reverse", &spawn_ctx, move || {
        let mut gpio = LinuxReverseGpio::open_default();
        if !gpio.is_open() {
            push_hw_fault(
                &ctx.inbox,
                &ctx.wake,
                "reverse",
                "GPIO43 open failed at startup (retrying)".to_owned(),
            );
        }
        let mut acc_gpio = LinuxAccGpio::open_default(init_acc);
        if !acc_gpio.is_open() {
            push_hw_fault(
                &ctx.inbox,
                &ctx.wake,
                "power",
                "GPIO106 open failed at startup (retrying)".to_owned(),
            );
        }
        let mut last = dual_rev.is_gpio_reverse();
        while !ctx.stop.load(Ordering::Relaxed) {
            let cur = gpio.poll();
            if cur != last {
                last = cur;
                // Enqueue the Lane-0 Reverse edge BEFORE publishing `dual_rev.set_gpio(cur)` so
                // `retract_pending_powerdown()` can never observe `is_effective_reverse() == true`
                // while `!hw_inbox.reverse_pending()` if preempted between the two steps.
                ctx.inbox.push(HwEvent::Gpio43Reverse(cur));
                let _ = dual_rev.set_gpio(cur);
                ctx.wake.wake();
            }
            if let Some(acc_on) = acc_gpio.poll_edge() {
                push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::Gpio106Acc(acc_on));
            }
            thread::sleep(Duration::from_millis(GPIO43_POLL_INTERVAL_MS));
        }
    });
}

/// 2. Renesas VIP SPI + 400 ms DO_WDI watchdog + cold-boot handshake + 5 s `0x0080 [0x03]` ATOD poll.
fn spawn_vip_worker(
    handles: &mut Vec<JoinHandle<()>>,
    ctx: WorkerBusCtx,
    vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    vip_capture: Option<VipCaptureConfig>,
) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-vip", "vip", &spawn_ctx, move || {
        run_vip_worker(ctx, vip_tx_queue, vip_capture);
    });
}

fn drain_vip_tx_and_periodic_polls(
    framer: &mut VipSpiFramer,
    vip_tx_queue: &Mutex<VecDeque<VipMessage>>,
    last_hb: &mut Instant,
    last_atod: &mut Option<Instant>,
) {
    let was_suppressed = framer.heartbeats_suppressed();
    if let Ok(mut q) = vip_tx_queue.lock() {
        while let Some(msg) = q.pop_front() {
            framer.enqueue(msg);
        }
    }
    let suppressed = framer.heartbeats_suppressed();
    if was_suppressed && !suppressed {
        // ACC-ON / Reverse re-asserted `0x0043='1'`: kick an immediate heartbeat so VIP
        // watchdog monitoring resumes cleanly.
        *last_hb = Instant::now();
        framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    }
    if suppressed {
        return;
    }
    if last_hb.elapsed() >= Duration::from_millis(900) && framer.tx_queue_len() < 8 {
        *last_hb = Instant::now();
        framer.enqueue(VipMessage::empty(MSG_HB_RESP));
    }
    if framer.is_link_ready()
        && framer.tx_queue_len() < 8
        && last_atod.map_or(true, |t| t.elapsed() >= Duration::from_secs(5))
    {
        *last_atod = Some(Instant::now());
        // Bench-verified Mazda Gen-1 12 V battery ADC channel poll: `0x0080 [0x03]`.
        framer.enqueue(VipMessage::new(MSG_ATOD_REQUEST_1, &[ATOD_BATTERY_CHANNEL]));
    }
}

fn run_vip_worker(
    ctx: WorkerBusCtx,
    vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    vip_capture: Option<VipCaptureConfig>,
) {
    set_current_thread_nice("mzd-vip", -10);
    let mut wdi = WdiKicker::open();
    let mut bus = match VipSpiBus::open(VIP_SPI_DEV, VIP_IRQ_GPIO) {
        Ok(spi) => {
            push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::VipBusReady);
            Some(spi)
        }
        Err(e) => {
            eprintln!(
                "mzdd: failed to open VIP SPI {VIP_SPI_DEV} / IRQ gpio{VIP_IRQ_GPIO}: {e} (HAL_READY remains 0; keeping DO_WDI alive)"
            );
            push_hw_fault(
                &ctx.inbox,
                &ctx.wake,
                "vip",
                format!("VipSpiBus::open({VIP_SPI_DEV}) failed: {e}"),
            );
            None
        }
    };

    let mut framer = VipSpiFramer::new();
    framer.enqueue_startup_handshake();

    let mut capture = vip_capture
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
    let mut initial_pending = bus.as_ref().is_some_and(VipSpiBus::is_irq_low);
    let mut last_hb = Instant::now();
    let mut last_atod: Option<Instant> = None;
    let mut last_alive_push: Option<Instant> = None;
    let mut spi_err_count: u64 = 0;

    while !ctx.stop.load(Ordering::Relaxed) {
        if let Some(seq) = wdi.kick_if_due() {
            push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::WdiTick(seq));
        }
        let Some(ref mut spi) = bus else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };

        drain_vip_tx_and_periodic_polls(&mut framer, &vip_tx_queue, &mut last_hb, &mut last_atod);

        let got_irq = if initial_pending {
            initial_pending = false;
            true
        } else {
            spi.wait_irq(50)
        };

        if !got_irq {
            continue;
        }
        let tx_ms = vip_started.elapsed().as_millis() as u64;
        let (wire, sent_data) = framer.next_tx_frame_at(tx_ms);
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
                        push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::VipRx(msg));
                    }
                    VipFrame::Ack
                        if last_alive_push
                            .map_or(true, |t| t.elapsed() >= Duration::from_secs(1)) =>
                    {
                        last_alive_push = Some(Instant::now());
                        push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::VipAlive);
                    }
                    _ => {}
                }
            }
            Err(e) => {
                spi_err_count = spi_err_count.saturating_add(1);
                if should_log_drop(spi_err_count) {
                    eprintln!("mzdd: VIP SPI transfer failed (count={spi_err_count}): {e}");
                    push_hw_fault(
                        &ctx.inbox,
                        &ctx.wake,
                        "vip",
                        format!("SPI transfer failed count={spi_err_count}: {e}"),
                    );
                }
            }
        }
    }
    if let Some(ref mut cap) = capture {
        cap.flush();
    }
}

/// 3. LVDS UART1 100 Hz RT multi-touch & hardware brightness thread.
fn spawn_lvds_worker(handles: &mut Vec<JoinHandle<()>>, ctx: WorkerBusCtx, cfg: LvdsWorkerConfig) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-lvds", "lvds", &spawn_ctx, move || {
        run_lvds_worker(ctx, cfg);
    });
}

fn apply_lvds_sync_action(
    lvds: &mut LvdsUart,
    sync: &mut LvdsSyncState,
    action: LvdsSyncAction,
    pwm_err_count: &mut u64,
) {
    match action {
        LvdsSyncAction::None => {}
        LvdsSyncAction::ColdWakeAndSetBrightness(pwm) => {
            lvds.send_cold_wake();
            match lvds.set_brightness(pwm) {
                Ok(()) => sync.record_brightness_applied(pwm),
                Err(e) => {
                    *pwm_err_count = pwm_err_count.saturating_add(1);
                    if should_log_drop(*pwm_err_count) {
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
                *pwm_err_count = pwm_err_count.saturating_add(1);
                if should_log_drop(*pwm_err_count) {
                    eprintln!(
                        "mzdd: LVDS set_brightness({pwm}) failed (count={pwm_err_count}): {e}"
                    );
                }
            }
        },
        LvdsSyncAction::SleepDark => match lvds.send_sleep_mode() {
            Ok(()) => sync.record_sleep_applied(),
            Err(e) => {
                *pwm_err_count = pwm_err_count.saturating_add(1);
                if should_log_drop(*pwm_err_count) {
                    eprintln!("mzdd: LVDS send_sleep_mode() failed (count={pwm_err_count}): {e}");
                }
            }
        },
    }
}

fn run_lvds_worker(ctx: WorkerBusCtx, cfg: LvdsWorkerConfig) {
    let mut lvds = match LvdsUart::open(LVDS_UART_DEV) {
        Ok(u) => u,
        Err(e) => {
            eprintln!(
                "mzdd: failed to open LVDS UART {LVDS_UART_DEV}: {e} (touchscreen & backlight control unavailable)"
            );
            push_hw_fault(
                &ctx.inbox,
                &ctx.wake,
                "lvds",
                format!("LvdsUart::open({LVDS_UART_DEV}) failed: {e}"),
            );
            return;
        }
    };
    lvds.enable_realtime_priority();
    // Early HDCP disarm + dark sleep on cold/warm boot: if a warm reset (e.g. Stock
    // `Nav+Back+Mute`) left MAX9268 HDCP=1 or the Display MCU awake, clear HDCP and
    // hold PWM=0 + SleepMode (strictly with CREAD=0) before `drmModeSetCrtc()` reveal.
    lvds.disarm_hdcp_dark();
    // Do NOT call `send_cold_wake()` before DRM modeset (`drmModeSetCrtc`): the Mazda3 Display MCU
    // ignores wake/PWM frames received prior to LVDS pixel-clock lock. `LvdsSyncState` waits for
    // `lvds_wake_gen` (bumped on `CmdGuestReady` or `DRM_FAILOVER` first `SETCRTC`).
    let mut sync = LvdsSyncState::default();
    let mut touch_tracker = LvdsTouchTracker::new();
    let mut raw_seq = 0u32;
    let mut seq = 0u32;
    let mut pwm_err_count: u64 = 0;
    let started = Instant::now();
    while !ctx.stop.load(Ordering::Relaxed) {
        lvds.wait_next_poll_slot();
        // Load `lvds_wake_gen` FIRST (Acquire), then `desired_pwm` and `stealth_dark` (Acquire)
        // to pair with reactor `stealth_dark.store(Release)` + `desired_pwm.store(Release)` ->
        // `lvds_wake_gen.fetch_add(Release)`.
        let gen = cfg.lvds_wake_gen.load(Ordering::Acquire);
        let cur = cfg.desired_pwm.load(Ordering::Acquire);
        let is_stealth = cfg.stealth_dark.load(Ordering::Acquire);
        let action = sync.next_action(cur, gen, is_stealth);
        apply_lvds_sync_action(&mut lvds, &mut sync, action, &mut pwm_err_count);

        let ts_ms = started.elapsed().as_millis() as u32;
        // Skip 100 Hz touch polling strictly while stealth-dark with backlight OFF
        // (manual Screen Off while driving keeps `is_stealth == false` so touch-to-wake
        // continues working at 100 Hz!).
        let transitions = if is_stealth && cur == 0 {
            touch_tracker.poll_timeout_release(ts_ms, &mut seq)
        } else {
            match lvds.poll_touch_frame(ts_ms, &mut raw_seq) {
                Some(batch) => touch_tracker.process_frame(&batch, ts_ms, &mut seq),
                None => touch_tracker.poll_timeout_release(ts_ms, &mut seq),
            }
        };
        for &ev in transitions.as_slice() {
            push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::LvdsTouch(ev));
        }
    }
    if cfg.lvds_sleep_on_stop.load(Ordering::Acquire) {
        match lvds.send_sleep_mode() {
            Ok(()) => eprintln!(
                "mzdd: LVDS Display MCU entered SleepMode (PWM=0 + mode 6) before hardware reboot"
            ),
            Err(e) => eprintln!("mzdd: LVDS pre-reboot send_sleep_mode() failed: {e}"),
        }
    }
}

/// 4. UART5 RS-485 SDLP RDS background reader (optional when `/dev/ttymxc4` is present).
fn spawn_rds_worker(handles: &mut Vec<JoinHandle<()>>, ctx: WorkerBusCtx) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-rds", "rds", &spawn_ctx, move || {
        set_current_thread_nice("mzd-rds", 0);
        let mut port = match Rs485RdsPort::open_default_result() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("mzdd: UART5 RS-485 RDS port {UART5_RDS_DEV} unavailable: {e}");
                push_hw_fault(
                    &ctx.inbox,
                    &ctx.wake,
                    "rds",
                    format!("Rs485RdsPort::open({UART5_RDS_DEV}) failed: {e}"),
                );
                return;
            }
        };
        let mut groups = Vec::with_capacity(16);
        while !ctx.stop.load(Ordering::Relaxed) {
            let read_bytes = port.poll_rds_groups_into(&mut groups);
            if !groups.is_empty() {
                push_hw_event(
                    &ctx.inbox,
                    &ctx.wake,
                    HwEvent::RdsGroups(std::mem::take(&mut groups)),
                );
            } else if read_bytes == 0 {
                // Guard against tight busy-spin if the TTY returns immediate EOF/error.
                thread::sleep(Duration::from_millis(20));
            }
        }
    });
}

/// 4b. UART3 ST Teseo II STA8088 onboard GNSS read-only reader (optional when `/dev/ttymxc2` exists).
fn spawn_gnss_worker(handles: &mut Vec<JoinHandle<()>>, ctx: WorkerBusCtx, gnss_path: PathBuf) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-gnss", "gnss", &spawn_ctx, move || {
        set_current_thread_nice("mzd-gnss", 0);
        let mut port = match GnssUartPort::open(&gnss_path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "mzdd: UART3 GNSS port {} unavailable: {e}",
                    gnss_path.display()
                );
                push_hw_fault(
                    &ctx.inbox,
                    &ctx.wake,
                    "gnss",
                    format!("GnssUartPort::open({}) failed: {e}", gnss_path.display()),
                );
                return;
            }
        };
        let started = Instant::now();
        let mut epochs = Vec::with_capacity(4);
        while !ctx.stop.load(Ordering::Relaxed) {
            let now_ms = started.elapsed().as_millis() as u64;
            let read_bytes = port.poll_epochs_into(now_ms, &mut epochs);
            if !epochs.is_empty() {
                for ep in epochs.drain(..) {
                    push_hw_event(&ctx.inbox, &ctx.wake, HwEvent::GnssEpoch(Box::new(ep)));
                }
            } else if read_bytes == 0 {
                // Guard against tight busy-spin if the TTY returns immediate EOF/error.
                thread::sleep(Duration::from_millis(20));
            }
        }
    });
}

/// Removable-only `/dev/sd*` USB OS bundle probe (`verify-bundle --json`, zero mmcblk/mtd).
///
/// Suppressed in Live-USB Try mode (`mzd_boot.live_usb=1`) so no OS ever prompts to Try or
/// Install from the stick it is currently booted from.
fn spawn_usb_probe_worker(
    handles: &mut Vec<JoinHandle<()>>,
    ctx: WorkerBusCtx,
    stock_backup: PathBuf,
    path_a_installed: bool,
) {
    let spawn_ctx = ctx.clone_ctx();
    spawn_named(handles, "mzd-usb-probe", "usb", &spawn_ctx, move || {
        set_current_thread_nice("mzd-usb-probe", 0);
        let mut probe = usb_probe::UsbBundleProbe::new(stock_backup, path_a_installed);
        while !ctx.stop.load(Ordering::Relaxed) {
            if let Some(change) = probe.poll_once() {
                push_hw_event(
                    &ctx.inbox,
                    &ctx.wake,
                    HwEvent::UsbBundleChanged(change.map(Box::new)),
                );
            }
            // Poll every 100 ms when an OS bundle is mounted (fast unplug preemption),
            // or 500 ms when idle, waking every 50 ms on stop.
            let steps = if probe.has_active_bundle() { 2 } else { 10 };
            for _ in 0..steps {
                if ctx.stop.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    });
}
