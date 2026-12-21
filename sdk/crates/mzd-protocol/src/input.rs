// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/input.sock` — 16-byte zero-allocation binary input stream (`< 5 us`, zero JSON).
//!
//! Uses `AF_UNIX` `SOCK_SEQPACKET` on Linux (CMU + `mzd-vm`) and transparently frames the
//! identical 16-byte fixed C-ABI struct over `AF_UNIX` `SOCK_STREAM` on macOS dev/sim.

use std::io;
use std::mem::{offset_of, size_of};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;

pub const INPUT_FLAG_SIM: u8 = 1 << 0;
pub const INPUT_FLAG_REPEAT: u8 = 1 << 1;
/// Factual observation bit: Layer 1 woke a dimmed/off display on this input event.
/// Guests decide policy (e.g. ignore first wake tap or act on it directly).
pub const INPUT_FLAG_WAKE_CONSUMED: u8 = 1 << 2;
pub const INPUT_FLAG_REVERSE_ACTIVE: u8 = 1 << 3;
pub const INPUT_FLAG_STEALTH_DARK: u8 = 1 << 4;
// Bit 5 is reserved (retired `INPUT_FLAG_L1_CONSUMED` in v0.4.0: Layer 1 consumes hardware
// volume/mute controls below the API and never emits them on `/run/mzd/input.sock`).

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputKind {
    Rotary = 1,
    Button = 2,
    Touch = 3,
}

impl TryFrom<u8> for InputKind {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            1 => Ok(Self::Rotary),
            2 => Ok(Self::Button),
            3 => Ok(Self::Touch),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RotaryId {
    Commander = 0,
    /// Hardware volume knob (used internally by Layer-1 hardware adapters & `SimInject::Input`;
    /// consumed by Layer 1 into `state.shm` + `EvtAudio` + `EvtVolumeUi`, NEVER emitted on
    /// `/run/mzd/input.sock`).
    Volume = 1,
}

impl TryFrom<u8> for RotaryId {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Commander),
            1 => Ok(Self::Volume),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CarKey {
    Nav = 0,
    Home = 1,
    Music = 2,
    Back = 3,
    Favorites = 4,
    CommanderPush = 5,
    CommanderUp = 6,
    CommanderDown = 7,
    CommanderLeft = 8,
    CommanderRight = 9,
    /// Steering-wheel Vol+ (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolUp = 10,
    /// Steering-wheel Vol- (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcVolDown = 11,
    /// Steering-wheel / console volume-knob Mute (Layer-1 consumed into `state.shm` + `EvtVolumeUi`; internal / `SimInject` only, never emitted on `input.sock`).
    SwcMute = 12,
    SwcTrackNext = 13,
    SwcTrackPrev = 14,
    SwcVoice = 15,
    SwcCallAnswer = 16,
    SwcCallHangup = 17,
}

impl TryFrom<u8> for CarKey {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Nav),
            1 => Ok(Self::Home),
            2 => Ok(Self::Music),
            3 => Ok(Self::Back),
            4 => Ok(Self::Favorites),
            5 => Ok(Self::CommanderPush),
            6 => Ok(Self::CommanderUp),
            7 => Ok(Self::CommanderDown),
            8 => Ok(Self::CommanderLeft),
            9 => Ok(Self::CommanderRight),
            10 => Ok(Self::SwcVolUp),
            11 => Ok(Self::SwcVolDown),
            12 => Ok(Self::SwcMute),
            13 => Ok(Self::SwcTrackNext),
            14 => Ok(Self::SwcTrackPrev),
            15 => Ok(Self::SwcVoice),
            16 => Ok(Self::SwcCallAnswer),
            17 => Ok(Self::SwcCallHangup),
            other => Err(other),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputPhase {
    Up = 0,
    Down = 1,
    Move = 2,
    Cancel = 3,
}

impl TryFrom<u8> for InputPhase {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Up),
            1 => Ok(Self::Down),
            2 => Ok(Self::Move),
            3 => Ok(Self::Cancel),
            other => Err(other),
        }
    }
}

/// Exact 16-byte binary input event (`struct mzd_input_event` in `sdk/include/mzd.h`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MzdInputEvent {
    pub ts_ms: u32,
    pub kind: u8,
    pub code: u8,
    pub phase: u8,
    pub flags: u8,
    pub x: i16,
    pub y: i16,
    pub seq: u32,
}

