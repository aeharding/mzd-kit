// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Connect Gen-1 7" LVDS Display MCU UART Protocol (`/dev/ttymxc0`, 230400 8E1).
//!
//! Byte-exact framing verified against live Mazda silicon:
//! - Cold-wake HDCP-off + AUTO_RESET + NormalMode frames (4-frame idempotent wake sequence)
//! - Brightness PWM frame (`0..=10000` LE): `[0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, lo, hi, csum]`
//! - Multi-touch poll frame (11 bytes) & checksummed 4-slot decoder emitting zero-alloc
//!   16-byte `mzd_protocol::MzdInputEvent` packets directly!

use mzd_protocol::{InputPhase, MzdInputEvent};
use mzdd_core::backlight::LVDS_BRIGHTNESS_MAX;
use std::time::Duration;

pub const LVDS_UART_DEV: &str = "/dev/ttymxc0";
pub const LVDS_INT_GPIO: u32 = 164; // GPIO6_IO04 (DI_LVDS_INT)
pub const LVDS_POLL_DEADLINE: Duration = Duration::from_micros(4_500);

pub const LVDS_SER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x80, 0x95, 0x01, 0x00];
pub const LVDS_DESER_HDCP_OFF_CMD: [u8; 5] = [0x79, 0x90, 0x95, 0x01, 0x00];
pub const LVDS_DESER_AUTO_RESET_CMD: [u8; 5] = [0x79, 0x90, 0x06, 0x01, 0x4f];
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

    /// Read an LVDS touch reply frame from a non-blocking Unix FD using event-driven `libc::poll()`
    /// bounded strictly by `max_wait` (zero `250 us` busy-sleep loops!).
    ///
    /// Returns `(decoded_batch, poll_calls)` so callers and unit tests can verify bounded syscall rate.
    pub fn read_touch_frame_polled(
        fd: RawFd,
        ts_ms: u32,
        seq_counter: &mut u32,
        max_wait: Duration,
    ) -> (Option<TouchFrameBatch>, u32) {
        let mut rx = [0u8; 64];
        let mut got = 0usize;
        let mut poll_calls = 0u32;
        let deadline = Instant::now() + max_wait;

        while got < rx.len() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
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
                    return (Some(batch), poll_calls);
                }
            } else if n == 0 {
                // Guard against spurious POLLIN + EOF spinning at 100% CPU.
                break;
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

        (
            decode_touch_frame(&rx[..got], ts_ms, seq_counter),
            poll_calls,
        )
    }

    /// Linux `/dev/ttymxc0` 230400 8E1 Display MCU transport (100 Hz paced touch + brightness PWM).
    pub struct LvdsUart {
        file: File,
        last_slot: Instant,
    }

    impl LvdsUart {
        pub fn open(dev: &str) -> Result<Self, HalError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(dev)?;
            let fd = file.as_raw_fd();
            unsafe {
                let mut tio: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut tio) != 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                libc::cfmakeraw(&mut tio);
                tio.c_cflag |= libc::CS8 | libc::PARENB | libc::CLOCAL | libc::CREAD;
                tio.c_cflag &= !(libc::PARODD | libc::CSTOPB | libc::CRTSCTS);
                libc::cfsetispeed(&mut tio, libc::B230400);
                libc::cfsetospeed(&mut tio, libc::B230400);
                tio.c_cc[libc::VMIN] = 0;
                tio.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                    return Err(HalError::Io(std::io::Error::last_os_error()));
                }
                libc::tcflush(fd, libc::TCIOFLUSH);
            }
            Ok(Self {
                file,
                last_slot: Instant::now(),
            })
        }

        pub fn enable_realtime_priority(&self) {
            unsafe {
                let mut param: libc::sched_param = std::mem::zeroed();
                param.sched_priority = 20;
                let _ = libc::sched_setscheduler(0, libc::SCHED_FIFO, &param);
            }
        }

        /// Pace polls cleanly to 100 Hz (`10.012 ms` half-cycle of the `49.94 Hz` LVDS frame).
        pub fn wait_next_poll_slot(&mut self) {
            let target = Duration::from_micros(10_012);
            let elapsed = self.last_slot.elapsed();
            if elapsed < target {
                thread::sleep(target - elapsed);
            }
            self.last_slot = Instant::now();
        }

        pub fn send_cold_wake(&mut self) {
            for frame in LVDS_COLD_WAKE_FRAMES {
                let _ = self.file.write_all(frame);
                thread::sleep(Duration::from_millis(12));
            }
        }

        pub fn set_brightness(&mut self, level: u16) -> Result<(), HalError> {
            let cmd = encode_brightness_cmd(level);
            self.file.write_all(&cmd)?;
            Ok(())
        }

        pub fn poll_touch_frame(
            &mut self,
            ts_ms: u32,
            seq_counter: &mut u32,
        ) -> Option<TouchFrameBatch> {
            let fd = self.file.as_raw_fd();
            unsafe {
                libc::tcflush(fd, libc::TCIFLUSH);
            }
            if self.file.write_all(&LVDS_TOUCH_POLL_CMD).is_err() {
                return None;
            }
            let (batch, _) = read_touch_frame_polled(fd, ts_ms, seq_counter, LVDS_POLL_DEADLINE);
            batch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let x: u16 = 600;
        let y_inv: u16 = 100;
        let mut pkt = [0u8; 13];
        pkt[0..5].copy_from_slice(&[0x79, 0x02, 0x00, 0x08, 0x03]);
        pkt[5] = 2; // slot 0
        pkt[6] = 0x01; // Down
        pkt[7] = (x >> 2) as u8;
        pkt[8] = (y_inv >> 2) as u8;
        pkt[9] = (((x & 0x03) << 6) | ((y_inv & 0x03) << 2)) as u8;
        pkt[12] = pkt[..12].iter().fold(0u8, |a, &b| a.wrapping_add(b));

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
}
