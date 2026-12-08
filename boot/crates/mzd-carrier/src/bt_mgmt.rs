// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-`libc` Linux Bluetooth Management (MGMT) socket client (`AF_BLUETOOTH`, `HCI_CHANNEL_CONTROL`).
//!
//! Replaces `btmgmt` + `libreadline` + `libtinfo` (`-444 KiB`) and `/init`'s `mkfifo` shell wrapper
//! with a `<2 ms`, non-blocking (`poll()`-bounded) native subcommand in `greenlight-boot`:
//! - Programs `HCI_UNCONFIGURED` TI WL1285Q public BD_ADDR (`MGMT_OP_SET_PUBLIC_ADDRESS = 0x0039`),
//!   automatically recovering from the 2 s post-`HCI_SETUP` `HCI_AUTO_OFF` `REJECTED` window and
//!   waiting on `MGMT_EV_INDEX_ADDED (0x0004)` via `poll()` (zero sleep loops).
//! - Configures `powered` (`0x0005`), `connectable` (`0x0007`), and `fast_connectable` (`0x0008`).
//!
//! All protocol constants, struct layouts, and state transitions are verified directly against
//! Linux 7.3.7 `include/net/bluetooth/{mgmt.h,hci_sock.h}` and `net/bluetooth/mgmt.c`.

use std::fmt;
use std::time::{Duration, Instant};

/// Linux `AF_BLUETOOTH` socket family (`include/linux/socket.h`).
pub const AF_BLUETOOTH: i32 = 31;
/// Linux `BTPROTO_HCI` protocol (`include/net/bluetooth/bluetooth.h`).
pub const BTPROTO_HCI: i32 = 1;
/// `HCI_DEV_NONE` index for binding a MGMT control socket (`include/net/bluetooth/hci_sock.h`).
pub const HCI_DEV_NONE: u16 = 0xffff;
/// `HCI_CHANNEL_CONTROL` channel for Bluetooth MGMT API (`include/net/bluetooth/hci_sock.h`).
pub const HCI_CHANNEL_CONTROL: u16 = 3;

/// Fixed 6-byte MGMT wire header size (`opcode: u16, index: u16, len: u16`, little-endian).
pub const MGMT_HDR_SIZE: usize = 6;
/// Maximum MGMT command parameter length this client ever sends (6-byte `bdaddr`).
const MAX_CMD_PARAM_BYTES: usize = 32;
/// Maximum MGMT event buffer read from the kernel (fits `READ_INFO` 280 B + headroom).
#[cfg(target_os = "linux")]
const MAX_EVENT_FRAME_BYTES: usize = 512;

/// MGMT opcodes (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_OP_READ_INFO: u16 = 0x0004;
pub const MGMT_OP_SET_POWERED: u16 = 0x0005;
pub const MGMT_OP_SET_CONNECTABLE: u16 = 0x0007;
pub const MGMT_OP_SET_FAST_CONNECTABLE: u16 = 0x0008;
pub const MGMT_OP_READ_CONFIG_INFO: u16 = 0x0037;
pub const MGMT_OP_SET_PUBLIC_ADDRESS: u16 = 0x0039;

/// MGMT events (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_EV_CMD_COMPLETE: u16 = 0x0001;
pub const MGMT_EV_CMD_STATUS: u16 = 0x0002;
pub const MGMT_EV_INDEX_ADDED: u16 = 0x0004;
pub const MGMT_EV_UNCONF_INDEX_ADDED: u16 = 0x001d;

/// MGMT status codes (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_STATUS_SUCCESS: u8 = 0x00;
pub const MGMT_STATUS_REJECTED: u8 = 0x0b;
pub const MGMT_STATUS_NOT_SUPPORTED: u8 = 0x0c;
pub const MGMT_STATUS_INVALID_PARAMS: u8 = 0x0d;
pub const MGMT_STATUS_INVALID_INDEX: u8 = 0x11;

/// MGMT controller setting bitmasks (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_SETTING_POWERED: u32 = 1 << 0;
pub const MGMT_SETTING_CONNECTABLE: u32 = 1 << 1;
pub const MGMT_SETTING_FAST_CONNECTABLE: u32 = 1 << 2;