const _: () = {
    assert!(size_of::<MzdInputEvent>() == 16);
    assert!(offset_of!(MzdInputEvent, ts_ms) == 0);
    assert!(offset_of!(MzdInputEvent, kind) == 4);
    assert!(offset_of!(MzdInputEvent, code) == 5);
    assert!(offset_of!(MzdInputEvent, phase) == 6);
    assert!(offset_of!(MzdInputEvent, flags) == 7);
    assert!(offset_of!(MzdInputEvent, x) == 8);
    assert!(offset_of!(MzdInputEvent, y) == 10);
    assert!(offset_of!(MzdInputEvent, seq) == 12);
};

impl MzdInputEvent {
    pub const WIRE_LEN: usize = 16;

    pub fn rotary(ts_ms: u32, id: RotaryId, delta: i16, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Rotary as u8,
            code: id as u8,
            phase: 0,
            flags: 0,
            x: delta,
            y: 0,
            seq,
        }
    }

    pub fn button(ts_ms: u32, key: CarKey, pressed: bool, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Button as u8,
            code: key as u8,
            phase: if pressed {
                InputPhase::Down as u8
            } else {
                InputPhase::Up as u8
            },
            flags: 0,
            x: 0,
            y: 0,
            seq,
        }
    }

    pub fn touch(ts_ms: u32, slot: u8, phase: InputPhase, x: i16, y: i16, seq: u32) -> Self {
        Self {
            ts_ms,
            kind: InputKind::Touch as u8,
            code: slot.min(3),
            phase: phase as u8,
            flags: 0,
            x,
            y,
            seq,
        }
    }

    /// Returns `true` if this event represents a hardware volume/mute control (`RotaryId::Volume`,
    /// `CarKey::SwcVolUp`, `CarKey::SwcVolDown`, `CarKey::SwcMute`) that Layer 1 consumes below
    /// the API into `state.shm` + `EvtAudio` + `EvtVolumeUi` and NEVER emits on `/run/mzd/input.sock`.
    #[inline]
    pub const fn is_l1_volume_control(&self) -> bool {
        (self.kind == InputKind::Rotary as u8 && self.code == RotaryId::Volume as u8)
            || (self.kind == InputKind::Button as u8
                && (self.code == CarKey::SwcVolUp as u8
                    || self.code == CarKey::SwcVolDown as u8
                    || self.code == CarKey::SwcMute as u8))
    }

    #[inline]
    pub fn to_le_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.ts_ms.to_le_bytes());
        out[4] = self.kind;
        out[5] = self.code;
        out[6] = self.phase;
        out[7] = self.flags;
        out[8..10].copy_from_slice(&self.x.to_le_bytes());
        out[10..12].copy_from_slice(&self.y.to_le_bytes());
        out[12..16].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    #[inline]
    pub fn from_le_bytes(raw: &[u8; 16]) -> Self {
        Self {
            ts_ms: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
            kind: raw[4],
            code: raw[5],
            phase: raw[6],
            flags: raw[7],
            x: i16::from_le_bytes([raw[8], raw[9]]),
            y: i16::from_le_bytes([raw[10], raw[11]]),
            seq: u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]),
        }
    }
}

#[cfg(target_os = "linux")]
const INPUT_SOCK_TYPE: libc::c_int = libc::SOCK_SEQPACKET;
#[cfg(not(target_os = "linux"))]
const INPUT_SOCK_TYPE: libc::c_int = libc::SOCK_STREAM;

fn make_sockaddr_un(path: &Path) -> io::Result<libc::sockaddr_un> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_len = addr.sun_path.len().saturating_sub(1);
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket path must not be empty",
        ));
    }
    if bytes.len() > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path too long ({} bytes > {} byte sun_path limit): {} — hint: use a shorter path such as `--run-dir /tmp/mzd-vm`",
                bytes.len(),
                max_len,
                path.display()
            ),
        ));
    }
    for (dst, &b) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = b as libc::c_char;
    }
    Ok(addr)
}

