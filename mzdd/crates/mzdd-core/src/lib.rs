// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic deterministic engine, normalized subsystems, and binary `/run/mzd/*`
//! server reactor shared 1:1 by `mzdd` (hardware), `mzdd-sim` (simulator), and direct-hardware
//! `libmzd` consumers that compose `mzdd-core` with `mzd-hal-mazda-gen1` while `mzdd` is disabled.
//!
//! Contains ZERO board-specific device paths (`/dev/spidev*`, `/dev/ttymxc*`, `/sys/class/gpio`)
//! so `mzdd-core`, `mzdd-sim`, `mzd-vm`, and `sdk/*` stay cleanly decoupled from board HAL crates
//! under Safety Gate `[12/20]`.

pub mod audio;
pub mod backlight;
pub mod bus;
pub mod eco;
pub mod engine;
pub mod flight;
pub mod gnss;
pub mod hud;
pub mod power;
pub mod prefs;
pub mod rds;
pub mod reverse;
pub mod server;
pub mod settings;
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
