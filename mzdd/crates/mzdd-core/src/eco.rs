// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure deterministic Mazda i-ELOOP / Fuel Economy / i-stop (`EvtEnergyEconomy` `0x001E`)
//! and Maintenance (`EvtMaintenance` `0x0021`) aggregation, mod-255 pulse unwrapping,
//! rate limiting, and concise flight-recorder summarization.

use crate::bus::{EcoBusDelta, MaintBusDelta};
use mzd_protocol::{
    EnergyEconomyEvent, MaintenanceEvent, EEM_VALID_CLUSTER_AVG, EEM_VALID_CYL_DEACT,
    EEM_VALID_EQUIP_FLAGS, EEM_VALID_IELOOP_BARS, EEM_VALID_IELOOP_FLOW, EEM_VALID_IELOOP_TOTALS,
    EEM_VALID_IELOOP_WARN, EEM_VALID_ISTOP_READINESS, EEM_VALID_ISTOP_STATE,
    EEM_VALID_OIL_DETERIOR, EEM_VALID_PULSES, EEM_VALID_UNITS, ISTOP_FLAG_DENY_AC,
    ISTOP_FLAG_DENY_BATT, ISTOP_FLAG_DENY_BRAKE, ISTOP_FLAG_DENY_DPF, ISTOP_FLAG_DENY_KEY_CABIN,
    ISTOP_FLAG_DENY_NRANGE, ISTOP_FLAG_DENY_STEER, ISTOP_FLAG_HEC_AVG_RESET, ISTOP_FLAG_LAMP_AMBER,
    ISTOP_FLAG_LAMP_GREEN, ISTOP_FLAG_PT_READY, ISTOP_FLAG_READY, MAINT_VALID_FUEL_TYPE,
    MAINT_VALID_MAINT_WRENCH, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
    MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OIL_LEVEL_MONITOR,
    MAINT_VALID_OIL_LEVEL_SENS_WARN, MAINT_VALID_OLS_VARIANT,
};

/// Minimum interval between continuous `0x0107`/`0x0149`-driven `EvtEnergyEconomy` emissions
/// (`200 ms` = `<= 5 Hz`). Discrete state changes (flow, bars, i-stop, units, equipment) emit
/// immediately without waiting for this throttle.
pub const ECO_CONTINUOUS_MIN_INTERVAL_MS: u64 = 200;

/// Minimum interval between periodic `[eco]` flight-recorder summaries (`15 s`) when no discrete
/// equipment, energy-flow, or i-stop readiness edge occurred.
pub const ECO_FLIGHT_LOG_INTERVAL_MS: u64 = 15_000;

/// Mazda `0x0179 payload[2]` (`CAP_SocLevel`) VDM keep-prior sentinel (`8`).
pub const CAP_SOC_LEVEL_KEEP_PRIOR: u8 = 8;

/// Unwrap one mod-`255` rolling pulse counter (`0..=254`, `0xFF` = SNA).
///
/// Verified against Stock `libjcivdm.so` (`0x299b0`, `0x29ee4`):
/// - `0xFF` is SNA and ignored without updating `last`.
/// - First non-SNA observation seeds `last` and returns `Some(0)` (so `EEM_VALID_PULSES` arms).
/// - Subsequent observations return `(cur + 255 - prev) % 255`.
#[inline]
pub fn unwrap_mod255_pulse(last: &mut Option<u8>, raw: u8) -> Option<u32> {
    if raw == 0xFF {
        return None;
    }
    let delta = match *last {
        None => 0,
        Some(prev) => (u32::from(raw) + 255 - u32::from(prev)) % 255,
    };
    *last = Some(raw);
    Some(delta)
}

/// Convert raw `0x011E b1+5` (`EEM_OIL_DETERIORATE_LEVEL`) to percentage (`0..=100` in 10% steps)
/// or `None` for SNA (`0` or `>= 12`, including `0x0F` observed on non-flexible trims).
///
/// Verified verbatim against Stock `svcjcivwm.so :: VWM_maintenance_UpdateOillife @ 0x4afb4`.
#[inline]
pub const fn decode_oil_deterioration_pct(raw: u8) -> Option<u8> {
    if raw >= 1 && raw <= 11 {
        Some((raw - 1) * 10)
    } else {
        None
    }
}

/// Side-effect outputs returned by [`EcoMaintenanceState`] update/tick methods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EcoStepOutput {
    pub emit_eco: Option<EnergyEconomyEvent>,
    pub emit_maint: Option<MaintenanceEvent>,
    pub eco_flight_log: Option<String>,
    pub maint_flight_log: Option<String>,
}