/// MGMT controller configuration option bitmasks (`include/net/bluetooth/mgmt.h`, Linux 7.3.7).
pub const MGMT_OPTION_EXTERNAL_CONFIG: u32 = 1 << 0;
pub const MGMT_OPTION_PUBLIC_ADDRESS: u32 = 1 << 1;

/// Default timeout for MGMT commands and `HCI_UNCONFIGURED` -> `MGMT_EV_INDEX_ADDED` wait.
pub const DEFAULT_BT_TIMEOUT_MS: u64 = 3000;
/// Maximum accepted `--timeout-ms` value (60 seconds; prevents overflow / accidental infinite hang).
pub const MAX_BT_TIMEOUT_MS: u64 = 60_000;

/// Bluetooth device address (`XX:XX:XX:XX:XX:XX`), stored in canonical human MSB-first order.
///
/// Linux Bluetooth HCI/MGMT carries `bdaddr_t` in **little-endian** wire order
/// (`"AA:BB:CC:DD:EE:FF"` -> `[0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdAddr([u8; 6]);

impl BdAddr {
    /// Parse a colon-separated MAC (`XX:XX:XX:XX:XX:XX`), rejecting malformed strings and
    /// `00:00:00:00:00:00` (`BDADDR_ANY`, rejected by Linux `set_public_address()`).
    pub fn parse(raw: &str) -> Result<Self, BtMgmtError> {
        let s = raw.trim();
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() != 6 {
            return Err(BtMgmtError::InvalidAddress(format!(
                "expected 6 colon-separated hex octets (XX:XX:XX:XX:XX:XX), got {s:?}"
            )));
        }
        let mut bytes = [0u8; 6];
        for (slot, part) in bytes.iter_mut().zip(parts.iter()) {
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(BtMgmtError::InvalidAddress(format!(
                    "invalid hex octet {part:?} in {s:?}"
                )));
            }
            *slot = u8::from_str_radix(part, 16)
                .map_err(|_| BtMgmtError::InvalidAddress(format!("invalid hex octet {part:?}")))?;
        }
        let addr = Self(bytes);
        if addr.is_zero() {
            return Err(BtMgmtError::InvalidAddress(
                "refusing all-zero BDADDR_ANY (00:00:00:00:00:00)".to_string(),
            ));
        }
        Ok(addr)
    }

    /// Construct from the 6-byte little-endian `bdaddr_t` wire representation.
    pub const fn from_wire_le(le: [u8; 6]) -> Self {
        Self([le[5], le[4], le[3], le[2], le[1], le[0]])
    }

    /// Convert into the 6-byte little-endian `bdaddr_t` wire representation.
    pub const fn to_wire_le(self) -> [u8; 6] {
        [
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0],
        ]
    }

    /// Return `true` if all 6 octets are `0x00` (`BDADDR_ANY`).
    pub const fn is_zero(self) -> bool {
        self.0[0] == 0
            && self.0[1] == 0
            && self.0[2] == 0
            && self.0[3] == 0
            && self.0[4] == 0
            && self.0[5] == 0
    }

    pub const fn octets(self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for BdAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

/// Decoded controller status from `MGMT_OP_READ_INFO`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerInfo {
    pub addr: BdAddr,
    pub supported_settings: u32,
    pub current_settings: u32,
}

impl ControllerInfo {
    pub const fn powered(self) -> bool {
        (self.current_settings & MGMT_SETTING_POWERED) != 0
    }

    pub const fn connectable(self) -> bool {
        (self.current_settings & MGMT_SETTING_CONNECTABLE) != 0
    }

    pub const fn fast_connectable(self) -> bool {
        (self.current_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0
    }
}

/// Snapshot returned by probing controller `index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerProbe {
    Configured(ControllerInfo),
    Unconfigured {
        supported_options: u32,
        missing_options: u32,
    },
    Absent,
}

/// Optional controller radio settings requested on `bt-addr`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ControllerSettingsUpdate {
    pub power: Option<bool>,
    pub connectable: Option<bool>,
    pub fast_conn: Option<bool>,
}

impl ControllerSettingsUpdate {
    pub const fn is_empty(self) -> bool {
        self.power.is_none() && self.connectable.is_none() && self.fast_conn.is_none()
    }
}

