// SPDX-License-Identifier: GPL-3.0-or-later
//! Best-effort Renesas VIP SPI `0x0030` + `DO_WDI` RAII keepalive guard for `mzd-carrier kexec-stock`.
//!
//! When warm-kexecing from running Stock `74.00.324A` into Linux 7 (`mzd_boot.stock_pid1=1`)
//! and then into the Stock `3.0.35` PID-1 Flash-Helper via `mzd-carrier kexec-stock`, the
//! Renesas VIP MCU stays in active-mode (`~6.5–7 s` heartbeat watchdog, rather than cold-boot
//! `20 s`). Starting this lightweight guard at `kexec-stock` entry sends `0x0030` immediately
//! (`t = 0 ms`) and every `400 ms` during payload staging / CPIO packing / SHA-256 hashing, then
//! cleanly joins the worker thread and closes `/dev/spidev1.0` strictly BEFORE `SYS_kexec_load` /
//! `reboot(LINUX_REBOOT_CMD_KEXEC)`.
//!
//! Zero external dependencies beyond `libc` (already required by `mzd-carrier`).
//! Strictly permits ONLY `/dev/spidev1.0` (`ecspi2`); refuses `spidev0.*` (SPI-NOR).

use std::collections::VecDeque;

/// Strictly permitted Renesas VIP MCU SPI bus (`ecspi2 @ 0x0200c000`).
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
pub const VIP_SPI_MODE: u8 = 3;
pub const VIP_FRAME_LEN: usize = 20;
pub const VIP_HEARTBEAT_INTERVAL_MS: u64 = 400;
pub const HW_WDI_GPIO: u32 = 84;

/// Renesas VIP SPI control frames (byte 19 is `0x00`, NOT checksummed).
pub const VIP_FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const VIP_FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const VIP_FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Verified Renesas VIP SPI keepalive MsgIDs (`10-bit` on RX, LE `u16` on wire).
pub const VIP_MSG_SYS_HELLO: u16 = 0x0002;
pub const VIP_MSG_HB_RESP: u16 = 0x0030;
pub const VIP_MSG_HB_REQ: u16 = 0x0031;
pub const VIP_MSG_POWER_HOLD: u16 = 0x0043;
pub const VIP_MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const VIP_MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;

/// Enforce that VIP keepalive ONLY ever opens `/dev/spidev1.0` (`ecspi2`), never `spidev0.*` (SPI-NOR).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), String> {
    if path != VIP_SPI_DEV {
        return Err(format!(
            "refusing non-VIP SPI device `{path}` (only `{VIP_SPI_DEV}` is permitted)"
        ));
    }
    Ok(())
}

/// 8-bit wrapping sum checksum over bytes `0..19` of a Renesas VIP SPI data frame.
pub fn vip_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Encode a 20-byte Renesas VIP SPI data frame (`[id_lo, id_hi, len, payload.., 0.., sum]`).
pub fn encode_vip_frame(msg_id: u16, payload: &[u8]) -> [u8; VIP_FRAME_LEN] {
    let mut frame = [0u8; VIP_FRAME_LEN];
    let id = msg_id.to_le_bytes();
    frame[0] = id[0];
    frame[1] = id[1];
    let len = payload.len().min(16);
    frame[2] = len as u8;
    frame[3..3 + len].copy_from_slice(&payload[..len]);
    frame[19] = vip_checksum(&frame[..19]);
    frame
}

/// Decoded 20-byte Renesas VIP SPI RX frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipRxFrame {
    Idle,
    Ack,
    Nack,
    Data { msg_id: u16, len: u8 },
    BadChecksum,
}

/// Decode a 20-byte Renesas VIP SPI RX frame.
pub fn decode_vip_rx(raw: &[u8; VIP_FRAME_LEN]) -> VipRxFrame {
    if raw[0] == 0x00 && raw[1] == 0x00 {
        return VipRxFrame::Idle;
    }
    if raw[0] == 0xc1 && raw[1] == 0x03 {
        return VipRxFrame::Ack;
    }
    if raw[0] == 0xc2 && raw[1] == 0x03 {
        return VipRxFrame::Nack;
    }
    if raw[19] != vip_checksum(&raw[..19]) {
        return VipRxFrame::BadChecksum;
    }
    let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
    let len = raw[2].min(16);
    VipRxFrame::Data { msg_id, len }
}

/// Snapshot of VIP SPI keepalive counters returned when the guard stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VipHeartbeatStats {
    pub transfers: u64,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub hb_queued: u64,
    pub wdi_kicks: u64,
    pub cs_change: u8,
}

