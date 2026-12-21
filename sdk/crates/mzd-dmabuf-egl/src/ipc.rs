// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking Fork A `AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` client for `/run/mzd/video.sock`
//! (`mzd-vpu`) and `/run/mzd/camera.sock` (`mzd-cam`).
//!
//! Under `mzd-kit` v1 (Fork A), Layer-1 media daemons bind and own `/run/mzd/video.sock` and
//! `/run/mzd/camera.sock` (`0660`). Guests only call `connect()`, receive `REGISTER_BUFFERS` /
//! `REGISTER_BUFFERS_V2` (`SCM_RIGHTS` DMABUF FDs), `PRESENT`, and `STOP` events, and reply with
//! `RELEASE` strictly after VSYNC flips away from each buffer.

use mzd_protocol::dmabuf::{
    DMABUF_CMD_PRESENT, DMABUF_CMD_REGISTER_V1, DMABUF_CMD_REGISTER_V2, DMABUF_CMD_STOP,
};
use mzd_protocol::{
    default_camera_sock_path, default_video_sock_path, DmabufPresent, DmabufRegV1, DmabufRegV2,
    DmabufRelease, MAX_DMABUF_FDS,
};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::ptr;

/// Legacy 16-byte `PRESENT` payload length (without trailing `meta_word`).
const LEGACY_PRESENT_LEN: usize = 16;

/// Environment override for `/run/mzd/video.sock`.
pub const ENV_VPU_VIDEO_SOCK: &str = "MZD_VPU_VIDEO_SOCK";
/// Environment override for `/run/mzd/camera.sock`.
pub const ENV_CAM_SOCK: &str = "MZD_CAM_SOCK";

/// Resolve the CODA960 H.264 DMABUF socket path (`$MZD_VPU_VIDEO_SOCK` -> `$MZD_RUN_DIR/video.sock`).
pub fn resolve_video_sock_path() -> PathBuf {
    std::env::var_os(ENV_VPU_VIDEO_SOCK)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_video_sock_path)
}

/// Resolve the IPU2 IC Reverse Camera DMABUF socket path (`$MZD_CAM_SOCK` -> `$MZD_RUN_DIR/camera.sock`).
pub fn resolve_camera_sock_path() -> PathBuf {
    std::env::var_os(ENV_CAM_SOCK)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_camera_sock_path)
}

/// Decoded zero-copy DMABUF IPC event with leak-free [`OwnedFd`] ownership.
#[derive(Debug)]
pub enum DmabufIpcEvent {
    /// Producer registered (or re-registered) its DMABUF pool (`REGISTER_BUFFERS` v1 or v2).
    Registered {
        info: DmabufRegV2,
        fds: Vec<OwnedFd>,
    },
    /// Producer decoded/captured a new frame into `buf_idx`.
    Present(DmabufPresent),
    /// Producer stopped the active stream (socket remains open for subsequent `Registered`).
    Stopped,
}

#[repr(C)]
union AlignedCmsgBuf {
    buf: [u8; 256],
    _align: libc::cmsghdr,
}

fn make_sockaddr_un(path: &Path) -> io::Result<libc::sockaddr_un> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut addr: libc::sockaddr_un = unsafe { zeroed() };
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
    for (i, &b) in bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    Ok(addr)
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn set_nonblocking_and_nosigpipe(fd: RawFd) -> io::Result<()> {
    set_cloexec(fd);
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        let one: libc::c_int = 1;
        let _ = libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            &one as *const libc::c_int as *const libc::c_void,
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    Ok(())
}

/// Non-blocking `AF_UNIX` `SOCK_SEQPACKET` client connecting to L1-bound `video.sock` or `camera.sock`.
///
/// On Linux targets (including ARMv7 i.MX6Q), uses native `SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC`
/// matching `mzd-vpu` and `mzd-cam` 1:1. On non-Linux dev hosts (macOS), uses `SOCK_STREAM` with
/// identical wire payloads and `SCM_RIGHTS` handling for local unit testing.
pub struct DmabufIpcClient {
    fd: Option<OwnedFd>,
    path: PathBuf,
}

impl DmabufIpcClient {
    /// Connect non-blockingly to an L1-bound DMABUF socket (`video.sock` or `camera.sock`).
    pub fn connect(path: &Path) -> io::Result<Self> {
        let addr = make_sockaddr_un(path)?;
        #[cfg(target_os = "linux")]
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Wrap immediately so any early error path closes the socket with zero leaks.
        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        #[cfg(not(target_os = "linux"))]
        set_nonblocking_and_nosigpipe(owned.as_raw_fd())?;

        let rc = unsafe {
            libc::connect(
                owned.as_raw_fd(),
                &addr as *const libc::sockaddr_un as *const libc::sockaddr,
                size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(err);
            }
        }
        Ok(Self {
            fd: Some(owned),
            path: path.to_path_buf(),
        })
    }