/// Pure, board-agnostic state machine aggregating `EvtEnergyEconomy` (`0x001E`) and
/// `EvtMaintenance` (`0x0021`) snapshots from normalized VIP/CAN deltas.
#[derive(Debug, Clone)]
pub struct EcoMaintenanceState {
    eco: EnergyEconomyEvent,
    maint: MaintenanceEvent,
    last_odo_roll: Option<u8>,
    last_fuel_pulse: Option<u8>,
    has_primary_fuel_type: bool,
    regen_ctl_stat: Option<u8>,
    last_eco_emit_ms: Option<u64>,
    eco_dirty: bool,
    last_eco_flight_ms: Option<u64>,
    eco_flight_dirty: bool,
    maint_flight_logged: bool,
}

impl Default for EcoMaintenanceState {
    fn default() -> Self {
        Self::new()
    }
}

impl EcoMaintenanceState {
    pub fn new() -> Self {
        let maint = MaintenanceEvent {
            oil_deterioration_pct: 0xFF,
            ..MaintenanceEvent::default()
        };
        Self {
            eco: EnergyEconomyEvent::default(),
            maint,
            last_odo_roll: None,
            last_fuel_pulse: None,
            has_primary_fuel_type: false,
            regen_ctl_stat: None,
            last_eco_emit_ms: None,
            eco_dirty: false,
            last_eco_flight_ms: None,
            eco_flight_dirty: false,
            maint_flight_logged: false,
        }
    }

    /// Latest non-empty `EvtEnergyEconomy` snapshot (for unicast replay on opt-in `CmdGuestReady`).
    pub fn eco_snapshot(&self) -> Option<EnergyEconomyEvent> {
        (!self.eco.is_empty()).then_some(self.eco)
    }

    /// Latest non-empty `EvtMaintenance` snapshot (for unicast replay on opt-in `CmdGuestReady`).
    pub fn maint_snapshot(&self) -> Option<MaintenanceEvent> {
        (!self.maint.is_empty()).then_some(self.maint)
    }

    /// Apply raw mod-255 `0x0107` odometer & fuel pulses (`0xFF` = SNA ignored).
    pub fn on_pulses(&mut self, odo_roll_count: u8, fuel_pulse: u8, now_ms: u64) -> EcoStepOutput {
        let mut out = EcoStepOutput::default();
        let prev = self.eco;
        let mut got_valid = false;
        if let Some(d_odo) = unwrap_mod255_pulse(&mut self.last_odo_roll, odo_roll_count) {
            self.eco.odo_pulse_total = self.eco.odo_pulse_total.wrapping_add(d_odo);
            got_valid = true;
        }
        if let Some(d_fuel) = unwrap_mod255_pulse(&mut self.last_fuel_pulse, fuel_pulse) {
            self.eco.fuel_pulse_total = self.eco.fuel_pulse_total.wrapping_add(d_fuel);
            got_valid = true;
        }
        if !got_valid {
            return out;
        }
        let first_valid = (self.eco.valid_mask & EEM_VALID_PULSES) == 0;
        self.eco.valid_mask |= EEM_VALID_PULSES;
        if self.eco != prev {
            self.schedule_eco_emit(now_ms, first_valid, false, &mut out);
        }
        out
    }

    /// Apply a decoded eco/i-ELOOP/i-stop/cylinder/equipment delta.
    pub fn on_eco_delta(&mut self, delta: &EcoBusDelta, now_ms: u64) -> EcoStepOutput {
        let mut out = EcoStepOutput::default();
        let prev = self.eco;
        let prev_flow = (
            self.eco.energy_flow_state,
            self.eco.regen_type,
            self.eco.bisg_type,
            self.eco.fuel_type,
            self.eco.istop_flags & ISTOP_FLAG_READY,
            self.eco.valid_mask
                & (EEM_VALID_IELOOP_FLOW | EEM_VALID_EQUIP_FLAGS | EEM_VALID_ISTOP_READINESS),
        );

        if let Some(avg) = delta.cluster_avg_fuel_raw {
            self.eco.cluster_avg_fuel_raw = avg;
            self.eco.valid_mask |= EEM_VALID_CLUSTER_AVG;
        }
        if let Some(rst) = delta.avg_fuel_rst_hec {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_HEC_AVG_RESET, rst);
        }
        if let Some(dist_u) = delta.dist_unit_cfg {
            self.eco.dist_unit_cfg = dist_u;
            self.eco.valid_mask |= EEM_VALID_UNITS;
        }
        if let Some(fuel_u) = delta.fuel_unit_cfg {
            self.eco.fuel_unit_cfg = fuel_u;
            self.eco.valid_mask |= EEM_VALID_UNITS;
        }