/// Result of `ensure_public_address()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetAddrOutcome {
    pub addr: BdAddr,
    pub changed: bool,
    pub info: ControllerInfo,
}

/// Raw decoded MGMT event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MgmtFrame {
    pub event: u16,
    pub index: u16,
    pub params: Vec<u8>,
}

/// Errors produced by Bluetooth MGMT operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtMgmtError {
    InvalidAddress(String),
    UnsupportedHost(String),
    Io(String),
    Timeout(String),
    Protocol(String),
    MgmtStatus { opcode: u16, status: u8 },
    AddressMismatch { expected: BdAddr, actual: BdAddr },
}

impl fmt::Display for BtMgmtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAddress(s) => write!(f, "invalid Bluetooth address: {s}"),
            Self::UnsupportedHost(s) => write!(f, "unsupported host platform: {s}"),
            Self::Io(s) => write!(f, "MGMT socket I/O error: {s}"),
            Self::Timeout(s) => write!(f, "MGMT timeout: {s}"),
            Self::Protocol(s) => write!(f, "malformed MGMT response: {s}"),
            Self::MgmtStatus { opcode, status } => write!(
                f,
                "MGMT command 0x{opcode:04x} failed with status 0x{status:02x} ({})",
                mgmt_status_name(*status)
            ),
            Self::AddressMismatch { expected, actual } => write!(
                f,
                "controller reported BD_ADDR {actual} after setting {expected}"
            ),
        }
    }
}

impl std::error::Error for BtMgmtError {}

/// Human-readable name for common Linux Bluetooth MGMT status codes.
pub const fn mgmt_status_name(status: u8) -> &'static str {
    match status {
        0x00 => "Success",
        0x01 => "Unknown Command",
        0x02 => "Not Connected",
        0x03 => "Failed",
        0x04 => "Connect Failed",
        0x05 => "Auth Failed",
        0x06 => "Not Paired",
        0x07 => "No Resources",
        0x08 => "Timeout",
        0x09 => "Already Connected",
        0x0a => "Busy",
        0x0b => "Rejected",
        0x0c => "Not Supported",
        0x0d => "Invalid Params",
        0x0e => "Disconnected",
        0x0f => "Not Powered",
        0x10 => "Cancelled",
        0x11 => "Invalid Index",
        0x12 => "RFKilled",
        0x13 => "Already Paired",
        0x14 => "Permission Denied",
        _ => "Unknown",
    }
}

/// Testable transport boundary over a Bluetooth MGMT socket.
pub trait MgmtTransport {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError>;
    /// Receive the next MGMT event frame, returning `Ok(None)` if `timeout` elapses first.
    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError>;
}

/// Encode a 6-byte MGMT command header + payload into a wire packet.
pub fn encode_mgmt_cmd(opcode: u16, index: u16, params: &[u8]) -> Result<Vec<u8>, BtMgmtError> {
    if params.len() > MAX_CMD_PARAM_BYTES {
        return Err(BtMgmtError::Protocol(format!(
            "MGMT command 0x{opcode:04x} param len {} exceeds {MAX_CMD_PARAM_BYTES}",
            params.len()
        )));
    }
    let mut pkt = Vec::with_capacity(MGMT_HDR_SIZE + params.len());
    pkt.extend_from_slice(&opcode.to_le_bytes());
    pkt.extend_from_slice(&index.to_le_bytes());
    pkt.extend_from_slice(&(params.len() as u16).to_le_bytes());
    pkt.extend_from_slice(params);
    Ok(pkt)
}

