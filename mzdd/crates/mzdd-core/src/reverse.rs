// SPDX-License-Identifier: GPL-3.0-or-later
//! Dual-source FMVSS 111 Reverse gear fusion (`GPIO` 0 ms immediate + `180 ms` debounced bus).

use mzd_protocol::ReverseSource;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// Entry debounce window for vehicle-bus Reverse frames (`180 ms`); exit is immediate (`0 ms`).
pub const VIP_REVERSE_DEBOUNCE_MS: u64 = 180;
/// Hardware Reverse GPIO polling period (`5 ms`, `0 ms` edge).
pub const GPIO43_POLL_INTERVAL_MS: u64 = 5;
/// Consecutive GPIO read errors before marking the hardware pin faulted/cleared.
pub const GPIO43_FAULT_HYSTERESIS: u8 = 5;

const BIT_GPIO: u8 = 1 << 0;
const BIT_VIP: u8 = 1 << 1;
const BIT_SIM: u8 = 1 << 2;

/// Lock-free dual-source Reverse state with OR-redundancy across GPIO, bus, and simulator.
#[derive(Debug)]
pub struct DualSourceReverse {
    bits: AtomicU8,
    last_source: AtomicU8,
    gpio_edges: AtomicU64,
}

impl Default for DualSourceReverse {
    fn default() -> Self {
        Self::new()
    }
}

impl DualSourceReverse {
    pub const fn new() -> Self {
        Self {
            bits: AtomicU8::new(0),
            last_source: AtomicU8::new(ReverseSource::Gpio as u8),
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
        if ((prev & BIT_GPIO) != 0) != engaged {
            self.last_source
                .store(ReverseSource::Gpio as u8, Ordering::Release);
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
        if ((prev & BIT_VIP) != 0) != engaged {
            self.last_source
                .store(ReverseSource::Vip as u8, Ordering::Release);
        }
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
        if ((prev & BIT_SIM) != 0) != engaged {
            self.last_source
                .store(ReverseSource::Sim as u8, Ordering::Release);
        }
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
    pub fn is_effective_reverse(&self) -> bool {
        self.raw_bits() != 0
    }

    #[inline]
    pub fn primary_source(&self) -> ReverseSource {
        let b = self.raw_bits();
        if (b & BIT_GPIO) != 0 {
            ReverseSource::Gpio
        } else if (b & BIT_VIP) != 0 {
            ReverseSource::Vip
        } else if (b & BIT_SIM) != 0 {
            ReverseSource::Sim
        } else {
            match self.last_source.load(Ordering::Acquire) {
                0 => ReverseSource::Gpio,
                1 => ReverseSource::Vip,
                _ => ReverseSource::Sim,
            }
        }
    }

    #[inline]
    pub fn gpio_edges(&self) -> u64 {
        self.gpio_edges.load(Ordering::Relaxed)
    }
}

/// Asymmetric debouncer for vehicle-bus Reverse (`180 ms` entry, `0 ms` immediate exit).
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

/// Fault-hysteresis filter for hardware Reverse GPIO polling reads.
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
        assert!(!rev.set_vip(true));
        assert!(!rev.set_gpio(false));
        assert!(rev.is_effective_reverse());
        assert_eq!(rev.primary_source(), ReverseSource::Vip);
        assert!(rev.set_vip(false));
        assert!(!rev.is_effective_reverse());
        assert_eq!(rev.primary_source(), ReverseSource::Vip);
        assert!(rev.set_gpio(true));
        assert_eq!(rev.primary_source(), ReverseSource::Gpio);
        assert!(rev.set_gpio(false));
        assert_eq!(
            rev.primary_source(),
            ReverseSource::Gpio,
            "GPIO43 release must preserve Gpio source instead of falling back to Sim"
        );
        assert!(rev.set_sim(true));
        assert_eq!(rev.primary_source(), ReverseSource::Sim);
        assert!(rev.set_sim(false));
        assert_eq!(rev.primary_source(), ReverseSource::Sim);
    }

    #[test]
    fn vip_debouncer_180ms_entry_0ms_exit() {
        let mut d = VipReverseDebouncer::new();
        assert_eq!(d.update(true, 100), None);
        assert_eq!(d.tick(279), None);
        assert_eq!(d.tick(280), Some(true));
        assert_eq!(d.update(false, 281), Some(false));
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
