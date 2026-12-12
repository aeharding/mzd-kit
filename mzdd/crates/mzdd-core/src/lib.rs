// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic deterministic Layer-1 engine, normalized subsystems, and binary `/run/mzd/*`
//! server reactor shared 1:1 by `mzdd` (hardware) and `mzdd-sim` (simulator).
//!
//! Contains ZERO board-specific device paths (`/dev/spidev*`, `/dev/ttymxc*`, `/sys/class/gpio`)
//! so `mzdd-sim` stays cleanly decoupled from board HAL crates under Gate `[12/18]`.

pub mod audio;
pub mod backlight;
pub mod bus;
pub mod engine;
pub mod flight;
pub mod power;
pub mod prefs;
pub mod rds;
pub mod reverse;
pub mod server;
pub mod time;
pub mod tuner;

use std::fmt;
use std::io;

/// Lightweight error type for Layer-1 operations (zero external crates).
#[derive(Debug)]
pub enum HalError {
    Io(io::Error),
    Protocol(&'static str),
    Unavailable(&'static str),
}

impl fmt::Display for HalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "hardware I/O error: {e}"),
            Self::Protocol(msg) => write!(f, "hardware protocol error: {msg}"),
            Self::Unavailable(msg) => write!(f, "hardware unavailable: {msg}"),
        }
    }
}

impl std::error::Error for HalError {}

impl From<io::Error> for HalError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