/// Decode a raw MGMT event frame received from the kernel.
pub fn decode_mgmt_frame(raw: &[u8]) -> Result<MgmtFrame, BtMgmtError> {
    if raw.len() < MGMT_HDR_SIZE {
        return Err(BtMgmtError::Protocol(format!(
            "short MGMT frame ({} < {MGMT_HDR_SIZE} bytes)",
            raw.len()
        )));
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let param_len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if raw.len() < MGMT_HDR_SIZE + param_len {
        return Err(BtMgmtError::Protocol(format!(
            "truncated MGMT event 0x{event:04x}: declared {param_len} param bytes, got {}",
            raw.len() - MGMT_HDR_SIZE
        )));
    }
    Ok(MgmtFrame {
        event,
        index,
        params: raw[MGMT_HDR_SIZE..MGMT_HDR_SIZE + param_len].to_vec(),
    })
}

/// Validate the non-negative byte count returned by `write(2)` on a Linux Bluetooth MGMT
/// (`HCI_CHANNEL_CONTROL`) socket.
///
/// Linux `net/bluetooth/hci_sock.c:hci_mgmt_cmd()` returns `skb->len` on normal dispatch, OR
/// `0` when early-rejecting a command via `mgmt_cmd_status()` (for example `MGMT_OP_READ_INFO`
/// on an `HCI_UNCONFIGURED`, `HCI_SETUP`, `HCI_CONFIG`, or absent controller), after queuing
/// the `MGMT_EV_CMD_STATUS` reply frame onto the socket. Both `0` and `expected` are therefore
/// valid Linux kernel write completions (matching BlueZ `src/shared/mgmt.c`).
pub fn validate_mgmt_write_len(written: isize, expected: usize) -> Result<(), BtMgmtError> {
    if written == 0 || (written > 0 && (written as usize) == expected) {
        return Ok(());
    }
    Err(BtMgmtError::Io(format!(
        "short MGMT write ({written} != {expected} bytes)"
    )))
}

/// Real Linux `AF_BLUETOOTH` `HCI_CHANNEL_CONTROL` non-blocking MGMT socket.
#[cfg(target_os = "linux")]
pub struct LinuxMgmtSocket {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct SockAddrHci {
    hci_family: u16,
    hci_dev: u16,
    hci_channel: u16,
}

#[cfg(target_os = "linux")]
impl LinuxMgmtSocket {
    /// Open and bind a non-blocking, close-on-exec Bluetooth MGMT control socket.
    pub fn open() -> Result<Self, BtMgmtError> {
        let fd = unsafe {
            libc::socket(
                AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                BTPROTO_HCI,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(BtMgmtError::Io(format!(
                "socket(AF_BLUETOOTH, SOCK_RAW, BTPROTO_HCI) failed: {err}"
            )));
        }

        let addr = SockAddrHci {
            hci_family: AF_BLUETOOTH as u16,
            hci_dev: HCI_DEV_NONE,
            hci_channel: HCI_CHANNEL_CONTROL,
        };
        let rc = unsafe {
            libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(BtMgmtError::Io(format!(
                "bind(HCI_CHANNEL_CONTROL) failed: {err}"
            )));
        }

        Ok(Self { fd })
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxMgmtSocket {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(target_os = "linux")]
impl MgmtTransport for LinuxMgmtSocket {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError> {
        let pkt = encode_mgmt_cmd(opcode, index, params)?;
        loop {
            let n = unsafe { libc::write(self.fd, pkt.as_ptr().cast::<libc::c_void>(), pkt.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(BtMgmtError::Io(format!(
                    "write(MGMT opcode=0x{opcode:04x} index={index}) failed: {err}"
                )));
            }
            return validate_mgmt_write_len(n, pkt.len());
        }
    }

    fn recv_frame(&mut self, timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; MAX_EVENT_FRAME_BYTES];

        loop {
            let now = Instant::now();
            let rem_ms: libc::c_int = if now >= deadline {
                0
            } else {
                let ms = deadline.saturating_duration_since(now).as_millis();
                ms.min(libc::c_int::MAX as u128) as libc::c_int
            };

            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
            if rc == 0 {
                return Ok(None);
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(BtMgmtError::Io(format!("poll(MGMT) failed: {err}")));
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                return Err(BtMgmtError::Io(format!(
                    "MGMT socket poll error revents=0x{:x}",
                    pfd.revents
                )));
            }

            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    continue;
                }
                return Err(BtMgmtError::Io(format!("read(MGMT) failed: {err}")));
            }

            return decode_mgmt_frame(&buf[..n as usize]).map(Some);
        }
    }
}

/// Open the native Bluetooth MGMT transport (Linux only).
pub fn open_native_mgmt() -> Result<Box<dyn MgmtTransport>, BtMgmtError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(LinuxMgmtSocket::open()?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(BtMgmtError::UnsupportedHost(
            "AF_BLUETOOTH MGMT control socket requires Linux".to_string(),
        ))
    }
}

struct CmdReply {
    status: u8,
    data: Vec<u8>,
    saw_index_added: bool,
}

fn remaining_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn transact(
    transport: &mut dyn MgmtTransport,
    index: u16,
    opcode: u16,
    params: &[u8],
    deadline: Instant,
) -> Result<CmdReply, BtMgmtError> {
    transport.send_cmd(opcode, index, params)?;
    let mut saw_index_added = false;

    loop {
        let rem = remaining_until(deadline);
        let Some(frame) = transport.recv_frame(rem)? else {
            return Err(BtMgmtError::Timeout(format!(
                "timed out waiting for MGMT reply to opcode 0x{opcode:04x} on hci{index}"
            )));
        };

        if frame.event == MGMT_EV_INDEX_ADDED && frame.index == index {
            saw_index_added = true;
            continue;
        }

        if frame.index != index {
            continue;
        }

        if frame.event == MGMT_EV_CMD_COMPLETE {
            if frame.params.len() < 3 {
                return Err(BtMgmtError::Protocol(format!(
                    "short CMD_COMPLETE ({} bytes)",
                    frame.params.len()
                )));
            }
            let cmd_op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if cmd_op != opcode {
                continue;
            }
            return Ok(CmdReply {
                status: frame.params[2],
                data: frame.params[3..].to_vec(),
                saw_index_added,
            });
        }

        if frame.event == MGMT_EV_CMD_STATUS {
            if frame.params.len() < 3 {
                return Err(BtMgmtError::Protocol(format!(
                    "short CMD_STATUS ({} bytes)",
                    frame.params.len()
                )));
            }
            let cmd_op = u16::from_le_bytes([frame.params[0], frame.params[1]]);
            if cmd_op != opcode {
                continue;
            }
            return Ok(CmdReply {
                status: frame.params[2],
                data: Vec::new(),
                saw_index_added,
            });
        }
    }
}

fn parse_read_info(data: &[u8]) -> Result<ControllerInfo, BtMgmtError> {
    // `mgmt_rp_read_info`: bdaddr(6) + version(1) + manuf(2) + supported_settings(4) + current_settings(4) = 17 B min.
    if data.len() < 17 {
        return Err(BtMgmtError::Protocol(format!(
            "READ_INFO reply too short ({} < 17 bytes)",
            data.len()
        )));
    }
    let addr_le: [u8; 6] = data[0..6].try_into().unwrap();
    let supported_settings = u32::from_le_bytes(data[9..13].try_into().unwrap());
    let current_settings = u32::from_le_bytes(data[13..17].try_into().unwrap());
    Ok(ControllerInfo {
        addr: BdAddr::from_wire_le(addr_le),
        supported_settings,
        current_settings,
    })
}

fn parse_read_config_info(data: &[u8]) -> Result<(u32, u32), BtMgmtError> {
    // `mgmt_rp_read_config_info`: manufacturer(2) + supported_options(4) + missing_options(4) = 10 B.
    if data.len() < 10 {
        return Err(BtMgmtError::Protocol(format!(
            "READ_CONFIG_INFO reply too short ({} < 10 bytes)",
            data.len()
        )));
    }
    let supported_options = u32::from_le_bytes(data[2..6].try_into().unwrap());
    let missing_options = u32::from_le_bytes(data[6..10].try_into().unwrap());
    Ok((supported_options, missing_options))
}

fn parse_settings_rsp(opcode: u16, data: &[u8]) -> Result<u32, BtMgmtError> {
    if data.len() < 4 {
        return Err(BtMgmtError::Protocol(format!(
            "MGMT opcode 0x{opcode:04x} settings reply too short ({} < 4 bytes)",
            data.len()
        )));
    }
    Ok(u32::from_le_bytes(data[0..4].try_into().unwrap()))
}

/// Probe controller `index` once (`READ_INFO`, falling back to `READ_CONFIG_INFO` when unconfigured).
pub fn probe_controller_once(
    transport: &mut dyn MgmtTransport,
    index: u16,
    deadline: Instant,
) -> Result<ControllerProbe, BtMgmtError> {
    let info_rsp = transact(transport, index, MGMT_OP_READ_INFO, &[], deadline)?;
    match info_rsp.status {
        MGMT_STATUS_SUCCESS => Ok(ControllerProbe::Configured(parse_read_info(
            &info_rsp.data,
        )?)),
        MGMT_STATUS_INVALID_INDEX => {
            let cfg_rsp = transact(transport, index, MGMT_OP_READ_CONFIG_INFO, &[], deadline)?;
            match cfg_rsp.status {
                MGMT_STATUS_SUCCESS => {
                    let (supported_options, missing_options) =
                        parse_read_config_info(&cfg_rsp.data)?;
                    Ok(ControllerProbe::Unconfigured {
                        supported_options,
                        missing_options,
                    })
                }
                MGMT_STATUS_INVALID_INDEX => Ok(ControllerProbe::Absent),
                other => Err(BtMgmtError::MgmtStatus {
                    opcode: MGMT_OP_READ_CONFIG_INFO,
                    status: other,
                }),
            }
        }
        other => Err(BtMgmtError::MgmtStatus {
            opcode: MGMT_OP_READ_INFO,
            status: other,
        }),
    }
}

/// Probe controller `index`, waiting up to `timeout` for `hci<index>` to appear if initially absent.
pub fn wait_for_controller(
    transport: &mut dyn MgmtTransport,
    index: u16,
    timeout: Duration,
) -> Result<ControllerProbe, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    loop {
        let probe = probe_controller_once(transport, index, deadline)?;
        if probe != ControllerProbe::Absent {
            return Ok(probe);
        }
        let rem = remaining_until(deadline);
        if rem.is_zero() {
            return Err(BtMgmtError::Timeout(format!(
                "hci{index} did not appear within {} ms",
                timeout.as_millis()
            )));
        }
        // Wait directly on kernel MGMT_EV_INDEX_ADDED / MGMT_EV_UNCONF_INDEX_ADDED (bounded slice).
        let wait_slice = rem.min(Duration::from_millis(250));
        if let Some(frame) = transport.recv_frame(wait_slice)?
            && frame.index == index
            && matches!(
                frame.event,
                MGMT_EV_INDEX_ADDED | MGMT_EV_UNCONF_INDEX_ADDED
            )
        {
            continue;
        }
    }
}

fn send_mode_cmd(
    transport: &mut dyn MgmtTransport,
    index: u16,
    opcode: u16,
    enabled: bool,
    deadline: Instant,
) -> Result<u32, BtMgmtError> {
    let rsp = transact(transport, index, opcode, &[u8::from(enabled)], deadline)?;
    if rsp.status != MGMT_STATUS_SUCCESS {
        return Err(BtMgmtError::MgmtStatus {
            opcode,
            status: rsp.status,
        });
    }
    parse_settings_rsp(opcode, &rsp.data)
}

/// Ensure controller `index` is configured with `target` as its public BD_ADDR.
///
/// Handles all Mazda Gen-1 WL1285Q states cleanly:
/// 1. Already configured with `target` -> returns `changed = false` in a single `READ_INFO`.
/// 2. `HCI_UNCONFIGURED` (missing public BD_ADDR) -> sends `SET_PUBLIC_ADDRESS` directly (kernel
///    already closed `hci0`), waits on `MGMT_EV_INDEX_ADDED` via `poll()`, and confirms `READ_INFO`.
/// 3. Configured with mismatched BD_ADDR -> powers off (`SET_POWERED(0)` if powered, or proactive
///    `SET_POWERED(1)` -> `SET_POWERED(0)` when `!info.powered()` to defeat Linux 7.3.7's 2 s
///    post-`HCI_SETUP` `HCI_AUTO_OFF` wedge in `hci_core.c:914-921`) before `SET_PUBLIC_ADDRESS`.
pub fn ensure_public_address(
    transport: &mut dyn MgmtTransport,
    index: u16,
    target: BdAddr,
    timeout: Duration,
) -> Result<SetAddrOutcome, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    let probe = wait_for_controller(transport, index, timeout)?;

    match probe {
        ControllerProbe::Configured(info) => {
            if info.addr == target {
                return Ok(SetAddrOutcome {
                    addr: target,
                    changed: false,
                    info,
                });
            }
            if info.powered() {
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, false, deadline)?;
            } else {
                // Linux 7.3.7 2 s post-`HCI_SETUP` `HCI_AUTO_OFF` trap (`hci_core.h:1992` +
                // `hci_core.c:914-921`): while `HCI_UP && HCI_AUTO_OFF`, `READ_INFO` reports
                // `powered == false` and `set_public_address()` returns SUCCESS, but `hci_power_on()`
                // returns early without calling `set_bdaddr()`, clearing `HCI_CONFIG`, or emitting
                // `MGMT_EV_INDEX_ADDED`. Proactively toggle power on -> off first to cancel
                // `HCI_AUTO_OFF` and close `hci0` cleanly before `SET_PUBLIC_ADDRESS`.
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, true, deadline)?;
                let _ = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, false, deadline)?;
            }
        }
        ControllerProbe::Unconfigured { .. } => {}
        ControllerProbe::Absent => {
            return Err(BtMgmtError::Timeout(format!("hci{index} not found")));
        }
    }

    let wire = target.to_wire_le();
    let mut set_rsp = transact(
        transport,
        index,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        &wire,
        deadline,
    )?;

    // Defense-in-depth for concurrent power-on races between `READ_INFO` and `SET_PUBLIC_ADDRESS`:
    // if another task powered `hdev` on in the meantime, `set_public_address()` returns REJECTED.
    if set_rsp.status == MGMT_STATUS_REJECTED {
        let _ = transact(transport, index, MGMT_OP_SET_POWERED, &[1], deadline)?;
        let off_rsp = transact(transport, index, MGMT_OP_SET_POWERED, &[0], deadline)?;
        if off_rsp.status != MGMT_STATUS_SUCCESS && off_rsp.status != MGMT_STATUS_INVALID_INDEX {
            return Err(BtMgmtError::MgmtStatus {
                opcode: MGMT_OP_SET_POWERED,
                status: off_rsp.status,
            });
        }
        set_rsp = transact(
            transport,
            index,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            &wire,
            deadline,
        )?;
    }

    if set_rsp.status != MGMT_STATUS_SUCCESS {
        return Err(BtMgmtError::MgmtStatus {
            opcode: MGMT_OP_SET_PUBLIC_ADDRESS,
            status: set_rsp.status,
        });
    }

    // Confirm configured state and verify BD_ADDR readback == target.
    // On `HCI_UNCONFIGURED` -> configured (or address change), Linux queues async `power_on`
    // (`0xFC06` set_bdaddr) and emits `MGMT_EV_INDEX_ADDED` when `READ_INFO` becomes valid.
    let mut saw_index_added = set_rsp.saw_index_added;
    loop {
        let info_rsp = transact(transport, index, MGMT_OP_READ_INFO, &[], deadline)?;
        saw_index_added |= info_rsp.saw_index_added;
        match info_rsp.status {
            MGMT_STATUS_SUCCESS => {
                let info = parse_read_info(&info_rsp.data)?;
                if info.addr != target {
                    return Err(BtMgmtError::AddressMismatch {
                        expected: target,
                        actual: info.addr,
                    });
                }
                return Ok(SetAddrOutcome {
                    addr: target,
                    changed: true,
                    info,
                });
            }
            MGMT_STATUS_INVALID_INDEX => {
                let rem = remaining_until(deadline);
                if rem.is_zero() {
                    return Err(BtMgmtError::Timeout(format!(
                        "hci{index} did not finish configuring BD_ADDR {target} within {} ms",
                        timeout.as_millis()
                    )));
                }
                if !saw_index_added {
                    let wait_slice = rem.min(Duration::from_millis(250));
                    if let Some(frame) = transport.recv_frame(wait_slice)?
                        && frame.event == MGMT_EV_INDEX_ADDED
                        && frame.index == index
                    {
                        saw_index_added = true;
                    }
                } else {
                    // Already received INDEX_ADDED; wait briefly for any follow-up event before retry.
                    let _ = transport.recv_frame(rem.min(Duration::from_millis(20)))?;
                    saw_index_added = false;
                }
            }
            other => {
                return Err(BtMgmtError::MgmtStatus {
                    opcode: MGMT_OP_READ_INFO,
                    status: other,
                });
            }
        }
    }
}