    /// Connect to `/run/mzd/video.sock` (honoring `$MZD_VPU_VIDEO_SOCK` / `$MZD_RUN_DIR`).
    pub fn connect_video() -> io::Result<Self> {
        Self::connect(&resolve_video_sock_path())
    }

    /// Connect to `/run/mzd/camera.sock` (honoring `$MZD_CAM_SOCK` / `$MZD_RUN_DIR`).
    pub fn connect_camera() -> io::Result<Self> {
        Self::connect(&resolve_camera_sock_path())
    }

    /// Socket path this client connected to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Underlying non-blocking file descriptor for `poll()` / `epoll()` integration.
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.fd.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// True while the peer connection has not hit EOF or a fatal socket error.
    pub fn is_connected(&self) -> bool {
        self.fd.is_some()
    }

    /// Close the connection explicitly.
    pub fn disconnect(&mut self) {
        let _ = self.fd.take();
    }

    /// Non-blocking receive of the next [`DmabufIpcEvent`].
    ///
    /// - Returns `Ok(None)` when no packet is currently queued (`EAGAIN` / `EWOULDBLOCK` / `EINTR`).
    /// - Returns `Ok(Some(DmabufIpcEvent::Stopped))` on explicit `DMABUF_CMD_STOP` (connection stays open!).
    /// - Returns `Err(UnexpectedEof)` (and disconnects) when the L1 producer closes the socket.
    /// - Closes any malformed, truncated, or excess `SCM_RIGHTS` FDs immediately (zero FD leaks).
    pub fn try_recv(&mut self) -> io::Result<Option<DmabufIpcEvent>> {
        #[cfg(target_os = "linux")]
        {
            self.try_recv_seqpacket()
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.try_recv_stream()
        }
    }

    /// Send a non-blocking `DMABUF_CMD_RELEASE` (8 B) back to the L1 producer strictly after VSYNC.
    pub fn send_release(&self, buf_idx: u32) -> io::Result<()> {
        let Some(ref fd) = self.fd else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "DMABUF IPC socket disconnected",
            ));
        };
        let msg = DmabufRelease::new(buf_idx);
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MSG_DONTWAIT;
        let rc = unsafe {
            libc::send(
                fd.as_raw_fd(),
                &msg as *const DmabufRelease as *const libc::c_void,
                size_of::<DmabufRelease>(),
                flags,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else if (rc as usize) < size_of::<DmabufRelease>() {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short DMABUF_CMD_RELEASE send",
            ))
        } else {
            Ok(())
        }
    }

    #[cfg(target_os = "linux")]
    fn try_recv_seqpacket(&mut self) -> io::Result<Option<DmabufIpcEvent>> {
        let Some(fd) = self.raw_fd() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "DMABUF IPC socket disconnected",
            ));
        };
        let mut payload = [0u8; 64];
        let mut cbuf = AlignedCmsgBuf { buf: [0u8; 256] };
        let (n, fds, ctrunc) = match recvmsg_once(fd, &mut payload, &mut cbuf) {
            Ok(Some(res)) => res,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.disconnect();
                return Err(e);
            }
        };
        if ctrunc {
            drop(fds);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SCM_RIGHTS control buffer truncated (MSG_CTRUNC)",
            ));
        }
        decode_packet(&payload[..n], fds)
    }

    #[cfg(not(target_os = "linux"))]
    fn try_recv_stream(&mut self) -> io::Result<Option<DmabufIpcEvent>> {
        let Some(fd) = self.raw_fd() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "DMABUF IPC socket disconnected",
            ));
        };
        let mut payload = [0u8; 64];
        let mut cbuf = AlignedCmsgBuf { buf: [0u8; 256] };
        // Read 4-byte `cmd` header first so pipelined stream messages never coalesce on macOS.
        let (n, mut fds, ctrunc) = match recvmsg_once(fd, &mut payload[..4], &mut cbuf) {
            Ok(Some(res)) => res,
            Ok(None) => return Ok(None),
            Err(e) => {
                self.disconnect();
                return Err(e);
            }
        };
        if ctrunc {
            drop(fds);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SCM_RIGHTS control buffer truncated (MSG_CTRUNC)",
            ));
        }
        if n < 4 {
            if let Err(e) = recv_exact_remainder(fd, &mut payload[n..4], &mut fds) {
                self.disconnect();
                return Err(e);
            }
        }
        let cmd = u32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let total_len = match cmd {
            DMABUF_CMD_REGISTER_V1 => size_of::<DmabufRegV1>(),
            DMABUF_CMD_REGISTER_V2 => size_of::<DmabufRegV2>(),
            DMABUF_CMD_PRESENT => size_of::<DmabufPresent>(),
            DMABUF_CMD_STOP => 4,
            _ => {
                drop(fds);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown DMABUF IPC cmd {cmd}"),
                ));
            }
        };
        if total_len > 4 {
            if let Err(e) = recv_exact_remainder(fd, &mut payload[4..total_len], &mut fds) {
                self.disconnect();
                return Err(e);
            }
        }
        decode_packet(&payload[..total_len], fds)
    }
}

