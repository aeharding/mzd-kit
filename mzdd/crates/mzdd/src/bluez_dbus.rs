// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct pure-Rust BlueZ 5 D-Bus 1.0 client & headless `NoInputNoOutput` Agent1.
//!
//! Zero external crates (pure `std` + `libc`), zero `bluetoothctl` PTY scraping, and zero new
//! `DT_NEEDED` shared libraries in ARMv7 `mzdd`. Speaks binary D-Bus 1.0 directly over
//! `/run/dbus/system_bus_socket` / `/var/run/dbus/system_bus_socket`:
//! - `org.freedesktop.DBus.ObjectManager.GetManagedObjects` (adapter & device enumeration)
//! - `org.bluez.Adapter1` (`Powered`, `Alias`, `Discoverable`, `Pairable`, `PairableTimeout`,
//!   `DiscoverableTimeout`, `RemoveDevice`, `StartDiscovery`, `StopDiscovery`)
//! - `org.bluez.Device1` (`Connect`, `Disconnect`, `Pair`, `Trusted`, `Paired`, `Connected`,
//!   `Address`, `Name`)
//! - `org.bluez.AgentManager1` + `org.bluez.Agent1` (`NoInputNoOutput` headless auto-accept for
//!   1-tap Wireless CarPlay & iAP2 `AuthorizeService`, plus bounded 5x 500 ms `Discoverable` retry
//!   for transient TI WL1285Q `HCI_Write_Current_IAC_LAP` `-EINVAL`).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use mzd_protocol::BluetoothDevice;
use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub const DBUS_SYSTEM_SOCKET_PATHS: &[&str] = &[
    "/run/dbus/system_bus_socket",
    "/var/run/dbus/system_bus_socket",
];
pub const BLUEZ_SERVICE: &str = "org.bluez";
pub const BLUEZ_AGENT_PATH: &str = "/org/mzd/bt_agent";
pub const BLUEZ_AGENT_CAPABILITY: &str = "NoInputNoOutput";
pub const DISCOVERABLE_RETRY_BACKOFF_MS: u64 = 400;
pub const DISCOVERABLE_MAX_RETRIES: u8 = 5;
const DISCOVERABLE_STALE_SIGNAL_GRACE: Duration = Duration::from_millis(1_500);
const BOOTSTRAP_BUSY_MAX_ATTEMPTS: u8 = 4;
#[cfg(not(test))]
const BOOTSTRAP_BUSY_BACKOFF_MS: u64 = 100;
#[cfg(test)]
const BOOTSTRAP_BUSY_BACKOFF_MS: u64 = 1;

const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";
const DBUS_IFACE_OBJMGR: &str = "org.freedesktop.DBus.ObjectManager";
const DBUS_IFACE_PEER: &str = "org.freedesktop.DBus.Peer";
const BLUEZ_IFACE_ADAPTER: &str = "org.bluez.Adapter1";
const BLUEZ_IFACE_DEVICE: &str = "org.bluez.Device1";
const BLUEZ_IFACE_AGENT_MGR: &str = "org.bluez.AgentManager1";
const BLUEZ_IFACE_AGENT: &str = "org.bluez.Agent1";

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;
const FLAG_NO_REPLY_EXPECTED: u8 = 1;
const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_ERROR_NAME: u8 = 4;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SENDER: u8 = 7;
const HDR_SIGNATURE: u8 = 8;

const MAX_HEADER_FIELDS_BYTES: usize = 65_536;
const MAX_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIG_DEPTH: usize = 32;
const SYNC_CALL_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Strict `XX:XX:XX:XX:XX:XX` ASCII hex Bluetooth MAC validator.
pub fn is_valid_bt_mac(mac: &str) -> bool {
    let b = mac.as_bytes();
    if b.len() != 17 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if idx % 3 == 2 {
            if ch != b':' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Strict BlueZ device object path builder (`<adapter_path>/dev_XX_XX_XX_XX_XX_XX`).
pub fn device_object_path(adapter_path: &str, mac: &str) -> Option<String> {
    if !is_valid_bt_mac(mac) || !adapter_path.starts_with('/') {
        return None;
    }
    Some(format!(
        "{}/dev_{}",
        adapter_path.trim_end_matches('/'),
        mac.to_ascii_uppercase().replace(':', "_")
    ))
}

/// Extract a normalized `XX:XX:XX:XX:XX:XX` MAC from a BlueZ device object path.
pub fn mac_from_device_path(path: &str) -> Option<String> {
    let mac = path
        .rsplit('/')
        .next()?
        .strip_prefix("dev_")?
        .replace('_', ":")
        .to_ascii_uppercase();
    is_valid_bt_mac(&mac).then_some(mac)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbusError {
    Io(String),
    Disconnected,
    Auth(String),
    Protocol(String),
    Timeout,
    Remote { name: String, message: String },
    NoAdapter,
    InvalidArg(String),
}

impl std::fmt::Display for DbusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "dbus io: {e}"),
            Self::Disconnected => write!(f, "dbus disconnected"),
            Self::Auth(e) => write!(f, "dbus auth: {e}"),
            Self::Protocol(e) => write!(f, "dbus protocol: {e}"),
            Self::Timeout => write!(f, "dbus timeout"),
            Self::Remote { name, message } => write!(f, "dbus error {name}: {message}"),
            Self::NoAdapter => write!(f, "no bluez adapter"),
            Self::InvalidArg(e) => write!(f, "invalid arg: {e}"),
        }
    }
}

impl DbusError {
    pub fn is_transport_fatal(&self) -> bool {
        matches!(self, Self::Disconnected | Self::Io(_) | Self::Protocol(_))
    }

    fn is_remote(&self, names: &[&str]) -> bool {
        matches!(self, Self::Remote { name, .. } if names.contains(&name.as_str()))
    }
}

// ============================================================================
// Pure-Rust D-Bus 1.0 Binary Wire Codec (LE TX, LE/BE RX)
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum DbusValue {
    Bool(bool),
    Uint32(u32),
    String(String),
    ObjectPath(String),
    Signature(String),
    Variant(Box<DbusValue>),
    Array(String, Vec<DbusValue>),
    Dict(String, String, Vec<(DbusValue, DbusValue)>),
    Ignored,
}

impl DbusValue {
    pub fn signature(&self) -> String {
        match self {
            Self::Bool(_) => "b".into(),
            Self::Uint32(_) => "u".into(),
            Self::String(_) => "s".into(),
            Self::ObjectPath(_) => "o".into(),
            Self::Signature(_) => "g".into(),
            Self::Variant(_) => "v".into(),
            Self::Array(e, _) => format!("a{e}"),
            Self::Dict(k, v, _) => format!("a{{{k}{v}}}"),
            Self::Ignored => "y".into(),
        }
    }

