// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Connect Gen-1 7" LVDS Display MCU UART Protocol (`/dev/ttymxc0`, 230400 8E1).
//!
//! Byte-exact framing verified against live Mazda silicon:
//! - Cold-wake HDCP-off + AUTO_RESET + NormalMode frames (4-frame idempotent wake sequence)
//! - Brightness PWM frame (`0..=10000` LE): `[0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]`
//! - Multi-touch poll frame (11 bytes) & checksummed 4-slot decoder emitting zero-alloc
//!   16-byte `mzd_protocol::MzdInputEvent` packets directly!
//!
//! Half-duplex MAX9259/MAX9264 UART1 safety (`bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch`):
//! - `CREAD` stays CLEARED (`UCR2_RXEN=0`, `UCR1_RRDYEN=0`) at idle, during `send_cold_wake()`,
//!   during `set_brightness()`, and across `LVDS_TOUCH_POLL_CMD` TX to avoid exposing the
//!   i.MX6 receiver to display sync pulses that can trigger a UART1 0xFF-flood soft reset.
//! - `CREAD=1` is enabled strictly for the bounded `4.5 ms` reply window after TX shift finishes,
//!   and immediately cleared back to `CREAD=0` as soon as the reply frame decodes or times out.
//! - On ARMv7 i.MX6Q `/dev/ttymxc0`, optional `/dev/mem` MMIO additionally parks `CSI0_DATA11`
//!   at `ALT5` (`GPIO5_IO29`) outside RX, phase-locks 100 Hz polls into the quiet `[+4.5 ms, +13.0 ms]`
//!   slots between display pulses (nominally 49.94 Hz), and gates RX turnaround on hardware
//!   `UART1_USR2.TXDC == 1`.
//! - `VMIN=1, VTIME=0` ensures Linux `n_tty_poll()` truly blocks until `>= 1` byte arrives instead
//!   of returning spurious `POLLIN` + `read() == 0`.

use mzd_protocol::{InputPhase, MzdInputEvent};
use mzdd_core::backlight::LVDS_BRIGHTNESS_MAX;
use std::time::Duration;

pub const LVDS_UART_DEV: &str = "/dev/ttymxc0";
pub const LVDS_INT_GPIO: u32 = 165; // GPIO6_IO05 (DI_LVDS_INT)
pub const LVDS_POLL_DEADLINE: Duration = Duration::from_micros(4_500);
/// Failsafe lift release timeout (ms) when UART polls drop/time out while any touch slot is held.
pub const LVDS_TOUCH_FAILSAFE_RELEASE_MS: u32 = 250;

pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
/// Stock-matched 7" Display MCU sleep mode frame (`LVDS_SendSleepMode`, mode 6, backlight OFF).
/// Checksum: `sum(0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00) == 0x87`.
pub const LVDS_SLEEP_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87,
];
pub const LVDS_NORMAL_MODE_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x02, 0x00, 0x00, 0x88,
];
pub const LVDS_COLD_WAKE_FRAMES: [&[u8]; 4] = [
    &LVDS_SER_HDCP_OFF_CMD,
    &LVDS_DESER_HDCP_OFF_CMD,
    &LVDS_DESER_AUTO_RESET_CMD,
    &LVDS_NORMAL_MODE_CMD,
];
pub const LVDS_TOUCH_POLL_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x03, 0x00, 0x00, 0x00, 0x88,
];

/// Compute any remaining cold-boot settle delay (ms) so MAX9264/MAX9268 link-lock has at least
/// `150 ms` of kernel uptime after `reg_lvds_ser` (`gpio-148 = 1`) before UART1 wake frames are
/// transmitted. Returns `0` on any boot already past `150 ms`.
pub fn cold_link_settle_delay_ms(proc_uptime: &str) -> u64 {
    let Some(secs) = proc_uptime
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
    else {
        return 0;
    };
    if !secs.is_finite() || secs < 0.0 {
        return 0;
    }
    let elapsed_ms = (secs * 1000.0) as u64;
    150u64.saturating_sub(elapsed_ms)
}

/// Build the exact 11-byte Mazda LVDS backlight brightness frame (`0..=10000`).
pub fn encode_brightness_cmd(level: u16) -> [u8; 11] {
    let clamped = level.min(LVDS_BRIGHTNESS_MAX);
    let [lo, hi] = clamped.to_le_bytes();
    let csum = 0x87u8.wrapping_add(lo).wrapping_add(hi);
    [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]
}

/// Zero-allocation stack batch of up to 4 simultaneous multi-touch events from one LVDS poll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchFrameBatch {
    pub len: usize,
    pub events: [MzdInputEvent; 4],
}

impl TouchFrameBatch {
    #[inline]
    pub fn as_slice(&self) -> &[MzdInputEvent] {
        &self.events[..self.len]
    }
}

/// Zero-allocation stack batch of normalized touch transitions (`Down`/`Move`/`Up`) emitted by
/// [`LvdsTouchTracker`] for one LVDS poll cycle (up to 4 active contacts + 4 synthesized lifts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TouchTransitionBatch {
    pub len: usize,
    pub events: [MzdInputEvent; 8],
}

impl TouchTransitionBatch {
    #[inline]
    pub fn as_slice(&self) -> &[MzdInputEvent] {
        &self.events[..self.len]
    }

    #[inline]
    fn push(&mut self, ev: MzdInputEvent) {
        if self.len < self.events.len() {
            self.events[self.len] = ev;
            self.len += 1;
        }
    }
}

/// Zero-allocation 4-slot stateful LVDS touch lift tracker.
///
/// On Mazda Connect Gen-1 hardware, lifting a finger causes the 7" Display MCU to return a valid
/// checksummed frame with zero active contacts (`raw_id < 2` -> `TouchFrameBatch { len: 0 }`)
/// rather than an explicit `state == 0x20` lift record. `LvdsTouchTracker` tracks all 4 slots so:
/// - Every valid `Some(batch)` (including `batch.len == 0`) synthesizes `InputPhase::Up` for any
///   previously active slot absent from the frame (zero frozen drags / zero blocked Commander focus).
/// - Active contacts are normalized strictly to `InputPhase::Down` on first appearance and
///   `InputPhase::Move` while held; explicit `Up`/`Cancel` emits at most one `Up` (zero duplicates).
/// - If UART polls return `None` for `>= 250 ms` while any slot is held, `poll_timeout_release()`
///   synthesizes `InputPhase::Up` for all held slots so a dropped poll at lift can never glue a
///   finger down permanently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LvdsTouchTracker {
    active: [Option<(i16, i16)>; 4],
    last_valid_ms: Option<u32>,
}

impl LvdsTouchTracker {
    pub const fn new() -> Self {
        Self {
            active: [None; 4],
            last_valid_ms: None,
        }
    }

    #[inline]
    pub fn any_active(&self) -> bool {
        self.active.iter().any(Option::is_some)
    }

    /// Process a valid decoded `TouchFrameBatch` (MUST be called for `batch.len == 0` too!).
    #[must_use = "forward synthesized touch transitions to input reactor"]
    pub fn process_frame(
        &mut self,
        batch: &TouchFrameBatch,
        ts_ms: u32,
        seq_counter: &mut u32,
    ) -> TouchTransitionBatch {
        self.last_valid_ms = Some(ts_ms);
        let mut seen = [false; 4];
        let mut out = TouchTransitionBatch::default();

        for &ev in batch.as_slice() {
            let slot = ev.code as usize;
            if slot >= self.active.len() {
                continue;
            }
            seen[slot] = true;
            if ev.phase == InputPhase::Up as u8 || ev.phase == InputPhase::Cancel as u8 {
                if self.active[slot].take().is_some() {
                    *seq_counter = seq_counter.wrapping_add(1);
                    out.push(MzdInputEvent::touch(
                        ts_ms,
                        slot as u8,
                        InputPhase::Up,
                        ev.x,
                        ev.y,
                        *seq_counter,
                    ));
                }
            } else {
                let phase = if self.active[slot].is_some() {
                    InputPhase::Move
                } else {
                    InputPhase::Down
                };
                self.active[slot] = Some((ev.x, ev.y));
                *seq_counter = seq_counter.wrapping_add(1);
                out.push(MzdInputEvent::touch(
                    ts_ms,
                    slot as u8,
                    phase,
                    ev.x,
                    ev.y,
                    *seq_counter,
                ));
            }
        }

        for slot in 0..self.active.len() {
            if !seen[slot] {
                if let Some((lx, ly)) = self.active[slot].take() {
                    *seq_counter = seq_counter.wrapping_add(1);
                    out.push(MzdInputEvent::touch(
                        ts_ms,
                        slot as u8,
                        InputPhase::Up,
                        lx,
                        ly,
                        *seq_counter,
                    ));
                }
            }
        }

        out
    }

