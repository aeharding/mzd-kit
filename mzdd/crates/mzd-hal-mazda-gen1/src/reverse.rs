// SPDX-License-Identifier: GPL-3.0-or-later
//! Dual-source FMVSS 111 Reverse gear fusion (`GPIO43` `DI_VIP_SHIFTR` + `180 ms` VIP `0x0118`/`0x00c0`).
//!
//! Safety invariants:
//! - Hardware `GPIO43` (`DI_VIP_SHIFTR`) engages Reverse in `0 ms` with zero debounce.
//! - VIP SPI Reverse (`0x0118` / `0x00c0`) requires `180 ms` continuous assertion to enter
//!   (rejecting single-frame boot/CAN glitches) and exits in `0 ms` on de-assertion.
//! - Both sources are fused via lock-free single-`AtomicU8` OR-redundancy so Reverse NEVER drops
//!   if either source blips while the other remains asserted.

use mzd_protocol::ReverseSource;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// Entry debounce window for VIP SPI Reverse frames (`180 ms`); exit is immediate (`0 ms`).
pub const VIP_REVERSE_DEBOUNCE_MS: u64 = 180;

/// Hardware GPIO43 polling period on Linux (`5 ms`, `0 ms` entry/exit edge).
pub const GPIO43_POLL_INTERVAL_MS: u64 = 5;

/// Consecutive sysfs/GPIO read errors before marking the GPIO43 source faulted/cleared.
pub const GPIO43_FAULT_HYSTERESIS: u8 = 5;

const BIT_GPIO: u8 = 1 << 0;
const BIT_VIP: u8 = 1 << 1;
const BIT_SIM: u8 = 1 << 2;

/// Lock-free dual-source Reverse state shared across `mzd-rev-gpio`, `mzd-vip`, and the main reactor.
#[derive(Debug, Default)]
pub struct DualSourceReverse {
    bits: AtomicU8,
    gpio_edges: AtomicU64,
}

