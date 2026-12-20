// SPDX-License-Identifier: GPL-3.0-or-later
//! Background Linux hardware worker threads (`mzd-rev-gpio`, `mzd-vip`, `mzd-lvds`, `mzd-rds`,
//! `mzd-usb-probe`) plus portable post-DRM LVDS cold-wake synchronization state.

#[cfg(target_os = "linux")]
use crate::inbox::{push_hw_event, push_hw_fault, should_log_drop, HwEvent, PriorityHwInbox};
#[cfg(target_os = "linux")]
use crate::usb_probe;
#[cfg(target_os = "linux")]
use mzd_hal_mazda_gen1::vip::VipMessage;
#[cfg(target_os = "linux")]
use mzd_hal_mazda_gen1::vip_capture::VipCaptureConfig;
#[cfg(target_os = "linux")]
use mzdd_core::reverse::DualSourceReverse;
#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

/// Post-DRM LVDS cold-wake & brightness synchronization state used by `mzd-lvds`.
///
/// The Mazda3 7" LVDS Display MCU ignores UART1 wake & PWM commands received before the i.MX6Q
/// LDB pixel clock is locked by `drmModeSetCrtc`. Gating `send_cold_wake()` + initial PWM on
/// `wake_gen` bumps (emitted strictly after `CmdGuestReady` or `DRM_FAILOVER` `SETCRTC`)
/// guarantees zero pre-Frame-0 flashes and deterministic bright-from-cold-boot illumination!
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LvdsSyncState {
    seen_wake_gen: u32,
    has_modeset: bool,
    pending_wake: bool,
    last_pwm: Option<u16>,
    in_sleep_mode: bool,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LvdsSyncAction {
    None,
    ColdWakeAndSetBrightness(u16),
    SetBrightness(u16),
    SleepDark,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl LvdsSyncState {
    pub(crate) fn next_action(
        &mut self,
        target_pwm: u16,
        wake_gen: u32,
        stealth_dark: bool,
    ) -> LvdsSyncAction {
        if wake_gen != self.seen_wake_gen {
            self.seen_wake_gen = wake_gen;
            self.has_modeset = true;
            self.pending_wake = true;
            self.in_sleep_mode = false;
        }
        if !self.has_modeset {
            return LvdsSyncAction::None;
        }
        if target_pwm > 0
            && (self.pending_wake || self.in_sleep_mode || self.last_pwm.unwrap_or(0) == 0)
        {
            return LvdsSyncAction::ColdWakeAndSetBrightness(target_pwm);
        }
        if target_pwm == 0 && stealth_dark {
            if !self.in_sleep_mode {
                return LvdsSyncAction::SleepDark;
            }
            return LvdsSyncAction::None;
        }
        if self.last_pwm != Some(target_pwm) && (target_pwm > 0 || self.last_pwm.is_some()) {
            return LvdsSyncAction::SetBrightness(target_pwm);
        }
        LvdsSyncAction::None
    }

    pub(crate) fn record_brightness_applied(&mut self, pwm: u16) {
        self.last_pwm = Some(pwm);
        self.in_sleep_mode = false;
        if pwm > 0 {
            self.pending_wake = false;
        }
    }

    pub(crate) fn record_sleep_applied(&mut self) {
        self.last_pwm = Some(0);
        self.in_sleep_mode = true;
        // Keep `pending_wake = true` so exiting SleepDark MUST run `ColdWakeAndSetBrightness`.
        self.pending_wake = true;
    }
}

/// Elevate the calling Linux thread's scheduling niceness (e.g. `-10` for `mzdd-reactor` and
/// `mzd-vip` so 100 Hz LVDS touch & Commander frames never stall behind CPU0 background tasks).
/// Linux NPTL `setpriority(PRIO_PROCESS, 0, nice)` applies strictly to the calling thread.
/// Non-fatal on unprivileged test/container environments (`EACCES`/`EPERM`).
#[cfg(target_os = "linux")]
pub(crate) fn set_current_thread_nice(label: &str, nice_val: libc::c_int) {
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice_val) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM)) {
            eprintln!("mzdd: setpriority({label}, {nice_val}) failed: {err}");
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxWorkerArgs {
    pub(crate) dual_rev: Arc<DualSourceReverse>,
    pub(crate) init_acc: bool,
    pub(crate) desired_pwm: Arc<AtomicU16>,
    pub(crate) stealth_dark: Arc<AtomicBool>,
    pub(crate) lvds_wake_gen: Arc<AtomicU32>,
    pub(crate) lvds_sleep_on_stop: Arc<AtomicBool>,
    pub(crate) inbox: Arc<PriorityHwInbox>,
    pub(crate) vip_tx_queue: Arc<Mutex<VecDeque<VipMessage>>>,
    pub(crate) vip_capture: Option<VipCaptureConfig>,
    pub(crate) stock_backup: PathBuf,
    pub(crate) gnss_dev: Option<PathBuf>,
    pub(crate) path_a_installed: bool,
    pub(crate) live_usb: bool,
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) wake: mzdd_core::server::WakeupHandle,
}