/// Apply optional `--connectable`, `--fast-conn`, and `--power` settings to a configured controller.
///
/// Applies `connectable` and `fast_conn` BEFORE `power=on` so Linux's `hci_power_on` programs the
/// final scan parameters in a single HCI pass when the controller starts powered off!
pub fn apply_controller_settings(
    transport: &mut dyn MgmtTransport,
    index: u16,
    update: ControllerSettingsUpdate,
    timeout: Duration,
) -> Result<u32, BtMgmtError> {
    let deadline = Instant::now() + timeout;
    let mut current_settings = match probe_controller_once(transport, index, deadline)? {
        ControllerProbe::Configured(info) => info.current_settings,
        ControllerProbe::Unconfigured {
            missing_options, ..
        } => {
            return Err(BtMgmtError::Protocol(format!(
                "hci{index} is unconfigured (missing_opts=0x{missing_options:x}); set public address first"
            )));
        }
        ControllerProbe::Absent => {
            return Err(BtMgmtError::MgmtStatus {
                opcode: MGMT_OP_READ_INFO,
                status: MGMT_STATUS_INVALID_INDEX,
            });
        }
    };

    if let Some(connectable) = update.connectable {
        current_settings = send_mode_cmd(
            transport,
            index,
            MGMT_OP_SET_CONNECTABLE,
            connectable,
            deadline,
        )?;
    }
    if let Some(fast_conn) = update.fast_conn {
        current_settings = send_mode_cmd(
            transport,
            index,
            MGMT_OP_SET_FAST_CONNECTABLE,
            fast_conn,
            deadline,
        )?;
    }
    if let Some(power) = update.power {
        current_settings = send_mode_cmd(transport, index, MGMT_OP_SET_POWERED, power, deadline)?;
    }
    Ok(current_settings)
}

