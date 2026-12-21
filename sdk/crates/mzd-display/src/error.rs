// SPDX-License-Identifier: GPL-3.0-or-later
//! Error types for `mzd-display`.

use std::fmt;
use std::io;

/// Errors returned by [`crate::Display`] and [`crate::GlDisplay`] operations.
#[derive(Debug)]
pub enum DisplayError {
    /// No usable display backend was detected (`$MZD_SIM_DISPLAY_SHM` unset and no KMS DRM card).
    NoBackend(String),
    /// Invalid caller input (wrong framebuffer dimensions, invalid configuration, etc.).
    InvalidInput(String),
    /// Operating system I/O error (`open`, `ioctl`, `mmap`, `poll`).
    Io(io::Error),
    /// Display master was relinquished via `drop_master()` and has not yet been reclaimed.
    MasterDropped,
    /// A previous non-blocking VSync page flip is still pending; drain it via `poll_flip()`.
    FlipPending,
    /// Runtime dynamic library or symbol resolution failure (`libdrm`, `libgbm`, `libEGL`,
    /// `libGLESv2`, or `OpenGL.framework`).
    LibraryLoad(String),
    /// DRM/KMS discovery, modesetting, dumb-buffer, or page-flip failure.
    Drm(String),
    /// GBM, EGL, CGL, or OpenGL context / framebuffer setup or presentation failure.
    Gl(String),
    /// Layer-1 `/run/mzd/hal.sock` protocol or socket error during cooperative DRM handover.
    Protocol(mzd_protocol::ProtocolError),
}

impl From<io::Error> for DisplayError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<mzd_protocol::ProtocolError> for DisplayError {
    fn from(err: mzd_protocol::ProtocolError) -> Self {
        Self::Protocol(err)
    }
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBackend(msg) => write!(f, "no display backend available: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid display input: {msg}"),
            Self::Io(err) => write!(f, "display I/O error: {err}"),
            Self::MasterDropped => {
                write!(
                    f,
                    "DRM master is currently dropped (call reclaim_master() before presenting)"
                )
            }
            Self::FlipPending => {
                write!(
                    f,
                    "previous DRM page flip is still pending (drain via poll_flip() first)"
                )
            }
            Self::LibraryLoad(msg) => write!(f, "graphics library load failed: {msg}"),
            Self::Drm(msg) => write!(f, "DRM/KMS error: {msg}"),
            Self::Gl(msg) => write!(f, "GL/EGL/CGL error: {msg}"),
            Self::Protocol(err) => write!(f, "HAL protocol error: {err}"),
        }
    }
}

impl std::error::Error for DisplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Protocol(err) => Some(err),
            _ => None,
        }
    }
}