    pub fn unwrap_variant(&self) -> &Self {
        match self {
            Self::Variant(i) => i.unwrap_variant(),
            o => o,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self.unwrap_variant() {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.unwrap_variant() {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self.unwrap_variant() {
            Self::Uint32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(DbusValue, DbusValue)]> {
        match self.unwrap_variant() {
            Self::Dict(_, _, e) => Some(e),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[DbusValue]> {
        match self.unwrap_variant() {
            Self::Array(_, items) => Some(items),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DbusMessage {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub body: Vec<DbusValue>,
}

impl DbusMessage {
    fn call(
        serial: u32,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Self {
        Self {
            msg_type: MSG_METHOD_CALL,
            serial,
            path: Some(path.into()),
            interface: Some(iface.into()),
            member: Some(member.into()),
            destination: Some(dest.into()),
            body,
            ..Self::default()
        }
    }

    fn reply(
        serial: u32,
        reply_serial: u32,
        dest: Option<String>,
        err: Option<String>,
        body: Vec<DbusValue>,
    ) -> Self {
        Self {
            msg_type: if err.is_some() {
                MSG_ERROR
            } else {
                MSG_METHOD_RETURN
            },
            serial,
            error_name: err,
            reply_serial: Some(reply_serial),
            destination: dest,
            body,
            ..Self::default()
        }
    }
}

fn align_up(offset: usize, align: usize) -> usize {
    if align <= 1 {
        offset
    } else {
        (offset + align - 1) & !(align - 1)
    }
}

fn align_of_sig_byte(b: u8) -> Result<usize, DbusError> {
    match b {
        b'y' | b'g' | b'v' => Ok(1),
        b'n' | b'q' => Ok(2),
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => Ok(4),
        b'x' | b't' | b'd' | b'(' | b'{' => Ok(8),
        _ => Err(DbusError::Protocol(format!("unsupported type 0x{b:02x}"))),
    }
}

fn split_complete_type(sig: &str, depth: usize) -> Result<(&str, &str), DbusError> {
    if depth > MAX_SIG_DEPTH || sig.is_empty() {
        return Err(DbusError::Protocol(
            "invalid or deeply nested signature".into(),
        ));
    }
    let bytes = sig.as_bytes();
    match bytes[0] {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b'h' | b's' | b'o'
        | b'g' | b'v' => Ok((&sig[..1], &sig[1..])),
        b'a' => {
            let (e, r) = split_complete_type(&sig[1..], depth + 1)?;
            Ok((&sig[..1 + e.len()], r))
        }
        b'(' | b'{' => {
            let open = bytes[0];
            let close = if open == b'(' { b')' } else { b'}' };
            let mut nesting = 0usize;
            for (idx, &ch) in bytes.iter().enumerate() {
                if ch == open {
                    nesting += 1;
                } else if ch == close {
                    nesting -= 1;
                    if nesting == 0 {
                        return Ok((&sig[..=idx], &sig[idx + 1..]));
                    }
                }
            }
            Err(DbusError::Protocol(format!(
                "unterminated container in {sig}"
            )))
        }
        other => Err(DbusError::Protocol(format!(
            "invalid sig token 0x{other:02x}"
        ))),
    }
}

struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
        }
    }

    fn pad(&mut self, align: usize) {
        self.buf.resize(align_up(self.buf.len(), align), 0);
    }

    fn u32(&mut self, v: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    fn sig(&mut self, s: &str) {
        self.buf.push(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    fn len_prefixed(
        &mut self,
        elem_align: usize,
        f: impl FnOnce(&mut Self) -> Result<(), DbusError>,
    ) -> Result<(), DbusError> {
        self.pad(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.pad(elem_align);
        let start = self.buf.len();
        f(self)?;
        let n = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&n.to_le_bytes());
        Ok(())
    }

    fn value(&mut self, val: &DbusValue) -> Result<(), DbusError> {
        match val {
            DbusValue::Ignored => self.buf.push(0),
            DbusValue::Bool(v) => self.u32(u32::from(*v)),
            DbusValue::Uint32(v) => self.u32(*v),
            DbusValue::String(s) | DbusValue::ObjectPath(s) => self.str(s),
            DbusValue::Signature(s) => self.sig(s),
            DbusValue::Variant(inner) => {
                self.sig(&inner.signature());
                self.value(inner)?;
            }
            DbusValue::Array(elem_sig, items) => {
                let first = *elem_sig
                    .as_bytes()
                    .first()
                    .ok_or_else(|| DbusError::Protocol("empty array sig".into()))?;
                self.len_prefixed(align_of_sig_byte(first)?, |w| {
                    for item in items {
                        w.value(item)?;
                    }
                    Ok(())
                })?;
            }
            DbusValue::Dict(_, _, entries) => {
                self.len_prefixed(8, |w| {
                    for (k, v) in entries {
                        w.pad(8);
                        w.value(k)?;
                        w.value(v)?;
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn hdr(&mut self, code: u8, val: &DbusValue) -> Result<(), DbusError> {
        self.pad(8);
        self.buf.push(code);
        self.sig(&val.signature());
        self.value(val)
    }
}

struct WireReader<'a> {
    data: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> WireReader<'a> {
    fn new(data: &'a [u8], le: bool) -> Self {
        Self { data, pos: 0, le }
    }

    fn pad(&mut self, align: usize) -> Result<(), DbusError> {
        let next = align_up(self.pos, align);
        if next > self.data.len() {
            return Err(DbusError::Protocol("truncated padding".into()));
        }
        self.pos = next;
        Ok(())
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], DbusError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| DbusError::Protocol("overflow".into()))?;
        if end > self.data.len() {
            return Err(DbusError::Protocol("truncated payload".into()));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, DbusError> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DbusError> {
        self.pad(4)?;
        let b: [u8; 4] = self.bytes(4)?.try_into().unwrap();
        Ok(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    fn utf8(&mut self, len: usize) -> Result<String, DbusError> {
        let b = self.bytes(len)?;
        if self.u8()? != 0 {
            return Err(DbusError::Protocol("missing NUL".into()));
        }
        String::from_utf8(b.to_vec()).map_err(|_| DbusError::Protocol("invalid UTF-8".into()))
    }

    fn value(&mut self, sig: &str, depth: usize) -> Result<DbusValue, DbusError> {
        if depth > MAX_SIG_DEPTH || sig.is_empty() {
            return Err(DbusError::Protocol("sig depth".into()));
        }
        match sig.as_bytes()[0] {
            b'y' => {
                let _ = self.u8()?;
                Ok(DbusValue::Ignored)
            }
            b'n' | b'q' => {
                self.pad(2)?;
                let _ = self.bytes(2)?;
                Ok(DbusValue::Ignored)
            }
            b'i' => {
                let _ = self.u32()?;
                Ok(DbusValue::Ignored)
            }
            b'x' | b't' | b'd' => {
                self.pad(8)?;
                let _ = self.bytes(8)?;
                Ok(DbusValue::Ignored)
            }
            b'b' => Ok(DbusValue::Bool(self.u32()? != 0)),
            b'u' | b'h' => Ok(DbusValue::Uint32(self.u32()?)),
            b's' => {
                let n = self.u32()? as usize;
                Ok(DbusValue::String(self.utf8(n)?))
            }
            b'o' => {
                let n = self.u32()? as usize;
                Ok(DbusValue::ObjectPath(self.utf8(n)?))
            }
            b'g' => {
                let n = self.u8()? as usize;
                Ok(DbusValue::Signature(self.utf8(n)?))
            }
            b'v' => {
                let n = self.u8()? as usize;
                let inner = self.utf8(n)?;
                let (one, rest) = split_complete_type(&inner, depth + 1)?;
                if !rest.is_empty() {
                    return Err(DbusError::Protocol("variant must be single type".into()));
                }
                Ok(DbusValue::Variant(Box::new(self.value(one, depth + 1)?)))
            }
            b'a' => {
                let elem_sig = &sig[1..];
                let first = *elem_sig
                    .as_bytes()
                    .first()
                    .ok_or_else(|| DbusError::Protocol("dangling array".into()))?;
                let byte_len = self.u32()? as usize;
                self.pad(align_of_sig_byte(first)?)?;
                let end = self
                    .pos
                    .checked_add(byte_len)
                    .ok_or_else(|| DbusError::Protocol("array overflow".into()))?;
                if end > self.data.len() {
                    return Err(DbusError::Protocol("truncated array".into()));
                }
                if first == b'{' {
                    let inner = elem_sig
                        .strip_prefix('{')
                        .and_then(|s| s.strip_suffix('}'))
                        .ok_or_else(|| DbusError::Protocol("malformed dict".into()))?;
                    let (key_sig, val_sig) = split_complete_type(inner, depth + 1)?;
                    let mut entries = Vec::new();
                    while self.pos < end {
                        self.pad(8)?;
                        let k = self.value(key_sig, depth + 1)?;
                        let v = self.value(val_sig, depth + 1)?;
                        entries.push((k, v));
                    }
                    if self.pos != end {
                        return Err(DbusError::Protocol("dict overrun".into()));
                    }
                    Ok(DbusValue::Dict(key_sig.into(), val_sig.into(), entries))
                } else if first == b'y' {
                    self.pos = end;
                    Ok(DbusValue::Array("y".into(), Vec::new()))
                } else {
                    let mut items = Vec::new();
                    while self.pos < end {
                        items.push(self.value(elem_sig, depth + 1)?);
                    }
                    if self.pos != end {
                        return Err(DbusError::Protocol("array overrun".into()));
                    }
                    Ok(DbusValue::Array(elem_sig.into(), items))
                }
            }
            b'(' => {
                let mut rem = sig
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                    .ok_or_else(|| DbusError::Protocol("malformed struct".into()))?;
                self.pad(8)?;
                while !rem.is_empty() {
                    let (one, next) = split_complete_type(rem, depth + 1)?;
                    let _ = self.value(one, depth + 1)?;
                    rem = next;
                }
                Ok(DbusValue::Ignored)
            }
            other => Err(DbusError::Protocol(format!(
                "unsupported decode 0x{other:02x}"
            ))),
        }
    }
}

pub fn encode_message(msg: &DbusMessage) -> Result<Vec<u8>, DbusError> {
    let mut body_w = WireWriter::new();
    let mut body_sig = String::new();
    for val in &msg.body {
        body_sig.push_str(&val.signature());
        body_w.value(val)?;
    }
    let mut w = WireWriter::new();
    w.buf.extend_from_slice(&[b'l', msg.msg_type, msg.flags, 1]);
    w.u32(body_w.buf.len() as u32);
    w.u32(msg.serial);
    w.len_prefixed(8, |w| {
        if let Some(ref p) = msg.path {
            w.hdr(HDR_PATH, &DbusValue::ObjectPath(p.clone()))?;
        }
        if let Some(ref i) = msg.interface {
            w.hdr(HDR_INTERFACE, &DbusValue::String(i.clone()))?;
        }
        if let Some(ref m) = msg.member {
            w.hdr(HDR_MEMBER, &DbusValue::String(m.clone()))?;
        }
        if let Some(ref e) = msg.error_name {
            w.hdr(HDR_ERROR_NAME, &DbusValue::String(e.clone()))?;
        }
        if let Some(rs) = msg.reply_serial {
            w.hdr(HDR_REPLY_SERIAL, &DbusValue::Uint32(rs))?;
        }
        if let Some(ref d) = msg.destination {
            w.hdr(HDR_DESTINATION, &DbusValue::String(d.clone()))?;
        }
        if let Some(ref s) = msg.sender {
            w.hdr(HDR_SENDER, &DbusValue::String(s.clone()))?;
        }
        if !body_sig.is_empty() {
            w.hdr(HDR_SIGNATURE, &DbusValue::Signature(body_sig))?;
        }
        Ok(())
    })?;
    w.pad(8);
    w.buf.extend_from_slice(&body_w.buf);
    Ok(w.buf)
}

fn peek_message_len(buf: &[u8]) -> Result<Option<usize>, DbusError> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let le = match buf[0] {
        b'l' => true,
        b'B' => false,
        o => return Err(DbusError::Protocol(format!("endian 0x{o:02x}"))),
    };
    if buf[3] != 1 {
        return Err(DbusError::Protocol(format!("version {}", buf[3])));
    }
    let u32_at = |off: usize| {
        let b: [u8; 4] = buf[off..off + 4].try_into().unwrap();
        if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    let body_len = u32_at(4) as usize;
    let fields_len = u32_at(12) as usize;
    if fields_len > MAX_HEADER_FIELDS_BYTES {
        return Err(DbusError::Protocol("header > 64 KiB".into()));
    }
    let total = align_up(16 + fields_len, 8)
        .checked_add(body_len)
        .ok_or_else(|| DbusError::Protocol("len overflow".into()))?;
    if total > MAX_MESSAGE_BYTES {
        return Err(DbusError::Protocol("msg > 2 MiB".into()));
    }
    Ok((buf.len() >= total).then_some(total))
}

pub fn decode_message(frame: &[u8]) -> Result<DbusMessage, DbusError> {
    let total =
        peek_message_len(frame)?.ok_or_else(|| DbusError::Protocol("incomplete frame".into()))?;
    let le = frame[0] == b'l';
    let mut hdr = WireReader::new(&frame[..total], le);
    hdr.pos = 4;
    let body_len = hdr.u32()? as usize;
    let serial = hdr.u32()?;
    let fields_len = hdr.u32()? as usize;
    let fields_end = 16 + fields_len;

    let mut msg = DbusMessage {
        msg_type: frame[1],
        flags: frame[2],
        serial,
        ..DbusMessage::default()
    };
    let mut signature = String::new();
    while hdr.pos < fields_end {
        hdr.pad(8)?;
        let code = hdr.u8()?;
        let val = hdr.value("v", 0)?;
        match code {
            HDR_PATH => msg.path = val.as_str().map(str::to_string),
            HDR_INTERFACE => msg.interface = val.as_str().map(str::to_string),
            HDR_MEMBER => msg.member = val.as_str().map(str::to_string),
            HDR_ERROR_NAME => msg.error_name = val.as_str().map(str::to_string),
            HDR_REPLY_SERIAL => msg.reply_serial = val.as_u32(),
            HDR_DESTINATION => msg.destination = val.as_str().map(str::to_string),
            HDR_SENDER => msg.sender = val.as_str().map(str::to_string),
            HDR_SIGNATURE => {
                if let Some(s) = val.as_str() {
                    signature = s.into();
                }
            }
            _ => {}
        }
    }
    let header_end = align_up(fields_end, 8);
    if !signature.is_empty() {
        let mut br = WireReader::new(&frame[header_end..header_end + body_len], le);
        let mut rem = signature.as_str();
        while !rem.is_empty() {
            let (one, next) = split_complete_type(rem, 0)?;
            msg.body.push(br.value(one, 0)?);
            rem = next;
        }
    }
    Ok(msg)
}

// ============================================================================
// Transport Abstraction & SASL EXTERNAL Handshake
// ============================================================================

pub trait DbusTransport: Send {
    fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), DbusError>;
    fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn read_blocking_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
}

pub struct UnixDbusTransport {
    stream: UnixStream,
}

impl UnixDbusTransport {
    pub fn connect_system_bus() -> Result<Self, DbusError> {
        for path in DBUS_SYSTEM_SOCKET_PATHS {
            if Path::new(path).exists() {
                return Self::connect_path(Path::new(path));
            }
        }
        Err(DbusError::Io("system_bus_socket not found".into()))
    }

    pub fn connect_path(path: &Path) -> Result<Self, DbusError> {
        let stream = UnixStream::connect(path).map_err(|e| DbusError::Io(e.to_string()))?;
        stream
            .set_nonblocking(true)
            .map_err(|e| DbusError::Io(e.to_string()))?;
        Ok(Self { stream })
    }
}

impl DbusTransport for UnixDbusTransport {
    fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), DbusError> {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut written = 0usize;
        while written < data.len() {
            match self.stream.write(&data[written..]) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(DbusError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
        Ok(())
    }

    fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }

    fn read_blocking_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.stream.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "dbus timeout"));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                other => return other,
            }
        }
    }
}

fn read_sasl_line<T: DbusTransport>(
    transport: &mut T,
    timeout: Duration,
) -> Result<String, DbusError> {
    let mut line = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(DbusError::Timeout);
        }
        match transport.read_blocking_timeout(&mut byte, rem) {
            Ok(0) => return Err(DbusError::Disconnected),
            Ok(_) => {
                line.push(byte[0]);
                if line.len() > 512 {
                    return Err(DbusError::Auth("SASL line too long".into()));
                }
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                    return String::from_utf8(line)
                        .map_err(|_| DbusError::Auth("invalid SASL".into()));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(DbusError::Timeout),
            Err(e) => return Err(DbusError::Io(e.to_string())),
        }
    }
}

fn sasl_auth_external<T: DbusTransport>(transport: &mut T, uid: u32) -> Result<(), DbusError> {
    let hex: String = uid
        .to_string()
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    transport.write_all_bytes(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
    let resp = read_sasl_line(transport, Duration::from_secs(2))?;
    if resp.starts_with("OK ") {
        return transport.write_all_bytes(b"BEGIN\r\n");
    }
    transport.write_all_bytes(b"AUTH EXTERNAL\r\n")?;
    let resp2 = read_sasl_line(transport, Duration::from_secs(2))?;
    let ok = if resp2.starts_with("DATA") {
        transport.write_all_bytes(b"DATA\r\n")?;
        read_sasl_line(transport, Duration::from_secs(2))?.starts_with("OK ")
    } else {
        resp2.starts_with("OK ")
    };
    if ok {
        transport.write_all_bytes(b"BEGIN\r\n")
    } else {
        Err(DbusError::Auth(format!("SASL rejected: {resp}/{resp2}")))
    }
}

// ============================================================================
// BlueZ 5 High-Level State & D-Bus Client
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluezDeviceInfo {
    pub path: String,
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub connected: bool,
}

impl BluezDeviceInfo {
    /// BlueZ 5.66 `new_link_key_callback()` (`src/adapter.c:8516`) immediately calls
    /// `device_set_bonded()` (emitting `PropertiesChanged("Bonded": true)`), whereas
    /// `device_set_paired()` (`src/device.c:5964`) withholds `PropertiesChanged("Paired": true)`
    /// behind `dev->pending_paired = true` until reverse SDP resolves — which stalls/fails when an
    /// iPhone switches immediately from iAP2 BT to Wireless CarPlay Wi-Fi. Every caller of
    /// `device_set_bonded()` in BlueZ 5.66 stores a persistent link key/LTK and marks the device
    /// paired, so `paired || bonded` is the authoritative paired state.
    #[inline]
    pub fn is_paired_or_bonded(&self) -> bool {
        self.paired || self.bonded
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluezAdapterInfo {
    pub path: String,
    pub address: String,
    pub alias: String,
    pub powered: bool,
    pub discoverable: bool,
    pub pairable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluezDbusEvent {
    AdapterAliasChanged(String),
    AdapterStateChanged {
        discoverable: bool,
        pairable: bool,
    },
    PairedDevicesChanged(Vec<BluetoothDevice>),
    DeviceConnectedChanged {
        address: String,
        connected: bool,
    },
    DeviceConnectFailed {
        address: String,
        reason: String,
    },
    DiscoverableFailed(String),
    AgentAuthorized {
        device_path: String,
        uuid: Option<String>,
    },
    AgentCancelled,
    BluezOwnerChanged {
        online: bool,
    },
    /// Active `org.bluez.Adapter1` disappeared (`InterfacesRemoved`) while `bluetoothd` stayed up.
    AdapterRemoved,
}

struct PendingAsyncCall {
    member: &'static str,
    address: String,
}

pub struct BluezDbusClient<T: DbusTransport> {
    transport: T,
    next_serial: u32,
    unique_name: String,
    rx_buf: Vec<u8>,
    deferred: VecDeque<DbusMessage>,
    adapter: Option<BluezAdapterInfo>,
    devices: BTreeMap<String, BluezDeviceInfo>,
    agent_registered: bool,
    last_emitted_paired: Option<Vec<BluetoothDevice>>,
    last_emitted_alias: Option<String>,
    last_emitted_adapter_state: Option<(bool, bool)>,
    pending_events: VecDeque<BluezDbusEvent>,
    pending_trust_paths: VecDeque<String>,
    pending_async_calls: BTreeMap<u32, PendingAsyncCall>,
    discoverable_retry_at: Option<Instant>,
    discoverable_retries_used: u8,
    desired_discoverable: bool,
    desired_discoverable_timeout_s: u16,
    pairing_cmd_gen: u64,
    discoverable_grace_until: Option<Instant>,
    pending_clear_pairable: bool,
}

impl BluezDbusClient<UnixDbusTransport> {
    pub fn connect_system_bus() -> Result<Self, DbusError> {
        Self::from_transport(UnixDbusTransport::connect_system_bus()?, unsafe {
            libc::geteuid()
        })
    }
}

impl<T: DbusTransport> BluezDbusClient<T> {
    pub fn from_transport(mut transport: T, uid: u32) -> Result<Self, DbusError> {
        sasl_auth_external(&mut transport, uid)?;
        let mut client = Self {
            transport,
            next_serial: 1,
            unique_name: String::new(),
            rx_buf: Vec::with_capacity(4096),
            deferred: VecDeque::new(),
            adapter: None,
            devices: BTreeMap::new(),
            agent_registered: false,
            last_emitted_paired: None,
            last_emitted_alias: None,
            last_emitted_adapter_state: None,
            pending_events: VecDeque::new(),
            pending_trust_paths: VecDeque::new(),
            pending_async_calls: BTreeMap::new(),
            discoverable_retry_at: None,
            discoverable_retries_used: 0,
            desired_discoverable: false,
            desired_discoverable_timeout_s: 120,
            pairing_cmd_gen: 0,
            discoverable_grace_until: None,
            pending_clear_pairable: false,
        };
        let hello = client.call_sync(DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE, "Hello", vec![])?;
        client.unique_name = hello
            .first()
            .and_then(DbusValue::as_str)
            .unwrap_or_default()
            .into();
        // Omit `sender='org.bluez'` on BlueZ signals (matching `cprxd` and filtering strictly on
        // `/org/bluez` object paths + `org.bluez.{Adapter1,Device1}` interfaces in `handle_signal`)
        // so early-boot subscription before `bluetoothd` starts and restarts stay 100% resilient.
        for rule in [
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesAdded'",
            "type='signal',interface='org.freedesktop.DBus.ObjectManager',member='InterfacesRemoved'",
            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Device1'",
            "type='signal',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',arg0='org.bluez.Adapter1'",
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'",
        ] {
            client.call_sync(
                DBUS_SERVICE,
                DBUS_PATH,
                DBUS_SERVICE,
                "AddMatch",
                vec![DbusValue::String(rule.into())],
            )?;
        }
        Ok(client)
    }

    pub fn unique_name(&self) -> &str {
        &self.unique_name
    }

    pub fn adapter(&self) -> Option<&BluezAdapterInfo> {
        self.adapter.as_ref()
    }

    pub fn device_name_for_path(&self, path: &str) -> Option<&str> {
        self.devices.get(path).map(|d| d.name.as_str())
    }

    pub fn is_device_connected(&self, mac: &str) -> bool {
        self.devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
            .is_some_and(|d| d.connected)
    }

    pub fn is_device_paired_or_bonded(&self, path: &str) -> bool {
        self.devices
            .get(path)
            .is_some_and(BluezDeviceInfo::is_paired_or_bonded)
    }

    #[allow(dead_code)]
    pub fn pairing_cmd_gen(&self) -> u64 {
        self.pairing_cmd_gen
    }

    #[allow(dead_code)]
    pub fn agent_registered(&self) -> bool {
        self.agent_registered
    }

    #[cfg(test)]
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn paired_devices(&self) -> Vec<BluetoothDevice> {
        let mut out: Vec<BluetoothDevice> = self
            .devices
            .values()
            .filter(|d| d.is_paired_or_bonded() && is_valid_bt_mac(&d.address))
            .map(|d| BluetoothDevice {
                address: d.address.clone(),
                name: d.name.clone(),
                connected: d.connected,
                connecting: false,
            })
            .collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        out
    }

    /// Record a pairing window requested before `bootstrap_bluez()` completes so bootstrap does
    /// not emit a transient `(false, false)` adapter state flicker right before enabling pairing,
    /// and pre-bootstrap stale `Adapter1` `PropertiesChanged(Discoverable=false)` signals cannot
    /// clear `desired_discoverable` or trip `pending_clear_pairable`.
    pub fn set_initial_pairing_intent(&mut self, discoverable: bool, timeout_s: u16) {
        self.desired_discoverable = discoverable;
        if discoverable {
            self.desired_discoverable_timeout_s = timeout_s;
            self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
            self.pending_clear_pairable = false;
        } else {
            self.discoverable_grace_until = None;
        }
    }

    fn warn_or_fatal(ctx: &str, res: Result<(), DbusError>) -> Result<(), DbusError> {
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.is_transport_fatal() => Err(e),
            Err(e) => {
                eprintln!("mzdd: bluez {ctx} warn: {e}");
                Ok(())
            }
        }
    }

    fn is_busy_err(err: &DbusError) -> bool {
        err.is_remote(&[
            "org.bluez.Error.Busy",
            "org.bluez.Error.InProgress",
            "org.bluez.Error.NotReady",
        ])
    }

    fn set_property_retry_busy(
        &mut self,
        path: &str,
        iface: &str,
        prop: &str,
        value: DbusValue,
    ) -> Result<(), DbusError> {
        for attempt in 0..BOOTSTRAP_BUSY_MAX_ATTEMPTS {
            match self.set_property(path, iface, prop, value.clone()) {
                Ok(()) => return Ok(()),
                Err(e) if Self::is_busy_err(&e) && attempt + 1 < BOOTSTRAP_BUSY_MAX_ATTEMPTS => {
                    std::thread::sleep(Duration::from_millis(BOOTSTRAP_BUSY_BACKOFF_MS));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn bluez_name_has_owner(&mut self) -> Result<bool, DbusError> {
        let reply = self.call_sync(
            DBUS_SERVICE,
            DBUS_PATH,
            DBUS_SERVICE,
            "NameHasOwner",
            vec![DbusValue::String(BLUEZ_SERVICE.into())],
        )?;
        Ok(reply.first().and_then(DbusValue::as_bool).unwrap_or(false))
    }

    /// Bootstrap BlueZ `hci0`: verify `org.bluez` already has an owner on the system bus (so
    /// booting before `bluetoothd` starts never triggers spurious D-Bus service activation errors
    /// in `dbus.log`), enumerate managed objects (deferring snapshot emission until after
    /// `Alias` override to avoid a pre-override `"BlueZ 5.66"` flicker), register headless
    /// `NoInputNoOutput` Agent1, power adapter on (retrying transient `org.bluez.Error.Busy` while
    /// `bluetoothd` AutoEnable completes), set `Adapter1.Alias` to `adapter_alias`, and explicitly
    /// clear `Pairable = false` & `Discoverable = false` when idle so BlueZ's default
    /// `Pairable = true` never latches `BT_PAIRING_ACTIVE` or blocks CarPlay Wi-Fi radio coex.
    pub fn bootstrap_bluez(&mut self, adapter_alias: &str) -> Result<bool, DbusError> {
        let alias = {
            let t = adapter_alias.trim();
            if t.is_empty() {
                DEFAULT_BT_ADAPTER_NAME
            } else {
                t
            }
        };
        if !self.bluez_name_has_owner()? {
            return Ok(false);
        }
        self.refresh_managed_objects_internal(false)?;
        let Some(p) = self.adapter.as_ref().map(|a| a.path.clone()) else {
            return Ok(false);
        };
        self.register_default_agent()?;
        self.set_property_retry_busy(&p, BLUEZ_IFACE_ADAPTER, "Powered", DbusValue::Bool(true))?;
        self.set_property_retry_busy(
            &p,
            BLUEZ_IFACE_ADAPTER,
            "Alias",
            DbusValue::String(alias.into()),
        )?;
        if !self.desired_discoverable {
            Self::warn_or_fatal(
                "bootstrap Pairable=false",
                self.set_property_retry_busy(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "Pairable",
                    DbusValue::Bool(false),
                ),
            )?;
            Self::warn_or_fatal(
                "bootstrap Discoverable=false",
                self.set_property_retry_busy(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "Discoverable",
                    DbusValue::Bool(false),
                ),
            )?;
            self.pending_clear_pairable = false;
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
            a.alias = alias.into();
            if !self.desired_discoverable {
                a.pairable = false;
                a.discoverable = false;
            }
        }
        self.emit_snapshot_diffs();
        if !self.desired_discoverable {
            self.emit_adapter_state_if_changed();
        }
        Ok(true)
    }

    pub fn register_default_agent(&mut self) -> Result<(), DbusError> {
        if let Err(e) = self.call_sync(
            BLUEZ_SERVICE,
            "/org/bluez",
            BLUEZ_IFACE_AGENT_MGR,
            "RegisterAgent",
            vec![
                DbusValue::ObjectPath(BLUEZ_AGENT_PATH.into()),
                DbusValue::String(BLUEZ_AGENT_CAPABILITY.into()),
            ],
        ) {
            if !e.is_remote(&["org.bluez.Error.AlreadyExists"]) {
                return Err(e);
            }
        }
        self.call_sync(
            BLUEZ_SERVICE,
            "/org/bluez",
            BLUEZ_IFACE_AGENT_MGR,
            "RequestDefaultAgent",
            vec![DbusValue::ObjectPath(BLUEZ_AGENT_PATH.into())],
        )?;
        self.agent_registered = true;
        Ok(())
    }

    pub fn refresh_managed_objects(&mut self) -> Result<(), DbusError> {
        self.refresh_managed_objects_internal(true)
    }

    fn refresh_managed_objects_internal(&mut self, emit_diffs: bool) -> Result<(), DbusError> {
        let reply = self.call_sync(
            BLUEZ_SERVICE,
            "/",
            DBUS_IFACE_OBJMGR,
            "GetManagedObjects",
            vec![],
        )?;
        self.adapter = None;
        self.devices.clear();
        if let Some(objects) = reply.first().and_then(DbusValue::as_dict) {
            for (pv, iv) in objects {
                if let (Some(path), Some(ifaces)) = (pv.as_str(), iv.as_dict()) {
                    self.ingest_interfaces(path, ifaces, false);
                }
            }
        }
        if emit_diffs {
            self.emit_snapshot_diffs();
        }
        Ok(())
    }

    fn set_pairable_internal(
        &mut self,
        enabled: bool,
        timeout_s: u16,
        emit_state: bool,
    ) -> Result<(), DbusError> {
        let p = self.adapter_path_or_err()?;
        if enabled {
            Self::warn_or_fatal(
                "PairableTimeout",
                self.set_property(
                    &p,
                    BLUEZ_IFACE_ADAPTER,
                    "PairableTimeout",
                    DbusValue::Uint32(u32::from(timeout_s)),
                ),
            )?;
        } else {
            self.pending_clear_pairable = false;
        }
        self.set_property(
            &p,
            BLUEZ_IFACE_ADAPTER,
            "Pairable",
            DbusValue::Bool(enabled),
        )?;
        if let Some(ref mut a) = self.adapter {
            a.pairable = enabled;
        }
        if emit_state {
            self.emit_adapter_state_if_changed();
        }
        Ok(())
    }

    pub fn set_pairable(&mut self, enabled: bool) -> Result<(), DbusError> {
        let timeout_s = if enabled {
            self.desired_discoverable_timeout_s
        } else {
            0
        };
        self.set_pairable_internal(enabled, timeout_s, true)
    }

    pub fn set_discoverable(&mut self, enabled: bool, timeout_s: u16) -> Result<(), DbusError> {
        self.pairing_cmd_gen = self.pairing_cmd_gen.wrapping_add(1);
        self.desired_discoverable = enabled;
        if enabled {
            self.desired_discoverable_timeout_s = timeout_s;
            self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
        } else {
            self.discoverable_grace_until = None;
        }
        self.discoverable_retry_at = None;
        self.discoverable_retries_used = 0;
        self.pending_clear_pairable = false;
        if enabled {
            self.apply_discoverable_on(timeout_s)
        } else {
            let p = self.adapter_path_or_err()?;
            // Clear Pairable BEFORE Discoverable so we never emit a transient
            // `{ discoverable: false, pairable: true }` blip that would keep BT_PAIRING_ACTIVE set.
            Self::warn_or_fatal(
                "disable Pairable",
                self.set_property(&p, BLUEZ_IFACE_ADAPTER, "Pairable", DbusValue::Bool(false)),
            )?;
            self.set_property(
                &p,
                BLUEZ_IFACE_ADAPTER,
                "Discoverable",
                DbusValue::Bool(false),
            )?;
            if let Some(ref mut a) = self.adapter {
                a.pairable = false;
                a.discoverable = false;
            }
            self.emit_adapter_state_if_changed();
            Ok(())
        }
    }

    fn handle_discoverable_step_err(
        &mut self,
        step: &str,
        err: DbusError,
    ) -> Result<(), DbusError> {
        if err.is_transport_fatal() {
            return Err(err);
        }
        eprintln!("mzdd: bluez {step} failed: {err}");
        if self.discoverable_retries_used < DISCOVERABLE_MAX_RETRIES {
            self.discoverable_retry_at =
                Some(Instant::now() + Duration::from_millis(DISCOVERABLE_RETRY_BACKOFF_MS));
            Ok(())
        } else {
            self.desired_discoverable = false;
            self.discoverable_retry_at = None;
            self.discoverable_grace_until = None;
            self.pending_clear_pairable = false;
            let _ = self.set_pairable_internal(false, 0, false);
            if let Some(ref mut a) = self.adapter {
                a.discoverable = false;
                a.pairable = false;
            }
            self.last_emitted_adapter_state = Some((false, false));
            self.pending_events
                .push_back(BluezDbusEvent::DiscoverableFailed(err.to_string()));
            Ok(())
        }
    }

    fn apply_discoverable_on(&mut self, timeout_s: u16) -> Result<(), DbusError> {
        let adapter_path = match self.adapter_path_or_err() {
            Ok(p) => p,
            Err(DbusError::NoAdapter) => {
                if let Err(e) = self.refresh_managed_objects_internal(false) {
                    if e.is_transport_fatal() {
                        return Err(e);
                    }
                }
                match self.adapter_path_or_err() {
                    Ok(p) => p,
                    Err(e) => return self.handle_discoverable_step_err("adapter_lookup", e),
                }
            }
            Err(e) => return Err(e),
        };
        // Always assert Powered=true FIRST before enabling Pairable / Discoverable.
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Powered",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Powered=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
        }
        Self::warn_or_fatal(
            "PairableTimeout",
            self.set_property(
                &adapter_path,
                BLUEZ_IFACE_ADAPTER,
                "PairableTimeout",
                DbusValue::Uint32(u32::from(timeout_s)),
            ),
        )?;
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Pairable",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Pairable=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.pairable = true;
        }
        Self::warn_or_fatal(
            "DiscoverableTimeout",
            self.set_property(
                &adapter_path,
                BLUEZ_IFACE_ADAPTER,
                "DiscoverableTimeout",
                DbusValue::Uint32(u32::from(timeout_s)),
            ),
        )?;
        if let Err(e) = self.set_property(
            &adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "Discoverable",
            DbusValue::Bool(true),
        ) {
            return self.handle_discoverable_step_err("Discoverable=true", e);
        }
        if let Some(ref mut a) = self.adapter {
            a.powered = true;
            a.pairable = true;
            a.discoverable = true;
        }
        self.discoverable_retries_used = 0;
        self.discoverable_retry_at = None;
        self.discoverable_grace_until = Some(Instant::now() + DISCOVERABLE_STALE_SIGNAL_GRACE);
        self.pending_clear_pairable = false;
        // Always emit confirmed `(true, true)` after all three properties succeed so `mzdd-core`
        // starts (or refreshes) the 120 s countdown strictly upon BlueZ confirmation.
        self.last_emitted_adapter_state = Some((true, true));
        self.pending_events
            .push_back(BluezDbusEvent::AdapterStateChanged {
                discoverable: true,
                pairable: true,
            });
        Ok(())
    }

    #[allow(dead_code)]
    fn adapter_call(&mut self, member: &str) -> Result<(), DbusError> {
        let p = self.adapter_path_or_err()?;
        self.call_sync(BLUEZ_SERVICE, &p, BLUEZ_IFACE_ADAPTER, member, vec![])?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn start_discovery(&mut self) -> Result<(), DbusError> {
        self.adapter_call("StartDiscovery")
    }

    #[allow(dead_code)]
    pub fn stop_discovery(&mut self) -> Result<(), DbusError> {
        self.adapter_call("StopDiscovery")
    }

    fn device_async_call(&mut self, mac: &str, member: &'static str) -> Result<u32, DbusError> {
        let p = self.resolve_device_path(mac)?;
        let serial = self.send_call(BLUEZ_SERVICE, &p, BLUEZ_IFACE_DEVICE, member, vec![])?;
        self.pending_async_calls.insert(
            serial,
            PendingAsyncCall {
                member,
                address: mac.to_ascii_uppercase(),
            },
        );
        Ok(serial)
    }

    pub fn connect_device(&mut self, mac: &str) -> Result<u32, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if self.is_device_connected(mac) {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address: mac.to_ascii_uppercase(),
                    connected: true,
                });
            return Ok(0);
        }
        self.device_async_call(mac, "Connect")
    }

    #[allow(dead_code)]
    pub fn pair_device(&mut self, mac: &str) -> Result<u32, DbusError> {
        self.device_async_call(mac, "Pair")
    }

    pub fn disconnect_device(&mut self, mac: &str) -> Result<(), DbusError> {
        let p = self.resolve_device_path(mac)?;
        if let Err(e) = self.call_sync(BLUEZ_SERVICE, &p, BLUEZ_IFACE_DEVICE, "Disconnect", vec![])
        {
            if !e.is_remote(&[
                "org.bluez.Error.NotConnected",
                "org.freedesktop.DBus.Error.UnknownObject",
            ]) {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn set_device_trusted(&mut self, mac: &str, trusted: bool) -> Result<(), DbusError> {
        let p = self.resolve_device_path(mac)?;
        self.set_property(&p, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(trusted))?;
        if let Some(d) = self.devices.get_mut(&p) {
            d.trusted = trusted;
        }
        Ok(())
    }

    fn remove_device_path(&mut self, adapter_path: &str, dev_path: &str) -> Result<(), DbusError> {
        let _ = self.call_sync(
            BLUEZ_SERVICE,
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Disconnect",
            vec![],
        );
        let _ = self.set_property(
            dev_path,
            BLUEZ_IFACE_DEVICE,
            "Trusted",
            DbusValue::Bool(false),
        );
        if let Err(e) = self.call_sync(
            BLUEZ_SERVICE,
            adapter_path,
            BLUEZ_IFACE_ADAPTER,
            "RemoveDevice",
            vec![DbusValue::ObjectPath(dev_path.into())],
        ) {
            if !e.is_remote(&[
                "org.bluez.Error.DoesNotExist",
                "org.freedesktop.DBus.Error.UnknownObject",
            ]) {
                return Err(e);
            }
        }
        self.devices.remove(dev_path);
        Ok(())
    }

    pub fn forget_device(&mut self, mac: &str) -> Result<(), DbusError> {
        let adapter_path = self.adapter_path_or_err()?;
        let dev_path = self.resolve_device_path(mac)?;
        self.remove_device_path(&adapter_path, &dev_path)?;
        self.emit_snapshot_diffs();
        Ok(())
    }

    pub fn remove_all_devices(&mut self) -> Result<usize, DbusError> {
        let adapter_path = self.adapter_path_or_err()?;
        let _ = self.refresh_managed_objects();
        let paths: Vec<String> = self.devices.keys().cloned().collect();
        let removed = paths
            .iter()
            .filter(|p| self.remove_device_path(&adapter_path, p).is_ok())
            .count();
        self.emit_snapshot_diffs();
        Ok(removed)
    }

    pub fn poll(&mut self) -> Result<Vec<BluezDbusEvent>, DbusError> {
        self.drain_socket_nonblocking()?;
        while let Some(msg) = self.deferred.pop_front() {
            self.handle_incoming(msg)?;
        }
        while let Some(path) = self.pending_trust_paths.pop_front() {
            if let Err(e) =
                self.set_property(&path, BLUEZ_IFACE_DEVICE, "Trusted", DbusValue::Bool(true))
            {
                if e.is_transport_fatal() {
                    return Err(e);
                }
                eprintln!("mzdd: bluez trust warn {path}: {e}");
            } else {
                if let Some(d) = self.devices.get_mut(&path) {
                    d.trusted = true;
                }
                eprintln!("mzdd: bluez device trusted path={path}");
            }
        }
        if self.pending_clear_pairable {
            self.pending_clear_pairable = false;
            self.desired_discoverable = false;
            self.discoverable_grace_until = None;
            if let Err(e) = self.set_pairable_internal(false, 0, true) {
                if e.is_transport_fatal() {
                    return Err(e);
                }
                eprintln!("mzdd: bluez clear pairable warn: {e}");
                if let Some(ref mut a) = self.adapter {
                    a.pairable = false;
                }
                self.emit_adapter_state_if_changed();
            }
        }
        if !self.desired_discoverable {
            self.discoverable_retry_at = None;
            self.discoverable_retries_used = 0;
        } else if let Some(due) = self.discoverable_retry_at {
            if Instant::now() >= due {
                self.discoverable_retry_at = None;
                if self.discoverable_retries_used < DISCOVERABLE_MAX_RETRIES {
                    self.discoverable_retries_used += 1;
                    eprintln!(
                        "mzdd: bluez retrying Discoverable=true ({}/{DISCOVERABLE_MAX_RETRIES})",
                        self.discoverable_retries_used
                    );
                    self.apply_discoverable_on(self.desired_discoverable_timeout_s)?;
                }
            }
        }
        Ok(self.pending_events.drain(..).collect())
    }

    fn adapter_path_or_err(&self) -> Result<String, DbusError> {
        self.adapter
            .as_ref()
            .map(|a| a.path.clone())
            .ok_or(DbusError::NoAdapter)
    }

    fn resolve_device_path(&self, mac: &str) -> Result<String, DbusError> {
        if !is_valid_bt_mac(mac) {
            return Err(DbusError::InvalidArg(format!("invalid MAC: {mac}")));
        }
        if let Some(d) = self
            .devices
            .values()
            .find(|d| d.address.eq_ignore_ascii_case(mac))
        {
            return Ok(d.path.clone());
        }
        let adapter_path = self.adapter_path_or_err()?;
        device_object_path(&adapter_path, mac).ok_or_else(|| DbusError::InvalidArg(mac.into()))
    }

    fn set_property(
        &mut self,
        path: &str,
        iface: &str,
        prop: &str,
        value: DbusValue,
    ) -> Result<(), DbusError> {
        self.call_sync(
            BLUEZ_SERVICE,
            path,
            DBUS_IFACE_PROPS,
            "Set",
            vec![
                DbusValue::String(iface.into()),
                DbusValue::String(prop.into()),
                DbusValue::Variant(Box::new(value)),
            ],
        )?;
        Ok(())
    }

    fn alloc_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn send_call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Result<u32, DbusError> {
        let serial = self.alloc_serial();
        let bytes = encode_message(&DbusMessage::call(serial, dest, path, iface, member, body))?;
        self.transport.write_all_bytes(&bytes)?;
        Ok(serial)
    }

    fn call_sync(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Result<Vec<DbusValue>, DbusError> {
        let serial = self.send_call(dest, path, iface, member, body)?;
        let deadline = Instant::now() + SYNC_CALL_TIMEOUT;
        loop {
            if let Some(msg) = self.pop_buffered()? {
                if msg.reply_serial == Some(serial)
                    && (msg.msg_type == MSG_METHOD_RETURN || msg.msg_type == MSG_ERROR)
                {
                    return match msg.msg_type {
                        MSG_METHOD_RETURN => Ok(msg.body),
                        _ => Err(DbusError::Remote {
                            name: msg
                                .error_name
                                .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".into()),
                            message: msg
                                .body
                                .first()
                                .and_then(DbusValue::as_str)
                                .unwrap_or_default()
                                .into(),
                        }),
                    };
                }
                if msg.msg_type == MSG_METHOD_CALL {
                    self.handle_incoming(msg)?;
                } else {
                    self.deferred.push_back(msg);
                }
                continue;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(DbusError::Timeout);
            }
            let mut tmp = [0u8; 4096];
            match self.transport.read_blocking_timeout(&mut tmp, rem) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(DbusError::Timeout),
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
    }

    fn drain_socket_nonblocking(&mut self) -> Result<(), DbusError> {
        let mut tmp = [0u8; 4096];
        for _ in 0..16 {
            match self.transport.read_nonblocking(&mut tmp) {
                Ok(0) => return Err(DbusError::Disconnected),
                Ok(n) => self.rx_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(DbusError::Io(e.to_string())),
            }
        }
        while let Some(msg) = self.pop_buffered()? {
            self.deferred.push_back(msg);
        }
        Ok(())
    }

    fn pop_buffered(&mut self) -> Result<Option<DbusMessage>, DbusError> {
        let Some(total) = peek_message_len(&self.rx_buf)? else {
            return Ok(None);
        };
        let frame: Vec<u8> = self.rx_buf.drain(..total).collect();
        Ok(Some(decode_message(&frame)?))
    }

    fn handle_incoming(&mut self, msg: DbusMessage) -> Result<(), DbusError> {
        match msg.msg_type {
            MSG_METHOD_CALL => self.handle_agent_call(msg)?,
            MSG_SIGNAL => self.handle_signal(msg),
            MSG_METHOD_RETURN | MSG_ERROR => {
                if let Some(rs) = msg.reply_serial {
                    if let Some(call) = self.pending_async_calls.remove(&rs) {
                        if msg.msg_type == MSG_ERROR {
                            let err_name = msg.error_name.as_deref().unwrap_or("Error");
                            let err_msg = msg
                                .body
                                .first()
                                .and_then(DbusValue::as_str)
                                .unwrap_or_default();
                            eprintln!(
                                "mzdd: bluez async {}({}) failed: {}: {}",
                                call.member, call.address, err_name, err_msg
                            );
                            if call.member == "Connect" {
                                if err_name == "org.bluez.Error.AlreadyConnected" {
                                    self.pending_events.push_back(
                                        BluezDbusEvent::DeviceConnectedChanged {
                                            address: call.address,
                                            connected: true,
                                        },
                                    );
                                } else {
                                    self.pending_events.push_back(
                                        BluezDbusEvent::DeviceConnectFailed {
                                            address: call.address,
                                            reason: format!("{err_name}: {err_msg}"),
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_agent_call(&mut self, msg: DbusMessage) -> Result<(), DbusError> {
        let iface = msg.interface.as_deref().unwrap_or_default();
        let member = msg.member.as_deref().unwrap_or_default();
        let path = msg.path.as_deref().unwrap_or_default();
        let reply_body = if iface == DBUS_IFACE_PEER && member == "Ping" {
            Some(vec![])
        } else if path == BLUEZ_AGENT_PATH && (iface == BLUEZ_IFACE_AGENT || iface.is_empty()) {
            let dev = msg.body.first().and_then(DbusValue::as_str).unwrap_or("");
            match member {
                "AuthorizeService" | "RequestAuthorization" | "RequestConfirmation" => {
                    let uuid = (member == "AuthorizeService").then(|| {
                        msg.body
                            .get(1)
                            .and_then(DbusValue::as_str)
                            .unwrap_or("")
                            .to_string()
                    });
                    eprintln!(
                        "mzdd: bluez agent {member} dev={dev} uuid={}",
                        uuid.as_deref().unwrap_or("-")
                    );
                    if !dev.is_empty() {
                        self.pending_trust_paths.push_back(dev.into());
                        self.pending_events
                            .push_back(BluezDbusEvent::AgentAuthorized {
                                device_path: dev.into(),
                                uuid,
                            });
                    }
                    Some(vec![])
                }
                "RequestPinCode" => {
                    eprintln!("mzdd: bluez agent RequestPinCode dev={dev}");
                    if !dev.is_empty() {
                        self.pending_trust_paths.push_back(dev.into());
                        self.pending_events
                            .push_back(BluezDbusEvent::AgentAuthorized {
                                device_path: dev.into(),
                                uuid: None,
                            });
                    }
                    Some(vec![DbusValue::String("0000".into())])
                }
                "RequestPasskey" => {
                    eprintln!("mzdd: bluez agent RequestPasskey dev={dev}");
                    if !dev.is_empty() {
                        self.pending_trust_paths.push_back(dev.into());
                        self.pending_events
                            .push_back(BluezDbusEvent::AgentAuthorized {
                                device_path: dev.into(),
                                uuid: None,
                            });
                    }
                    Some(vec![DbusValue::Uint32(0)])
                }
                "DisplayPinCode" | "DisplayPasskey" => {
                    eprintln!("mzdd: bluez agent {member} dev={dev}");
                    Some(vec![])
                }
                "Cancel" => {
                    eprintln!("mzdd: bluez agent Cancel");
                    self.pending_events
                        .push_back(BluezDbusEvent::AgentCancelled);
                    Some(vec![])
                }
                "Release" => {
                    eprintln!("mzdd: bluez agent Release");
                    self.agent_registered = false;
                    Some(vec![])
                }
                _ => None,
            }
        } else {
            None
        };
        if (msg.flags & FLAG_NO_REPLY_EXPECTED) == 0 {
            let serial = self.alloc_serial();
            let reply = match reply_body {
                Some(body) => DbusMessage::reply(serial, msg.serial, msg.sender, None, body),
                None => DbusMessage::reply(
                    serial,
                    msg.serial,
                    msg.sender,
                    Some("org.freedesktop.DBus.Error.UnknownMethod".into()),
                    vec![DbusValue::String(member.into())],
                ),
            };
            self.transport.write_all_bytes(&encode_message(&reply)?)?;
        }
        Ok(())
    }

    fn handle_signal(&mut self, msg: DbusMessage) {
        let iface = msg.interface.as_deref().unwrap_or_default();
        let member = msg.member.as_deref().unwrap_or_default();
        match (iface, member) {
            (DBUS_IFACE_OBJMGR, "InterfacesAdded") => {
                if let (Some(p), Some(i)) = (
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_dict),
                ) {
                    if p.starts_with("/org/bluez") {
                        self.ingest_interfaces(p, i, true);
                        self.emit_snapshot_diffs();
                    }
                }
            }
            (DBUS_IFACE_OBJMGR, "InterfacesRemoved") => {
                if let (Some(p), Some(rem)) = (
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_array),
                ) {
                    if p.starts_with("/org/bluez") {
                        let mut adapter_removed = false;
                        for iv in rem {
                            if iv.as_str() == Some(BLUEZ_IFACE_DEVICE) {
                                self.devices.remove(p);
                            } else if iv.as_str() == Some(BLUEZ_IFACE_ADAPTER)
                                && self.adapter.as_ref().is_some_and(|a| a.path == p)
                            {
                                self.adapter = None;
                                self.devices.clear();
                                self.last_emitted_paired = None;
                                adapter_removed = true;
                            }
                        }
                        if adapter_removed {
                            self.pending_events
                                .push_back(BluezDbusEvent::AdapterRemoved);
                        } else {
                            self.emit_snapshot_diffs();
                        }
                    }
                }
            }
            (DBUS_IFACE_PROPS, "PropertiesChanged") => {
                let (Some(p), Some(ci), Some(props)) = (
                    msg.path.as_deref(),
                    msg.body.first().and_then(DbusValue::as_str),
                    msg.body.get(1).and_then(DbusValue::as_dict),
                ) else {
                    return;
                };
                if !p.starts_with("/org/bluez") {
                    return;
                }
                if ci == BLUEZ_IFACE_ADAPTER {
                    let protect_pairing = self.desired_discoverable
                        && (self.discoverable_retry_at.is_some()
                            || self
                                .discoverable_grace_until
                                .is_some_and(|until| Instant::now() < until));
                    self.apply_adapter_props(p, props, protect_pairing);
                    if let Some(ref a) = self.adapter {
                        if !a.powered && self.desired_discoverable && !protect_pairing {
                            self.desired_discoverable = false;
                            self.discoverable_retry_at = None;
                            self.discoverable_grace_until = None;
                            self.pending_clear_pairable = false;
                            self.last_emitted_adapter_state = Some((false, false));
                            self.pending_events
                                .push_back(BluezDbusEvent::DiscoverableFailed(
                                    "Bluetooth adapter powered off".into(),
                                ));
                        } else if !a.discoverable && !protect_pairing {
                            self.desired_discoverable = false;
                            self.discoverable_grace_until = None;
                            if a.pairable {
                                self.pending_clear_pairable = true;
                            }
                        }
                    }
                    self.emit_snapshot_diffs();
                    self.emit_adapter_state_if_changed();
                } else if ci == BLUEZ_IFACE_DEVICE {
                    self.apply_device_props(p, props, true);
                    self.emit_snapshot_diffs();
                }
            }
            (DBUS_SERVICE, "NameOwnerChanged")
                if msg.body.first().and_then(DbusValue::as_str) == Some(BLUEZ_SERVICE) =>
            {
                let online = !msg
                    .body
                    .get(2)
                    .and_then(DbusValue::as_str)
                    .unwrap_or("")
                    .is_empty();
                self.agent_registered = false;
                self.pending_async_calls.clear();
                self.discoverable_grace_until = None;
                if !online {
                    self.adapter = None;
                    self.devices.clear();
                    self.last_emitted_paired = None;
                }
                self.pending_events
                    .push_back(BluezDbusEvent::BluezOwnerChanged { online });
            }
            _ => {}
        }
    }

    fn ingest_interfaces(&mut self, path: &str, ifaces: &[(DbusValue, DbusValue)], live: bool) {
        for (iv, pv) in ifaces {
            if let (Some(iface), Some(props)) = (iv.as_str(), pv.as_dict()) {
                match iface {
                    BLUEZ_IFACE_ADAPTER
                        if self.adapter.is_none()
                            || self.adapter.as_ref().is_some_and(|a| a.path == path) =>
                    {
                        self.apply_adapter_props(path, props, false);
                    }
                    BLUEZ_IFACE_DEVICE => self.apply_device_props(path, props, live),
                    _ => {}
                }
            }
        }
    }

    fn apply_adapter_props(
        &mut self,
        path: &str,
        props: &[(DbusValue, DbusValue)],
        protect_pairing: bool,
    ) {
        let a = self.adapter.get_or_insert_with(|| BluezAdapterInfo {
            path: path.into(),
            address: String::new(),
            alias: DEFAULT_BT_ADAPTER_NAME.into(),
            powered: false,
            discoverable: false,
            pairable: false,
        });
        if a.path != path {
            return;
        }
        for (k, v) in props {
            match k.as_str() {
                Some("Address") => {
                    if let Some(s) = v.as_str() {
                        a.address = s.to_ascii_uppercase();
                    }
                }
                Some("Alias") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        a.alias = s.into();
                    }
                }
                Some("Powered") => {
                    if let Some(b) = v.as_bool() {
                        if b || !protect_pairing {
                            a.powered = b;
                        }
                    }
                }
                Some("Discoverable") => {
                    if let Some(b) = v.as_bool() {
                        if b {
                            a.discoverable = true;
                            self.discoverable_retry_at = None;
                            self.discoverable_retries_used = 0;
                        } else if !protect_pairing {
                            a.discoverable = false;
                        }
                    }
                }
                Some("Pairable") => {
                    if let Some(b) = v.as_bool() {
                        if b || !protect_pairing {
                            a.pairable = b;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_device_props(&mut self, path: &str, props: &[(DbusValue, DbusValue)], live: bool) {
        let e = self
            .devices
            .entry(path.into())
            .or_insert_with(|| BluezDeviceInfo {
                path: path.into(),
                address: mac_from_device_path(path).unwrap_or_default(),
                name: "Bluetooth Device".into(),
                paired: false,
                bonded: false,
                trusted: false,
                connected: false,
            });
        let was_paired = e.is_paired_or_bonded();
        let was_conn = e.connected;
        let mut name_p = None;
        let mut alias_p = None;
        let mut paired_upd = None;
        let mut bonded_upd = None;
        for (k, v) in props {
            match k.as_str() {
                Some("Address") => {
                    if let Some(s) = v.as_str().filter(|s| is_valid_bt_mac(s)) {
                        e.address = s.to_ascii_uppercase();
                    }
                }
                Some("Name") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        name_p = Some(s.to_string());
                    }
                }
                Some("Alias") => {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        alias_p = Some(s.to_string());
                    }
                }
                Some("Paired") => {
                    if let Some(b) = v.as_bool() {
                        paired_upd = Some(b);
                    }
                }
                Some("Bonded") => {
                    if let Some(b) = v.as_bool() {
                        bonded_upd = Some(b);
                    }
                }
                Some("Trusted") => {
                    if let Some(b) = v.as_bool() {
                        e.trusted = b;
                    }
                }
                Some("Connected") => {
                    if let Some(b) = v.as_bool() {
                        e.connected = b;
                    }
                }
                _ => {}
            }
        }
        if let Some(b) = bonded_upd {
            e.bonded = b;
        }
        if let Some(p) = paired_upd {
            e.paired = p;
            if !p && bonded_upd != Some(true) {
                e.bonded = false;
            }
        }
        if let Some(n) = name_p {
            e.name = n;
        } else if let Some(a) = alias_p {
            if e.name == "Bluetooth Device" || !is_valid_bt_mac(&a.replace('-', ":")) {
                e.name = a;
            }
        }
        let is_paired = e.is_paired_or_bonded();
        let newly_paired = live && !was_paired && is_paired;
        let conn_changed = live && was_conn != e.connected;
        let addr = e.address.clone();
        let name = e.name.clone();
        let paired_now = e.paired;
        let bonded_now = e.bonded;
        let trusted_now = e.trusted;
        let conn = e.connected;
        if newly_paired {
            eprintln!(
                "mzdd: bluez device paired addr={addr} name=\"{name}\" paired={paired_now} bonded={bonded_now} trusted={trusted_now}"
            );
            if !trusted_now {
                self.pending_trust_paths.push_back(path.into());
            }
            // Do NOT prematurely slam Discoverable=false / Pairable=false on bare `Bonded=true`
            // before iAP2/CarPlay connects — the Guest closes the pairing window via
            // `CmdBtCancelPairing` once handoff completes (or the 120 s timer expires).
        }
        if conn_changed && is_valid_bt_mac(&addr) {
            self.pending_events
                .push_back(BluezDbusEvent::DeviceConnectedChanged {
                    address: addr,
                    connected: conn,
                });
        }
    }

    fn emit_adapter_state_if_changed(&mut self) {
        if let Some(ref a) = self.adapter {
            // Suppress transient discoverable=false while bounded WL1285Q retries / start grace
            // are active or while poll() is about to clear Pairable=false after expiry.
            let protect_pairing = self.desired_discoverable
                && (self.discoverable_retry_at.is_some()
                    || self
                        .discoverable_grace_until
                        .is_some_and(|until| Instant::now() < until));
            if self.pending_clear_pairable || (protect_pairing && (!a.discoverable || !a.pairable))
            {
                return;
            }
            let state = if a.powered {
                (a.discoverable, a.pairable)
            } else {
                (false, false)
            };
            if self.last_emitted_adapter_state != Some(state) {
                self.last_emitted_adapter_state = Some(state);
                self.pending_events
                    .push_back(BluezDbusEvent::AdapterStateChanged {
                        discoverable: state.0,
                        pairable: state.1,
                    });
            }
        }
    }

    fn emit_snapshot_diffs(&mut self) {
        if let Some(ref a) = self.adapter {
            if self.last_emitted_alias.as_deref() != Some(a.alias.as_str()) {
                self.last_emitted_alias = Some(a.alias.clone());
                self.pending_events
                    .push_back(BluezDbusEvent::AdapterAliasChanged(a.alias.clone()));
            }
        }
        let paired = self.paired_devices();
        if self.last_emitted_paired.as_ref() != Some(&paired) {
            self.last_emitted_paired = Some(paired.clone());
            self.pending_events
                .push_back(BluezDbusEvent::PairedDevicesChanged(paired));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn pv(k: &str, v: DbusValue) -> (DbusValue, DbusValue) {
        (DbusValue::String(k.into()), DbusValue::Variant(Box::new(v)))
    }

    fn dict_sv(e: Vec<(DbusValue, DbusValue)>) -> DbusValue {
        DbusValue::Dict("s".into(), "v".into(), e)
    }

    fn obj_entry(
        path: &str,
        iface: &str,
        props: Vec<(DbusValue, DbusValue)>,
    ) -> (DbusValue, DbusValue) {
        (
            DbusValue::ObjectPath(path.into()),
            DbusValue::Dict(
                "s".into(),
                "a{sv}".into(),
                vec![(DbusValue::String(iface.into()), dict_sv(props))],
            ),
        )
    }

    fn dev_info(mac: &str, name: &str, paired: bool, trusted: bool) -> BluezDeviceInfo {
        BluezDeviceInfo {
            path: device_object_path("/org/bluez/hci0", mac).unwrap(),
            address: mac.into(),
            name: name.into(),
            paired,
            bonded: paired,
            trusted,
            connected: false,
        }
    }

    pub(crate) struct MockDbusTransport {
        sasl_done: bool,
        in_buf: Vec<u8>,
        out_buf: VecDeque<u8>,
        disconnected: bool,
        next_serial: u32,
        powered: bool,
        alias: String,
        discoverable: bool,
        discoverable_timeout: u32,
        pairable: bool,
        pairable_timeout: u32,
        discovering: bool,
        agent: Option<(String, String)>,
        default_agent: Option<String>,
        devices: BTreeMap<String, BluezDeviceInfo>,
        no_adapter: bool,
        pub(crate) bluez_absent: bool,
        get_managed_objects_calls: u32,
        fail_powered_busy_times: u32,
        fail_pairable_times: u32,
        fail_discoverable_times: u32,
        fail_connect: bool,
        connect_already_connected: bool,
        agent_replies: Vec<u32>,
        trust_set_calls: u32,
    }

    impl MockDbusTransport {
        fn new(initial: Vec<BluezDeviceInfo>) -> Self {
            Self {
                sasl_done: false,
                in_buf: Vec::new(),
                out_buf: VecDeque::new(),
                disconnected: false,
                next_serial: 100,
                powered: false,
                alias: "BlueZ 5.66".into(),
                discoverable: false,
                discoverable_timeout: 180,
                pairable: true,
                pairable_timeout: 0,
                discovering: false,
                agent: None,
                default_agent: None,
                devices: initial.into_iter().map(|d| (d.path.clone(), d)).collect(),
                no_adapter: false,
                bluez_absent: false,
                get_managed_objects_calls: 0,
                fail_powered_busy_times: 0,
                fail_pairable_times: 0,
                fail_discoverable_times: 0,
                fail_connect: false,
                connect_already_connected: false,
                agent_replies: Vec::new(),
                trust_set_calls: 0,
            }
        }

        fn alloc(&mut self) -> u32 {
            let s = self.next_serial;
            self.next_serial += 1;
            s
        }

        fn push(&mut self, msg: DbusMessage) {
            self.out_buf.extend(encode_message(&msg).unwrap());
        }

        fn reply(&mut self, rs: u32, err: Option<&str>, body: Vec<DbusValue>) {
            let s = self.alloc();
            self.push(DbusMessage::reply(
                s,
                rs,
                Some(":1.42".into()),
                err.map(str::to_string),
                body,
            ));
        }

        fn emit_signal(&mut self, path: &str, iface: &str, member: &str, body: Vec<DbusValue>) {
            let s = self.alloc();
            self.push(DbusMessage {
                msg_type: MSG_SIGNAL,
                serial: s,
                path: Some(path.into()),
                interface: Some(iface.into()),
                member: Some(member.into()),
                body,
                ..DbusMessage::default()
            });
        }

        fn invoke_agent(&mut self, member: &str, body: Vec<DbusValue>) -> u32 {
            let s = self.alloc();
            self.push(DbusMessage::call(
                s,
                ":1.42",
                BLUEZ_AGENT_PATH,
                BLUEZ_IFACE_AGENT,
                member,
                body,
            ));
            s
        }

        fn managed_objects(&self) -> DbusValue {
            if self.no_adapter {
                return DbusValue::Dict("o".into(), "a{sa{sv}}".into(), vec![]);
            }
            let mut objs = vec![obj_entry(
                "/org/bluez/hci0",
                BLUEZ_IFACE_ADAPTER,
                vec![
                    pv("Address", DbusValue::String("02:00:00:00:00:01".into())),
                    pv("Alias", DbusValue::String(self.alias.clone())),
                    pv("Powered", DbusValue::Bool(self.powered)),
                    pv("Discoverable", DbusValue::Bool(self.discoverable)),
                    pv("Pairable", DbusValue::Bool(self.pairable)),
                    pv("UUIDs", DbusValue::Array("s".into(), vec![])),
                ],
            )];
            for d in self.devices.values() {
                objs.push(obj_entry(
                    &d.path,
                    BLUEZ_IFACE_DEVICE,
                    vec![
                        pv("Address", DbusValue::String(d.address.clone())),
                        pv("Name", DbusValue::String(d.name.clone())),
                        pv("Paired", DbusValue::Bool(d.paired)),
                        pv("Trusted", DbusValue::Bool(d.trusted)),
                        pv("Connected", DbusValue::Bool(d.connected)),
                    ],
                ));
            }
            DbusValue::Dict("o".into(), "a{sa{sv}}".into(), objs)
        }

        fn process(&mut self) {
            while let Ok(Some(total)) = peek_message_len(&self.in_buf) {
                let frame: Vec<u8> = self.in_buf.drain(..total).collect();
                let msg = decode_message(&frame).expect("valid client dbus frame");
                if msg.msg_type == MSG_METHOD_RETURN {
                    if let Some(rs) = msg.reply_serial {
                        self.agent_replies.push(rs);
                    }
                    continue;
                }
                if msg.msg_type != MSG_METHOD_CALL {
                    continue;
                }
                let iface = msg.interface.as_deref().unwrap_or("");
                let member = msg.member.as_deref().unwrap_or("");
                let path = msg.path.as_deref().unwrap_or("");
                match (iface, member) {
                    (DBUS_SERVICE, "Hello") => {
                        self.reply(msg.serial, None, vec![DbusValue::String(":1.42".into())]);
                    }
                    (DBUS_SERVICE, "AddMatch") => self.reply(msg.serial, None, vec![]),
                    (DBUS_SERVICE, "NameHasOwner") => {
                        let name = msg.body.first().and_then(DbusValue::as_str).unwrap_or("");
                        let owned = name == BLUEZ_SERVICE && !self.bluez_absent;
                        self.reply(msg.serial, None, vec![DbusValue::Bool(owned)]);
                    }
                    (DBUS_IFACE_OBJMGR, "GetManagedObjects") => {
                        self.get_managed_objects_calls += 1;
                        let o = self.managed_objects();
                        self.reply(msg.serial, None, vec![o]);
                    }
                    (BLUEZ_IFACE_AGENT_MGR, "RegisterAgent") => {
                        self.agent = Some((
                            msg.body[0].as_str().unwrap().into(),
                            msg.body[1].as_str().unwrap().into(),
                        ));
                        self.reply(msg.serial, None, vec![]);
                    }
                    (BLUEZ_IFACE_AGENT_MGR, "RequestDefaultAgent") => {
                        self.default_agent = msg.body[0].as_str().map(str::to_string);
                        self.reply(msg.serial, None, vec![]);
                    }
                    (DBUS_IFACE_PROPS, "Set") => {
                        let ti = msg.body[0].as_str().unwrap_or("");
                        let prop = msg.body[1].as_str().unwrap_or("");
                        let val = &msg.body[2];
                        if ti == BLUEZ_IFACE_ADAPTER {
                            match prop {
                                "Powered" => {
                                    let want = val.as_bool().unwrap();
                                    if want && self.fail_powered_busy_times > 0 {
                                        self.fail_powered_busy_times -= 1;
                                        self.reply(
                                            msg.serial,
                                            Some("org.bluez.Error.Busy"),
                                            vec![DbusValue::String("".into())],
                                        );
                                        continue;
                                    }
                                    self.powered = want;
                                }
                                "Alias" => self.alias = val.as_str().unwrap().into(),
                                "Pairable" => {
                                    let want = val.as_bool().unwrap();
                                    if want && self.fail_pairable_times > 0 {
                                        self.fail_pairable_times -= 1;
                                        self.reply(
                                            msg.serial,
                                            Some("org.bluez.Error.Busy"),
                                            vec![DbusValue::String("Adapter busy".into())],
                                        );
                                        continue;
                                    }
                                    self.pairable = want;
                                }
                                "PairableTimeout" => {
                                    self.pairable_timeout = val.as_u32().unwrap();
                                }
                                "DiscoverableTimeout" => {
                                    self.discoverable_timeout = val.as_u32().unwrap();
                                }
                                "Discoverable" => {
                                    let want = val.as_bool().unwrap();
                                    if want && self.fail_discoverable_times > 0 {
                                        self.fail_discoverable_times -= 1;
                                        self.reply(
                                            msg.serial,
                                            Some("org.bluez.Error.Failed"),
                                            vec![DbusValue::String(
                                                "Invalid Parameters (0x0d)".into(),
                                            )],
                                        );
                                        continue;
                                    }
                                    self.discoverable = want;
                                }
                                _ => {}
                            }
                        } else if ti == BLUEZ_IFACE_DEVICE && prop == "Trusted" {
                            let val_b = val.as_bool().unwrap();
                            self.trust_set_calls += 1;
                            if let Some(d) = self.devices.get_mut(path) {
                                d.trusted = val_b;
                            } else {
                                self.devices.insert(
                                    path.into(),
                                    BluezDeviceInfo {
                                        path: path.into(),
                                        address: mac_from_device_path(path).unwrap_or_default(),
                                        name: "Bluetooth Device".into(),
                                        paired: false,
                                        bonded: true,
                                        trusted: val_b,
                                        connected: false,
                                    },
                                );
                            }
                        }
                        self.reply(msg.serial, None, vec![]);
                    }
                    (BLUEZ_IFACE_ADAPTER, "StartDiscovery") => {
                        self.discovering = true;
                        self.reply(msg.serial, None, vec![]);
                    }
                    (BLUEZ_IFACE_ADAPTER, "StopDiscovery") => {
                        self.discovering = false;
                        self.reply(msg.serial, None, vec![]);
                    }
                    (BLUEZ_IFACE_ADAPTER, "RemoveDevice") => {
                        let target = msg.body[0].as_str().unwrap().to_string();
                        self.devices.remove(&target);
                        self.reply(msg.serial, None, vec![]);
                        self.emit_signal(
                            "/",
                            DBUS_IFACE_OBJMGR,
                            "InterfacesRemoved",
                            vec![
                                DbusValue::ObjectPath(target),
                                DbusValue::Array(
                                    "s".into(),
                                    vec![DbusValue::String(BLUEZ_IFACE_DEVICE.into())],
                                ),
                            ],
                        );
                    }
                    (BLUEZ_IFACE_DEVICE, "Connect") | (BLUEZ_IFACE_DEVICE, "Disconnect") => {
                        let conn = member == "Connect";
                        if conn && self.connect_already_connected {
                            self.reply(
                                msg.serial,
                                Some("org.bluez.Error.AlreadyConnected"),
                                vec![DbusValue::String("Already Connected".into())],
                            );
                            continue;
                        }
                        if conn && self.fail_connect {
                            self.reply(
                                msg.serial,
                                Some("org.bluez.Error.Failed"),
                                vec![DbusValue::String("Host is down".into())],
                            );
                            continue;
                        }
                        if let Some(d) = self.devices.get_mut(path) {
                            d.connected = conn;
                        }
                        self.reply(msg.serial, None, vec![]);
                        self.emit_signal(
                            path,
                            DBUS_IFACE_PROPS,
                            "PropertiesChanged",
                            vec![
                                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                                dict_sv(vec![pv("Connected", DbusValue::Bool(conn))]),
                                DbusValue::Array("s".into(), vec![]),
                            ],
                        );
                    }
                    (BLUEZ_IFACE_DEVICE, "Pair") => {
                        if let Some(d) = self.devices.get_mut(path) {
                            d.paired = true;
                        }
                        self.reply(msg.serial, None, vec![]);
                    }
                    _ => self.reply(
                        msg.serial,
                        Some("org.freedesktop.DBus.Error.UnknownMethod"),
                        vec![DbusValue::String(member.into())],
                    ),
                }
            }
        }
    }

    impl DbusTransport for MockDbusTransport {
        fn write_all_bytes(&mut self, data: &[u8]) -> Result<(), DbusError> {
            if self.disconnected {
                return Err(DbusError::Disconnected);
            }
            self.in_buf.extend_from_slice(data);
            if !self.sasl_done {
                while let Some(pos) = self.in_buf.windows(2).position(|w| w == b"\r\n") {
                    let line = String::from_utf8_lossy(&self.in_buf[..pos]).to_string();
                    self.in_buf.drain(..pos + 2);
                    if line.contains("AUTH EXTERNAL") {
                        self.out_buf
                            .extend(b"OK 0123456789abcdef0123456789abcdef\r\n");
                    } else if line == "BEGIN" {
                        self.sasl_done = true;
                        break;
                    }
                }
            }
            if self.sasl_done {
                self.process();
            }
            Ok(())
        }

        fn read_nonblocking(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.out_buf.is_empty() {
                return if self.disconnected {
                    Ok(0)
                } else {
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"))
                };
            }
            let n = buf.len().min(self.out_buf.len());
            for slot in &mut buf[..n] {
                *slot = self.out_buf.pop_front().unwrap();
            }
            Ok(n)
        }

        fn read_blocking_timeout(&mut self, buf: &mut [u8], _: Duration) -> io::Result<usize> {
            self.read_nonblocking(buf)
        }
    }

    #[test]
    fn dbus_wire_codec_roundtrips_nested_object_manager_and_empty_containers() {
        let msg = DbusMessage::reply(
            7,
            3,
            Some(":1.4".into()),
            None,
            vec![DbusValue::Dict(
                "o".into(),
                "a{sa{sv}}".into(),
                vec![obj_entry(
                    "/org/bluez/hci0",
                    BLUEZ_IFACE_ADAPTER,
                    vec![
                        pv("EmptyBytes", DbusValue::Array("y".into(), vec![])),
                        pv("EmptyDict", DbusValue::Dict("q".into(), "v".into(), vec![])),
                        pv("Powered", DbusValue::Bool(true)),
                        pv("Class", DbusValue::Uint32(0x2c0408)),
                    ],
                )],
            )],
        );
        let decoded = decode_message(&encode_message(&msg).unwrap()).unwrap();
        assert_eq!(
            (decoded.serial, decoded.reply_serial, decoded.body),
            (7, Some(3), msg.body)
        );
        assert_eq!(
            device_object_path("/org/bluez/hci0", "02:aa:bb:cc:dd:ee").as_deref(),
            Some("/org/bluez/hci0/dev_02_AA_BB_CC_DD_EE")
        );
        assert_eq!(device_object_path("/org/bluez/hci0", "not-a-mac"), None);
        assert_eq!(
            mac_from_device_path("/org/bluez/hci0/dev_02_11_22_33_44_55").as_deref(),
            Some("02:11:22:33:44:55")
        );
    }

    #[test]
    fn dbus_boot_power_on_agent_registration_paired_discovery_and_headless_authorize() {
        let mut client = BluezDbusClient::from_transport(
            MockDbusTransport::new(vec![
                dev_info("02:00:00:00:00:11", "Test Phone A", true, true),
                dev_info("02:00:00:00:00:99", "Unpaired Nearby", false, false),
            ]),
            0,
        )
        .unwrap();
        assert_eq!(client.unique_name(), ":1.42");
        // BlueZ 5.66 main.conf initializes hci0 with Pairable=true and default alias "BlueZ 5.66".
        assert!(client.transport.pairable);
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap() && client.agent_registered());
        assert!(client.transport.powered && client.transport.alias == "Mazda Greenlight");
        assert!(
            !client.transport.pairable && !client.transport.discoverable,
            "bootstrap_bluez must clear Pairable=false and Discoverable=false when idle"
        );
        // Verify zero pre-override "BlueZ 5.66" alias flicker (P2-1) and clean idle adapter state.
        let boot_evs = client.poll().unwrap();
        assert!(!boot_evs
            .iter()
            .any(|e| matches!(e, BluezDbusEvent::AdapterAliasChanged(a) if a == "BlueZ 5.66")));
        assert!(boot_evs.contains(&BluezDbusEvent::AdapterAliasChanged(
            "Mazda Greenlight".into()
        )));
        assert!(boot_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: false,
        }));
        assert_eq!(
            client.transport.agent,
            Some((BLUEZ_AGENT_PATH.into(), BLUEZ_AGENT_CAPABILITY.into()))
        );
        assert_eq!(
            client.transport.default_agent.as_deref(),
            Some(BLUEZ_AGENT_PATH)
        );
        assert_eq!(
            client.paired_devices(),
            vec![BluetoothDevice {
                address: "02:00:00:00:00:11".into(),
                name: "Test Phone A".into(),
                connected: false,
                connecting: false,
            }]
        );

        let new_dev = dev_info("02:00:00:00:00:33", "Test Phone C", false, false);
        client
            .transport_mut()
            .devices
            .insert(new_dev.path.clone(), new_dev.clone());
        let auth_serial = client.transport_mut().invoke_agent(
            "AuthorizeService",
            vec![
                DbusValue::ObjectPath(new_dev.path.clone()),
                DbusValue::String("00000000-deca-fade-deca-deafdecacaff".into()),
            ],
        );
        assert!(client
            .poll()
            .unwrap()
            .contains(&BluezDbusEvent::AgentAuthorized {
                device_path: new_dev.path.clone(),
                uuid: Some("00000000-deca-fade-deca-deafdecacaff".into()),
            }));
        assert!(
            client.transport.agent_replies.contains(&auth_serial)
                && client.transport.devices[&new_dev.path].trusted
        );

        client.pair_device("02:00:00:00:00:33").unwrap();
        assert!(client.transport.devices[&new_dev.path].paired);
        client.start_discovery().unwrap();
        assert!(client.transport.discovering);
        client.stop_discovery().unwrap();
        assert!(!client.transport.discovering);
    }

    #[test]
    fn dbus_multi_phone_switch_forget_connect_failure_and_discoverable_retry() {
        let mut mock = MockDbusTransport::new(vec![
            dev_info("02:00:00:00:00:11", "Test Phone A", true, true),
            dev_info("02:00:00:00:00:22", "Test Phone B", true, true),
        ]);
        mock.fail_discoverable_times = 1;
        let mut client = BluezDbusClient::from_transport(mock, 0).unwrap();
        assert!(client.bootstrap_bluez("Mazda Connect").unwrap());

        client.set_discoverable(true, 120).unwrap();
        assert!(!client.transport.discoverable);
        assert!(client.transport.pairable && client.transport.pairable_timeout == 120);
        client.discoverable_retry_at = Instant::now().checked_sub(Duration::from_millis(1));
        let _ = client.poll().unwrap();
        assert!(client.transport.discoverable && client.transport.discoverable_timeout == 120);
        // Advance past post-start stale-signal grace window before simulating BlueZ's
        // 120 s DiscoverableTimeout expiry while Pairable is still true:
        // poll() must clear Pairable=false and emit atomic (false, false) without leaking Pairable=true!
        client.discoverable_grace_until = Instant::now().checked_sub(Duration::from_millis(1));
        client.transport_mut().discoverable = false;
        client.transport_mut().emit_signal(
            "/org/bluez/hci0",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_ADAPTER.into()),
                dict_sv(vec![pv("Discoverable", DbusValue::Bool(false))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let exp_evs = client.poll().unwrap();
        assert!(
            !client.transport.pairable && !client.transport.discoverable,
            "BlueZ DiscoverableTimeout expiry must clear Pairable=false"
        );
        assert!(exp_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: false,
        }));
        assert!(!exp_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: true,
        }));
        client.set_discoverable(false, 0).unwrap();
        assert!(!client.transport.discoverable && !client.transport.pairable);

        client.connect_device("02:00:00:00:00:11").unwrap();
        let evs = client.poll().unwrap();
        assert!(evs.contains(&BluezDbusEvent::DeviceConnectedChanged {
            address: "02:00:00:00:00:11".into(),
            connected: true,
        }));
        client.disconnect_device("02:00:00:00:00:11").unwrap();
        client.connect_device("02:00:00:00:00:22").unwrap();
        assert!(client
            .poll()
            .unwrap()
            .contains(&BluezDbusEvent::DeviceConnectedChanged {
                address: "02:00:00:00:00:22".into(),
                connected: true,
            }));
        assert!(!client.transport.devices["/org/bluez/hci0/dev_02_00_00_00_00_11"].connected);
        assert!(client.transport.devices["/org/bluez/hci0/dev_02_00_00_00_00_22"].connected);

        // Async Connect failure emits DeviceConnectFailed so UI clears connecting spinner.
        client.transport_mut().fail_connect = true;
        client.connect_device("02:00:00:00:00:11").unwrap();
        let fail_evs = client.poll().unwrap();
        assert!(fail_evs.iter().any(|e| matches!(
            e,
            BluezDbusEvent::DeviceConnectFailed { address, .. } if address == "02:00:00:00:00:11"
        )));

        client.forget_device("02:00:00:00:00:11").unwrap();
        assert_eq!(client.paired_devices().len(), 1);
        assert_eq!(client.paired_devices()[0].address, "02:00:00:00:00:22");
        assert!(!client
            .transport
            .devices
            .contains_key("/org/bluez/hci0/dev_02_00_00_00_00_11"));
        assert!(
            client.forget_device("02:00:00:00:00:11\nremove").is_err()
                && client.connect_device("not-a-mac").is_err()
        );
    }

    #[test]
    fn dbus_disconnect_and_bluetoothd_restart_recovery() {
        let mut client = BluezDbusClient::from_transport(
            MockDbusTransport::new(vec![dev_info(
                "02:00:00:00:00:11",
                "Test Phone A",
                true,
                true,
            )]),
            0,
        )
        .unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());

        client.transport_mut().emit_signal(
            DBUS_PATH,
            DBUS_SERVICE,
            "NameOwnerChanged",
            vec![
                DbusValue::String(BLUEZ_SERVICE.into()),
                DbusValue::String(":1.2".into()),
                DbusValue::String(String::new()),
            ],
        );
        assert!(client
            .poll()
            .unwrap()
            .contains(&BluezDbusEvent::BluezOwnerChanged { online: false }));
        assert!(!client.agent_registered() && client.adapter().is_none());

        client.transport_mut().powered = false;
        client.transport_mut().agent = None;
        client.transport_mut().emit_signal(
            DBUS_PATH,
            DBUS_SERVICE,
            "NameOwnerChanged",
            vec![
                DbusValue::String(BLUEZ_SERVICE.into()),
                DbusValue::String(String::new()),
                DbusValue::String(":1.9".into()),
            ],
        );
        assert!(client
            .poll()
            .unwrap()
            .contains(&BluezDbusEvent::BluezOwnerChanged { online: true }));
        assert!(
            client.bootstrap_bluez("Mazda Greenlight").unwrap()
                && client.agent_registered()
                && client.transport.powered
                && client.transport.alias == "Mazda Greenlight"
        );
        assert_eq!(client.paired_devices().len(), 1);

        client.transport_mut().disconnected = true;
        assert!(client.poll().unwrap_err().is_transport_fatal());
    }

    fn check_real_dbus_daemon_requirement(
        daemon_exists: bool,
        require_env: Option<&str>,
    ) -> Result<bool, &'static str> {
        if daemon_exists {
            return Ok(true);
        }
        if require_env.map(str::trim) == Some("1") {
            return Err(
                "MZD_REQUIRE_REAL_DBUS_TEST=1 is set, but /usr/bin/dbus-daemon is not installed",
            );
        }
        Ok(false)
    }

    #[test]
    fn real_dbus_test_requirement_fails_loud_when_env_enforced() {
        assert_eq!(check_real_dbus_daemon_requirement(true, None), Ok(true));
        assert_eq!(
            check_real_dbus_daemon_requirement(true, Some("1")),
            Ok(true)
        );
        assert_eq!(check_real_dbus_daemon_requirement(false, None), Ok(false));
        assert_eq!(
            check_real_dbus_daemon_requirement(false, Some("0")),
            Ok(false)
        );
        assert!(check_real_dbus_daemon_requirement(false, Some("1")).is_err());
    }

    #[cfg(target_os = "linux")]
    fn require_or_skip_real_dbus_daemon() -> bool {
        let req = std::env::var("MZD_REQUIRE_REAL_DBUS_TEST").ok();
        match check_real_dbus_daemon_requirement(
            Path::new("/usr/bin/dbus-daemon").exists(),
            req.as_deref(),
        ) {
            Ok(true) => true,
            Ok(false) => {
                eprintln!(
                    "SKIP: /usr/bin/dbus-daemon not installed (set MZD_REQUIRE_REAL_DBUS_TEST=1 to fail loud)"
                );
                false
            }
            Err(msg) => panic!("{msg}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dbus_live_daemon_wire_interop_when_installed() {
        if !require_or_skip_real_dbus_daemon() {
            return;
        }
        struct ChildGuard(Option<std::process::Child>, std::path::PathBuf);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let _ = std::fs::remove_file(&self.1);
            }
        }
        let sock = std::env::temp_dir().join(format!("mzd_dbus_wire_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let child = std::process::Command::new("/usr/bin/dbus-daemon")
            .args([
                "--session",
                &format!("--address=unix:path={}", sock.display()),
                "--nofork",
                "--nopidfile",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        let mut guard = ChildGuard(Some(child), sock.clone());
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let transport = UnixDbusTransport::connect_path(&sock).expect("connect real dbus-daemon");
        let mut client = BluezDbusClient::from_transport(transport, unsafe { libc::geteuid() })
            .expect("SASL EXTERNAL + Hello + 5x AddMatch against real dbus-daemon");
        assert!(
            client.unique_name().starts_with(":1."),
            "unique={}",
            client.unique_name()
        );
        let names = client
            .call_sync(DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE, "ListNames", vec![])
            .expect("ListNames against real dbus-daemon");
        assert!(names[0]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(DBUS_SERVICE)));
        let err = client.refresh_managed_objects().unwrap_err();
        assert!(
            matches!(err, DbusError::Remote { .. }),
            "expected real D-Bus Remote error, got {err:?}"
        );
        if let Some(mut c) = guard.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        assert!(client.poll().unwrap_err().is_transport_fatal());
    }

    #[test]
    fn dbus_inbound_bonded_trusts_and_autocloses_pairing_without_waiting_for_sdp() {
        let existing = dev_info("02:00:00:00:00:11", "Test Phone A", true, true);
        let mut client =
            BluezDbusClient::from_transport(MockDbusTransport::new(vec![existing.clone()]), 0)
                .unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let _ = client.poll().unwrap();

        // Open 120 s pairing window.
        client.set_discoverable(true, 120).unwrap();
        let _ = client.poll().unwrap();
        assert!(client.transport.discoverable && client.transport.pairable);

        // An already-paired phone reconnecting must NOT close the active pairing window.
        client.transport_mut().emit_signal(
            &existing.path,
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv("Connected", DbusValue::Bool(true))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let reconn_evs = client.poll().unwrap();
        assert!(
            reconn_evs.contains(&BluezDbusEvent::DeviceConnectedChanged {
                address: "02:00:00:00:00:11".into(),
                connected: true,
            })
        );
        assert!(
            client.transport.discoverable && client.transport.pairable,
            "existing paired device reconnecting must not close pairing window"
        );
        assert_eq!(client.transport.trust_set_calls, 0);

        // New phone arrives via InterfacesAdded (Paired=false, Bonded=false, Connected=true).
        let new_path = "/org/bluez/hci0/dev_02_00_00_00_00_17";
        client.transport_mut().emit_signal(
            "/",
            DBUS_IFACE_OBJMGR,
            "InterfacesAdded",
            vec![
                DbusValue::ObjectPath(new_path.into()),
                DbusValue::Dict(
                    "s".into(),
                    "a{sv}".into(),
                    vec![(
                        DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                        dict_sv(vec![
                            pv("Address", DbusValue::String("02:00:00:00:00:17".into())),
                            pv("Name", DbusValue::String("Test Phone B".into())),
                            pv("Paired", DbusValue::Bool(false)),
                            pv("Bonded", DbusValue::Bool(false)),
                            pv("Trusted", DbusValue::Bool(false)),
                            pv("Connected", DbusValue::Bool(true)),
                        ]),
                    )],
                ),
            ],
        );
        let _ = client.poll().unwrap();
        assert!(client.transport.discoverable && client.transport.pairable);
        assert_eq!(client.paired_devices().len(), 1);

        // BlueZ 5.66 `new_link_key_callback()` emits PropertiesChanged("Bonded": true) immediately
        // while deferring "Paired" behind `dev->pending_paired = true` until reverse SDP resolves.
        client.transport_mut().emit_signal(
            new_path,
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv("Bonded", DbusValue::Bool(true))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let pair_evs = client.poll().unwrap();
        assert_eq!(client.transport.trust_set_calls, 1);
        assert!(
            client.transport.devices[new_path].trusted,
            "newly bonded phone must be trusted immediately"
        );
        assert!(
            client.transport.discoverable && client.transport.pairable,
            "bare Bonded=true must NOT prematurely slam Discoverable=false before iAP2/CarPlay connects"
        );
        assert!(
            pair_evs.iter().any(|e| {
                matches!(
                    e,
                    BluezDbusEvent::PairedDevicesChanged(devs)
                        if devs.iter().any(|d| d.address == "02:00:00:00:00:17")
                )
            }),
            "PairedDevicesChanged must be emitted immediately on Bonded=true: {pair_evs:?}"
        );
        assert!(
            !pair_evs.contains(&BluezDbusEvent::AdapterStateChanged {
                discoverable: false,
                pairable: false,
            }),
            "must not emit closed AdapterStateChanged on bare Bonded=true: {pair_evs:?}"
        );
        // Explicit Guest cancel after handoff closes Discoverable/Pairable cleanly.
        client.set_discoverable(false, 0).unwrap();
        let close_evs = client.poll().unwrap();
        assert!(!client.transport.discoverable && !client.transport.pairable);
        assert!(close_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: false,
        }));

        // Late BlueZ reverse-SDP PropertiesChanged("Paired": true) must be a clean no-op
        // (zero duplicate Trusted=true RPCs and zero duplicate events).
        client.transport_mut().emit_signal(
            new_path,
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv("Paired", DbusValue::Bool(true))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let late_evs = client.poll().unwrap();
        assert!(
            late_evs.is_empty(),
            "late Paired=true must not duplicate: {late_evs:?}"
        );
        assert_eq!(client.transport.trust_set_calls, 1);

        // Non-BlueZ path signals are ignored cleanly even without `sender='org.bluez'` in AddMatch.
        client.transport_mut().emit_signal(
            "/org/other/service",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                dict_sv(vec![pv("Bonded", DbusValue::Bool(true))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        assert!(client.poll().unwrap().is_empty());
        assert_eq!(client.paired_devices().len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dbus_two_client_boot_order_bonded_and_paired_handoff() {
        if !require_or_skip_real_dbus_daemon() {
            return;
        }
        struct ChildGuard(Option<std::process::Child>, std::path::PathBuf);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let _ = std::fs::remove_file(&self.1);
            }
        }
        let sock =
            std::env::temp_dir().join(format!("mzd_dbus_two_client_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let child = std::process::Command::new("/usr/bin/dbus-daemon")
            .args([
                "--session",
                &format!("--address=unix:path={}", sock.display()),
                "--nofork",
                "--nopidfile",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        let _guard = ChildGuard(Some(child), sock.clone());
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // 1. Client 1 (BluezDbusClient) connects FIRST — BEFORE `org.bluez` exists — and probes
        //    GetManagedObjects twice while bluetoothd is still starting (exact CMU boot order).
        let uid = unsafe { libc::geteuid() };
        let t1 = UnixDbusTransport::connect_path(&sock).expect("client1 connect");
        let mut client = BluezDbusClient::from_transport(t1, uid).expect("client1 init");
        for _ in 0..2 {
            assert!(matches!(
                client.refresh_managed_objects(),
                Err(DbusError::Remote { .. })
            ));
        }

        // 2. Client 2 (mock BlueZ 5.66) connects SECOND and claims `org.bluez`.
        let sock2 = sock.clone();
        let (stage_tx, stage_rx) = std::sync::mpsc::channel::<&'static str>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<&'static str>();

        let server_thread = std::thread::spawn(move || {
            let mut t2 = UnixDbusTransport::connect_path(&sock2).expect("mock bluez connect");
            sasl_auth_external(&mut t2, uid).expect("mock bluez sasl");
            let mut serial = 1u32;
            let mut rx = Vec::new();
            let mut next_s = || {
                let s = serial;
                serial += 1;
                s
            };
            let send_msg = |t: &mut UnixDbusTransport, msg: &DbusMessage| {
                let bytes = encode_message(msg).expect("encode");
                t.write_all_bytes(&bytes).expect("write");
            };
            let read_one = |t: &mut UnixDbusTransport,
                            buf: &mut Vec<u8>,
                            timeout: Duration|
             -> Option<DbusMessage> {
                let deadline = Instant::now() + timeout;
                loop {
                    if let Ok(Some(len)) = peek_message_len(buf) {
                        let frame: Vec<u8> = buf.drain(..len).collect();
                        return Some(decode_message(&frame).expect("decode server rx"));
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return None;
                    }
                    let mut tmp = [0u8; 4096];
                    match t.read_blocking_timeout(&mut tmp, rem) {
                        Ok(0) => return None,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(_) => return None,
                    }
                }
            };

            let s = next_s();
            send_msg(
                &mut t2,
                &DbusMessage::call(s, DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE, "Hello", vec![]),
            );
            let _ = read_one(&mut t2, &mut rx, Duration::from_secs(2)).expect("hello reply");

            let s = next_s();
            send_msg(
                &mut t2,
                &DbusMessage::call(
                    s,
                    DBUS_SERVICE,
                    DBUS_PATH,
                    DBUS_SERVICE,
                    "RequestName",
                    vec![
                        DbusValue::String(BLUEZ_SERVICE.into()),
                        DbusValue::Uint32(0),
                    ],
                ),
            );
            loop {
                let m = read_one(&mut t2, &mut rx, Duration::from_secs(2)).expect("reqname reply");
                if m.reply_serial == Some(s) {
                    break;
                }
            }
            stage_tx.send("owned").unwrap();

            let dev_path = "/org/bluez/hci0/dev_02_00_00_00_00_17";
            let mut powered = true;
            let mut alias = "BlueZ 5.66".to_string();
            let mut discoverable = false;
            let mut pairable = true;
            let mut trusted = false;
            let mut trust_calls = 0u32;

            loop {
                if let Ok(cmd) = go_rx.try_recv() {
                    if cmd == "emit_bonded" {
                        // Realistic BlueZ 5.66 InterfacesAdded with empty Introspectable &
                        // Properties dicts + full Device1 property types (u, n, as, a{qv}, ay, s).
                        let mut body_w = WireWriter::new();
                        body_w.str(dev_path);
                        body_w
                            .len_prefixed(8, |w| {
                                w.pad(8);
                                w.str("org.freedesktop.DBus.Introspectable");
                                w.len_prefixed(8, |_| Ok(()))?;
                                w.pad(8);
                                w.str(BLUEZ_IFACE_DEVICE);
                                w.len_prefixed(8, |dw| {
                                    dw.pad(8);
                                    dw.str("Address");
                                    dw.sig("s");
                                    dw.str("02:00:00:00:00:17");
                                    dw.pad(8);
                                    dw.str("Name");
                                    dw.sig("s");
                                    dw.str("Test Phone");
                                    dw.pad(8);
                                    dw.str("Alias");
                                    dw.sig("s");
                                    dw.str("Test Phone");
                                    dw.pad(8);
                                    dw.str("Class");
                                    dw.sig("u");
                                    dw.u32(0x7a020c);
                                    dw.pad(8);
                                    dw.str("RSSI");
                                    dw.sig("n");
                                    dw.pad(2);
                                    dw.buf.extend_from_slice(&(-52i16).to_le_bytes());
                                    dw.pad(8);
                                    dw.str("Paired");
                                    dw.sig("b");
                                    dw.u32(0);
                                    dw.pad(8);
                                    dw.str("Bonded");
                                    dw.sig("b");
                                    dw.u32(0);
                                    dw.pad(8);
                                    dw.str("Trusted");
                                    dw.sig("b");
                                    dw.u32(0);
                                    dw.pad(8);
                                    dw.str("Connected");
                                    dw.sig("b");
                                    dw.u32(1);
                                    dw.pad(8);
                                    dw.str("UUIDs");
                                    dw.sig("as");
                                    dw.value(&DbusValue::Array(
                                        "s".into(),
                                        vec![DbusValue::String(
                                            "0000110e-0000-1000-8000-00805f9b34fb".into(),
                                        )],
                                    ))?;
                                    dw.pad(8);
                                    dw.str("ManufacturerData");
                                    dw.sig("a{qv}");
                                    dw.len_prefixed(8, |mw| {
                                        mw.pad(8);
                                        mw.buf.extend_from_slice(&0x004cu16.to_le_bytes());
                                        mw.sig("ay");
                                        mw.len_prefixed(1, |ay| {
                                            ay.buf.extend_from_slice(&[0x01, 0x02, 0x03]);
                                            Ok(())
                                        })
                                    })?;
                                    dw.pad(8);
                                    dw.str("AdvertisingFlags");
                                    dw.sig("ay");
                                    dw.len_prefixed(1, |ay| {
                                        ay.buf.push(0x1a);
                                        Ok(())
                                    })?;
                                    dw.pad(8);
                                    dw.str("Modalias");
                                    dw.sig("s");
                                    dw.str("bluetooth:v004Cp7609d1910");
                                    Ok(())
                                })?;
                                w.pad(8);
                                w.str(DBUS_IFACE_PROPS);
                                w.len_prefixed(8, |_| Ok(()))
                            })
                            .unwrap();
                        let s1 = next_s();
                        let mut hdr_w = WireWriter::new();
                        hdr_w.buf.extend_from_slice(&[b'l', MSG_SIGNAL, 0, 1]);
                        hdr_w.u32(body_w.buf.len() as u32);
                        hdr_w.u32(s1);
                        hdr_w
                            .len_prefixed(8, |w| {
                                w.hdr(HDR_PATH, &DbusValue::ObjectPath("/".into()))?;
                                w.hdr(HDR_INTERFACE, &DbusValue::String(DBUS_IFACE_OBJMGR.into()))?;
                                w.hdr(HDR_MEMBER, &DbusValue::String("InterfacesAdded".into()))?;
                                w.hdr(HDR_SIGNATURE, &DbusValue::Signature("oa{sa{sv}}".into()))?;
                                Ok(())
                            })
                            .unwrap();
                        hdr_w.pad(8);
                        hdr_w.buf.extend_from_slice(&body_w.buf);
                        t2.write_all_bytes(&hdr_w.buf).unwrap();

                        // Exact BlueZ 5.66 `new_link_key_callback`: emits `Bonded=true` ONLY
                        // while withholding `Paired=true` behind `dev->pending_paired = true`.
                        let s2 = next_s();
                        send_msg(
                            &mut t2,
                            &DbusMessage {
                                msg_type: MSG_SIGNAL,
                                serial: s2,
                                path: Some(dev_path.into()),
                                interface: Some(DBUS_IFACE_PROPS.into()),
                                member: Some("PropertiesChanged".into()),
                                body: vec![
                                    DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                                    dict_sv(vec![pv("Bonded", DbusValue::Bool(true))]),
                                    DbusValue::Array("s".into(), vec![]),
                                ],
                                ..DbusMessage::default()
                            },
                        );
                        stage_tx.send("emitted_bonded").unwrap();
                    } else if cmd == "emit_late_paired" {
                        let s3 = next_s();
                        send_msg(
                            &mut t2,
                            &DbusMessage {
                                msg_type: MSG_SIGNAL,
                                serial: s3,
                                path: Some(dev_path.into()),
                                interface: Some(DBUS_IFACE_PROPS.into()),
                                member: Some("PropertiesChanged".into()),
                                body: vec![
                                    DbusValue::String(BLUEZ_IFACE_DEVICE.into()),
                                    dict_sv(vec![pv("Paired", DbusValue::Bool(true))]),
                                    DbusValue::Array("s".into(), vec![]),
                                ],
                                ..DbusMessage::default()
                            },
                        );
                        stage_tx.send("emitted_late_paired").unwrap();
                    } else if cmd == "stop" {
                        break;
                    }
                }
                if let Some(m) = read_one(&mut t2, &mut rx, Duration::from_millis(10)) {
                    if m.msg_type != MSG_METHOD_CALL {
                        continue;
                    }
                    let iface = m.interface.as_deref().unwrap_or("");
                    let member = m.member.as_deref().unwrap_or("");
                    let s = next_s();
                    match (iface, member) {
                        (DBUS_IFACE_OBJMGR, "GetManagedObjects") => {
                            let objs = DbusValue::Dict(
                                "o".into(),
                                "a{sa{sv}}".into(),
                                vec![obj_entry(
                                    "/org/bluez/hci0",
                                    BLUEZ_IFACE_ADAPTER,
                                    vec![
                                        pv(
                                            "Address",
                                            DbusValue::String("02:00:00:00:00:01".into()),
                                        ),
                                        pv("Alias", DbusValue::String(alias.clone())),
                                        pv("Powered", DbusValue::Bool(powered)),
                                        pv("Discoverable", DbusValue::Bool(discoverable)),
                                        pv("Pairable", DbusValue::Bool(pairable)),
                                    ],
                                )],
                            );
                            send_msg(
                                &mut t2,
                                &DbusMessage::reply(s, m.serial, m.sender, None, vec![objs]),
                            );
                        }
                        (BLUEZ_IFACE_AGENT_MGR, "RegisterAgent")
                        | (BLUEZ_IFACE_AGENT_MGR, "RequestDefaultAgent") => {
                            send_msg(
                                &mut t2,
                                &DbusMessage::reply(s, m.serial, m.sender, None, vec![]),
                            );
                        }
                        (DBUS_IFACE_PROPS, "Set") => {
                            let ti = m.body[0].as_str().unwrap_or("");
                            let prop = m.body[1].as_str().unwrap_or("");
                            let val = &m.body[2];
                            if ti == BLUEZ_IFACE_ADAPTER {
                                match prop {
                                    "Powered" => powered = val.as_bool().unwrap_or(powered),
                                    "Alias" => alias = val.as_str().unwrap_or(&alias).into(),
                                    "Discoverable" => {
                                        discoverable = val.as_bool().unwrap_or(discoverable);
                                    }
                                    "Pairable" => pairable = val.as_bool().unwrap_or(pairable),
                                    _ => {}
                                }
                            } else if ti == BLUEZ_IFACE_DEVICE && prop == "Trusted" {
                                trusted = val.as_bool().unwrap_or(false);
                                trust_calls += 1;
                            }
                            send_msg(
                                &mut t2,
                                &DbusMessage::reply(s, m.serial, m.sender, None, vec![]),
                            );
                        }
                        _ => {
                            send_msg(
                                &mut t2,
                                &DbusMessage::reply(
                                    s,
                                    m.serial,
                                    m.sender,
                                    Some("org.freedesktop.DBus.Error.UnknownMethod".into()),
                                    vec![],
                                ),
                            );
                        }
                    }
                }
            }
            (trusted, trust_calls, discoverable, pairable)
        });

        assert_eq!(
            stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "owned"
        );
        let mut saw_online = false;
        for _ in 0..30 {
            let evs = client.poll().expect("poll owner");
            if evs.contains(&BluezDbusEvent::BluezOwnerChanged { online: true }) {
                saw_online = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_online, "expected BluezOwnerChanged online=true");

        assert!(client
            .bootstrap_bluez("Mazda Greenlight")
            .expect("bootstrap"));
        let _ = client.poll().expect("poll after bootstrap");
        client
            .set_discoverable(true, 120)
            .expect("set_discoverable");
        let _ = client.poll().expect("poll after set_discoverable");

        go_tx.send("emit_bonded").unwrap();
        assert_eq!(
            stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "emitted_bonded"
        );

        let mut all_evs = Vec::new();
        for _ in 0..30 {
            all_evs.extend(client.poll().expect("poll bonded"));
            let has_dev = all_evs.iter().any(|e| {
                matches!(
                    e,
                    BluezDbusEvent::PairedDevicesChanged(devs)
                        if devs.iter().any(|d| d.address == "02:00:00:00:00:17")
                )
            });
            if has_dev {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Late `Paired=true` after reverse SDP must be a clean no-op.
        go_tx.send("emit_late_paired").unwrap();
        assert_eq!(
            stage_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "emitted_late_paired"
        );
        let mut late_evs = Vec::new();
        for _ in 0..10 {
            late_evs.extend(client.poll().expect("poll late paired"));
            std::thread::sleep(Duration::from_millis(10));
        }

        go_tx.send("stop").unwrap();
        let (trusted, trust_calls, discoverable, pairable) = server_thread.join().unwrap();

        assert_eq!(client.paired_devices().len(), 1);
        assert_eq!(client.paired_devices()[0].address, "02:00:00:00:00:17");
        assert!(
            trusted && trust_calls == 1,
            "trusted={trusted} calls={trust_calls}"
        );
        assert!(
            discoverable && pairable,
            "bare Bonded=true must keep pairing open until Guest cancels: discoverable={discoverable} pairable={pairable}"
        );
        assert!(
            !all_evs.contains(&BluezDbusEvent::AdapterStateChanged {
                discoverable: false,
                pairable: false,
            }),
            "must not auto-close on bare Bonded=true: {all_evs:?}"
        );
        assert!(
            late_evs.is_empty(),
            "late Paired=true emitted duplicates: {late_evs:?}"
        );
    }

    #[test]
    fn dbus_bootstrap_retries_transient_busy_on_powered_cleanly() {
        let mut mock = MockDbusTransport::new(vec![]);
        mock.fail_powered_busy_times = 2;
        let mut client = BluezDbusClient::from_transport(mock, 0).unwrap();
        assert!(
            client.bootstrap_bluez("Mazda Greenlight").unwrap(),
            "bootstrap must retry transient org.bluez.Error.Busy on Powered=true cleanly"
        );
        assert!(client.transport.powered);
        assert_eq!(client.transport.alias, "Mazda Greenlight");
        assert!(!client.transport.discoverable && !client.transport.pairable);
    }

    #[test]
    fn dbus_set_discoverable_asserts_powered_and_ignores_stale_discoverable_false_during_grace() {
        let mut client =
            BluezDbusClient::from_transport(MockDbusTransport::new(vec![]), 0).unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let _ = client.poll().unwrap();

        // Simulate adapter powered off externally before StartPairing.
        client.transport_mut().powered = false;
        if let Some(ref mut a) = client.adapter {
            a.powered = false;
        }
        let gen_before = client.pairing_cmd_gen();
        client.set_discoverable(true, 120).unwrap();
        assert_eq!(client.pairing_cmd_gen(), gen_before + 1);
        assert!(
            client.transport.powered && client.transport.pairable && client.transport.discoverable,
            "set_discoverable(true) must assert Powered=true -> Pairable=true -> Discoverable=true"
        );
        let confirm_evs = client.poll().unwrap();
        assert!(confirm_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: true,
            pairable: true,
        }));

        // Inject a stale pre-command PropertiesChanged(Discoverable=false) (e.g. from ClearAll)
        // immediately after StartPairing: MUST NOT trip pending_clear_pairable or kill pairing!
        client.transport_mut().emit_signal(
            "/org/bluez/hci0",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_ADAPTER.into()),
                dict_sv(vec![pv("Discoverable", DbusValue::Bool(false))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let stale_evs = client.poll().unwrap();
        assert!(
            client.transport.discoverable && client.transport.pairable,
            "stale Discoverable=false during grace must NOT clear Pairable or kill pairing"
        );
        assert!(
            !stale_evs.contains(&BluezDbusEvent::AdapterStateChanged {
                discoverable: false,
                pairable: false,
            }),
            "stale signal must not emit closed adapter state: {stale_evs:?}"
        );
    }

    #[test]
    fn dbus_set_discoverable_exhausted_retries_and_missing_adapter_emit_fault() {
        // Case A: Discoverable=true fails persistently -> retries bounded then emits DiscoverableFailed.
        let mut mock = MockDbusTransport::new(vec![]);
        mock.fail_discoverable_times = 10;
        let mut client = BluezDbusClient::from_transport(mock, 0).unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let _ = client.poll().unwrap();

        client.set_discoverable(true, 120).unwrap();
        let mut all_evs = client.poll().unwrap();
        for _ in 0..DISCOVERABLE_MAX_RETRIES {
            client.discoverable_retry_at = Instant::now().checked_sub(Duration::from_millis(1));
            all_evs.extend(client.poll().unwrap());
        }
        assert!(
            !all_evs.contains(&BluezDbusEvent::AdapterStateChanged {
                discoverable: true,
                pairable: true,
            }),
            "must NEVER emit confirmed discoverable=true when BlueZ fails"
        );
        assert!(
            all_evs
                .iter()
                .any(|e| matches!(e, BluezDbusEvent::DiscoverableFailed(_))),
            "must emit DiscoverableFailed after bounded retries: {all_evs:?}"
        );
        assert!(!client.transport.pairable && !client.transport.discoverable);

        // Case B: Missing adapter (`hci0` never appeared, exact Walk-Up #4 boot-002) -> emits DiscoverableFailed.
        let mut no_hci = MockDbusTransport::new(vec![]);
        no_hci.no_adapter = true;
        let mut client2 = BluezDbusClient::from_transport(no_hci, 0).unwrap();
        assert!(!client2.bootstrap_bluez("Mazda Greenlight").unwrap());
        client2.set_discoverable(true, 120).unwrap();
        let mut no_hci_evs = client2.poll().unwrap();
        for _ in 0..DISCOVERABLE_MAX_RETRIES {
            client2.discoverable_retry_at = Instant::now().checked_sub(Duration::from_millis(1));
            no_hci_evs.extend(client2.poll().unwrap());
        }
        assert!(
            no_hci_evs
                .iter()
                .any(|e| matches!(e, BluezDbusEvent::DiscoverableFailed(r) if r.contains("no bluez adapter"))),
            "missing hci0 must emit DiscoverableFailed: {no_hci_evs:?}"
        );
    }

    #[test]
    fn dbus_same_phone_repair_agent_authorized_and_already_connected_handling() {
        let existing = dev_info("02:00:00:00:00:55", "Test Phone", true, false);
        let mut client =
            BluezDbusClient::from_transport(MockDbusTransport::new(vec![existing.clone()]), 0)
                .unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let _ = client.poll().unwrap();

        client.set_discoverable(true, 120).unwrap();
        let _ = client.poll().unwrap();

        // Same-phone re-pairing via JustWorksRepairing invokes Agent1.RequestConfirmation on an
        // ALREADY-known MAC -> emits AgentAuthorized, trusts device, keeps pairing open.
        let auth_serial = client.transport_mut().invoke_agent(
            "RequestConfirmation",
            vec![
                DbusValue::ObjectPath(existing.path.clone()),
                DbusValue::Uint32(123456),
            ],
        );
        let auth_evs = client.poll().unwrap();
        assert!(client.transport.agent_replies.contains(&auth_serial));
        assert!(client.transport.devices[&existing.path].trusted);
        assert!(auth_evs.contains(&BluezDbusEvent::AgentAuthorized {
            device_path: existing.path.clone(),
            uuid: None,
        }));
        assert!(
            client.transport.discoverable && client.transport.pairable,
            "same-phone re-pair auth must keep Discoverable/Pairable open until Guest closes"
        );
        assert_eq!(
            client.device_name_for_path(&existing.path),
            Some("Test Phone")
        );
        assert!(client.is_device_paired_or_bonded(&existing.path));

        // Unbonded device path must report is_device_paired_or_bonded == false so bt_worker
        // never emits DeviceAuthorized mid-SSP before the user accepts pairing on their phone.
        let unbonded = dev_info("02:00:00:00:00:66", "Brand New Phone", false, false);
        client
            .devices
            .insert(unbonded.path.clone(), unbonded.clone());
        assert!(!client.is_device_paired_or_bonded(&unbonded.path));

        // Async Connect returning org.bluez.Error.AlreadyConnected must report connected=true
        // (NEVER DeviceConnectFailed -> connected=false!).
        client.transport_mut().connect_already_connected = true;
        client.connect_device("02:00:00:00:00:55").unwrap();
        let already_evs = client.poll().unwrap();
        assert!(
            already_evs.contains(&BluezDbusEvent::DeviceConnectedChanged {
                address: "02:00:00:00:00:55".into(),
                connected: true,
            }),
            "AlreadyConnected must emit DeviceConnectedChanged(true): {already_evs:?}"
        );
        assert!(
            !already_evs
                .iter()
                .any(|e| matches!(e, BluezDbusEvent::DeviceConnectFailed { .. })),
            "AlreadyConnected must NEVER emit DeviceConnectFailed: {already_evs:?}"
        );
    }

    #[test]
    fn dbus_pre_bootstrap_pairing_intent_and_simultaneous_expiry_behave_cleanly() {
        let mut client =
            BluezDbusClient::from_transport(MockDbusTransport::new(vec![]), 0).unwrap();
        // Simulate StartPairing arriving BEFORE bootstrap completes, followed by stale Adapter1
        // PropertiesChanged(Discoverable=false, Pairable=true) while bluetoothd AutoEnable settles.
        client.set_initial_pairing_intent(true, 120);
        client.transport_mut().emit_signal(
            "/org/bluez/hci0",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_ADAPTER.into()),
                dict_sv(vec![
                    pv("Powered", DbusValue::Bool(true)),
                    pv("Discoverable", DbusValue::Bool(false)),
                    pv("Pairable", DbusValue::Bool(true)),
                ]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let pre_evs = client.poll().unwrap();
        assert!(
            client.desired_discoverable && !client.pending_clear_pairable,
            "pre-bootstrap stale Discoverable=false must preserve desired_discoverable and not trip pending_clear_pairable"
        );
        assert!(
            !pre_evs.contains(&BluezDbusEvent::AdapterStateChanged {
                discoverable: false,
                pairable: false,
            }),
            "must not emit premature (false, false) while pairing intent is active: {pre_evs:?}"
        );

        // Now bootstrap completes and pairing activates cleanly.
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        client.set_discoverable(true, 120).unwrap();
        let _ = client.poll().unwrap();
        assert!(client.transport.discoverable && client.transport.pairable);

        // Expire grace window and deliver simultaneous Discoverable=false + Pairable=false
        // expiry -> must clear desired_discoverable so a later idle Powered=false does NOT
        // emit a spurious DiscoverableFailed("Bluetooth adapter powered off").
        client.discoverable_grace_until = Instant::now().checked_sub(Duration::from_millis(1));
        client.transport_mut().emit_signal(
            "/org/bluez/hci0",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_ADAPTER.into()),
                dict_sv(vec![
                    pv("Discoverable", DbusValue::Bool(false)),
                    pv("Pairable", DbusValue::Bool(false)),
                ]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let exp_evs = client.poll().unwrap();
        assert!(!client.desired_discoverable);
        assert!(exp_evs.contains(&BluezDbusEvent::AdapterStateChanged {
            discoverable: false,
            pairable: false,
        }));

        client.transport_mut().emit_signal(
            "/org/bluez/hci0",
            DBUS_IFACE_PROPS,
            "PropertiesChanged",
            vec![
                DbusValue::String(BLUEZ_IFACE_ADAPTER.into()),
                dict_sv(vec![pv("Powered", DbusValue::Bool(false))]),
                DbusValue::Array("s".into(), vec![]),
            ],
        );
        let idle_off_evs = client.poll().unwrap();
        assert!(
            !idle_off_evs
                .iter()
                .any(|e| matches!(e, BluezDbusEvent::DiscoverableFailed(_))),
            "idle Powered=false after expiry must not emit spurious DiscoverableFailed: {idle_off_evs:?}"
        );
    }

    #[test]
    fn dbus_bootstrap_skips_get_managed_objects_when_bluez_has_no_owner() {
        let mut mock = MockDbusTransport::new(vec![]);
        mock.bluez_absent = true;
        let mut client = BluezDbusClient::from_transport(mock, 0).unwrap();

        // While `bluetoothd` has not claimed `org.bluez`, `bootstrap_bluez()` MUST return `Ok(false)`
        // without calling `GetManagedObjects` (preventing dbus-daemon activation errors in dbus.log!).
        assert!(!client.bootstrap_bluez("Mazda Greenlight").unwrap());
        assert_eq!(client.transport_mut().get_managed_objects_calls, 0);
        assert!(!client.agent_registered());

        // Once `bluetoothd` claims `org.bluez`, bootstrap completes cleanly on the next call.
        client.transport_mut().bluez_absent = false;
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        assert_eq!(client.transport_mut().get_managed_objects_calls, 1);
        assert!(client.agent_registered());
    }

    #[test]
    fn dbus_adapter_removed_and_owner_offline_do_not_emit_bogus_empty_devices_and_resync_on_return()
    {
        let phone = dev_info("02:00:00:00:00:99", "Driver Phone", true, true);
        let mock = MockDbusTransport::new(vec![phone]);
        let mut client = BluezDbusClient::from_transport(mock, 0).unwrap();
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let boot_evs = client.poll().unwrap();
        assert!(boot_evs.iter().any(|e| matches!(
            e,
            BluezDbusEvent::PairedDevicesChanged(devs)
                if devs.len() == 1 && devs[0].address == "02:00:00:00:00:99"
        )));

        // Removing `org.bluez.Adapter1` emits `AdapterRemoved` and MUST NOT emit a bogus empty
        // `PairedDevicesChanged([])` that could wipe guest paired-phone caches!
        client.transport_mut().emit_signal(
            "/",
            DBUS_IFACE_OBJMGR,
            "InterfacesRemoved",
            vec![
                DbusValue::ObjectPath("/org/bluez/hci0".into()),
                DbusValue::Array(
                    "s".into(),
                    vec![DbusValue::String(BLUEZ_IFACE_ADAPTER.into())],
                ),
            ],
        );
        let rem_evs = client.poll().unwrap();
        assert!(rem_evs.contains(&BluezDbusEvent::AdapterRemoved));
        assert!(
            !rem_evs
                .iter()
                .any(|e| matches!(e, BluezDbusEvent::PairedDevicesChanged(_))),
            "AdapterRemoved must not emit bogus PairedDevicesChanged([]): {rem_evs:?}"
        );
        assert!(client.adapter().is_none());

        // Re-bootstrapping after adapter return MUST re-emit `PairedDevicesChanged` even though the
        // paired device list matches what was emitted prior to removal.
        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let re_evs = client.poll().unwrap();
        assert!(re_evs.iter().any(|e| matches!(
            e,
            BluezDbusEvent::PairedDevicesChanged(devs)
                if devs.len() == 1 && devs[0].address == "02:00:00:00:00:99"
        )));

        // Same guarantee across `BluezOwnerChanged { online: false -> true }`:
        client.transport_mut().emit_signal(
            DBUS_PATH,
            DBUS_SERVICE,
            "NameOwnerChanged",
            vec![
                DbusValue::String(BLUEZ_SERVICE.into()),
                DbusValue::String(":1.9".into()),
                DbusValue::String("".into()),
            ],
        );
        let off_evs = client.poll().unwrap();
        assert!(off_evs.contains(&BluezDbusEvent::BluezOwnerChanged { online: false }));
        assert!(!off_evs
            .iter()
            .any(|e| matches!(e, BluezDbusEvent::PairedDevicesChanged(_))));

        assert!(client.bootstrap_bluez("Mazda Greenlight").unwrap());
        let re2_evs = client.poll().unwrap();
        assert!(re2_evs.iter().any(|e| matches!(
            e,
            BluezDbusEvent::PairedDevicesChanged(devs)
                if devs.len() == 1 && devs[0].address == "02:00:00:00:00:99"
        )));
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mock_client_for_worker_test(
        paired: &[(&str, &str)],
        bluez_absent: bool,
    ) -> BluezDbusClient<MockDbusTransport> {
        let initial = paired
            .iter()
            .map(|(mac, name)| dev_info(mac, name, true, true))
            .collect();
        let mut mock = MockDbusTransport::new(initial);
        mock.bluez_absent = bluez_absent;
        BluezDbusClient::from_transport(mock, 0).unwrap()
    }
}