fn recvmsg_once(
    fd: RawFd,
    dst: &mut [u8],
    cbuf: &mut AlignedCmsgBuf,
) -> io::Result<Option<(usize, Vec<OwnedFd>, bool)>> {
    let mut iov = libc::iovec {
        iov_base: dst.as_mut_ptr() as *mut libc::c_void,
        iov_len: dst.len(),
    };
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cbuf.buf.as_mut_ptr() as *mut libc::c_void };
    msg.msg_controllen = size_of::<AlignedCmsgBuf>() as _;

    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;

    let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
    if n < 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error();
        if raw == Some(libc::EAGAIN) || raw == Some(libc::EWOULDBLOCK) || raw == Some(libc::EINTR) {
            return Ok(None);
        }
        return Err(err);
    }
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "DMABUF IPC peer disconnected",
        ));
    }

    let mut received_fds = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len =
                    ((*cmsg).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
                let fd_count = data_len / size_of::<RawFd>();
                let data_ptr = libc::CMSG_DATA(cmsg) as *const RawFd;
                for i in 0..fd_count {
                    let rfd = ptr::read_unaligned(data_ptr.add(i));
                    if rfd >= 0 {
                        #[cfg(not(target_os = "linux"))]
                        set_cloexec(rfd);
                        received_fds.push(OwnedFd::from_raw_fd(rfd));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    let ctrunc = (msg.msg_flags & libc::MSG_CTRUNC) != 0;
    Ok(Some((n as usize, received_fds, ctrunc)))
}

#[cfg(not(target_os = "linux"))]
fn recv_exact_remainder(fd: RawFd, dst: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<()> {
    let mut got = 0usize;
    let mut spins = 0u32;
    while got < dst.len() {
        let mut cbuf = AlignedCmsgBuf { buf: [0u8; 256] };
        match recvmsg_once(fd, &mut dst[got..], &mut cbuf)? {
            Some((n, mut more_fds, ctrunc)) => {
                if ctrunc {
                    drop(more_fds);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "SCM_RIGHTS truncated",
                    ));
                }
                fds.append(&mut more_fds);
                got += n;
            }
            None => {
                spins += 1;
                if spins > 200 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out reading DMABUF stream frame remainder",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_micros(250));
            }
        }
    }
    Ok(())
}

fn decode_packet(payload: &[u8], mut fds: Vec<OwnedFd>) -> io::Result<Option<DmabufIpcEvent>> {
    if payload.len() < 4 {
        drop(fds);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated DMABUF IPC packet (< 4 bytes)",
        ));
    }
    let cmd = u32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
    match cmd {
        DMABUF_CMD_REGISTER_V1 if payload.len() >= size_of::<DmabufRegV1>() => {
            let info: DmabufRegV1 =
                unsafe { ptr::read_unaligned(payload.as_ptr() as *const DmabufRegV1) };
            let expected = (info.count as usize).min(MAX_DMABUF_FDS);
            if expected == 0 || fds.len() < expected {
                let got = fds.len();
                drop(fds);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("REGISTER_V1 expected {expected} FDs, received {got}"),
                ));
            }
            // Truncating `Vec<OwnedFd>` automatically closes any excess FDs.
            fds.truncate(expected);
            Ok(Some(DmabufIpcEvent::Registered {
                info: DmabufRegV2::from_v1(info),
                fds,
            }))
        }
        DMABUF_CMD_REGISTER_V2 if payload.len() >= size_of::<DmabufRegV2>() => {
            let info: DmabufRegV2 =
                unsafe { ptr::read_unaligned(payload.as_ptr() as *const DmabufRegV2) };
            let expected = (info.count as usize).min(MAX_DMABUF_FDS);
            if expected == 0 || fds.len() < expected {
                let got = fds.len();
                drop(fds);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("REGISTER_V2 expected {expected} FDs, received {got}"),
                ));
            }
            fds.truncate(expected);
            Ok(Some(DmabufIpcEvent::Registered { info, fds }))
        }
        DMABUF_CMD_PRESENT if payload.len() >= LEGACY_PRESENT_LEN => {
            // Unexpected FDs on PRESENT are closed immediately on drop.
            drop(fds);
            let mut pm = DmabufPresent::default();
            let copy_len = payload.len().min(size_of::<DmabufPresent>());
            unsafe {
                ptr::copy_nonoverlapping(
                    payload.as_ptr(),
                    (&mut pm as *mut DmabufPresent) as *mut u8,
                    copy_len,
                );
            }
            Ok(Some(DmabufIpcEvent::Present(pm)))
        }
        DMABUF_CMD_STOP => {
            drop(fds);
            Ok(Some(DmabufIpcEvent::Stopped))
        }
        _ => {
            drop(fds);
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "malformed or unknown DMABUF IPC packet cmd={cmd} len={}",
                    payload.len()
                ),
            ))
        }
    }
}