/// Minimal stop-and-wait Renesas VIP SPI keepalive state machine.
#[derive(Debug, Default)]
pub struct VipLinkMini {
    tx_queue: VecDeque<[u8; VIP_FRAME_LEN]>,
    in_flight: Option<[u8; VIP_FRAME_LEN]>,
    awaiting_ack: bool,
    send_count: u8,
    tx_ctrl_kind: u8, // 0=none, 1=ACK, 2=NACK
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub hb_queued: u64,
    pub transfers: u64,
    pub cs_change: u8,
    cs_fallback_done: bool,
}

impl VipLinkMini {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue_frame(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    /// Queue immediate `0x0030` HB_RESP first, followed by active-mode power-hold handshake.
    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue_heartbeat();
        self.enqueue_frame(encode_vip_frame(VIP_MSG_POWER_HOLD, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.enqueue_frame(encode_vip_frame(VIP_MSG_HB_RESP, &[]));
        self.hb_queued = self.hb_queued.saturating_add(1);
    }

    pub fn has_pending_tx(&self) -> bool {
        self.tx_ctrl_kind != 0
            || self.awaiting_ack
            || self.in_flight.is_some()
            || !self.tx_queue.is_empty()
    }

    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (VIP_FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (VIP_FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none()
                && let Some(frame) = self.tx_queue.pop_front()
            {
                self.in_flight = Some(frame);
                self.send_count = 0;
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipRxFrame {
        self.transfers = self.transfers.saturating_add(1);
        let decoded = decode_vip_rx(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipRxFrame::Ack) || self.send_count > 1);

        match decoded {
            VipRxFrame::Idle => self.tx_ctrl_kind = 0,
            VipRxFrame::Ack => {
                self.rx_acks = self.rx_acks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::Nack => {
                self.rx_nacks = self.rx_nacks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::BadChecksum => {
                self.tx_ctrl_kind = 2;
            }
            VipRxFrame::Data { msg_id, .. } => {
                self.rx_valid = self.rx_valid.saturating_add(1);
                self.tx_ctrl_kind = 1;
                if msg_id == VIP_MSG_HB_REQ {
                    self.enqueue_heartbeat();
                } else if msg_id == VIP_MSG_SYS_HELLO {
                    self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
                }
            }
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }
        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }
        if !self.cs_fallback_done && self.transfers >= 12 && self.rx_acks == 0 && self.rx_valid == 0
        {
            self.cs_change = 1;
            self.cs_fallback_done = true;
        }
        decoded
    }
}

/// RAII background Renesas VIP SPI `0x0030` + `DO_WDI` keepalive guard.
///
/// Always stops, joins its background thread, and closes `/dev/spidev1.0` cleanly on
/// [`Self::stop_and_join`] or [`Drop`].
pub struct VipHeartbeatGuard {
    #[cfg(target_os = "linux")]
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    handle: Option<std::thread::JoinHandle<VipHeartbeatStats>>,
}

impl VipHeartbeatGuard {
    /// Start best-effort VIP SPI `0x0030` keepalive if `/dev/spidev1.0` is available on Linux.
    /// Returns `None` cleanly on non-Linux hosts or when `/dev/spidev1.0` is absent.
    pub fn start_best_effort() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            linux_vip::start_guard()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Stop the keepalive thread, join it cleanly (closing `/dev/spidev1.0`), and return counters.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    pub fn stop_and_join(mut self) -> VipHeartbeatStats {
        #[cfg(target_os = "linux")]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.handle.take() {
                return h.join().unwrap_or_default();
            }
        }
        VipHeartbeatStats::default()
    }
}

impl Drop for VipHeartbeatGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

/// Returns `true` if another live process under `proc_root` (excluding `self_pid`) currently has
/// `dev_path` open, preventing concurrent stop-and-wait SPI bus contention when a running OS VIP
/// daemon is already actively feeding `/dev/spidev1.0`.
pub fn another_process_owns_device(
    proc_root: &std::path::Path,
    self_pid: u32,
    dev_path: &str,
) -> bool {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    let target = std::path::Path::new(dev_path);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd.path())
                && link == target
            {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
mod linux_vip {
    use super::{
        HW_WDI_GPIO, VIP_FRAME_LEN, VIP_HEARTBEAT_INTERVAL_MS, VIP_SPI_DEV, VIP_SPI_MODE,
        VIP_SPI_SPEED_HZ, VipHeartbeatGuard, VipHeartbeatStats, VipLinkMini,
        another_process_owns_device, validate_vip_spi_dev,
    };
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const SPI_IOC_WR_MODE: usize = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: usize = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: usize = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: usize = 0x4020_6b00;

    #[repr(C)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        pad: [u8; 4],
    }

    const _: () = assert!(std::mem::size_of::<SpiIocTransfer>() == 32);

    fn open_vip_spi() -> Option<File> {
        validate_vip_spi_dev(VIP_SPI_DEV).ok()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(VIP_SPI_DEV)
            .ok()?;
        let fd = file.as_raw_fd();
        let mode: u8 = VIP_SPI_MODE;
        let bpw: u8 = 8;
        let speed: u32 = VIP_SPI_SPEED_HZ;
        // SAFETY: Valid spidev fd and typed scalar pointers matching Linux spidev UAPI.
        unsafe {
            if libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) < 0 {
                return None;
            }
            if libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bpw) < 0 {
                return None;
            }
            if libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                return None;
            }
        }
        Some(file)
    }

