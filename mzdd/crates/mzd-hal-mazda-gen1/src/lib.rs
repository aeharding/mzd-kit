// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency Mazda Connect Gen-1 hardware codecs, safety interlocks, and deterministic
//! state machines shared 1:1 by `mzdd` (ARMv7 CMU daemon) and `mzdd-sim` (simulator).
//!
//! Absorbs all Mazda Gen-1 quirks behind the normalized `/run/mzd/*` binary C-ABI:
//! - Renesas VIP SPI (`/dev/spidev1.0`, `GPIO42` IRQ, `DO_WDI` `GPIO84` 400 ms kick, `0x004b`
//!   smart camera keep-warm, `0x0080`/`0x0081` ATOD 12 V battery, CAN telemetry, 18 hardkeys)
//! - Bose & non-Bose TAU audio (`0x0242`/`0x0187`/`0x01b4`/`0x0240`/`0x019b`/`0x01aa`/`0x0189`,
//!   coalescing ALSA TLV320AIC310x, `MSG_MIC_PWR_EN` auto-management)
//! - UART1 LVDS Display MCU (`/dev/ttymxc0` 230400 8E1, 100 Hz phase-locked multi-touch, verbatim
//!   Stock `74.00.324A` 11-step Day/Night/Reverse curves behind normalized `0..=100` brightness)
//! - Dual-source FMVSS 111 Reverse (`GPIO43` 5 ms poll + `180 ms` debounced VIP `0x0118`/`0x00c0`)
//! - ACC & door-open stealth pre-wake (`GPIO106`, 30 s default / 50 s max / 53 s VIP hard ceiling)
//! - Always-resident `Back + Nav` `5.0 s` hardware escape hatch -> stock OS reboot
//! - FM/AM `VBS_RADIO` + UART5 RS-485 `jciTds` RDS + fail-closed OEM ADD HUD & BCM policy

pub mod audio;
pub mod backlight;
pub mod engine;
pub mod lvds_uart;
pub mod power;
pub mod reverse;
pub mod server;
pub mod tuner;
pub mod vip;

use std::fmt;
use std::io;

/// Lightweight error type for hardware bus operations (zero external crates).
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
