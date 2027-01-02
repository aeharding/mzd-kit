// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure deterministic Mazda i-ELOOP / Fuel Economy / i-stop (`EvtEnergyEconomy` `0x001E`)
//! and Maintenance (`EvtMaintenance` `0x0021`) aggregation, mod-255 pulse unwrapping,
//! rate limiting, and concise flight-recorder summarization.

mod delta;
#[cfg(test)]
mod tests;

use crate::bus::{EcoBusDelta, MaintBusDelta, MaintenanceReleaseKind};
use mzd_protocol::{
    EnergyEconomyEvent, MaintenanceActionKind, MaintenanceEvent, EEM_VALID_EQUIP_FLAGS,
    EEM_VALID_IELOOP_WARN, EEM_VALID_PULSES, EEM_VALID_REGEN_EQUIP, MAINT_VALID_FUEL_TYPE,
    MAINT_VALID_MAINT_WRENCH, MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT,
    MAINT_VALID_OIL_DTR_RESET_ECHO, MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OIL_LEVEL_MONITOR,
    MAINT_VALID_OIL_LEVEL_SENS_WARN, MAINT_VALID_OLS_VARIANT,
};

/// Minimum interval between continuous `0x0107`/`0x0149`/`0x0153`-driven `EvtEnergyEconomy`
/// emissions (`200 ms` = `<= 5 Hz`). Discrete state changes (flow, bars, DC-DC flags / 12 V cap,
/// i-stop, units, equipment) emit immediately without waiting for this throttle.
pub const ECO_CONTINUOUS_MIN_INTERVAL_MS: u64 = 200;

/// Minimum interval between periodic `[eco]` flight-recorder summaries (`15 s`) when no discrete
/// equipment, energy-flow, or i-stop readiness edge occurred.
pub const ECO_FLIGHT_LOG_INTERVAL_MS: u64 = 15_000;

/// Hold window (`15 s`) during which high-resolution `0x015E` (`0.1% / LSB`) 12 V battery SOC
/// takes precedence over coarse `0x0123 0xBF00` (`0.5% / LSB`) to prevent quantization jitter.
pub const BATT_SOC_HIRES_HOLD_MS: u64 = 15_000;

/// Mazda `0x0179 payload[2]` (`CAP_SocLevel`) keep-prior sentinel (`8`).
pub const CAP_SOC_LEVEL_KEEP_PRIOR: u8 = 8;

/// Stock `CLOCK_MONOTONIC` momentary hold (`2,000 ms`) before transmitting `0x0131 [DD 4A 00]`
/// after `ResetOilDeterioration` (`0x03`) or `SetOilMonitorMode` (`0x01 | 0x02`).
pub const MAINT_OIL_RELEASE_PULSE_MS: u64 = 2_000;

/// Stock `CLOCK_MONOTONIC` momentary hold (`1,000 ms`) before transmitting `0x0131 [DD 4F 00]`
/// after `ResetAvgFuel` (`0x01`).
pub const MAINT_FUEL_RELEASE_PULSE_MS: u64 = 1_000;

/// Unwrap one mod-`255` rolling pulse counter (`0..=254`, `0xFF` = SNA).
///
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
    /// Emitted once per change when passive live i-ELOOP hardware proof or an explicit
    /// `0x0123 BF10` `regen_type == 0` proof updates the persisted `ieloop_equipped` state.
    pub persist_ieloop_equipped: Option<bool>,
    /// Due momentary `0x00` maintenance/fuel release pulses (`0x0131 [DD 4A 00]` / `[DD 4F 00]`).
    pub maint_releases: Vec<MaintenanceReleaseKind>,
}

/// Minimum-interval emission throttle with deferred dirty flushing.
#[derive(Debug, Clone, Copy, Default)]
struct EmitGate {
    last_ms: Option<u64>,
    dirty: bool,
}

impl EmitGate {
    fn is_due(&self, now_ms: u64, interval_ms: u64) -> bool {
        self.last_ms
            .map_or(true, |prev| now_ms.saturating_sub(prev) >= interval_ms)
    }

    fn try_emit(&mut self, now_ms: u64, interval_ms: u64, force: bool) -> bool {
        if force || self.is_due(now_ms, interval_ms) {
            self.dirty = false;
            self.last_ms = Some(now_ms);
            true
        } else {
            self.dirty = true;
            false
        }
    }