    fn spi_xfer(
        fd: libc::c_int,
        tx: &[u8; VIP_FRAME_LEN],
        rx: &mut [u8; VIP_FRAME_LEN],
        cs_change: u8,
    ) -> bool {
        let mut xfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as usize as u64,
            rx_buf: rx.as_mut_ptr() as usize as u64,
            len: VIP_FRAME_LEN as u32,
            speed_hz: VIP_SPI_SPEED_HZ,
            delay_usecs: 0,
            bits_per_word: 8,
            cs_change,
            pad: [0u8; 4],
        };
        // SAFETY: Valid spidev fd and 32-byte SpiIocTransfer pointing to valid 20-byte buffers.
        unsafe { libc::ioctl(fd, SPI_IOC_MESSAGE_1 as _, &mut xfer) >= 0 }
    }

    fn toggle_wdi_best_effort(state: &mut bool) -> bool {
        let val_path = Path::new("/sys/class/gpio/gpio84/value");
        if !val_path.exists() {
            let _ = std::fs::write("/sys/class/gpio/export", format!("{HW_WDI_GPIO}"));
            let _ = std::fs::write("/sys/class/gpio/gpio84/direction", "out");
        }
        *state = !*state;
        std::fs::write(val_path, if *state { "1" } else { "0" }).is_ok()
    }

    pub(super) fn start_guard() -> Option<VipHeartbeatGuard> {
        if another_process_owns_device(Path::new("/proc"), std::process::id(), VIP_SPI_DEV) {
            return None;
        }
        let spi = open_vip_spi()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        // Immediately send the first `0x0030` + handshake burst synchronously on the calling
        // thread before spawning the background loop so warm-Stock active-mode WDT is fed at t=0!
        let mut link = VipLinkMini::new();
        link.enqueue_startup_handshake();
        let fd = spi.as_raw_fd();
        let mut rx = [0u8; VIP_FRAME_LEN];
        for _ in 0..16 {
            let (tx, sd) = link.next_tx_frame();
            if spi_xfer(fd, &tx, &mut rx, link.cs_change) {
                link.on_rx_frame(&rx, sd);
            } else {
                break;
            }
            if !link.has_pending_tx() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        let handle = thread::Builder::new()
            .name("mzd-carrier-vip".to_string())
            .spawn(move || {
                let _spi_owned = spi;
                let fd = _spi_owned.as_raw_fd();
                let mut rx = [0u8; VIP_FRAME_LEN];
                let mut wdi_state = false;
                let mut wdi_kicks: u64 = 0;
                if toggle_wdi_best_effort(&mut wdi_state) {
                    wdi_kicks = wdi_kicks.saturating_add(1);
                }
                let hb_period = Duration::from_millis(VIP_HEARTBEAT_INTERVAL_MS);
                let mut last_hb = Instant::now();
                let mut last_wdi = Instant::now();

                while !stop_bg.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now.saturating_duration_since(last_hb) >= hb_period {
                        link.enqueue_heartbeat();
                        last_hb = now;
                    }
                    if now.saturating_duration_since(last_wdi) >= hb_period {
                        if toggle_wdi_best_effort(&mut wdi_state) {
                            wdi_kicks = wdi_kicks.saturating_add(1);
                        }
                        last_wdi = now;
                    }

                    let burst = if link.has_pending_tx() { 8 } else { 1 };
                    for _ in 0..burst {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let (tx, sd) = link.next_tx_frame();
                        if spi_xfer(fd, &tx, &mut rx, link.cs_change) {
                            link.on_rx_frame(&rx, sd);
                        } else {
                            break;
                        }
                        if !link.has_pending_tx() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }

                    thread::sleep(Duration::from_millis(25));
                }

                // Flush one final `0x0030` heartbeat + DO_WDI toggle right before closing
                // `/dev/spidev1.0` so the VIP active-mode ~7 s timer starts fresh across
                // `SYS_kexec_load` + `reboot(LINUX_REBOOT_CMD_KEXEC)` -> Stock 3.0.35 PID-1.
                link.enqueue_heartbeat();
                if toggle_wdi_best_effort(&mut wdi_state) {
                    wdi_kicks = wdi_kicks.saturating_add(1);
                }
                for _ in 0..8 {
                    let (tx, sd) = link.next_tx_frame();
                    if spi_xfer(fd, &tx, &mut rx, link.cs_change) {
                        link.on_rx_frame(&rx, sd);
                    } else {
                        break;
                    }
                    if !link.has_pending_tx() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }

                VipHeartbeatStats {
                    transfers: link.transfers,
                    rx_acks: link.rx_acks,
                    rx_valid: link.rx_valid,
                    rx_nacks: link.rx_nacks,
                    hb_queued: link.hb_queued,
                    wdi_kicks,
                    cs_change: link.cs_change,
                }
            })
            .ok()?;

        Some(VipHeartbeatGuard {
            stop,
            handle: Some(handle),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_vip_spidev_only_and_rejects_spi_nor() {
        assert!(validate_vip_spi_dev("/dev/spidev1.0").is_ok());
        let forbidden_spi_nor = format!("/dev/spidev{}.0", 0);
        assert!(validate_vip_spi_dev(&forbidden_spi_nor).is_err());
        assert!(validate_vip_spi_dev("/dev/spidev2.0").is_err());
    }

    #[test]
    fn encodes_decodes_and_drives_stop_and_wait_heartbeat() {
        let hb = encode_vip_frame(VIP_MSG_HB_RESP, &[]);
        assert_eq!(hb[0], 0x30);
        assert_eq!(hb[1], 0x00);
        assert_eq!(hb[2], 0x00);
        assert_eq!(hb[19], 0x30);
        assert_eq!(
            decode_vip_rx(&hb),
            VipRxFrame::Data {
                msg_id: VIP_MSG_HB_RESP,
                len: 0
            }
        );

        let mut link = VipLinkMini::new();
        link.enqueue_startup_handshake();
        // First TX frame MUST be immediate 0x0030 HB_RESP!
        let (tx0, sd0) = link.next_tx_frame();
        assert!(sd0);
        assert_eq!(u16::from_le_bytes([tx0[0], tx0[1]]), VIP_MSG_HB_RESP);
        link.on_rx_frame(&VIP_FRAME_IDLE, sd0);
        let (tx1, sd1) = link.next_tx_frame();
        assert!(!sd1);
        assert_eq!(tx1, VIP_FRAME_IDLE);
        link.on_rx_frame(&VIP_FRAME_ACK, sd1);
        assert_eq!(link.rx_acks, 1);

        // Incoming 0x0031 HB_REQ queues ACK + fresh 0x0030 HB_RESP
        let prev_hb = link.hb_queued;
        let req = encode_vip_frame(VIP_MSG_HB_REQ, &[]);
        link.on_rx_frame(&req, false);
        assert_eq!(link.hb_queued, prev_hb + 1);
        let (ack_tx, ack_sd) = link.next_tx_frame();
        assert!(!ack_sd);
        assert_eq!(ack_tx, VIP_FRAME_ACK);

        // 12 idle transfers with 0 ACKs/valid frames trigger cs_change=1 fallback
        let mut fb = VipLinkMini::new();
        for _ in 0..12 {
            fb.on_rx_frame(&VIP_FRAME_IDLE, false);
        }
        assert_eq!(fb.cs_change, 1);
    }

    #[test]
    fn another_process_owns_device_detects_other_pid_and_ignores_self() {
        let base = std::env::temp_dir().join(format!(
            "mzd-carrier-vip-proc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let self_fd = base.join("100/fd");
        let other_fd = base.join("200/fd");
        std::fs::create_dir_all(&self_fd).unwrap();
        std::fs::create_dir_all(&other_fd).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(VIP_SPI_DEV, self_fd.join("3")).unwrap();
            assert!(!another_process_owns_device(&base, 100, VIP_SPI_DEV));
            std::os::unix::fs::symlink("/dev/null", other_fd.join("3")).unwrap();
            assert!(!another_process_owns_device(&base, 100, VIP_SPI_DEV));
            std::os::unix::fs::symlink(VIP_SPI_DEV, other_fd.join("4")).unwrap();
            assert!(another_process_owns_device(&base, 100, VIP_SPI_DEV));
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