/// Deterministic mock MGMT transport for exhaustive unit & state-machine tests.
#[derive(Debug, Default)]
pub struct MockMgmtTransport {
    pub sent: Vec<(u16, u16, Vec<u8>)>,
    pub rx: std::collections::VecDeque<Option<MgmtFrame>>,
}

impl MockMgmtTransport {
    pub fn push_cmd_complete(&mut self, index: u16, opcode: u16, status: u8, data: &[u8]) {
        let mut params = Vec::with_capacity(3 + data.len());
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        params.extend_from_slice(data);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_COMPLETE,
            index,
            params,
        }));
    }

    pub fn push_cmd_status(&mut self, index: u16, opcode: u16, status: u8) {
        let mut params = Vec::with_capacity(3);
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_STATUS,
            index,
            params,
        }));
    }

    pub fn push_event(&mut self, event: u16, index: u16, params: &[u8]) {
        self.rx.push_back(Some(MgmtFrame {
            event,
            index,
            params: params.to_vec(),
        }));
    }

    pub fn push_timeout(&mut self) {
        self.rx.push_back(None);
    }

    /// Build a canonical 17-byte `READ_INFO` reply payload.
    pub fn read_info_payload(addr: BdAddr, supported: u32, current: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(17);
        out.extend_from_slice(&addr.to_wire_le());
        out.push(0x06); // Bluetooth 4.0 (WL1285Q)
        out.extend_from_slice(&0x000du16.to_le_bytes()); // Texas Instruments Inc.
        out.extend_from_slice(&supported.to_le_bytes());
        out.extend_from_slice(&current.to_le_bytes());
        out
    }

    /// Build a canonical 10-byte `READ_CONFIG_INFO` reply payload.
    pub fn read_config_info_payload(supported_opts: u32, missing_opts: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(10);
        out.extend_from_slice(&0x000du16.to_le_bytes()); // TI
        out.extend_from_slice(&supported_opts.to_le_bytes());
        out.extend_from_slice(&missing_opts.to_le_bytes());
        out
    }
}

impl MgmtTransport for MockMgmtTransport {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError> {
        // Exercise wire encoder validation on every mock command too.
        let _ = encode_mgmt_cmd(opcode, index, params)?;
        self.sent.push((opcode, index, params.to_vec()));
        Ok(())
    }

    fn recv_frame(&mut self, _timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError> {
        Ok(self.rx.pop_front().flatten())
    }
}