    /// Failsafe lift release when `poll_touch_frame()` returns `None` for `>= 250 ms` since the
    /// last valid frame while any slot is still held.
    #[must_use = "forward stale-contact release events to input reactor"]
    pub fn poll_timeout_release(
        &mut self,
        now_ms: u32,
        seq_counter: &mut u32,
    ) -> TouchTransitionBatch {
        let mut out = TouchTransitionBatch::default();
        if !self.any_active() {
            return out;
        }
        let Some(last_ms) = self.last_valid_ms else {
            return out;
        };
        if now_ms.wrapping_sub(last_ms) < LVDS_TOUCH_FAILSAFE_RELEASE_MS {
            return out;
        }
        for slot in 0..self.active.len() {
            if let Some((lx, ly)) = self.active[slot].take() {
                *seq_counter = seq_counter.wrapping_add(1);
                out.push(MzdInputEvent::touch(
                    now_ms,
                    slot as u8,
                    InputPhase::Up,
                    lx,
                    ly,
                    *seq_counter,
                ));
            }
        }
        out
    }
}

/// Decode a validated Mazda LVDS touch response frame into a zero-allocation `TouchFrameBatch`.
/// Returns `None` if no valid checksummed `[0x79, 0x02, 0x00, len, 0x03, ..., csum]` frame exists.
pub fn decode_touch_frame(
    raw: &[u8],
    ts_ms: u32,
    seq_counter: &mut u32,
) -> Option<TouchFrameBatch> {
    let pos = raw
        .windows(3)
        .position(|w| w[0] == 0x79 && w[1] == 0x02 && w[2] == 0x00)?;
    let pkt = &raw[pos..];
    if pkt.len() < 13 || pkt[4] != 0x03 {
        return None;
    }
    let body_len = pkt[3] as usize;
    if body_len < 8 || pkt.len() < 4 + body_len + 1 {
        return None;
    }
    let csum_idx = 4 + body_len;
    let calc = pkt[..csum_idx]
        .iter()
        .fold(0u8, |acc, &b| acc.wrapping_add(b));
    if pkt[csum_idx] != calc {
        return None;
    }

    let count = ((body_len - 1) / 7).min(4);
    let mut batch = TouchFrameBatch::default();
    for i in 0..count {
        let rec = &pkt[5 + i * 7..5 + (i + 1) * 7];
        let raw_id = rec[0];
        if raw_id < 2 {
            continue;
        }
        let slot = (raw_id - 2).min(3);
        let state = rec[1];
        let phase = if state == 0x20 {
            InputPhase::Up
        } else if state == 0x01 || state == 0x00 {
            InputPhase::Down
        } else {
            InputPhase::Move
        };
        let x = ((((rec[2] as u16) << 2) | ((rec[4] as u16) >> 6)).min(799)) as i16;
        let y_inv = (((rec[3] as u16) << 2) | (((rec[4] as u16) >> 2) & 0x03)).min(479);
        let y = (479u16.saturating_sub(y_inv)) as i16;
        *seq_counter = seq_counter.wrapping_add(1);
        batch.events[batch.len] = MzdInputEvent::touch(ts_ms, slot, phase, x, y, *seq_counter);
        batch.len += 1;
    }
    Some(batch)
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use mzdd_core::HalError;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::thread;
    use std::time::{Duration, Instant};

    /// IOMUXC `SW_MUX_CTL_PAD_CSI0_DATA11` (`0x020e0284`):
    /// Reverse-channel RX pinmux switch (`3` = `UART1_RX_DATA`, `5` = `GPIO5_IO29`).
    #[cfg(target_arch = "arm")]
    const IOMUXC_BASE: libc::off_t = 0x020e_0000;
    const UART1_RX_MUX_OFF: usize = 0x284 / 4;
    #[cfg(target_arch = "arm")]
    const UART1_RX_PAD_OFF: usize = 0x654 / 4;

    /// GPIO5 (`0x020ac000`): `CSI0_DATA11` is `GPIO5_IO29` (bit 29 of `GPIO5_PSR` @ `+0x08`).
    /// Reading `GPIO5_PSR` while parked at `ALT5` lets us observe the Mazda display's periodic
    /// `49.94 Hz` (`20.025 ms`) double `262 us` reverse-channel pulse and phase-lock our touch
    /// polls strictly into the `18.3 ms` quiet window between pulses.
    #[cfg(target_arch = "arm")]
    const GPIO5_BASE: libc::off_t = 0x020a_c000;
    const GPIO5_PSR_OFF: usize = 0x08 / 4;
    const GPIO5_RX_BIT: u32 = 1 << 29;

    /// UART1 (`0x02020000`): `USR2` (`+0x98`) bit 3 = `TXDC` (Transmitter Complete).
    /// Waiting for hardware `TXDC == 1` guarantees we open `MUX=3` + `UCR2_RXEN=1` right in
    /// the middle of the ~220 us silent turnaround gap before byte 0 (`0x79`).
    #[cfg(target_arch = "arm")]
    const UART1_BASE: libc::off_t = 0x0202_0000;
    const UART1_USR2_OFF: usize = 0x98 / 4;
    const USR2_TXDC: u32 = 1 << 3;

    const DEFAULT_DISPLAY_PERIOD_US: u64 = 20_025;
    const SLOT_A_OFFSET_US: u64 = 4_500;
    const SLOT_B_OFFSET_US: u64 = 13_000;
    const RESYNC_COUNTDOWN: u32 = 25;
    const PULSE1_MIN_HIGH_US: u64 = 2_000;

    #[derive(Default)]
    struct PollStats {
        since_ms: Option<u32>,
        sync_hits: u32,
        sync_misses: u32,
        valid: u32,
        timeouts: u32,
        invalid: u32,
        bus_busy: u32,
        tx_errors: u32,
    }

    // Measure across roughly one resync interval (26 cycles). A short sample is
    // dominated by GPIO sampling jitter. After a long touch the number of cycles
    // is ambiguous, so preserve the current validated period rather than resetting
    // a converged non-default display back to DEFAULT_DISPLAY_PERIOD_US.
    fn recovery_period_us(elapsed_us: u64, period_us: u64) -> u64 {
        if period_us == 0 {
            return DEFAULT_DISPLAY_PERIOD_US;
        }
        let cycles = elapsed_us.saturating_add(period_us / 2) / period_us;
        if !(20..=40).contains(&cycles) {
            return period_us;
        }
        let measured_us = elapsed_us.saturating_add(cycles / 2) / cycles;
        if (19_800..=20_250).contains(&measured_us) {
            measured_us
        } else {
            period_us
        }
    }

    /// Read an LVDS touch reply frame from a non-blocking Unix FD using event-driven `libc::poll()`
    /// bounded strictly by `max_wait` (zero `250 us` busy-sleep loops!).
    ///
    /// Distinguishes open TTYs (`isatty(fd) == 1`) from pipes/sockets:
    /// - On pipes/closed peers (`!is_tty` or `POLLHUP`), `read() == 0` exits immediately with 0 spin.
    /// - On an open TTY (`is_tty && (revents & POLLHUP) == 0`), a transient `read() == 0` (such as
    ///   a caller-configured `VMIN=0`) never aborts the poll window prematurely; it sleeps briefly
    ///   (bounded by remaining `max_wait`) instead of spinning at 100% CPU.
    ///
    /// Returns `(decoded_batch, poll_calls)` so callers and unit tests can verify bounded syscall rate.
    pub fn read_touch_frame_polled(
        fd: RawFd,
        ts_ms: u32,
        seq_counter: &mut u32,
        max_wait: Duration,
    ) -> (Option<TouchFrameBatch>, u32) {
        read_touch_reply(fd, ts_ms, seq_counter, max_wait, &mut PollStats::default())
    }

    fn read_touch_reply(
        fd: RawFd,
        ts_ms: u32,
        seq_counter: &mut u32,
        max_wait: Duration,
        stats: &mut PollStats,
    ) -> (Option<TouchFrameBatch>, u32) {
        let mut rx = [0u8; 64];
        let mut got = 0usize;
        let mut poll_calls = 0u32;
        let is_tty = unsafe { libc::isatty(fd) == 1 };
        let deadline = Instant::now() + max_wait;

        while got < rx.len() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                stats.timeouts = stats.timeouts.saturating_add(1);
                break;
            }
            // Round up to whole milliseconds (min 1 ms, bounded by max_wait ceiling) for libc::poll().
            let timeout_ms =
                rem.as_micros().div_ceil(1000).clamp(1, i32::MAX as u128) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            poll_calls = poll_calls.saturating_add(1);
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if rc == 0 {
                stats.timeouts = stats.timeouts.saturating_add(1);
                break;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                break;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                // Peer hangup with no readable data -> exit cleanly without spinning.
                break;
            }

            let n = unsafe {
                libc::read(
                    fd,
                    rx[got..].as_mut_ptr() as *mut libc::c_void,
                    rx.len() - got,
                )
            };
            if n > 0 {
                got += n as usize;
                if let Some(batch) = decode_touch_frame(&rx[..got], ts_ms, seq_counter) {
                    stats.valid = stats.valid.saturating_add(1);
                    return (Some(batch), poll_calls);
                }
            } else if n == 0 {
                if !is_tty || (pfd.revents & libc::POLLHUP) != 0 {
                    // Guard against spurious POLLIN + EOF spinning at 100% CPU on pipes or closed PTYs.
                    break;
                }
                // Open TTY returned 0 (e.g. caller passed a VMIN=0 TTY): wait briefly without
                // aborting the reply window or spinning 100% CPU.
                let nap = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_micros(200));
                if nap.is_zero() {
                    stats.timeouts = stats.timeouts.saturating_add(1);
                    break;
                }
                thread::sleep(nap);
            } else {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                break;
            }
        }

        // Every successful read above already attempted a decode. A partial
        // or corrupt reply can also time out while waiting for a valid frame.
        if got > 0 {
            stats.invalid = stats.invalid.saturating_add(1);
        }
        (None, poll_calls)
    }

    /// RAII guard for optional i.MX6Q `/dev/mem` mappings (`IOMUXC`, `GPIO5`, `UART1`) so early
    /// `open()` errors (`OpenOptions::open`, `tcgetattr`, `tcsetattr`) never leak `mmap` pages.
    struct LvdsMmio {
        iomux_page: *mut u32,
        gpio5_page: *const u32,
        uart1_page: *const u32,
    }

    // SAFETY: `LvdsMmio` owns its optional i.MX6 `/dev/mem` mappings and stays on one thread at a time.
    unsafe impl Send for LvdsMmio {}

    impl LvdsMmio {
        fn empty() -> Self {
            Self {
                iomux_page: std::ptr::null_mut(),
                gpio5_page: std::ptr::null(),
                uart1_page: std::ptr::null(),
            }
        }
    }

    impl Drop for LvdsMmio {
        fn drop(&mut self) {
            unsafe {
                if !self.iomux_page.is_null() {
                    libc::munmap(self.iomux_page as *mut libc::c_void, 4096);
                }
                if !self.gpio5_page.is_null() {
                    libc::munmap(self.gpio5_page as *mut libc::c_void, 4096);
                }
                if !self.uart1_page.is_null() {
                    libc::munmap(self.uart1_page as *mut libc::c_void, 4096);
                }
            }
        }
    }

    /// Linux `/dev/ttymxc0` 230400 8E1 Display MCU transport (100 Hz half-duplex touch + brightness PWM).
    pub struct LvdsUart {
        file: File,
        tio_rx_off: libc::termios,
        tio_rx_on: libc::termios,
        rx_enabled: bool,
        mmio: LvdsMmio,
        // The scheduler advances pulse_anchor even when it did not see an edge.
        pulse_anchor: Option<Instant>,
        last_measured_pulse: Option<Instant>,
        pulse_period_us: u64,
        next_slot_b: bool,
        resync_countdown: u32,
        missed_windows: u32,
        stats: PollStats,
        active_touch: bool,
        is_hw_uart: bool,
        last_slot: Instant,
        tcsetattr_err_logged: bool,
    }

    impl LvdsUart {
        #[cfg(target_arch = "arm")]
        fn open_mmio() -> LvdsMmio {
            let Ok(f) = OpenOptions::new().read(true).write(true).open("/dev/mem") else {
                return LvdsMmio::empty();
            };
            let map_rw = |base: libc::off_t| -> *mut u32 {
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        f.as_raw_fd(),
                        base,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    std::ptr::null_mut()
                } else {
                    ptr as *mut u32
                }
            };
            let map_ro = |base: libc::off_t| -> *const u32 {
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        4096,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        f.as_raw_fd(),
                        base,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    std::ptr::null()
                } else {
                    ptr as *const u32
                }
            };
            LvdsMmio {
                iomux_page: map_rw(IOMUXC_BASE),
                gpio5_page: map_ro(GPIO5_BASE),
                uart1_page: map_ro(UART1_BASE),
            }
        }

        #[cfg(not(target_arch = "arm"))]
        fn open_mmio() -> LvdsMmio {
            LvdsMmio::empty()
        }

        pub fn open(dev: &str) -> Result<Self, HalError> {
            let is_hw_uart = dev == LVDS_UART_DEV;
            let mmio = if is_hw_uart {
                Self::open_mmio()
            } else {
                LvdsMmio::empty()
            };
            #[cfg(target_arch = "arm")]
            if !mmio.iomux_page.is_null() {
                unsafe {
                    // Configure 100k pull-up on CSI0_DAT11 and park it at ALT5 (GPIO5_IO29) while idle.
                    std::ptr::write_volatile(mmio.iomux_page.add(UART1_RX_PAD_OFF), 0x0001_b040);
                    std::ptr::write_volatile(mmio.iomux_page.add(UART1_RX_MUX_OFF), 5);
                }
            }

            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(dev)?;
            let fd = file.as_raw_fd();
            // Pre-build RX-off (`CREAD=0` -> `UCR2_RXEN=0` via kernel patch 0002) and RX-on
            // (`CREAD=1` -> `UCR2_RXEN=1`) termios structs, both with `VMIN=1, VTIME=0` so
            // Linux `n_tty_poll()` truly blocks until >= 1 byte arrives.
            let mut tio_rx_on: libc::termios = unsafe { std::mem::zeroed() };
            let tio_rx_off: libc::termios;
            unsafe {
                if libc::tcgetattr(fd, &mut tio_rx_on) != 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                libc::cfmakeraw(&mut tio_rx_on);
                tio_rx_on.c_iflag |= libc::IGNBRK | libc::IGNPAR;
                tio_rx_on.c_cflag |= libc::CS8 | libc::PARENB | libc::CLOCAL | libc::CREAD;
                tio_rx_on.c_cflag &= !(libc::PARODD | libc::CSTOPB | libc::CRTSCTS);
                libc::cfsetispeed(&mut tio_rx_on, libc::B230400);
                libc::cfsetospeed(&mut tio_rx_on, libc::B230400);
                tio_rx_on.c_cc[libc::VMIN] = 1;
                tio_rx_on.c_cc[libc::VTIME] = 0;

                tio_rx_off = libc::termios {
                    c_cflag: tio_rx_on.c_cflag & !libc::CREAD,
                    ..tio_rx_on
                };
                if libc::tcsetattr(fd, libc::TCSANOW, &tio_rx_off) != 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                libc::tcflush(fd, libc::TCIOFLUSH);
            }
            let mut this = Self {
                file,
                tio_rx_off,
                tio_rx_on,
                rx_enabled: false,
                mmio,
                pulse_anchor: None,
                last_measured_pulse: None,
                pulse_period_us: DEFAULT_DISPLAY_PERIOD_US,
                next_slot_b: false,
                resync_countdown: RESYNC_COUNTDOWN,
                missed_windows: 0,
                stats: PollStats::default(),
                active_touch: false,
                is_hw_uart,
                last_slot: Instant::now(),
                tcsetattr_err_logged: false,
            };
            if !this.mmio.gpio5_page.is_null() {
                let _ = this.detect_display_pulse(Duration::from_millis(24), PULSE1_MIN_HIGH_US);
            }
            Ok(this)
        }

        #[inline]
        fn set_rx_enable(&mut self, enabled: bool) {
            let tio = if enabled {
                &self.tio_rx_on
            } else {
                &self.tio_rx_off
            };
            let rc = unsafe { libc::tcsetattr(self.file.as_raw_fd(), libc::TCSANOW, tio) };
            if rc != 0 && !self.tcsetattr_err_logged {
                self.tcsetattr_err_logged = true;
                eprintln!(
                    "mzd-lvds: WARNING: tcsetattr(CREAD={}) failed: {}",
                    u8::from(enabled),
                    std::io::Error::last_os_error()
                );
            }
            self.rx_enabled = enabled;
        }

        #[cfg(test)]
        pub(super) fn debug_termios_and_state(&self) -> (libc::termios, libc::termios, bool) {
            (self.tio_rx_off, self.tio_rx_on, self.rx_enabled)
        }

        #[inline]
        fn set_rx_mux(&self, alt: u32) {
            if !self.mmio.iomux_page.is_null() {
                unsafe {
                    std::ptr::write_volatile(self.mmio.iomux_page.add(UART1_RX_MUX_OFF), alt);
                }
            }
        }

        #[inline]
        fn read_rx_pin(&self) -> bool {
            if self.mmio.gpio5_page.is_null() {
                true
            } else {
                unsafe {
                    (std::ptr::read_volatile(self.mmio.gpio5_page.add(GPIO5_PSR_OFF))
                        & GPIO5_RX_BIT)
                        != 0
                }
            }
        }

        #[inline]
        fn tx_complete(&self) -> bool {
            if self.mmio.uart1_page.is_null() {
                false
            } else {
                unsafe {
                    (std::ptr::read_volatile(self.mmio.uart1_page.add(UART1_USR2_OFF)) & USR2_TXDC)
                        != 0
                }
            }
        }

        /// Observe `GPIO5_IO29` (while `MUX=5` & `CREAD=0`) for the Mazda display's periodic
        /// `~262 us` LOW reverse-channel pulse (`49.94 Hz` / `20.025 ms`), locking our touch
        /// polling phase cleanly outside the `1.7 ms` noisy pulse window.
        ///
        /// Always requires a real HIGH->LOW falling edge (never timestamps an in-progress LOW).
        /// On full-period scans (`min_high_us = PULSE1_MIN_HIGH_US`), requires `>= 2 ms` of
        /// continuous HIGH lead-in so pulse 2 of a `~1.4 ms`-spaced doublet cannot be mistaken
        /// for pulse 1 or alias `recovery_period_us()`.
        fn detect_display_pulse(&mut self, timeout: Duration, min_high_us: u64) -> bool {
            if self.mmio.gpio5_page.is_null() {
                return false;
            }
            self.set_rx_enable(false);
            self.set_rx_mux(5);
            let deadline = Instant::now() + timeout;
            let mut required_high_us = min_high_us;
            let mut high_start: Option<Instant> = None;
            let mut armed = false;
            let mut low_start: Option<Instant> = None;
            while Instant::now() < deadline {
                let high = self.read_rx_pin();
                let now = Instant::now();
                if high {
                    if let Some(ls) = low_start.take() {
                        let dur_us = now.saturating_duration_since(ls).as_micros();
                        if dur_us >= 150 {
                            // Keep the existing cadence while phase lock is healthy.
                            // A prediction made just before this edge cannot measure its period.
                            if self.missed_windows >= 2 {
                                if let Some(prev) = self.last_measured_pulse {
                                    self.pulse_period_us = recovery_period_us(
                                        ls.saturating_duration_since(prev).as_micros() as u64,
                                        self.pulse_period_us,
                                    );
                                }
                            }
                            self.last_measured_pulse = Some(ls);
                            self.stats.sync_hits = self.stats.sync_hits.saturating_add(1);
                            self.missed_windows = 0;
                            self.pulse_anchor = Some(ls);
                            self.next_slot_b = false;
                            self.resync_countdown = RESYNC_COUNTDOWN;
                            return true;
                        }
                        // Rejecting a short/clipped LOW must re-require the quiet lead-in
                        // so pulse 2 of a doublet cannot slip through after a clipped pulse 1.
                        armed = false;
                    }
                    let hs = *high_start.get_or_insert(now);
                    if !armed
                        && now.saturating_duration_since(hs).as_micros() as u64 >= required_high_us
                    {
                        armed = true;
                    }
                } else {
                    high_start = None;
                    if armed {
                        low_start.get_or_insert(now);
                    } else {
                        // Entered mid-pulse (pin already LOW before arming): require quiet lead-in
                        // so pulse 2 (~1.4 ms later) cannot alias pulse 1 on a late normal resync.
                        required_high_us = required_high_us.max(PULSE1_MIN_HIGH_US);
                    }
                }
                thread::sleep(Duration::from_micros(30));
            }
            self.stats.sync_misses = self.stats.sync_misses.saturating_add(1);
            false
        }

        pub fn enable_realtime_priority(&self) {
            unsafe {
                let mut param: libc::sched_param = std::mem::zeroed();
                param.sched_priority = 20;
                let _ = libc::sched_setscheduler(0, libc::SCHED_FIFO, &param);
            }
        }

        /// Pace polls at two per display cycle (nominally 100 Hz).
        /// When GPIO5 MMIO is available on Mazda Gen-1 silicon, phase-locks strictly into the
        /// quiet `[+4.5 ms, +13.0 ms]` slots between the display's sync pulses.
        pub fn wait_next_poll_slot(&mut self) {
            if self.mmio.gpio5_page.is_null() {
                let target = Duration::from_micros(10_012);
                let elapsed = self.last_slot.elapsed();
                if elapsed < target {
                    thread::sleep(target - elapsed);
                }
                self.last_slot = Instant::now();
                return;
            }

            if self.pulse_anchor.is_none() {
                thread::sleep(Duration::from_micros(if self.active_touch {
                    8_333
                } else {
                    10_000
                }));
                if self.active_touch
                    || !self.detect_display_pulse(Duration::from_millis(24), PULSE1_MIN_HIGH_US)
                {
                    return;
                }
                // Rejoin at slot A, never poll immediately after the first low
                // pulse of a doublet while the second pulse may still be pending.
            }
            let period = Duration::from_micros(self.pulse_period_us);
            let Some(mut anchor) = self.pulse_anchor else {
                return;
            };

            let now = Instant::now();
            while anchor + period <= now {
                anchor += period;
            }
            self.pulse_anchor = Some(anchor);

            if self.next_slot_b {
                self.next_slot_b = false;
                let target = anchor + Duration::from_micros(SLOT_B_OFFSET_US);
                if let Some(rem) = target.checked_duration_since(now) {
                    thread::sleep(rem);
                }
                return;
            }

            let mut slot_a = anchor + Duration::from_micros(SLOT_A_OFFSET_US);
            if slot_a <= now {
                anchor += period;
                self.pulse_anchor = Some(anchor);
                if !self.active_touch {
                    if self.resync_countdown == 0 {
                        // Retry a miss on the next idle cycle. After two misses,
                        // search a full period (requiring quiet lead-in for pulse 1)
                        // instead of free-running out of phase.
                        let recovering = self.missed_windows >= 2;
                        let early_us = if recovering { 3_000 } else { 700 };
                        let timeout_us = if recovering { 24_000 } else { 3_500 };
                        let min_high_us = if recovering { PULSE1_MIN_HIGH_US } else { 0 };
                        let watch_at = anchor
                            .checked_sub(Duration::from_micros(early_us))
                            .unwrap_or(now);
                        if let Some(rem) = watch_at.checked_duration_since(Instant::now()) {
                            thread::sleep(rem);
                        }
                        if self.detect_display_pulse(Duration::from_micros(timeout_us), min_high_us)
                        {
                            anchor = self.pulse_anchor.unwrap_or(anchor);
                        } else if recovering {
                            // No trustworthy edge. Drop the stale phase and use
                            // the original cold acquisition path next time.
                            self.pulse_anchor = None;
                            self.last_measured_pulse = None;
                            self.pulse_period_us = DEFAULT_DISPLAY_PERIOD_US;
                            self.missed_windows = 0;
                            return;
                        } else {
                            self.missed_windows += 1;
                        }
                    } else {
                        self.resync_countdown -= 1;
                    }
                }
                slot_a = anchor + Duration::from_micros(SLOT_A_OFFSET_US);
            }
            self.next_slot_b = true;
            if let Some(rem) = slot_a.checked_duration_since(Instant::now()) {
                thread::sleep(rem);
            }
        }

        /// Transmit a single half-duplex UART1 frame while `CREAD=0` (`UCR2_RXEN=0`) and
        /// `CSI0_DAT11` is parked at `ALT5`, guarding against active display sync pulses.
        fn write_guarded_frame(&mut self, frame: &[u8]) -> Result<(), HalError> {
            let fd = self.file.as_raw_fd();
            self.set_rx_enable(false);
            self.set_rx_mux(5);
            let bus_wait = Instant::now();
            while !self.read_rx_pin() && bus_wait.elapsed() < Duration::from_millis(4) {
                thread::sleep(Duration::from_micros(100));
            }
            let tx_start = Instant::now();
            self.file.write_all(frame)?;
            if !self.mmio.uart1_page.is_null() {
                let wire_yield_us = (frame.len() as u64).saturating_mul(41).max(160);
                thread::sleep(Duration::from_micros(wire_yield_us));
                let bound_us = wire_yield_us.saturating_add(1_100);
                while !self.tx_complete() && tx_start.elapsed() < Duration::from_micros(bound_us) {
                    std::hint::spin_loop();
                }
            } else {
                unsafe {
                    let _ = libc::tcdrain(fd);
                }
            }
            unsafe {
                libc::tcflush(fd, libc::TCIFLUSH);
            }
            Ok(())
        }

        /// Disarm any lingering MAX9259/MAX9268 HDCP state (e.g. after a warm Stock
        /// `Nav+Back+Mute` reset) and hold the Display MCU dark (`PWM=0` + `SleepMode` mode 6)
        /// strictly with `CREAD=0` before `drmModeSetCrtc()` reveal.
        pub fn disarm_hdcp_dark(&mut self) {
            for (idx, frame) in [&LVDS_SER_HDCP_OFF_CMD[..], &LVDS_DESER_HDCP_OFF_CMD[..]]
                .iter()
                .enumerate()
            {
                if let Err(e) = self.write_guarded_frame(frame) {
                    eprintln!("mzd-lvds: early HDCP-off frame #{idx} write failed: {e}");
                }
                thread::sleep(Duration::from_millis(4));
            }
            if let Err(e) = self.send_sleep_mode() {
                eprintln!("mzd-lvds: early disarm_hdcp_dark sleep failed: {e}");
            }
        }

        pub fn send_cold_wake(&mut self) {
            if self.is_hw_uart {
                if let Ok(uptime) = std::fs::read_to_string("/proc/uptime") {
                    let wait_ms = cold_link_settle_delay_ms(&uptime);
                    if wait_ms > 0 {
                        thread::sleep(Duration::from_millis(wait_ms));
                    }
                }
            }
            for (idx, frame) in LVDS_COLD_WAKE_FRAMES.iter().enumerate() {
                // Before asserting `LVDS_NORMAL_MODE_CMD` (idx == 3), explicitly zero backlight
                // PWM so warm restarts from Stock Mazda Connect never flash stale Stock brightness!
                if idx + 1 == LVDS_COLD_WAKE_FRAMES.len() {
                    if let Err(e) = self.set_brightness(0) {
                        eprintln!("mzd-lvds: cold-wake pre-normal PWM=0 failed: {e}");
                    }
                    thread::sleep(Duration::from_millis(4));
                }
                if let Err(e) = self.write_guarded_frame(frame) {
                    eprintln!("mzd-lvds: cold-wake frame #{idx} write failed: {e}");
                }
                let settle_ms = if idx + 1 < LVDS_COLD_WAKE_FRAMES.len() {
                    8
                } else {
                    12
                };
                thread::sleep(Duration::from_millis(settle_ms));
            }
        }

        pub fn set_brightness(&mut self, level: u16) -> Result<(), HalError> {
            let cmd = encode_brightness_cmd(level);
            self.write_guarded_frame(&cmd)
        }

        /// Put the Mazda 7" Display MCU into Stock-matched sleep mode (backlight `0` + `8 ms`
        /// settle + [`LVDS_SLEEP_MODE_CMD`] mode 6 + `8 ms` settle) with `CREAD=0` (`UCR2_RXEN=0`)
        /// during stealth-dark Door-Open Pre-Wake and before clean hardware reboots.
        pub fn send_sleep_mode(&mut self) -> Result<(), HalError> {
            self.set_brightness(0)?;
            thread::sleep(Duration::from_millis(8));
            self.write_guarded_frame(&LVDS_SLEEP_MODE_CMD)?;
            thread::sleep(Duration::from_millis(8));
            Ok(())
        }

        // Emit one aggregate outside the RX/turnaround window, never per packet.
        fn report_poll_stats(&mut self, ts_ms: u32) {
            if !self.is_hw_uart {
                return;
            }
            let s = &mut self.stats;
            let since_ms = *s.since_ms.get_or_insert(ts_ms);
            if ts_ms.wrapping_sub(since_ms) >= 30_000 {
                eprintln!(
                    "mzd-lvds: gpio={} anchored={} period_us={} sync_hits={} sync_misses={} \
                     valid={} timeouts={} invalid={} bus_busy={} tx_errors={}",
                    !self.mmio.gpio5_page.is_null(),
                    self.pulse_anchor.is_some(),
                    self.pulse_period_us,
                    s.sync_hits,
                    s.sync_misses,
                    s.valid,
                    s.timeouts,
                    s.invalid,
                    s.bus_busy,
                    s.tx_errors,
                );
                *s = PollStats {
                    since_ms: Some(ts_ms),
                    ..PollStats::default()
                };
            }
        }

        /// Poll multi-touch coordinates with half-duplex `CREAD` RX gating:
        /// - Keeps `CREAD=0` (`UCR2_RXEN=0`) during TX shift (`525 us` @ 230400 8E1)
        /// - Enables `CREAD=1` + `tcflush(TCIFLUSH)` strictly for the bounded `4.5 ms` reply window
        /// - Immediately clears `CREAD=0` (`UCR2_RXEN=0`) -> parks `ALT5` when done.
        pub fn poll_touch_frame(
            &mut self,
            ts_ms: u32,
            seq_counter: &mut u32,
        ) -> Option<TouchFrameBatch> {
            let batch = self.exchange_touch_frame(ts_ms, seq_counter);
            // A skipped poll (line held low) must not leave the scheduler
            // suppressing resync indefinitely after the last contact.
            self.active_touch = batch
                .as_ref()
                .is_some_and(|b| b.as_slice().iter().any(|e| e.phase != InputPhase::Up as u8));
            self.report_poll_stats(ts_ms);
            batch
        }

        fn exchange_touch_frame(
            &mut self,
            ts_ms: u32,
            seq_counter: &mut u32,
        ) -> Option<TouchFrameBatch> {
            let fd = self.file.as_raw_fd();
            self.set_rx_enable(false);
            self.set_rx_mux(5);
            if !self.read_rx_pin() {
                self.stats.bus_busy = self.stats.bus_busy.saturating_add(1);
                return None;
            }
            let tx_start = Instant::now();
            if let Err(e) = self.file.write_all(&LVDS_TOUCH_POLL_CMD) {
                if self.stats.tx_errors == 0 {
                    eprintln!("mzd-lvds: touch poll write failed: {e}");
                }
                self.stats.tx_errors = self.stats.tx_errors.saturating_add(1);
                return None;
            }

            if !self.mmio.uart1_page.is_null() {
                // Yield CPU for most of the 525 us 11-byte 230400 8E1 TX shift, then wait for
                // exact hardware UART1_USR2.TXDC == 1 (+ 45 us turnaround settle).
                thread::sleep(Duration::from_micros(440));
                while !self.tx_complete() && tx_start.elapsed() < Duration::from_micros(1_500) {
                    std::hint::spin_loop();
                }
                let settle = Instant::now();
                while settle.elapsed() < Duration::from_micros(45) {
                    std::hint::spin_loop();
                }
            } else if self.is_hw_uart {
                // Non-MMIO fallback on real UART1: wait 640 us (525 us wire shift + 115 us margin)
                // instead of jiffy-quantized tcdrain() which can oversleep 10-20 ms past the
                // ~220 us Display MCU turnaround window.
                thread::sleep(Duration::from_micros(440));
                while tx_start.elapsed() < Duration::from_micros(640) {
                    std::hint::spin_loop();
                }
            } else {
                // PTY / non-hardware test transport: drain immediately.
                unsafe {
                    let _ = libc::tcdrain(fd);
                }
            }

            // Switch pinmux to ALT3 while UART1 RX hardware is OFF, flush stale RX, then enable CREAD=1!
            self.set_rx_mux(3);
            unsafe {
                libc::tcflush(fd, libc::TCIFLUSH);
            }
            self.set_rx_enable(true);

            let (batch, _) =
                read_touch_reply(fd, ts_ms, seq_counter, LVDS_POLL_DEADLINE, &mut self.stats);

            // Disable UCR2_RXEN (`CREAD=0`) FIRST so parking CSI0_DAT11 at ALT5 never glitches RXD!
            self.set_rx_enable(false);
            self.set_rx_mux(5);
            batch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_link_settle_delay_bounds_early_uptime_and_is_zero_once_settled() {
        assert_eq!(cold_link_settle_delay_ms("0.04 0.00"), 110);
        assert_eq!(cold_link_settle_delay_ms("0.15 0.00"), 0);
        assert_eq!(cold_link_settle_delay_ms("12.34 5.67"), 0);
        assert_eq!(cold_link_settle_delay_ms("invalid"), 0);
    }

    #[test]
    fn brightness_cmd_checksum_and_clamp() {
        let cmd = encode_brightness_cmd(5_000);
        let sum = cmd[..10].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        assert_eq!(cmd[10], sum);
        assert_eq!(u16::from_le_bytes([cmd[8], cmd[9]]), 5_000);
        let max_cmd = encode_brightness_cmd(50_000);
        assert_eq!(u16::from_le_bytes([max_cmd[8], max_cmd[9]]), 10_000);
    }

    #[test]
    fn touch_frame_decodes_zero_alloc_batch() {
        // Single-finger Down at x=400, y_inv=239 -> y=240, slot 0 (raw_id=2)
        let x: u16 = 400;
        let y_inv: u16 = 239;
        let mut pkt = [0u8; 13];
        pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
        pkt[5] = 2; // slot 0
        pkt[6] = 0x01; // Down
        pkt[7] = (x >> 2) as u8;
        pkt[8] = (y_inv >> 2) as u8;
        pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
        pkt[12] = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));

        let mut seq = 0u32;
        let batch = decode_touch_frame(&pkt, 1234, &mut seq).expect("valid frame");
        assert_eq!(batch.len, 1);
        assert_eq!(batch.events[0].code, 0);
        assert_eq!(batch.events[0].phase, InputPhase::Down as u8);
        assert_eq!(batch.events[0].x, 400);
        assert_eq!(batch.events[0].y, 240);
        assert_eq!(seq, 1);
    }

    fn build_wire_contacts(contacts: &[(u8, u8, u16, u16)]) -> Vec<u8> {
        let count = contacts.len().max(1);
        let body_len = 1 + count * 7;
        let mut pkt = vec![0u8; 4 + body_len + 1];
        pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, body_len as u8, 0x03]);
        if contacts.is_empty() {
            // Mazda3 idle/finger-lift frame: valid checksummed 13 B frame with raw_id=0 (< 2).
            pkt[5] = 0;
        } else {
            for (i, &(raw_id, state, x, y_inv)) in contacts.iter().enumerate() {
                let rec = &mut pkt[5 + i * 7..5 + (i + 1) * 7];
                rec[0] = raw_id;
                rec[1] = state;
                rec[2] = (x >> 2) as u8;
                rec[3] = (y_inv >> 2) as u8;
                rec[4] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
            }
        }
        let csum_idx = 4 + body_len;
        pkt[csum_idx] = pkt[..csum_idx]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        pkt
    }

    #[test]
    fn touch_tracker_single_tap_and_drag_emit_up_on_empty_mazda_frame() {
        let mut tracker = LvdsTouchTracker::new();
        let mut raw_seq = 0u32;
        let mut seq = 0u32;

        // 1. Single tap: Down -> empty checksummed frame (len==0) synthesizes Up at exact coords.
        let down_pkt = build_wire_contacts(&[(2, 0x01, 400, 239)]);
        let down_batch = decode_touch_frame(&down_pkt, 100, &mut raw_seq).expect("down frame");
        let t1 = tracker.process_frame(&down_batch, 100, &mut seq);
        assert_eq!(t1.len, 1);
        assert_eq!(t1.events[0].phase, InputPhase::Down as u8);
        assert_eq!(
            (t1.events[0].code, t1.events[0].x, t1.events[0].y),
            (0, 400, 240)
        );
        assert!(tracker.any_active());

        let empty_pkt = build_wire_contacts(&[]);
        let empty_batch = decode_touch_frame(&empty_pkt, 120, &mut raw_seq).expect("empty lift");
        assert_eq!(empty_batch.len, 0);
        let t2 = tracker.process_frame(&empty_batch, 120, &mut seq);
        assert_eq!(t2.len, 1);
        assert_eq!(t2.events[0].phase, InputPhase::Up as u8);
        assert_eq!(
            (t2.events[0].code, t2.events[0].x, t2.events[0].y),
            (0, 400, 240)
        );
        assert!(!tracker.any_active());

        // Subsequent empty frames emit zero duplicate Up events.
        let t3 = tracker.process_frame(&empty_batch, 130, &mut seq);
        assert_eq!(t3.len, 0);

        // 2. Drag: Down -> Move -> Move (even if MCU repeats state=0x01) -> Up at last drag point.
        let f1 = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x01, 100, 200)]),
            200,
            &mut raw_seq,
        )
        .unwrap();
        let f2 = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x01, 150, 200)]),
            210,
            &mut raw_seq,
        )
        .unwrap();
        let f3 = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x02, 220, 180)]),
            220,
            &mut raw_seq,
        )
        .unwrap();
        let f4 = decode_touch_frame(&empty_pkt, 230, &mut raw_seq).unwrap();

        let d1 = tracker.process_frame(&f1, 200, &mut seq);
        let d2 = tracker.process_frame(&f2, 210, &mut seq);
        let d3 = tracker.process_frame(&f3, 220, &mut seq);
        let d4 = tracker.process_frame(&f4, 230, &mut seq);
        assert_eq!(d1.events[0].phase, InputPhase::Down as u8);
        assert_eq!(d2.events[0].phase, InputPhase::Move as u8);
        assert_eq!(d3.events[0].phase, InputPhase::Move as u8);
        assert_eq!(d4.len, 1);
        assert_eq!(d4.events[0].phase, InputPhase::Up as u8);
        assert_eq!((d4.events[0].x, d4.events[0].y), (220, 299));
    }

    #[test]
    fn touch_tracker_explicit_up_no_duplicate_two_finger_pinch_and_failsafe_timeout() {
        let mut tracker = LvdsTouchTracker::new();
        let mut raw_seq = 0u32;
        let mut seq = 0u32;
        let empty_batch =
            decode_touch_frame(&build_wire_contacts(&[]), 10, &mut raw_seq).expect("empty");

        // 1. Explicit state==0x20 lift emits exactly one Up; next empty frame emits zero events.
        let down = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x01, 300, 100)]),
            50,
            &mut raw_seq,
        )
        .unwrap();
        let up_explicit = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x20, 305, 100)]),
            60,
            &mut raw_seq,
        )
        .unwrap();
        assert_eq!(
            tracker.process_frame(&down, 50, &mut seq).events[0].phase,
            InputPhase::Down as u8
        );
        let u1 = tracker.process_frame(&up_explicit, 60, &mut seq);
        assert_eq!(u1.len, 1);
        assert_eq!(u1.events[0].phase, InputPhase::Up as u8);
        assert_eq!(u1.events[0].x, 305);
        assert_eq!(tracker.process_frame(&empty_batch, 70, &mut seq).len, 0);

        // 2. 2-finger pinch: lift slot 1 while slot 0 held -> only slot 1 gets Up, then lift slot 0.
        let both_down = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x01, 200, 200), (3, 0x01, 500, 200)]),
            100,
            &mut raw_seq,
        )
        .unwrap();
        let p1 = tracker.process_frame(&both_down, 100, &mut seq);
        assert_eq!(p1.len, 2);
        assert_eq!(p1.events[0].phase, InputPhase::Down as u8);
        assert_eq!(p1.events[1].phase, InputPhase::Down as u8);

        let only_slot0 = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x02, 210, 200)]),
            110,
            &mut raw_seq,
        )
        .unwrap();
        let p2 = tracker.process_frame(&only_slot0, 110, &mut seq);
        assert_eq!(p2.len, 2);
        assert_eq!(
            (p2.events[0].code, p2.events[0].phase, p2.events[0].x),
            (0, InputPhase::Move as u8, 210)
        );
        assert_eq!(
            (p2.events[1].code, p2.events[1].phase, p2.events[1].x),
            (1, InputPhase::Up as u8, 500)
        );

        let p3 = tracker.process_frame(&empty_batch, 120, &mut seq);
        assert_eq!(p3.len, 1);
        assert_eq!(
            (p3.events[0].code, p3.events[0].phase, p3.events[0].x),
            (0, InputPhase::Up as u8, 210)
        );
        assert!(!tracker.any_active());

        // 3. 250 ms failsafe release on dropped UART polls (including u32 millisecond wraparound).
        let near_wrap = u32::MAX - 100;
        let held = decode_touch_frame(
            &build_wire_contacts(&[(2, 0x01, 610, 120), (3, 0x01, 650, 120)]),
            near_wrap,
            &mut raw_seq,
        )
        .unwrap();
        assert_eq!(tracker.process_frame(&held, near_wrap, &mut seq).len, 2);
        // +249 ms: still inside failsafe window -> no premature release.
        assert_eq!(
            tracker
                .poll_timeout_release(
                    near_wrap.wrapping_add(LVDS_TOUCH_FAILSAFE_RELEASE_MS - 1),
                    &mut seq
                )
                .len,
            0
        );
        // +250 ms (wrapped past u32::MAX): synthesizes Up for both held slots and clears them.
        let rel = tracker.poll_timeout_release(
            near_wrap.wrapping_add(LVDS_TOUCH_FAILSAFE_RELEASE_MS),
            &mut seq,
        );
        assert_eq!(rel.len, 2);
        assert_eq!(
            (rel.events[0].code, rel.events[0].phase, rel.events[0].x),
            (0, InputPhase::Up as u8, 610)
        );
        assert_eq!(
            (rel.events[1].code, rel.events[1].phase, rel.events[1].x),
            (1, InputPhase::Up as u8, 650)
        );
        assert!(!tracker.any_active());
        // No duplicate release on subsequent polls.
        assert_eq!(
            tracker
                .poll_timeout_release(near_wrap.wrapping_add(300), &mut seq)
                .len,
            0
        );
    }

    #[test]
    fn lvds_sleep_and_normal_mode_frames_match_stock_wire_checksum() {
        let sleep_sum = LVDS_SLEEP_MODE_CMD[..10]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(sleep_sum, 0x87);
        assert_eq!(LVDS_SLEEP_MODE_CMD[10], sleep_sum);
        assert_eq!(
            LVDS_SLEEP_MODE_CMD,
            [0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x87]
        );

        let normal_sum = LVDS_NORMAL_MODE_CMD[..10]
            .iter()
            .fold(0u8, |acc, &b| acc.wrapping_add(b));
        assert_eq!(normal_sum, 0x88);
        assert_eq!(LVDS_NORMAL_MODE_CMD[10], normal_sum);
        // Mode byte 7 flips 0x01 (sleep) <-> 0x02 (normal); all header/tail bytes match 1:1.
        assert_eq!(&LVDS_SLEEP_MODE_CMD[..7], &LVDS_NORMAL_MODE_CMD[..7]);
        assert_eq!(LVDS_SLEEP_MODE_CMD[7], 0x01);
        assert_eq!(LVDS_NORMAL_MODE_CMD[7], 0x02);
        assert_eq!(&LVDS_SLEEP_MODE_CMD[8..10], &LVDS_NORMAL_MODE_CMD[8..10]);
    }

    #[cfg(target_os = "linux")]
    fn build_touch_pkt(x: u16, y_inv: u16, state: u8) -> [u8; 13] {
        let mut pkt = [0u8; 13];
        pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
        pkt[5] = 2; // slot 0
        pkt[6] = state;
        pkt[7] = (x >> 2) as u8;
        pkt[8] = (y_inv >> 2) as u8;
        pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
        pkt[12] = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        pkt
    }

    #[cfg(target_os = "linux")]
    fn open_linux_pty_pair() -> (libc::c_int, String) {
        use std::ffi::CStr;
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "posix_openpt failed");
            assert_eq!(libc::grantpt(master), 0, "grantpt failed");
            assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
            let name_ptr = libc::ptsname(master);
            assert!(!name_ptr.is_null(), "ptsname failed");
            let slave_path = CStr::from_ptr(name_ptr).to_string_lossy().into_owned();
            (master, slave_path)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_reader_uses_single_poll_on_idle_and_reassembles_split_touch_frame() {
        use super::linux::read_touch_frame_polled;
        let mut fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rfd = fds[0];
        let wfd = fds[1];
        unsafe {
            let flags = libc::fcntl(rfd, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(rfd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        }

        // 1. Idle timeout: must block cleanly in libc::poll() with <= 2 syscalls (zero 250 us spin!)
        let mut seq = 0u32;
        let (none, polls) = read_touch_frame_polled(rfd, 100, &mut seq, Duration::from_millis(5));
        assert!(none.is_none());
        assert!(
            polls <= 2,
            "idle LVDS wait spun {polls} poll calls (expected <= 2, zero busy spin)"
        );

        // 2. Split-write touch frame wakes immediately via poll() and decodes cleanly
        let pkt = build_touch_pkt(600, 100, 0x01);
        let writer = std::thread::spawn(move || {
            unsafe {
                libc::write(wfd, pkt[..6].as_ptr() as *const libc::c_void, 6);
            }
            std::thread::sleep(Duration::from_millis(2));
            unsafe {
                libc::write(wfd, pkt[6..].as_ptr() as *const libc::c_void, 7);
            }
            wfd
        });

        let (batch, rx_polls) =
            read_touch_frame_polled(rfd, 250, &mut seq, Duration::from_millis(50));
        let wfd = writer.join().unwrap();
        let batch = batch.expect("decoded split touch frame");
        assert_eq!(batch.len, 1);
        assert_eq!(batch.events[0].x, 600);
        assert_eq!(batch.events[0].y, 379);
        assert!(rx_polls <= 4, "unexpectedly high poll calls: {rx_polls}");

        // 3. Peer EOF (POLLHUP) exits immediately with 1 poll call (no 100% CPU spin!)
        unsafe {
            libc::close(wfd);
        }
        let (eof_res, eof_polls) =
            read_touch_frame_polled(rfd, 300, &mut seq, Duration::from_millis(20));
        assert!(eof_res.is_none());
        assert_eq!(eof_polls, 1);
        unsafe {
            libc::close(rfd);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pty_lvds_uart_enforces_cread_gating_vmin1_and_decodes_split_touch_frames() {
        use super::linux::{read_touch_frame_polled, LvdsUart};
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        use std::time::Instant;

        let (master, slave_path) = open_linux_pty_pair();
        // Configure master raw so kernel line discipline never mangles binary 0x03/0x04/0x79 bytes.
        unsafe {
            let mut mtio: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(master, &mut mtio), 0);
            libc::cfmakeraw(&mut mtio);
            assert_eq!(libc::tcsetattr(master, libc::TCSANOW, &mtio), 0);
        }

        // 1. LvdsUart::open() MUST build half-duplex termios with CREAD=0 (off) / CREAD=1 (on),
        //    8E1, 230400 baud, VMIN=1, VTIME=0, and apply RX-off initially.
        //    (Note: Linux devpts `pty_set_termios()` forces CS8|CREAD and clears PARENB on PTYs,
        //    so we inspect LvdsUart's exact applied termios structs for CREAD/8E1 AND verify
        //    VMIN=1 / VTIME=0 directly from the kernel PTY via tcgetattr!)
        let mut lvds = LvdsUart::open(&slave_path).expect("open LvdsUart on PTY");
        let (tio_off, tio_on, rx_en_init) = lvds.debug_termios_and_state();
        assert!(
            !rx_en_init,
            "LvdsUart::open must leave RX disabled initially"
        );
        assert_eq!(
            tio_off.c_cflag & libc::CREAD,
            0,
            "tio_rx_off must clear CREAD to prevent UART1 0xFF-flood soft resets"
        );
        assert_ne!(
            tio_on.c_cflag & libc::CREAD,
            0,
            "tio_rx_on must enable CREAD strictly during the reply window"
        );
        assert_ne!(
            tio_off.c_cflag & libc::PARENB,
            0,
            "even parity must be enabled"
        );
        assert_eq!(
            tio_off.c_cflag & libc::PARODD,
            0,
            "odd parity must be cleared"
        );
        assert_eq!(tio_off.c_cc[libc::VMIN], 1);
        assert_eq!(tio_on.c_cc[libc::VMIN], 1);
        assert_eq!(tio_on.c_cc[libc::VTIME], 0);

        let check_slave = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&slave_path)
            .expect("open PTY slave for termios inspection");
        let sfd = check_slave.as_raw_fd();
        let read_tio = |fd: libc::c_int| -> libc::termios {
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(fd, &mut t), 0);
                t
            }
        };
        let t0 = read_tio(sfd);
        assert_eq!(
            t0.c_cc[libc::VMIN],
            1,
            "kernel PTY VMIN must be 1 for Linux n_tty_poll"
        );
        assert_eq!(t0.c_cc[libc::VTIME], 0);

        // 2. End-to-end poll_touch_frame() on real Linux PTY: TX poll cmd -> responder sends split
        //    13-byte touch frame -> slave reassembles cleanly and clears RX enable immediately!
        let pkt = build_touch_pkt(512, 120, 0x01);
        let responder = std::thread::spawn(move || {
            let mut cmd_buf = [0u8; 11];
            let mut read_total = 0usize;
            while read_total < cmd_buf.len() {
                let n = unsafe {
                    libc::read(
                        master,
                        cmd_buf[read_total..].as_mut_ptr() as *mut libc::c_void,
                        cmd_buf.len() - read_total,
                    )
                };
                assert!(n > 0, "expected 11-byte LVDS touch poll cmd on PTY master");
                read_total += n as usize;
            }
            assert_eq!(cmd_buf, LVDS_TOUCH_POLL_CMD);
            // Brief turnaround matching Display MCU (~0.5 ms), then split 5B + 8B reply.
            std::thread::sleep(Duration::from_micros(500));
            unsafe {
                assert_eq!(
                    libc::write(master, pkt[..5].as_ptr() as *const libc::c_void, 5),
                    5
                );
            }
            std::thread::sleep(Duration::from_micros(300));
            unsafe {
                assert_eq!(
                    libc::write(master, pkt[5..].as_ptr() as *const libc::c_void, 8),
                    8
                );
            }
            master
        });

        let mut seq = 0u32;
        let batch = lvds
            .poll_touch_frame(500, &mut seq)
            .expect("poll_touch_frame must decode split reply over real Linux PTY");
        let master = responder.join().unwrap();
        assert_eq!(batch.len, 1);
        assert_eq!(batch.events[0].x, 512);
        assert_eq!(batch.events[0].y, 359);
        assert!(
            !lvds.debug_termios_and_state().2,
            "CREAD must be cleared immediately after poll_touch_frame returns"
        );

        // 3. set_brightness(), send_sleep_mode(), & send_cold_wake() must keep RX disabled throughout.
        lvds.set_brightness(5_000).expect("set brightness on PTY");
        assert!(
            !lvds.debug_termios_and_state().2,
            "CREAD must remain cleared after set_brightness"
        );
        // Drain brightness bytes before verifying exact send_sleep_mode() wire output.
        let mut drain = [0u8; 64];
        let _ = unsafe { libc::read(master, drain.as_mut_ptr() as *mut libc::c_void, drain.len()) };

        lvds.send_sleep_mode().expect("send sleep mode on PTY");
        assert!(
            !lvds.debug_termios_and_state().2,
            "CREAD must remain cleared after send_sleep_mode"
        );
        let mut sleep_wire = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(50);
        while sleep_wire.len() < 22 && Instant::now() < deadline {
            let mut chunk = [0u8; 32];
            let n =
                unsafe { libc::read(master, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n > 0 {
                sleep_wire.extend_from_slice(&chunk[..n as usize]);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let mut expected_sleep_wire = Vec::with_capacity(22);
        expected_sleep_wire.extend_from_slice(&encode_brightness_cmd(0));
        expected_sleep_wire.extend_from_slice(&LVDS_SLEEP_MODE_CMD);
        assert_eq!(
            sleep_wire, expected_sleep_wire,
            "send_sleep_mode must transmit brightness(0) followed by Stock LVDS_SLEEP_MODE_CMD"
        );

        lvds.disarm_hdcp_dark();
        assert!(
            !lvds.debug_termios_and_state().2,
            "CREAD must remain cleared after disarm_hdcp_dark"
        );
        let mut disarm_wire = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(50);
        while disarm_wire.len() < 32 && Instant::now() < deadline {
            let mut chunk = [0u8; 64];
            let n =
                unsafe { libc::read(master, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n > 0 {
                disarm_wire.extend_from_slice(&chunk[..n as usize]);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let mut expected_disarm_wire = Vec::with_capacity(32);
        expected_disarm_wire.extend_from_slice(&LVDS_SER_HDCP_OFF_CMD);
        expected_disarm_wire.extend_from_slice(&LVDS_DESER_HDCP_OFF_CMD);
        expected_disarm_wire.extend_from_slice(&encode_brightness_cmd(0));
        expected_disarm_wire.extend_from_slice(&LVDS_SLEEP_MODE_CMD);
        assert_eq!(
            disarm_wire, expected_disarm_wire,
            "disarm_hdcp_dark must transmit SER/DESER HDCP-off + PWM=0 + LVDS_SLEEP_MODE_CMD"
        );

        lvds.send_cold_wake();
        assert!(
            !lvds.debug_termios_and_state().2,
            "CREAD must remain cleared after send_cold_wake"
        );
        let mut wake_wire = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(50);
        while wake_wire.len() < 37 && Instant::now() < deadline {
            let mut chunk = [0u8; 64];
            let n =
                unsafe { libc::read(master, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
            if n > 0 {
                wake_wire.extend_from_slice(&chunk[..n as usize]);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let mut expected_wake_wire = Vec::with_capacity(37);
        expected_wake_wire.extend_from_slice(&LVDS_SER_HDCP_OFF_CMD);
        expected_wake_wire.extend_from_slice(&LVDS_DESER_HDCP_OFF_CMD);
        expected_wake_wire.extend_from_slice(&LVDS_DESER_AUTO_RESET_CMD);
        expected_wake_wire.extend_from_slice(&encode_brightness_cmd(0));
        expected_wake_wire.extend_from_slice(&LVDS_NORMAL_MODE_CMD);
        assert_eq!(
            wake_wire, expected_wake_wire,
            "send_cold_wake must transmit HDCP-off + AUTO_RESET + PWM=0 BEFORE LVDS_NORMAL_MODE_CMD"
        );

        // 4. Empty PTY with VMIN=1 waits the full deadline cleanly (<= 2 poll calls,
        //    never breaks prematurely in 5 us on read()==0!).
        let t_start = Instant::now();
        let (none, idle_polls) =
            read_touch_frame_polled(sfd, 600, &mut seq, Duration::from_millis(8));
        assert!(none.is_none());
        assert!(
            t_start.elapsed() >= Duration::from_millis(6),
            "empty PTY aborted prematurely in {:?} (expected full ~8 ms wait)",
            t_start.elapsed()
        );
        assert!(
            idle_polls <= 2,
            "empty VMIN=1 PTY spun {idle_polls} poll calls (expected <= 2)"
        );

        // 5. Even on a misconfigured VMIN=0 TTY, read_touch_frame_polled() must NOT abort on
        //    transient n==0 and must still decode a frame arriving 3 ms later!
        unsafe {
            let mut t_vmin0 = read_tio(sfd);
            t_vmin0.c_cc[libc::VMIN] = 0;
            t_vmin0.c_cc[libc::VTIME] = 0;
            assert_eq!(libc::tcsetattr(sfd, libc::TCSANOW, &t_vmin0), 0);
        }
        let pkt2 = build_touch_pkt(200, 300, 0x20);
        let delayed_writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(3));
            unsafe {
                assert_eq!(
                    libc::write(master, pkt2.as_ptr() as *const libc::c_void, pkt2.len()),
                    pkt2.len() as isize
                );
            }
            master
        });
        let (delayed_batch, _) =
            read_touch_frame_polled(sfd, 700, &mut seq, Duration::from_millis(40));
        let master = delayed_writer.join().unwrap();
        let delayed_batch = delayed_batch.expect("VMIN=0 TTY must not break prematurely on n==0");
        assert_eq!(delayed_batch.len, 1);
        assert_eq!(delayed_batch.events[0].x, 200);
        assert_eq!(delayed_batch.events[0].y, 179);
        assert_eq!(delayed_batch.events[0].phase, InputPhase::Up as u8);

        drop(check_slave);
        drop(lvds);
        unsafe {
            libc::close(master);
        }
    }

    /// Real Linux PTY end-to-end test proving `LvdsUart` + `LvdsTouchTracker` synthesize clean
    /// `InputPhase::Up` lifts both on Mazda's 0-contact lift frame (`raw_id = 0`) AND on
    /// stale-contact timeout (`LVDS_TOUCH_FAILSAFE_RELEASE_MS`) when Display MCU frames drop!
    #[cfg(target_os = "linux")]
    #[test]
    fn pty_lvds_uart_end_to_end_zero_contact_lift_and_stale_timeout_release() {
        use super::linux::LvdsUart;
        use std::os::unix::io::RawFd;
        use std::time::Instant;

        let (master, slave_path) = open_linux_pty_pair();
        // Keep master raw & non-blocking so we can drain poll queries and inject touch frames cleanly.
        unsafe {
            let mut mtio: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(master, &mut mtio), 0);
            libc::cfmakeraw(&mut mtio);
            assert_eq!(libc::tcsetattr(master, libc::TCSANOW, &mtio), 0);
            let mflags = libc::fcntl(master, libc::F_GETFL);
            assert!(mflags >= 0);
            assert_eq!(
                libc::fcntl(master, libc::F_SETFL, mflags | libc::O_NONBLOCK),
                0
            );
        }

        let mut lvds = LvdsUart::open(&slave_path).expect("LvdsUart::open on real PTY");
        let mut tracker = LvdsTouchTracker::new();
        let mut raw_seq = 0u32;
        let mut seq = 0u32;

        // Helper: reply with `reply` on PTY master as soon as `lvds.poll_touch_frame()` sends its
        // 11-byte touch-poll query (after CREAD transitions 0 -> 1 inside `poll_touch_frame`).
        let inject_after_poll_tx = |mfd: RawFd, reply: Vec<u8>| {
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(80);
                let mut rx_seen = 0usize;
                let mut tmp = [0u8; 64];
                while rx_seen < 11 && Instant::now() < deadline {
                    let n = unsafe {
                        libc::read(mfd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
                    };
                    if n > 0 {
                        rx_seen += n as usize;
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                assert!(
                    rx_seen >= 11,
                    "expected 11-byte LVDS touch poll query on PTY master, got {rx_seen}"
                );
                // Allow LvdsUart to enable CREAD=1 right after TX completes before replying.
                std::thread::sleep(Duration::from_millis(2));
                if !reply.is_empty() {
                    let written = unsafe {
                        libc::write(mfd, reply.as_ptr() as *const libc::c_void, reply.len())
                    };
                    assert_eq!(written, reply.len() as isize, "PTY master write failed");
                }
            })
        };

        // Step 1: 1-contact touch down on slot 0 (raw_id=2) at (400, y_inv=239 -> y=240).
        let pkt_down = build_wire_contacts(&[(2, 0x01, 400, 239)]);
        let responder = inject_after_poll_tx(master, pkt_down);
        let batch1 = lvds
            .poll_touch_frame(100, &mut raw_seq)
            .expect("expected decoded 1-contact frame from real PTY");
        responder.join().unwrap();
        let evs1 = tracker.process_frame(&batch1, 100, &mut seq);
        assert_eq!(evs1.len, 1);
        assert_eq!(evs1.events[0].code, 0);
        assert_eq!(evs1.events[0].phase, InputPhase::Down as u8);
        assert_eq!(evs1.events[0].x, 400);
        assert_eq!(evs1.events[0].y, 240);

        // Step 2: Mazda 0-contact lift frame (`raw_id = 0`) over real PTY -> tracker synthesizes Up!
        let pkt_lift = build_wire_contacts(&[]);
        let responder = inject_after_poll_tx(master, pkt_lift);
        let batch2 = lvds
            .poll_touch_frame(110, &mut raw_seq)
            .expect("expected decoded 0-contact lift frame from real PTY");
        responder.join().unwrap();
        assert_eq!(batch2.len, 0, "0-contact lift batch must carry len=0");
        let evs2 = tracker.process_frame(&batch2, 110, &mut seq);
        assert_eq!(
            evs2.len, 1,
            "0-contact lift frame must synthesize release for slot 0"
        );
        assert_eq!(evs2.events[0].code, 0);
        assert_eq!(evs2.events[0].phase, InputPhase::Up as u8);

        // Step 3: Touch down on slot 1 (raw_id=3), then silent PTY (dropped Display MCU packets) ->
        // `poll_touch_frame()` returns `None` and `poll_timeout_release()` fires failsafe Up!
        let pkt_down2 = build_wire_contacts(&[(3, 0x01, 150, 179)]);
        let responder = inject_after_poll_tx(master, pkt_down2);
        let batch3 = lvds
            .poll_touch_frame(200, &mut raw_seq)
            .expect("expected second touch down frame from real PTY");
        responder.join().unwrap();
        let evs3 = tracker.process_frame(&batch3, 200, &mut seq);
        assert_eq!(evs3.len, 1);
        assert_eq!(evs3.events[0].code, 1);
        assert_eq!(evs3.events[0].phase, InputPhase::Down as u8);
        assert_eq!(evs3.events[0].x, 150);
        assert_eq!(evs3.events[0].y, 300);

        // Silent poll (no reply written to PTY master) -> poll_touch_frame returns None.
        let responder = inject_after_poll_tx(master, Vec::new());
        let batch_none = lvds.poll_touch_frame(250, &mut raw_seq);
        responder.join().unwrap();
        assert!(batch_none.is_none(), "silent PTY must yield None");

        // Before LVDS_TOUCH_FAILSAFE_RELEASE_MS: still held.
        let before =
            tracker.poll_timeout_release(200 + LVDS_TOUCH_FAILSAFE_RELEASE_MS - 1, &mut seq);
        assert_eq!(before.len, 0);
        // At LVDS_TOUCH_FAILSAFE_RELEASE_MS: failsafe synthesizes Up for slot 1!
        let stale = tracker.poll_timeout_release(200 + LVDS_TOUCH_FAILSAFE_RELEASE_MS, &mut seq);
        assert_eq!(stale.len, 1, "stale timeout must synthesize release");
        assert_eq!(stale.events[0].code, 1);
        assert_eq!(stale.events[0].phase, InputPhase::Up as u8);

        drop(lvds);
        unsafe {
            libc::close(master);
        }
    }

    #[test]
    fn lvds_int_gpio_matches_imx6_gpio6_io05() {
        assert_eq!(LVDS_INT_GPIO, (6 - 1) * 32 + 5);
    }
}