fn create_nonblocking_unix_socket() -> io::Result<RawFd> {
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            INPUT_SOCK_TYPE | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(libc::AF_UNIX, INPUT_SOCK_TYPE, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    Ok(fd)
}

/// Non-blocking Layer-1 input publisher (`mzdd` / `mzdd-sim`) broadcasting 16-byte events.
pub struct InputServer {
    listen_fd: RawFd,
    clients: Vec<RawFd>,
    path: PathBuf,
}

impl InputServer {
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let _ = std::fs::remove_file(path);
        let fd = create_nonblocking_unix_socket()?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        if unsafe { libc::listen(fd, 8) } != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(Self {
            listen_fd: fd,
            clients: Vec::with_capacity(4),
            path: path.to_path_buf(),
        })
    }

    /// Accept any waiting client connections (bounded to 4 concurrent clients).
    pub fn accept_ready(&mut self) -> usize {
        let mut accepted = 0;
        loop {
            #[cfg(target_os = "linux")]
            let cfd = unsafe {
                libc::accept4(
                    self.listen_fd,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                )
            };
            #[cfg(not(target_os = "linux"))]
            let cfd = unsafe { libc::accept(self.listen_fd, ptr::null_mut(), ptr::null_mut()) };
            if cfd < 0 {
                break;
            }
            #[cfg(not(target_os = "linux"))]
            unsafe {
                let fd_flags = libc::fcntl(cfd, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(cfd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
                let fl = libc::fcntl(cfd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(cfd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let one: libc::c_int = 1;
                libc::setsockopt(
                    cfd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    &one as *const _ as *const libc::c_void,
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
            if self.clients.len() >= 4 {
                unsafe { libc::close(cfd) };
                continue;
            }
            self.clients.push(cfd);
            accepted += 1;
        }
        accepted
    }

    /// Non-blocking broadcast of a 16-byte event to all connected clients (drops dead peers).
    pub fn broadcast(&mut self, ev: &MzdInputEvent) {
        let raw = ev.to_le_bytes();
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MSG_DONTWAIT;

        self.clients.retain(|&cfd| {
            let n = unsafe {
                libc::send(
                    cfd,
                    raw.as_ptr() as *const libc::c_void,
                    MzdInputEvent::WIRE_LEN,
                    flags,
                )
            };
            if n == MzdInputEvent::WIRE_LEN as isize {
                return true;
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    return true;
                }
            }
            unsafe { libc::close(cfd) };
            false
        });
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }
}

impl Drop for InputServer {
    fn drop(&mut self) {
        for cfd in self.clients.drain(..) {
            unsafe { libc::close(cfd) };
        }
        unsafe { libc::close(self.listen_fd) };
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Zero-allocation non-blocking Guest reader for `/run/mzd/input.sock`.
pub struct InputClient {
    fd: RawFd,
    #[cfg(not(target_os = "linux"))]
    partial: [u8; 16],
    #[cfg(not(target_os = "linux"))]
    partial_len: usize,
}

impl InputClient {
    pub fn connect_default() -> io::Result<Self> {
        Self::connect(&crate::default_input_sock_path())
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        let fd = create_nonblocking_unix_socket()?;
        let addr = make_sockaddr_un(path)?;
        let rc = unsafe {
            libc::connect(
                fd,
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                unsafe { libc::close(fd) };
                return Err(err);
            }
        }
        Ok(Self {
            fd,
            #[cfg(not(target_os = "linux"))]
            partial: [0u8; 16],
            #[cfg(not(target_os = "linux"))]
            partial_len: 0,
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Toggle `O_NONBLOCK` on the underlying `input.sock` file descriptor (symmetric with
    /// [`crate::HalClient::set_nonblocking`]).
    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        unsafe {
            let fl = libc::fcntl(self.fd, libc::F_GETFL);
            if fl < 0 {
                return Err(io::Error::last_os_error());
            }
            let new_fl = if nonblocking {
                fl | libc::O_NONBLOCK
            } else {
                fl & !libc::O_NONBLOCK
            };
            if libc::fcntl(self.fd, libc::F_SETFL, new_fl) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    /// Returns `Ok(None)` when no event is queued, or `Err(UnexpectedEof)` on server disconnect.
    /// On Linux `SOCK_SEQPACKET`, fails closed with `InvalidData` on any packet != 16 bytes.
    #[cfg(target_os = "linux")]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>> {
        let mut buf = [0u8; MzdInputEvent::WIRE_LEN];
        let n = unsafe {
            libc::recv(
                self.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "input.sock peer closed",
            ));
        }
        if n as usize != MzdInputEvent::WIRE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "input.sock packet length mismatch: got {n}, expected {}",
                    MzdInputEvent::WIRE_LEN
                ),
            ));
        }
        Ok(Some(MzdInputEvent::from_le_bytes(&buf)))
    }

    /// Non-blocking read of one 16-byte [`MzdInputEvent`].
    /// Returns `Ok(None)` when no event is queued, or `Err(UnexpectedEof)` on server disconnect.
    #[cfg(not(target_os = "linux"))]
    pub fn try_recv(&mut self) -> io::Result<Option<MzdInputEvent>> {
        let need = MzdInputEvent::WIRE_LEN - self.partial_len;
        let n = unsafe {
            libc::recv(
                self.fd,
                self.partial.as_mut_ptr().add(self.partial_len) as *mut libc::c_void,
                need,
                libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Ok(None);
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "input.sock peer closed",
            ));
        }
        self.partial_len += n as usize;
        if self.partial_len == MzdInputEvent::WIRE_LEN {
            self.partial_len = 0;
            return Ok(Some(MzdInputEvent::from_le_bytes(&self.partial)));
        }
        Ok(None)
    }
}

#[cfg(unix)]
impl AsRawFd for InputClient {
    fn as_raw_fd(&self) -> RawFd {
        self.raw_fd()
    }
}

impl Drop for InputClient {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_input_socket_roundtrip_rotary_buttons_and_touch() {
        let dir = std::env::temp_dir().join(format!("mzd-input-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("input.sock");

        let mut srv = InputServer::bind(&sock_path).unwrap();
        let mut cli = InputClient::connect(&sock_path).unwrap();
        assert_eq!(srv.accept_ready(), 1);
        assert_eq!(srv.client_count(), 1);

        let sent = [
            MzdInputEvent::rotary(1000, RotaryId::Commander, -3, 1),
            MzdInputEvent::button(1005, CarKey::Home, true, 2),
            MzdInputEvent::button(1080, CarKey::SwcCallHangup, false, 3),
            MzdInputEvent::touch(1090, 2, InputPhase::Move, 412, 238, 4),
        ];
        for ev in &sent {
            srv.broadcast(ev);
        }
        for expected in &sent {
            let got = cli.try_recv().unwrap().expect("expected input packet");
            assert_eq!(got, *expected);
        }
        assert_eq!(cli.try_recv().unwrap(), None);

        // Verify all 18 CarKey codes roundtrip cleanly.
        for code in 0u8..=17 {
            let key = CarKey::try_from(code).unwrap();
            assert_eq!(key as u8, code);
        }
        assert!(CarKey::try_from(18).is_err());

        // Verify canonical L1-consumed volume/mute control classification.
        assert!(MzdInputEvent::rotary(0, RotaryId::Volume, 1, 0).is_l1_volume_control());
        assert!(!MzdInputEvent::rotary(0, RotaryId::Commander, 1, 0).is_l1_volume_control());
        assert!(MzdInputEvent::button(0, CarKey::SwcVolUp, true, 0).is_l1_volume_control());
        assert!(MzdInputEvent::button(0, CarKey::SwcVolDown, true, 0).is_l1_volume_control());
        assert!(MzdInputEvent::button(0, CarKey::SwcMute, false, 0).is_l1_volume_control());
        assert!(!MzdInputEvent::button(0, CarKey::Home, true, 0).is_l1_volume_control());
        assert!(!MzdInputEvent::touch(0, 0, InputPhase::Down, 100, 100, 0).is_l1_volume_control());

        assert_eq!(cli.as_raw_fd(), cli.raw_fd());
        cli.set_nonblocking(false).unwrap();
        cli.set_nonblocking(true).unwrap();

        drop(cli);
        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlong_input_socket_path_reports_limit_and_hint() {
        let long_path = PathBuf::from(format!("/tmp/{}/input.sock", "a".repeat(120)));
        let err = InputClient::connect(&long_path).err().expect("must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let msg = err.to_string();
        assert!(msg.contains("sun_path limit"), "got: {msg}");
        assert!(msg.contains("--run-dir /tmp/mzd-vm"), "got: {msg}");
        assert!(msg.contains(&long_path.display().to_string()), "got: {msg}");
    }
}