        if delta.regen_bar_lvl.is_some()
            || delta.cap_charge_bar_lvl.is_some()
            || delta.cap_to_elec_active.is_some()
        {
            if let Some(v) = delta.regen_bar_lvl {
                self.eco.regen_bar_lvl = v;
            }
            if let Some(v) = delta.cap_charge_bar_lvl {
                self.eco.cap_charge_bar_lvl = v;
            }
            if let Some(v) = delta.cap_to_elec_active {
                self.eco.cap_to_elec_active = v;
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_BARS;
        }

        if delta.svd_fuel_rate_raw.is_some()
            || delta.svd_fuel_ieloop_raw.is_some()
            || delta.regen_power_iel_raw.is_some()
            || delta.elec_load_iel_raw.is_some()
        {
            if let Some(v) = delta.svd_fuel_rate_raw {
                self.eco.svd_fuel_rate_raw = v;
            }
            if let Some(v) = delta.svd_fuel_ieloop_raw {
                self.eco.svd_fuel_ieloop_raw = v;
            }
            if let Some(v) = delta.regen_power_iel_raw {
                self.eco.regen_power_iel_raw = v;
            }
            if let Some(v) = delta.elec_load_iel_raw {
                self.eco.elec_load_iel_raw = v;
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_TOTALS;
        }

        if delta.energy_flow_state.is_some() || delta.cap_soc_level.is_some() {
            let had_flow = (self.eco.valid_mask & EEM_VALID_IELOOP_FLOW) != 0;
            if let Some(v) = delta.energy_flow_state {
                self.eco.energy_flow_state = v;
            }
            if let Some(v) = delta.cap_soc_level {
                // `CAP_SocLevel == 8` is Stock VDM's keep-prior sentinel: preserve an already
                // observed SOC level rather than clobbering it with `8`.
                if v != CAP_SOC_LEVEL_KEEP_PRIOR || !had_flow {
                    self.eco.cap_soc_level = v;
                }
            }
            self.eco.valid_mask |= EEM_VALID_IELOOP_FLOW;
        }

        if let Some(ctl) = delta.regen_ctl_stat {
            self.regen_ctl_stat = Some(ctl);
        }
        if let Some(soc_pct) = delta.cap_soc_pct_warn {
            self.eco.cap_soc_pct_warn = soc_pct;
            self.eco.valid_mask |= EEM_VALID_IELOOP_WARN;
        }

        let mut saw_istop_state = false;
        if let Some(v) = delta.siss_status {
            self.eco.siss_status = v;
            saw_istop_state = true;
        }
        if let Some(v) = delta.istop_lamp_green {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_LAMP_GREEN, v);
            saw_istop_state = true;
        }
        if let Some(v) = delta.istop_lamp_amber {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_LAMP_AMBER, v);
            saw_istop_state = true;
        }
        if let Some(v) = delta.istop_deny_dpf {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_DPF, v);
            saw_istop_state = true;
        }
        if let Some(v) = delta.istop_deny_nrange {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_NRANGE, v);
            saw_istop_state = true;
        }
        if let Some(v) = delta.siss_engine_state {
            self.eco.siss_engine_state = v;
            if delta.cyl_state.is_none() {
                saw_istop_state = true;
            }
        }
        if saw_istop_state {
            self.eco.valid_mask |= EEM_VALID_ISTOP_STATE;
        }

        let mut saw_readiness = false;
        if let Some(v) = delta.istop_ready {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_READY, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_pt_ready {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_PT_READY, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_deny_batt {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_BATT, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_deny_ac {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_AC, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_deny_key_cabin {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_KEY_CABIN, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_deny_steer {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_STEER, v);
            saw_readiness = true;
        }
        if let Some(v) = delta.istop_deny_brake {
            set_flag_u16(&mut self.eco.istop_flags, ISTOP_FLAG_DENY_BRAKE, v);
            saw_readiness = true;
        }
        if saw_readiness {
            self.eco.valid_mask |= EEM_VALID_ISTOP_READINESS;
        }

        if let Some(cyl) = delta.cyl_state {
            self.eco.cyl_state = cyl;
            self.eco.valid_mask |= EEM_VALID_CYL_DEACT;
        }

        if delta.regen_type.is_some()
            || delta.bisg_type.is_some()
            || delta.fuel_type_primary.is_some()
            || delta.fuel_type_fallback.is_some()
        {
            if let Some(v) = delta.regen_type {
                self.eco.regen_type = v;
            }
            if let Some(v) = delta.bisg_type {
                self.eco.bisg_type = v;
            }
            if let Some(v) = delta.fuel_type_primary {
                self.eco.fuel_type = v;
                self.has_primary_fuel_type = true;
            } else if let Some(v) = delta.fuel_type_fallback {
                if !self.has_primary_fuel_type {
                    self.eco.fuel_type = v;
                }
            }
            self.eco.valid_mask |= EEM_VALID_EQUIP_FLAGS;
        }

        if let Some(raw_oil) = delta.oil_deteriorate_lvl {
            self.eco.oil_deteriorate_lvl = raw_oil;
            self.eco.valid_mask |= EEM_VALID_OIL_DETERIOR;
        }

        if let Some(sync_mode) = delta.trip_reset_sync_mode {
            self.eco.trip_reset_sync_mode = sync_mode;
        }

        if self.eco != prev && !self.eco.is_empty() {
            let new_flow = (
                self.eco.energy_flow_state,
                self.eco.regen_type,
                self.eco.bisg_type,
                self.eco.fuel_type,
                self.eco.istop_flags & ISTOP_FLAG_READY,
                self.eco.valid_mask
                    & (EEM_VALID_IELOOP_FLOW | EEM_VALID_EQUIP_FLAGS | EEM_VALID_ISTOP_READINESS),
            );
            let immediate_ipc = !delta.is_continuous_tick || prev.valid_mask != self.eco.valid_mask;
            let force_flight = new_flow != prev_flow;
            self.schedule_eco_emit(now_ms, immediate_ipc, force_flight, &mut out);
        }
        out
    }

    /// Apply a decoded maintenance delta (`0x011E`, `0x0157`, `0x0143`, `0x0121`).
    pub fn on_maint_delta(&mut self, delta: &MaintBusDelta) -> EcoStepOutput {
        let mut out = EcoStepOutput::default();
        let prev = self.maint;

        if let Some(raw_oil) = delta.oil_deteriorate_raw {
            match decode_oil_deterioration_pct(raw_oil) {
                Some(pct) => {
                    self.maint.oil_deterioration_pct = pct;
                    self.maint.valid_mask |= MAINT_VALID_OIL_DTR_PCT;
                }
                None => {
                    self.maint.oil_deterioration_pct = 0xFF;
                    self.maint.valid_mask &= !MAINT_VALID_OIL_DTR_PCT;
                }
            }
        }
        if let Some(v) = delta.oil_deterioration_warn {
            self.maint.oil_deterioration_warn = v;
            self.maint.valid_mask |= MAINT_VALID_OIL_DTR_WARN;
        }
        if let Some(v) = delta.oil_deterioration_active {
            self.maint.oil_deterioration_active = v;
            self.maint.valid_mask |= MAINT_VALID_OIL_DTR_ACTIVE;
        }
        if let Some(v) = delta.oil_deterioration_reset_echo {
            self.maint.oil_deterioration_reset_echo = v;
            self.maint.valid_mask |= MAINT_VALID_OIL_DTR_RESET_ECHO;
        }
        if let Some(v) = delta.oil_level_monitor {
            self.maint.oil_level_monitor = v;
            self.maint.valid_mask |= MAINT_VALID_OIL_LEVEL_MONITOR;
        }
        if let Some(v) = delta.oil_level_sens_warn {
            self.maint.oil_level_sens_warn = v;
            self.maint.valid_mask |= MAINT_VALID_OIL_LEVEL_SENS_WARN;
        }
        if let Some(v) = delta.maint_wrench_active {
            self.maint.maint_wrench_active = v;
            self.maint.valid_mask |= MAINT_VALID_MAINT_WRENCH;
        }
        if let Some(v) = delta.fuel_type {
            self.maint.fuel_type = v;
            self.maint.valid_mask |= MAINT_VALID_FUEL_TYPE;
        }
        if let Some(v) = delta.ols_variant {
            self.maint.ols_variant = v;
            self.maint.valid_mask |= MAINT_VALID_OLS_VARIANT;
        }

        if self.maint != prev && !self.maint.is_empty() {
            out.emit_maint = Some(self.maint);
            self.maint_flight_logged = true;
            out.maint_flight_log = Some(self.format_maint_flight_summary());
        } else if !self.maint_flight_logged && !self.maint.is_empty() {
            self.maint_flight_logged = true;
            out.maint_flight_log = Some(self.format_maint_flight_summary());
        }
        out
    }

    /// Flush any deferred continuous `EvtEnergyEconomy` update or periodic `[eco]` flight-recorder
    /// summary once its interval has elapsed.
    pub fn tick(&mut self, now_ms: u64) -> EcoStepOutput {
        let mut out = EcoStepOutput::default();
        if self.eco_dirty && !self.eco.is_empty() {
            let due = self.last_eco_emit_ms.map_or(true, |prev| {
                now_ms.saturating_sub(prev) >= ECO_CONTINUOUS_MIN_INTERVAL_MS
            });
            if due {
                self.eco_dirty = false;
                self.last_eco_emit_ms = Some(now_ms);
                out.emit_eco = Some(self.eco);
            }
        }
        if self.eco_flight_dirty && !self.eco.is_empty() {
            let log_due = self.last_eco_flight_ms.map_or(true, |prev| {
                now_ms.saturating_sub(prev) >= ECO_FLIGHT_LOG_INTERVAL_MS
            });
            if log_due {
                self.eco_flight_dirty = false;
                self.last_eco_flight_ms = Some(now_ms);
                out.eco_flight_log = Some(self.format_eco_flight_summary());
            }
        }
        out
    }

    fn schedule_eco_emit(
        &mut self,
        now_ms: u64,
        immediate: bool,
        force_flight: bool,
        out: &mut EcoStepOutput,
    ) {
        let ipc_due = immediate
            || self.last_eco_emit_ms.map_or(true, |prev| {
                now_ms.saturating_sub(prev) >= ECO_CONTINUOUS_MIN_INTERVAL_MS
            });
        if ipc_due {
            self.eco_dirty = false;
            self.last_eco_emit_ms = Some(now_ms);
            out.emit_eco = Some(self.eco);
        } else {
            self.eco_dirty = true;
        }

        let log_due = force_flight
            || self.last_eco_flight_ms.map_or(true, |prev| {
                now_ms.saturating_sub(prev) >= ECO_FLIGHT_LOG_INTERVAL_MS
            });
        if log_due {
            self.eco_flight_dirty = false;
            self.last_eco_flight_ms = Some(now_ms);
            out.eco_flight_log = Some(self.format_eco_flight_summary());
        } else {
            self.eco_flight_dirty = true;
        }
    }

    fn format_eco_flight_summary(&self) -> String {
        let e = &self.eco;
        let ctl = self
            .regen_ctl_stat
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        format!(
            "mask=0x{:03x} regen={}W load={}W soc={}% ctl={} bars={}/{}/{} flow={} avg={} odo_p={} fuel_p={} istop=0x{:03x} cyl={} equip=r{}/b{}/f{}",
            e.valid_mask,
            e.regen_power_iel_raw,
            e.elec_load_iel_raw,
            e.cap_soc_pct_warn,
            ctl,
            e.regen_bar_lvl,
            e.cap_charge_bar_lvl,
            e.cap_to_elec_active,
            e.energy_flow_state,
            e.cluster_avg_fuel_raw,
            e.odo_pulse_total,
            e.fuel_pulse_total,
            e.istop_flags,
            e.cyl_state,
            e.regen_type,
            e.bisg_type,
            e.fuel_type,
        )
    }

    fn format_maint_flight_summary(&self) -> String {
        let m = &self.maint;
        let oil_pct = if (m.valid_mask & MAINT_VALID_OIL_DTR_PCT) != 0 {
            format!("{}%", m.oil_deterioration_pct)
        } else {
            "SNA".to_string()
        };
        format!(
            "mask=0x{:03x} oil_pct={} warn={} active={} echo={} oil_lvl={} sens_warn={} wrench={} fuel={} ols={}",
            m.valid_mask,
            oil_pct,
            m.oil_deterioration_warn,
            m.oil_deterioration_active,
            m.oil_deterioration_reset_echo,
            m.oil_level_monitor,
            m.oil_level_sens_warn,
            m.maint_wrench_active,
            m.fuel_type,
            m.ols_variant,
        )
    }
}

#[inline]
fn set_flag_u16(word: &mut u16, bit: u16, set: bool) {
    if set {
        *word |= bit;
    } else {
        *word &= !bit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod255_pulse_unwrap_handles_wraparound_and_sna() {
        let mut last = None;
        // SNA before seed is ignored
        assert_eq!(unwrap_mod255_pulse(&mut last, 0xFF), None);
        assert_eq!(last, None);
        // Seed at 250 -> delta 0
        assert_eq!(unwrap_mod255_pulse(&mut last, 250), Some(0));
        assert_eq!(last, Some(250));
        // Advance 250 -> 254 (+4)
        assert_eq!(unwrap_mod255_pulse(&mut last, 254), Some(4));
        // SNA mid-stream does not clobber `last`
        assert_eq!(unwrap_mod255_pulse(&mut last, 0xFF), None);
        assert_eq!(last, Some(254));
        // Wraparound 254 -> 0 (+1, mod 255, NOT mod 256!)
        assert_eq!(unwrap_mod255_pulse(&mut last, 0), Some(1));
        // Advance 0 -> 5 (+5)
        assert_eq!(unwrap_mod255_pulse(&mut last, 5), Some(5));
        // Unchanged sample (+0)
        assert_eq!(unwrap_mod255_pulse(&mut last, 5), Some(0));
    }

    #[test]
    fn oil_deterioration_pct_matches_stock_svcjcivwm_formula() {
        assert_eq!(decode_oil_deterioration_pct(0), None);
        assert_eq!(decode_oil_deterioration_pct(1), Some(0));
        assert_eq!(decode_oil_deterioration_pct(2), Some(10));
        assert_eq!(decode_oil_deterioration_pct(6), Some(50));
        assert_eq!(decode_oil_deterioration_pct(11), Some(100));
        assert_eq!(decode_oil_deterioration_pct(12), None);
        assert_eq!(decode_oil_deterioration_pct(0x0F), None);
        assert_eq!(decode_oil_deterioration_pct(0xFF), None);
    }

    #[test]
    fn continuous_rate_limit_and_discrete_immediate_emit_plus_cap_soc_sentinel() {
        let mut st = EcoMaintenanceState::new();

        // First pulse seeds totals at 0 and emits immediately.
        let s0 = st.on_pulses(253, 10, 1_000);
        let e0 = s0.emit_eco.expect("first pulse must emit immediately");
        assert_eq!(e0.valid_mask, EEM_VALID_PULSES);
        assert_eq!(e0.odo_pulse_total, 0);
        assert_eq!(e0.fuel_pulse_total, 0);
        assert!(s0.eco_flight_log.is_some());

        // Continuous pulse 50 ms later is throttled (< 200 ms).
        let s1 = st.on_pulses(1, 15, 1_050);
        assert!(s1.emit_eco.is_none());
        assert_eq!(st.eco_snapshot().unwrap().odo_pulse_total, 3); // 253 -> 254 -> 0 -> 1 = +3 mod 255
        assert_eq!(st.eco_snapshot().unwrap().fuel_pulse_total, 5);

        // Tick at +150 ms still throttled; tick at +200 ms flushes!
        assert!(st.tick(1_150).emit_eco.is_none());
        let s2 = st.tick(1_200);
        let e2 = s2.emit_eco.expect("deferred pulse must flush at +200 ms");
        assert_eq!(e2.odo_pulse_total, 3);
        assert_eq!(e2.fuel_pulse_total, 5);

        // Discrete i-ELOOP flow change emits immediately even 20 ms after last emit!
        let s3 = st.on_eco_delta(
            &EcoBusDelta {
                energy_flow_state: Some(2),
                cap_soc_level: Some(4),
                ..EcoBusDelta::default()
            },
            1_220,
        );
        let e3 = s3.emit_eco.expect("discrete flow must emit immediately");
        assert_eq!(e3.energy_flow_state, 2);
        assert_eq!(e3.cap_soc_level, 4);
        assert!(s3.eco_flight_log.is_some(), "flow change logs immediately");

        // CAP_SocLevel == 8 (VDM keep-prior sentinel) MUST preserve prior level 4!
        let s4 = st.on_eco_delta(
            &EcoBusDelta {
                energy_flow_state: Some(3),
                cap_soc_level: Some(8),
                ..EcoBusDelta::default()
            },
            1_240,
        );
        let e4 = s4.emit_eco.expect("flow change emits");
        assert_eq!(e4.energy_flow_state, 3);
        assert_eq!(e4.cap_soc_level, 4, "sentinel 8 must preserve prior level");
    }
}