#[cfg(target_os = "linux")]
pub(crate) fn spawn_linux_workers(args: LinuxWorkerArgs) -> Vec<std::thread::JoinHandle<()>> {
    let LinuxWorkerArgs {
        dual_rev,
        init_acc,
        desired_pwm,
        stealth_dark,
        lvds_wake_gen,
        lvds_sleep_on_stop,
        inbox,
        vip_tx_queue,
        vip_capture,
        stock_backup,
        gnss_dev,
        path_a_installed,
        live_usb,
        stop,
        wake,
    } = args;
    use mzd_hal_mazda_gen1::linux_hw::{
        GnssUartPort, LinuxAccGpio, LinuxReverseGpio, Rs485RdsPort, UART5_RDS_DEV,
    };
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

    // 1. GPIO43 Reverse + GPIO106 ACC_Sense 5 ms pre-opened FD `pread` poller (0 heap allocs/tick!)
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
                let mut acc_gpio = LinuxAccGpio::open_default(init_acc);
                if !acc_gpio.is_open() {
                    push_hw_fault(
                        &inbox_bg,
                        &wake_bg,
                        "power",
                        "GPIO106 open failed at startup (retrying)".to_owned(),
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
                    if let Some(acc_on) = acc_gpio.poll_edge() {
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::Gpio106Acc(acc_on));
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
                set_current_thread_nice("mzd-vip", -10);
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
                // Early HDCP disarm + dark sleep on cold/warm boot: if a warm reset (e.g. Stock
                // `Nav+Back+Mute`) left MAX9268 HDCP=1 or the Display MCU awake, clear HDCP and
                // hold PWM=0 + SleepMode (strictly with CREAD=0) before `drmModeSetCrtc()` reveal.
                lvds.disarm_hdcp_dark();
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
                    // Load `lvds_wake_gen` FIRST (Acquire), then `desired_pwm` and `stealth_dark`
                    // (Acquire) to pair with reactor `stealth_dark.store(Release)` +
                    // `desired_pwm.store(Release)` -> `lvds_wake_gen.fetch_add(Release)`.
                    let gen = lvds_wake_gen.load(Ordering::Acquire);
                    let cur = desired_pwm.load(Ordering::Acquire);
                    let is_stealth = stealth_dark.load(Ordering::Acquire);
                    match sync.next_action(cur, gen, is_stealth) {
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
                        LvdsSyncAction::SleepDark => match lvds.send_sleep_mode() {
                            Ok(()) => sync.record_sleep_applied(),
                            Err(e) => {
                                pwm_err_count = pwm_err_count.saturating_add(1);
                                if should_log_drop(pwm_err_count) {
                                    eprintln!(
                                        "mzdd: LVDS send_sleep_mode() failed (count={pwm_err_count}): {e}"
                                    );
                                }
                            }
                        },
                    }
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
                        push_hw_event(&inbox_bg, &wake_bg, HwEvent::LvdsTouch(ev));
                    }
                }
                if lvds_sleep_on_stop.load(Ordering::Acquire) {
                    match lvds.send_sleep_mode() {
                        Ok(()) => eprintln!(
                            "mzdd: LVDS Display MCU entered SleepMode (PWM=0 + mode 6) before hardware reboot"
                        ),
                        Err(e) => eprintln!("mzdd: LVDS pre-reboot send_sleep_mode() failed: {e}"),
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
                set_current_thread_nice("mzd-rds", 0);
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

    // 4b. UART3 ST Teseo II STA8088 onboard GNSS read-only reader (optional when /dev/ttymxc2 exists)
    if let Some(gnss_path) = gnss_dev {
        let stop_bg = Arc::clone(&stop);
        let inbox_bg = Arc::clone(&inbox);
        let wake_bg = wake.clone();
        match thread::Builder::new()
            .name("mzd-gnss".into())
            .spawn(move || {
                set_current_thread_nice("mzd-gnss", 0);
                let mut port = match GnssUartPort::open(&gnss_path) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!(
                            "mzdd: UART3 GNSS port {} unavailable: {e}",
                            gnss_path.display()
                        );
                        push_hw_fault(
                            &inbox_bg,
                            &wake_bg,
                            "gnss",
                            format!("GnssUartPort::open({}) failed: {e}", gnss_path.display()),
                        );
                        return;
                    }
                };
                let started = Instant::now();
                let mut epochs = Vec::with_capacity(4);
                while !stop_bg.load(Ordering::Relaxed) {
                    let now_ms = started.elapsed().as_millis() as u64;
                    let read_bytes = port.poll_epochs_into(now_ms, &mut epochs);
                    if !epochs.is_empty() {
                        for ep in epochs.drain(..) {
                            push_hw_event(&inbox_bg, &wake_bg, HwEvent::GnssEpoch(Box::new(ep)));
                        }
                    } else if read_bytes == 0 {
                        // Guard against tight busy-spin if the TTY returns immediate EOF/error.
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                eprintln!("mzdd: failed to spawn mzd-gnss worker: {e}");
                push_hw_fault(&inbox, &wake, "gnss", format!("spawn mzd-gnss failed: {e}"));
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
                set_current_thread_nice("mzd-usb-probe", 0);
                let mut probe = usb_probe::UsbBundleProbe::new(stock_backup, path_a_installed);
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

    #[test]
    fn lvds_sync_state_waits_for_post_drm_wake_gen_and_forces_cold_wake() {
        let mut sync = LvdsSyncState::default();

        // Pre-modeset (wake_gen == 0): stay silent even if target_pwm is non-zero.
        assert_eq!(sync.next_action(0, 0, false), LvdsSyncAction::None);
        assert_eq!(sync.next_action(5_000, 0, false), LvdsSyncAction::None);

        // Post-DRM modeset (CmdGuestReady or DRM_FAILOVER SETCRTC bumps wake_gen 0 -> 1):
        // must trigger ColdWakeAndSetBrightness(5000)!
        assert_eq!(
            sync.next_action(5_000, 1, false),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);

        // Steady state sends nothing; subsequent brightness change sends SetBrightness only.
        assert_eq!(sync.next_action(5_000, 1, false), LvdsSyncAction::None);
        assert_eq!(
            sync.next_action(7_500, 1, false),
            LvdsSyncAction::SetBrightness(7_500)
        );
        sync.record_brightness_applied(7_500);

        // Manual Screen Off (stealth_dark=false) MUST use SetBrightness(0) (NOT SleepDark) so
        // touch-to-wake stays active, then back on forces ColdWakeAndSetBrightness again.
        assert_eq!(
            sync.next_action(0, 1, false),
            LvdsSyncAction::SetBrightness(0)
        );
        sync.record_brightness_applied(0);
        assert_eq!(
            sync.next_action(5_000, 1, false),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);

        // Guest restart / DRM failover bumping wake_gen 1 -> 2 forces ColdWakeAndSetBrightness
        // even when target_pwm is unchanged (5000 == last_pwm)!
        assert_eq!(
            sync.next_action(5_000, 2, false),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        sync.record_brightness_applied(5_000);
        assert_eq!(sync.next_action(5_000, 2, false), LvdsSyncAction::None);

        // Door-Open Stealth Pre-Wake lifecycle:
        // 1. Pre-modeset (wake_gen == 0): stays silent (no UART1 traffic before pixel-clock lock).
        let mut stealth = LvdsSyncState::default();
        assert_eq!(stealth.next_action(0, 0, true), LvdsSyncAction::None);
        // 2. Post-modeset with stealth_dark=true, target_pwm=0 -> SleepDark (mode 6) once!
        assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::SleepDark);
        stealth.record_sleep_applied();
        assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::None);
        // 3. FMVSS 111 Reverse mid-Pre-Wake (stealth_dark=true, target_pwm>=2500) snaps bright!
        assert_eq!(
            stealth.next_action(5_000, 1, true),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        stealth.record_brightness_applied(5_000);
        // 4. Reverse exit while still stealth-dark returns cleanly to SleepDark (mode 6).
        assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::SleepDark);
        stealth.record_sleep_applied();
        assert_eq!(stealth.next_action(0, 1, true), LvdsSyncAction::None);
        // 5. ACC OFF -> ON wakes with ColdWakeAndSetBrightness (mode 18) immediately!
        assert_eq!(
            stealth.next_action(5_000, 2, false),
            LvdsSyncAction::ColdWakeAndSetBrightness(5_000)
        );
        stealth.record_brightness_applied(5_000);
        assert_eq!(stealth.next_action(5_000, 2, false), LvdsSyncAction::None);

        // Wave 22C Cold-Boot Zero-Flash Crest Veil Ramp:
        // CmdGuestReady bumps wake_gen 0 -> 1 while target_pwm == 0 (deferred cold scale armed).
        // Panel stays LED-off (None) at t=0, then runs ColdWakeAndSetBrightness(108) on the first
        // non-zero 10 ms ramp step, followed by smooth SetBrightness steps up to 1400!
        let mut veil = LvdsSyncState::default();
        assert_eq!(veil.next_action(0, 1, false), LvdsSyncAction::None);
        assert_eq!(
            veil.next_action(108, 1, false),
            LvdsSyncAction::ColdWakeAndSetBrightness(108)
        );
        veil.record_brightness_applied(108);
        assert_eq!(
            veil.next_action(215, 1, false),
            LvdsSyncAction::SetBrightness(215)
        );
        veil.record_brightness_applied(215);
        assert_eq!(
            veil.next_action(1_400, 1, false),
            LvdsSyncAction::SetBrightness(1_400)
        );
        veil.record_brightness_applied(1_400);
    }
}