    fn try_flush(&mut self, now_ms: u64, interval_ms: u64) -> bool {
        if self.dirty && self.is_due(now_ms, interval_ms) {
            self.dirty = false;
            self.last_ms = Some(now_ms);
            true
        } else {
            false
        }
    }

    fn clear_dirty(&mut self) {
        self.dirty = false;
    }
}

/// Pure, board-agnostic state machine aggregating `EvtEnergyEconomy` (`0x001E`) and
/// `EvtMaintenance` (`0x0021`) snapshots from normalized VIP/CAN deltas.
#[derive(Debug, Clone)]
pub struct EcoMaintenanceState {
    eco: EnergyEconomyEvent,
    maint: MaintenanceEvent,
    last_odo_roll: Option<u8>,
    last_fuel_pulse: Option<u8>,
    pub(super) last_hires_batt_soc_ms: Option<u64>,
    has_primary_fuel_type: bool,
    live_ieloop_proven: bool,
    persisted_ieloop_equipped: Option<bool>,
    eco_ipc: EmitGate,
    eco_flight: EmitGate,
    maint_flight_logged: bool,
    oil_release_due_ms: Option<u64>,
    fuel_release_due_ms: Option<u64>,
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
            last_hires_batt_soc_ms: None,
            has_primary_fuel_type: false,
            live_ieloop_proven: false,
            persisted_ieloop_equipped: None,
            eco_ipc: EmitGate::default(),
            eco_flight: EmitGate::default(),
            maint_flight_logged: false,
            oil_release_due_ms: None,
            fuel_release_due_ms: None,
        }
    }

    /// Arm (or cancel on explicit `0x00` avg-fuel release) the Stock `CLOCK_MONOTONIC` momentary
    /// `0x00` release pulse for `0x0131 [DD 4A]` (`2,000 ms`) or `0x0131 [DD 4F]` (`1,000 ms`).
    pub fn arm_maint_release(&mut self, kind: MaintenanceActionKind, value_u8: u8, now_ms: u64) {
        match kind {
            MaintenanceActionKind::ResetOilDeterioration
            | MaintenanceActionKind::SetOilMonitorMode => {
                self.oil_release_due_ms = Some(now_ms.saturating_add(MAINT_OIL_RELEASE_PULSE_MS));
            }
            MaintenanceActionKind::ResetAvgFuel => {
                self.fuel_release_due_ms = if value_u8 == 1 {
                    Some(now_ms.saturating_add(MAINT_FUEL_RELEASE_PULSE_MS))
                } else {
                    None
                };
            }
            _ => {}
        }
    }

    /// Earliest monotonic deadline (ms) for a pending maintenance/fuel release pulse.
    pub fn next_release_deadline_ms(&self) -> Option<u64> {
        match (self.oil_release_due_ms, self.fuel_release_due_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Immediately drain any armed maintenance/fuel release pulses (e.g. on shutdown so no
    /// non-zero `0x0131 [DD 4A/4F]` latch is left asserted across powerdown).
    pub fn flush_pending_releases(&mut self) -> Vec<MaintenanceReleaseKind> {
        let mut out = Vec::new();
        if self.oil_release_due_ms.take().is_some() {
            out.push(MaintenanceReleaseKind::OilMonitor);
        }
        if self.fuel_release_due_ms.take().is_some() {
            out.push(MaintenanceReleaseKind::AvgFuel);
        }
        out
    }

    /// Hydrate persisted `ieloop_equipped` from `hw-prefs.cfg` on cold boot so Frame-1
    /// `EvtEnergyEconomy` immediately reports `EEM_VALID_REGEN_EQUIP` without waiting for the
    /// rare `0x0123 BF10` broadcast.
    pub fn seed_ieloop_equipped(&mut self, equipped: bool) {
        self.persisted_ieloop_equipped = Some(equipped);
        self.eco.regen_type = if equipped { 2 } else { 0 };
        self.eco.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
    }

    /// Merge (or replace if `ev.is_empty()`) the cached `EvtEnergyEconomy` snapshot in simulator
    /// mode (`CmdSimInject`).
    pub fn set_sim_eco(&mut self, ev: EnergyEconomyEvent) -> EnergyEconomyEvent {
        if ev.is_empty() {
            self.eco = EnergyEconomyEvent::default();
        } else {
            self.eco.merge_from(&ev);
        }
        self.eco_ipc.clear_dirty();
        self.eco
    }

    /// Merge (or reset if `ev.is_empty()`) the cached `EvtMaintenance` snapshot in simulator mode
    /// (`CmdSimInject`).
    pub fn set_sim_maint(&mut self, ev: MaintenanceEvent) -> MaintenanceEvent {
        if ev.is_empty() {
            self.maint = MaintenanceEvent {
                oil_deterioration_pct: 0xFF,
                ..MaintenanceEvent::default()
            };
        } else {
            self.maint.merge_from(&ev);
        }
        self.maint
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
        let prev_dcdc_discrete = self.dcdc_discrete_key();
        let prev_flow = self.eco_flight_key();

        self.apply_cluster_and_ieloop_delta(delta);
        self.apply_dcdc_delta(delta);
        self.apply_batt_soc_delta(delta, now_ms);
        self.apply_istop_and_cyl_delta(delta);
        self.apply_equipment_delta(delta, &mut out);

        if let Some(raw_oil) = delta.oil_deteriorate_lvl {
            self.eco.oil_deteriorate_lvl = raw_oil;
            self.eco.valid_mask |= mzd_protocol::EEM_VALID_OIL_DETERIOR;
        }
        if let Some(sync_mode) = delta.trip_reset_sync_mode {
            self.eco.trip_reset_sync_mode = sync_mode;
        }

        if self.eco != prev && !self.eco.is_empty() {
            let immediate_ipc = !delta.is_continuous_tick
                || prev.valid_mask != self.eco.valid_mask
                || self.dcdc_discrete_key() != prev_dcdc_discrete
                || prev.regen_type != self.eco.regen_type
                || out.persist_ieloop_equipped.is_some();
            let force_flight = self.eco_flight_key() != prev_flow;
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

    /// Flush any deferred continuous `EvtEnergyEconomy` update, periodic `[eco]` flight-recorder
    /// summary, or due `CLOCK_MONOTONIC` maintenance/fuel `0x00` release pulse once elapsed.
    pub fn tick(&mut self, now_ms: u64) -> EcoStepOutput {
        let mut out = EcoStepOutput::default();
        if self.oil_release_due_ms.is_some_and(|due| now_ms >= due) {
            self.oil_release_due_ms = None;
            out.maint_releases.push(MaintenanceReleaseKind::OilMonitor);
        }
        if self.fuel_release_due_ms.is_some_and(|due| now_ms >= due) {
            self.fuel_release_due_ms = None;
            out.maint_releases.push(MaintenanceReleaseKind::AvgFuel);
        }
        if self.eco.is_empty() {
            return out;
        }
        if self
            .eco_ipc
            .try_flush(now_ms, ECO_CONTINUOUS_MIN_INTERVAL_MS)
        {
            out.emit_eco = Some(self.eco);
        }
        if self
            .eco_flight
            .try_flush(now_ms, ECO_FLIGHT_LOG_INTERVAL_MS)
        {
            out.eco_flight_log = Some(self.format_eco_flight_summary());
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
        if self
            .eco_ipc
            .try_emit(now_ms, ECO_CONTINUOUS_MIN_INTERVAL_MS, immediate)
        {
            out.emit_eco = Some(self.eco);
        }
        if self
            .eco_flight
            .try_emit(now_ms, ECO_FLIGHT_LOG_INTERVAL_MS, force_flight)
        {
            out.eco_flight_log = Some(self.format_eco_flight_summary());
        }
    }

    fn format_eco_flight_summary(&self) -> String {
        let e = &self.eco;
        let soc = if (e.valid_mask & EEM_VALID_IELOOP_WARN) != 0 && e.cap_soc_pct_warn > 100 {
            "SNA".to_string()
        } else {
            format!("{}%", e.cap_soc_pct_warn)
        };
        let ctl = if (e.valid_mask & EEM_VALID_IELOOP_WARN) != 0 {
            e.regen_ctl_stat.to_string()
        } else {
            "-".to_string()
        };
        let batt_soc = e
            .battery_soc_pct_x10()
            .map_or_else(|| "-".to_string(), |v| format!("{}.{}%", v / 10, v % 10));
        format!(
            "mask=0x{:04x} regen={}W load={}W soc={} ctl={} dcdc=0x{:02x}/u{}/o{} bars={}/{}/{} flow={} avg={} odo_p={} fuel_p={} istop=0x{:03x} cyl={} equip=r{}/b{}/f{} batt_soc={}",
            e.valid_mask,
            e.regen_power_iel_raw,
            e.elec_load_iel_raw,
            soc,
            ctl,
            e.dcdc_flags,
            e.dcdc_out_u_rq,
            e.dcdc_soc_chrg_over_u_rq,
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
            batt_soc,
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
