// SPDX-License-Identifier: GPL-3.0-or-later
//! Mazda Connect Gen-1 silicon wire codecs & zero-allocation Linux bus drivers:
//! - [`vip`]: Renesas VIP SPI (`/dev/spidev1.0`, `GPIO42` IRQ via `pread`, `DO_WDI` `GPIO84`
//!   400 ms kick, `0x0080 [0x03]` ATOD battery poll, `0x004b` camera power, `0x0100` 4-wheel
//!   speed, `0x0118` HEC illumination/parking brake, `0x011a` AT gear, Bose TAU `0x0187`/
//!   `0x0189`/`0x01b4`/`0x0240`/`0x0242`, FM `VBS_RADIO` `0x0192`/`0x01a1`, SW1..SW4 18 hardkeys)
//! - [`vip_capture`]: bounded, zero-`serde` JSONL VIP frame capture with targeted/full unthrottled bypass
//! - [`vip_catalog`]: sorted machine-readable catalog of Mazda Connect Gen-1 VIP SPI MsgIDs
//! - [`lvds_uart`]: `/dev/ttymxc0` 230400 8E1 Display MCU codec & 100 Hz RT touch/PWM driver
//! - [`sdlp`]: `/dev/ttymxc4` 500 kbps 8N1 RS-485 `jciTds` SDLP wire codec (RDS-TMC / HD / VICS / DSQM)
//! - [`linux_hw`] (`target_os = "linux"`): zero-alloc `pread` `GPIO43` Reverse poller, coalescing
//!   ALSA card 0 TI TLV320AIC310x worker, and UART5 RS-485 `jciTds` SDLP reader

#[cfg(target_os = "linux")]
pub mod linux_hw;
pub mod lvds_uart;
pub mod sdlp;
pub mod vip;
pub mod vip_capture;
pub mod vip_catalog;
