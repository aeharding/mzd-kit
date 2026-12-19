// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimalist Commander-only 800×480 bootloader UI, proportional Inter renderer, pure-Rust PNG
//! encoder, and pure-libc Linux DRM/VIP/LVDS hardware runtime for `mzd-boot` (Phase 2).
//!
//! Strictly OS-agnostic (zero `mzdd`, zero `libmzd`, zero `mzd-protocol`, zero external crates)
//! and strictly Commander-knob-only (zero touchscreen RX / 100% Gen-1 ghost-touch immune).

pub use mzd_boot_kexec;

pub mod diag_log;
pub mod fbdev;
pub mod font_inter;
pub mod hw_linux;
pub mod png;
pub mod render;
pub mod state;