impl DualSourceReverse {
    pub const fn new() -> Self {
        Self {
            bits: AtomicU8::new(0),
            gpio_edges: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn set_gpio(&self, engaged: bool) -> bool {
        let prev = if engaged {
            self.bits.fetch_or(BIT_GPIO, Ordering::AcqRel)
        } else {
            self.bits.fetch_and(!BIT_GPIO, Ordering::AcqRel)
        };
        let was_gpio = (prev & BIT_GPIO) != 0;
        if was_gpio != engaged {
            self.gpio_edges.fetch_add(1, Ordering::Relaxed);
        }
        let now = if engaged {
            prev | BIT_GPIO
        } else {
            prev & !BIT_GPIO
        };
        (prev != 0) != (now != 0)
    }

    #[inline]
    pub fn set_vip(&self, engaged: bool) -> bool {
        let prev = if engaged {
            self.bits.fetch_or(BIT_VIP, Ordering::AcqRel)
        } else {
            self.bits.fetch_and(!BIT_VIP, Ordering::AcqRel)
        };
        let now = if engaged {
            prev | BIT_VIP
        } else {
            prev & !BIT_VIP
        };
        (prev != 0) != (now != 0)
    }

    #[inline]
    pub fn set_sim(&self, engaged: bool) -> bool {
        let prev = if engaged {
            self.bits.fetch_or(BIT_SIM, Ordering::AcqRel)
        } else {
            self.bits.fetch_and(!BIT_SIM, Ordering::AcqRel)
        };
        let now = if engaged {
            prev | BIT_SIM
        } else {
            prev & !BIT_SIM
        };
        (prev != 0) != (now != 0)
    }

    #[inline]
    pub fn raw_bits(&self) -> u8 {
        self.bits.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_gpio_reverse(&self) -> bool {
        (self.raw_bits() & BIT_GPIO) != 0
    }

    #[inline]
    pub fn is_vip_reverse(&self) -> bool {
        (self.raw_bits() & BIT_VIP) != 0
    }

    #[inline]
    pub fn is_sim_reverse(&self) -> bool {
        (self.raw_bits() & BIT_SIM) != 0
    }

    /// Authoritative FMVSS 111 fused Reverse status (`GPIO43 | VIP | Sim`).
    #[inline]
    pub fn is_effective_reverse(&self) -> bool {
        self.raw_bits() != 0
    }

    /// Authoritative primary source for `HalEvent::Reverse`.
    #[inline]
    pub fn primary_source(&self) -> ReverseSource {
        let b = self.raw_bits();
        if (b & BIT_GPIO) != 0 {
            ReverseSource::Gpio
        } else if (b & BIT_VIP) != 0 {
            ReverseSource::Vip
        } else {
            ReverseSource::Sim
        }
    }

    #[inline]
    pub fn gpio_edges(&self) -> u64 {
        self.gpio_edges.load(Ordering::Relaxed)
    }
}

/// Asymmetric debouncer for VIP SPI Reverse (`180 ms` entry, `0 ms` immediate exit).
#[derive(Debug, Default, Clone)]
pub struct VipReverseDebouncer {
    pending_since_ms: Option<u64>,
    latched: bool,
}

impl VipReverseDebouncer {
    pub const fn new() -> Self {
        Self {
            pending_since_ms: None,
            latched: false,
        }
    }

    /// Feed a raw VIP Reverse bit (`0x0118` / `0x00c0`). Returns `Some(new_state)` on transition.
    pub fn update(&mut self, raw_engaged: bool, now_ms: u64) -> Option<bool> {
        if !raw_engaged {
            self.pending_since_ms = None;
            if self.latched {
                self.latched = false;
                return Some(false);
            }
            return None;
        }
        if self.latched {
            return None;
        }
        let start = *self.pending_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(start) >= VIP_REVERSE_DEBOUNCE_MS {
            self.latched = true;
            return Some(true);
        }
        None
    }

    /// Advance debounce timer without a new frame (when VIP holds steady while asserted).
    pub fn tick(&mut self, now_ms: u64) -> Option<bool> {
        if !self.latched {
            if let Some(start) = self.pending_since_ms {
                if now_ms.saturating_sub(start) >= VIP_REVERSE_DEBOUNCE_MS {
                    self.latched = true;
                    return Some(true);
                }
            }
        }
        None
    }

    pub fn is_latched(&self) -> bool {
        self.latched
    }
}

/// Pure fault-hysteresis filter for `GPIO43` (`DI_VIP_SHIFTR`) polling reads.
#[derive(Debug, Default, Clone)]
pub struct GpioFaultFilter {
    consecutive_errors: u8,
    last_good: bool,
}

impl GpioFaultFilter {
    pub const fn new(initial: bool) -> Self {
        Self {
            consecutive_errors: 0,
            last_good: initial,
        }
    }

    /// Feed a poll result. Tolerates up to `GPIO43_FAULT_HYSTERESIS - 1` transient read errors
    /// without dropping an active Reverse gear; fails safe to `false` only after 5 consecutive errors.
    pub fn sample(&mut self, reading: Result<bool, ()>) -> bool {
        match reading {
            Ok(v) => {
                self.consecutive_errors = 0;
                self.last_good = v;
                v
            }
            Err(()) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= GPIO43_FAULT_HYSTERESIS {
                    self.last_good = false;
                }
                self.last_good
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use crate::vip::HW_REVERSE_GPIO;
    use std::fs;
    use std::path::PathBuf;

    /// Read Linux sysfs GPIO43 (`DI_VIP_SHIFTR`: raw active-HIGH on mainline Linux 7).
    pub struct LinuxReverseGpio {
        value_path: PathBuf,
        filter: GpioFaultFilter,
    }

    impl LinuxReverseGpio {
        pub fn open_default() -> Self {
            Self::open(HW_REVERSE_GPIO)
        }

        pub fn open(gpio: u32) -> Self {
            let dir = PathBuf::from(format!("/sys/class/gpio/gpio{gpio}"));
            if !dir.exists() {
                let _ = fs::write("/sys/class/gpio/export", format!("{gpio}\n"));
            }
            let _ = fs::write(dir.join("direction"), "in\n");
            let value_path = dir.join("value");
            let initial = Self::read_raw(&value_path).unwrap_or(false);
            Self {
                value_path,
                filter: GpioFaultFilter::new(initial),
            }
        }

        fn read_raw(path: &PathBuf) -> Result<bool, ()> {
            let s = fs::read_to_string(path).map_err(|_| ())?;
            match s.trim() {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(()),
            }
        }

        pub fn poll(&mut self) -> bool {
            let raw = Self::read_raw(&self.value_path);
            self.filter.sample(raw)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_source_or_redundancy_and_edge_tracking() {
        let rev = DualSourceReverse::new();
        assert!(!rev.is_effective_reverse());
        assert!(rev.set_gpio(true));
        assert!(rev.is_effective_reverse());
        assert_eq!(rev.primary_source(), ReverseSource::Gpio);
        assert_eq!(rev.gpio_edges(), 1);

        // VIP engages while GPIO already active -> effective state unchanged
        assert!(!rev.set_vip(true));
        assert!(rev.is_effective_reverse());

        // GPIO drops while VIP still active -> stays in Reverse (OR-redundancy)
        assert!(!rev.set_gpio(false));
        assert!(rev.is_effective_reverse());
        assert_eq!(rev.primary_source(), ReverseSource::Vip);
        assert_eq!(rev.gpio_edges(), 2);

        // VIP drops -> exits Reverse cleanly
        assert!(rev.set_vip(false));
        assert!(!rev.is_effective_reverse());
    }

    #[test]
    fn vip_debouncer_180ms_entry_0ms_exit() {
        let mut d = VipReverseDebouncer::new();
        assert_eq!(d.update(true, 100), None);
        assert_eq!(d.tick(279), None);
        assert_eq!(d.tick(280), Some(true));
        assert!(d.is_latched());
        // Single-sample exit is immediate (0 ms)
        assert_eq!(d.update(false, 281), Some(false));
        assert!(!d.is_latched());
        // Glitch shorter than 180 ms is rejected
        assert_eq!(d.update(true, 500), None);
        assert_eq!(d.update(false, 650), None);
        assert!(!d.is_latched());
    }

    #[test]
    fn gpio_fault_hysteresis_holds_through_4_transient_errors() {
        let mut f = GpioFaultFilter::new(true);
        for _ in 0..4 {
            assert!(f.sample(Err(())));
        }
        assert!(!f.sample(Err(())));
        assert!(f.sample(Ok(true)));
        assert!(!f.sample(Ok(false)));
    }
}
