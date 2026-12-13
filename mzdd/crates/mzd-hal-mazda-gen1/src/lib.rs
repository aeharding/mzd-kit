// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct-hardware Mazda Connect Gen-1 library boundary (`libmzd`).
//!
//! `mzd-hal-mazda-gen1` is the board-specific half of the clean `libmzd` Rust library boundary
//! alongside board-agnostic [`mzdd_core`] (re-exported here as [`core`]) and [`mzd_protocol`]
//! (re-exported here as [`protocol`]):
//!
//! - **Default path:** Let the optional `mzdd` daemon own hardware I/O and talk to `/run/mzd/*`
//!   via [`mzd_protocol`] / `sdk/include/mzd.h`.
//! - **Direct-hardware power-user path:** Disable `mzdd` (`[runtime] mzdd = false` in
//!   `mzd-guest.toml` or `mzd.mzdd=0` on the kernel command line) and link `mzd-hal-mazda-gen1`
//!   directly in your own OS process to own Mazda Gen-1 buses with zero daemon hop while keeping
//!   the boot/USB boundary unbrickable.
//!
//! ### Single-Writer Hardware Ownership Contract
//! Never run `mzdd` and a direct-hardware `libmzd` consumer simultaneously on the same CMU:
//! `/dev/spidev1.0` (VIP SPI), `/dev/ttymxc0` (Display MCU), `/dev/ttymxc4` (UART5 RS-485),
//! `GPIO84` (`DO_WDI` 400 ms watchdog), and ALSA card 0 require a single owner. When `mzdd` is
//! disabled, your OS owns `DO_WDI` + VIP `0x0030` keepalive, Reverse camera takeover, LVDS
//! backlight PWM, ACC-OFF clean shutdown, and writing `status=healthy` to `/run/mzd/healthy` to
//! settle A/B boot and stop the early init kicker.
//!
//! ### Modules
//! - [`vip`]: Renesas VIP SPI (`/dev/spidev1.0`, `GPIO42` IRQ via `pread`, `DO_WDI` `GPIO84`
//!   400 ms kick, `0x0080 [0x03]` ATOD battery poll, `0x004b` camera power, `0x0100` 4-wheel
//!   speed, `0x0107` coolant/baro, `0x0118` HEC illumination/parking brake, `0x0119` EPAS steering
//!   angle/torque/power, `0x011a` AT gear, `0x011b` fuel level, `0x0123` GCC odometer/ambient/CAN
//!   voltage, `0x015b` PCM speed/RPM/pedal, Bose TAU `0x0187`/`0x0189`/`0x01b4`/`0x0240`/`0x0242`,
//!   FM `VBS_RADIO` `0x0192`/`0x01a1`, SW1..SW4 18 hardkeys)
//! - [`vip_capture`]: bounded, zero-`serde` JSONL VIP frame capture with targeted/full unthrottled bypass
//! - [`vip_catalog`]: sorted machine-readable catalog of Mazda Connect Gen-1 VIP SPI MsgIDs
//! - [`lvds_uart`]: `/dev/ttymxc0` 230400 8E1 Display MCU codec & 100 Hz RT touch/PWM driver
//! - [`sdlp`]: `/dev/ttymxc4` 500 kbps 8N1 RS-485 `jciTds` SDLP wire codec (RDS-TMC / HD / VICS / DSQM)
//! - [`linux_hw`] (`target_os = "linux"`): zero-alloc `pread` `GPIO43` Reverse poller, coalescing
//!   ALSA card 0 TI TLV320AIC310x worker, and UART5 RS-485 `jciTds` SDLP reader
//! - [`core`]: re-export of [`mzdd_core`] (deterministic `MzdCoreEngine`, `HwBusCommand`/`HwBusEvent`,
//!   `DualSourceReverse`, audio/backlight/power/tuner/RDS state machines)
//! - [`protocol`]: re-export of [`mzd_protocol`] (normalized C-ABI types & constants)
//!
//! See `docs/LIBMZD.md` and `examples/libmzd_direct.rs` for a complete compilable Model B walkthrough.

pub use mzd_protocol as protocol;
pub use mzdd_core as core;

#[cfg(target_os = "linux")]
pub mod linux_hw;
pub mod lvds_uart;
pub mod sdlp;
pub mod vip;
pub mod vip_capture;
pub mod vip_catalog;

#[cfg(test)]
mod libmzd_boundary_tests {
    use crate::core::engine::{EngineConfig, MzdCoreEngine};
    use crate::core::reverse::DualSourceReverse;
    use crate::protocol::GUEST_CAP_REVERSE_RENDER;
    use std::sync::Arc;

    #[test]
    fn libmzd_reexports_board_agnostic_core_and_protocol_cleanly() {
        let rev = Arc::new(DualSourceReverse::new());
        let eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        assert_eq!(GUEST_CAP_REVERSE_RENDER, 1);
        assert!(!eng.is_reverse_render_opt_out());
    }
}
