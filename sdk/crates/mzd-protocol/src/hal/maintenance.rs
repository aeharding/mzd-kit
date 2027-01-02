// SPDX-License-Identifier: GPL-3.0-or-later
//! Maintenance oil-life and schedule (`0x0021`) event and typed `CmdMaintenanceAction` (`0x0142`) builders.

/// Presence bitmask bits for [`MaintenanceEvent`] (`MZD_MAINT_VALID_*` in `sdk/include/mzd.h`).
pub const MAINT_VALID_OIL_DTR_PCT: u32 = 1 << 0;
pub const MAINT_VALID_OIL_DTR_WARN: u32 = 1 << 1;
pub const MAINT_VALID_OIL_DTR_ACTIVE: u32 = 1 << 2;
pub const MAINT_VALID_OIL_DTR_RESET_ECHO: u32 = 1 << 3;
pub const MAINT_VALID_OIL_LEVEL_MONITOR: u32 = 1 << 4;
pub const MAINT_VALID_OIL_LEVEL_SENS_WARN: u32 = 1 << 5;
/// Legacy v0.6.0 bitmask name for `0x0143` slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule /
/// Canada flexible-oil inhibit flag (NOT a live dash maintenance wrench telltale).
/// Prefer [`MAINT_VALID_FIXED_SCHED_INHIBIT`] in new code.
pub const MAINT_VALID_MAINT_WRENCH: u32 = 1 << 6;
/// Accurate alias for [`MAINT_VALID_MAINT_WRENCH`] (`1 << 6`, wire-compatible with v0.6.0):
/// presence bit for `0x0143` slot 1 (`MntSwtch_B_Actl`, HEC fixed-schedule / Canada flexible-oil
/// inhibit flag; `1` = flexible oil monitor inhibited / fixed-schedule market).
pub const MAINT_VALID_FIXED_SCHED_INHIBIT: u32 = MAINT_VALID_MAINT_WRENCH;
pub const MAINT_VALID_FUEL_TYPE: u32 = 1 << 7;
pub const MAINT_VALID_OLS_VARIANT: u32 = 1 << 8;

/// Normalized vehicle oil-life, oil-level monitor, and maintenance schedule inhibit snapshot
/// (`EvtMaintenance`, `0x0021`, fixed 24 B C-ABI `struct mzd_evt_maintenance`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// **Important semantics:**
/// - `oil_deterioration_pct` reports **oil life remaining** (`100` = fresh oil right after reset,
///   `0` = oil change due, `0xFF` = SNA).
/// - `maint_wrench_active` (wire field name kept for `v0.6.0` ABI compatibility) carries `0x0143`
///   slot 1 (`MntSwtch_B_Actl`), which is the HEC **fixed-schedule / Canada flexible-oil inhibit**
///   flag — **not** a live dashboard maintenance wrench telltale.
/// - Prefer [`Self::oil_life_pct`], [`Self::is_oil_warning_active`], and
///   [`Self::is_fixed_schedule_inhibit`] instead of inspecting raw `valid_mask` bits directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceEvent {
    pub valid_mask: u32,
    /// Oil life remaining percentage (`100` = fresh oil, `0` = oil change due, `0xFF` = SNA).
    pub oil_deterioration_pct: u8,
    pub oil_deterioration_warn: u8,
    pub oil_deterioration_active: u8,
    pub oil_deterioration_reset_echo: u8,
    pub oil_level_monitor: u8,
    pub oil_level_sens_warn: u8,
    /// Raw `0x0143` slot 1 (`MntSwtch_B_Actl`): HEC fixed-schedule / Canada flexible-oil inhibit
    /// flag (`0` = flexible allowed, non-zero = fixed-schedule / flexible inhibited; NOT a live
    /// dash maintenance wrench indicator). Field name preserved for `v0.6.0` wire/source ABI.
    pub maint_wrench_active: u8,
    pub fuel_type: u8,
    pub ols_variant: u8,
}

impl MaintenanceEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// Validated oil life remaining percentage (`0..=100`, where `100` is fresh oil and `0` is
    /// oil change due), gated on [`MAINT_VALID_OIL_DTR_PCT`] and rejecting `0xFF` / `> 100` SNA.
    #[inline]
    pub const fn oil_life_pct(&self) -> Option<u8> {
        if (self.valid_mask & MAINT_VALID_OIL_DTR_PCT) != 0 && self.oil_deterioration_pct <= 100 {
            Some(self.oil_deterioration_pct)
        } else {
            None
        }
    }

    /// True when the flexible oil-life warning (`MAINT_VALID_OIL_DTR_WARN`) is valid and active.
    #[inline]
    pub const fn is_oil_warning_active(&self) -> bool {
        (self.valid_mask & MAINT_VALID_OIL_DTR_WARN) != 0 && self.oil_deterioration_warn != 0
    }

    /// True when `0x0143` slot 1 (`MntSwtch_B_Actl`, [`MAINT_VALID_FIXED_SCHED_INHIBIT`]) is valid
    /// and non-zero, indicating the cluster enforces fixed-schedule maintenance (e.g. Canada
    /// market flexible-oil inhibit) rather than flexible oil-life monitoring.
    #[inline]
    pub const fn is_fixed_schedule_inhibit(&self) -> bool {
        (self.valid_mask & MAINT_VALID_FIXED_SCHED_INHIBIT) != 0 && self.maint_wrench_active != 0
    }

    /// Wire-compatible `v0.6.0` alias for [`Self::is_fixed_schedule_inhibit`].
    ///
    /// Note: `0x0143` slot 1 (`MntSwtch_B_Actl`) is the HEC fixed-schedule / Canada flexible-oil
    /// inhibit flag, NOT a live dashboard maintenance wrench telltale.
    #[inline]
    pub const fn is_wrench_active(&self) -> bool {
        self.is_fixed_schedule_inhibit()
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & MAINT_VALID_OIL_DTR_PCT) != 0 {
            self.oil_deterioration_pct = delta.oil_deterioration_pct;
        }
        if (m & MAINT_VALID_OIL_DTR_WARN) != 0 {
            self.oil_deterioration_warn = delta.oil_deterioration_warn;
        }
        if (m & MAINT_VALID_OIL_DTR_ACTIVE) != 0 {
            self.oil_deterioration_active = delta.oil_deterioration_active;
        }
        if (m & MAINT_VALID_OIL_DTR_RESET_ECHO) != 0 {
            self.oil_deterioration_reset_echo = delta.oil_deterioration_reset_echo;
        }
        if (m & MAINT_VALID_OIL_LEVEL_MONITOR) != 0 {
            self.oil_level_monitor = delta.oil_level_monitor;
        }
        if (m & MAINT_VALID_OIL_LEVEL_SENS_WARN) != 0 {
            self.oil_level_sens_warn = delta.oil_level_sens_warn;
        }
        if (m & MAINT_VALID_MAINT_WRENCH) != 0 {
            self.maint_wrench_active = delta.maint_wrench_active;
        }
        if (m & MAINT_VALID_FUEL_TYPE) != 0 {
            self.fuel_type = delta.fuel_type;
        }
        if (m & MAINT_VALID_OLS_VARIANT) != 0 {
            self.ols_variant = delta.ols_variant;
        }
        self.valid_mask |= m;
    }
}

/// Action codes for [`MaintenanceAction`] (`MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`).
pub const MAINT_ACTION_POLL_ENGINE_CONF: u8 = 0;
pub const MAINT_ACTION_RESET_OIL_DETERIORATION: u8 = 1;
pub const MAINT_ACTION_SET_SCHEDULED_DIST: u8 = 2;
pub const MAINT_ACTION_SET_SCHEDULED_PERIOD: u8 = 3;
pub const MAINT_ACTION_RESET_SCHEDULED_MAINT: u8 = 4;
pub const MAINT_ACTION_RESET_TIRE_ROTATION: u8 = 5;
pub const MAINT_ACTION_RESET_OIL_CHANGE: u8 = 6;
pub const MAINT_ACTION_RESET_AVG_FUEL: u8 = 7;
pub const MAINT_ACTION_SET_OIL_MONITOR_MODE: u8 = 8;

/// Maximum valid 17-bit scheduled maintenance distance / inactive sentinel for
/// `MAINT_ACTION_SET_SCHEDULED_DIST` (`0x0145 [D9 30 u32 LE]`).
pub const MAINT_SCHED_DIST_MAX: u32 = 0x0001_FFFF;

/// Inactive sentinel for `MAINT_ACTION_SET_SCHEDULED_PERIOD` (`0x0145 [D9 31 u8]`).
pub const MAINT_SCHED_PERIOD_INACTIVE: u8 = 67;

/// Typed maintenance action enum (`0..=8`) matching `MZD_MAINT_ACTION_*` in `sdk/include/mzd.h`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaintenanceActionKind {
    PollEngineConf = 0,
    ResetOilDeterioration = 1,
    SetScheduledDist = 2,
    SetScheduledPeriod = 3,
    ResetScheduledMaint = 4,
    ResetTireRotation = 5,
    ResetOilChange = 6,
    ResetAvgFuel = 7,
    SetOilMonitorMode = 8,
}

impl TryFrom<u8> for MaintenanceActionKind {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::PollEngineConf),
            1 => Ok(Self::ResetOilDeterioration),
            2 => Ok(Self::SetScheduledDist),
            3 => Ok(Self::SetScheduledPeriod),
            4 => Ok(Self::ResetScheduledMaint),
            5 => Ok(Self::ResetTireRotation),
            6 => Ok(Self::ResetOilChange),
            7 => Ok(Self::ResetAvgFuel),
            8 => Ok(Self::SetOilMonitorMode),
            other => Err(other),
        }
    }
}

/// Maintenance / fuel-reset command payload (`CmdMaintenanceAction`, `0x0142`, fixed 8 B C-ABI
/// `struct mzd_cmd_maintenance_action`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceAction {
    pub action: u8,
    pub value_u8: u8,
    pub distance_u32: u32,
}

impl MaintenanceAction {
    #[inline]
    pub fn kind(&self) -> Result<MaintenanceActionKind, u8> {
        MaintenanceActionKind::try_from(self.action)
    }

    /// Validate `action` discriminant and wire parameter bounds against Stock `vip.bin` /
    /// factory OEM maintenance and energy-economy invariants (single source of truth for `mzdd` & `mzd-vm`).
    pub fn validate(&self) -> Result<MaintenanceActionKind, &'static str> {
        let kind = self.kind().map_err(|_| "unknown maintenance action")?;
        match kind {
            MaintenanceActionKind::PollEngineConf
            | MaintenanceActionKind::ResetOilDeterioration => Ok(kind),
            MaintenanceActionKind::SetScheduledDist => {
                if self.distance_u32 > MAINT_SCHED_DIST_MAX {
                    Err("scheduled distance must be <= 0x0001_FFFF")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::SetScheduledPeriod => {
                if self.value_u8 > MAINT_SCHED_PERIOD_INACTIVE || self.value_u8 == 31 {
                    Err("scheduled period must be <= 67 and != 31")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::ResetScheduledMaint
            | MaintenanceActionKind::ResetTireRotation
            | MaintenanceActionKind::ResetOilChange
            | MaintenanceActionKind::ResetAvgFuel => {
                if self.value_u8 > 1 {
                    Err("maintenance reset value must be 0 or 1")
                } else {
                    Ok(kind)
                }
            }
            MaintenanceActionKind::SetOilMonitorMode => {
                if self.value_u8 != 1 && self.value_u8 != 2 {
                    Err("oil monitor mode must be 1 (Fixed) or 2 (Flexible)")
                } else {
                    Ok(kind)
                }
            }
        }
    }

    pub const fn poll_engine_conf() -> Self {
        Self {
            action: MAINT_ACTION_POLL_ENGINE_CONF,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    pub const fn reset_oil_deterioration() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_DETERIORATION,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    pub const fn set_scheduled_dist(distance_u32: u32) -> Self {
        Self {
            action: MAINT_ACTION_SET_SCHEDULED_DIST,
            value_u8: 0,
            distance_u32,
        }
    }

    pub const fn set_scheduled_period(period_u8: u8) -> Self {
        Self {
            action: MAINT_ACTION_SET_SCHEDULED_PERIOD,
            value_u8: period_u8,
            distance_u32: 0,
        }
    }

    /// Encode remaining days until scheduled maintenance into Mazda's `0x0145 [D9 31]` wire byte.
    ///
    /// - `None` or `> 1080` days -> [`MAINT_SCHED_PERIOD_INACTIVE`] (`67`)
    /// - `<= 0` days -> `0`
    /// - `1..=30` days -> literal `1..=30`
    /// - `31..=1080` days -> `ceil(days / 30)` clamped to `2..=36` months plus `30` (`32..=66`)
    ///
    /// Never emits the invalid wire value `31`.
    #[inline]
    pub const fn encode_scheduled_period_days(remaining_days: Option<i32>) -> u8 {
        match remaining_days {
            None => MAINT_SCHED_PERIOD_INACTIVE,
            Some(d) if d > 1_080 => MAINT_SCHED_PERIOD_INACTIVE,
            Some(d) if d <= 0 => 0,
            Some(d) if d <= 30 => d as u8,
            Some(d) => {
                let months = (d + 29) / 30;
                let clamped = if months < 2 {
                    2
                } else if months > 36 {
                    36
                } else {
                    months
                };
                (clamped + 30) as u8
            }
        }
    }

    /// Set scheduled maintenance period from remaining days (never emits invalid wire value `31`).
    #[inline]
    pub const fn set_scheduled_period_days(remaining_days: Option<i32>) -> Self {
        Self::set_scheduled_period(Self::encode_scheduled_period_days(remaining_days))
    }

    /// Clear / disable the cluster scheduled maintenance distance reminder (`MAINT_SCHED_DIST_MAX`).
    #[inline]
    pub const fn clear_scheduled_dist() -> Self {
        Self::set_scheduled_dist(MAINT_SCHED_DIST_MAX)
    }

    /// Clear / disable the cluster scheduled maintenance time reminder (`MAINT_SCHED_PERIOD_INACTIVE`).
    #[inline]
    pub const fn clear_scheduled_period() -> Self {
        Self::set_scheduled_period(MAINT_SCHED_PERIOD_INACTIVE)
    }

    /// Clear the cluster scheduled-maintenance due flag (`0x0131 [DD 52 00]`).
    #[inline]
    pub const fn clear_scheduled_maint() -> Self {
        Self {
            action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster scheduled-maintenance flag due (`0x0131 [DD 52 01]`).
    #[inline]
    pub const fn set_scheduled_maint_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_SCHEDULED_MAINT,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Clear the cluster tire-rotation due flag (`0x0131 [DD 53 00]`).
    #[inline]
    pub const fn clear_tire_rotation() -> Self {
        Self {
            action: MAINT_ACTION_RESET_TIRE_ROTATION,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster tire-rotation flag due (`0x0131 [DD 53 01]`).
    #[inline]
    pub const fn set_tire_rotation_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_TIRE_ROTATION,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Clear the cluster oil-change due flag (`0x0131 [DD 54 00]`).
    #[inline]
    pub const fn clear_oil_change() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_CHANGE,
            value_u8: 0,
            distance_u32: 0,
        }
    }

    /// Mark the cluster oil-change flag due (`0x0131 [DD 54 01]`).
    #[inline]
    pub const fn set_oil_change_due() -> Self {
        Self {
            action: MAINT_ACTION_RESET_OIL_CHANGE,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Reset cluster average fuel economy (`0x0131 [DD 4F 01]`).
    #[inline]
    pub const fn reset_avg_fuel() -> Self {
        Self {
            action: MAINT_ACTION_RESET_AVG_FUEL,
            value_u8: 1,
            distance_u32: 0,
        }
    }

    /// Set PCM oil monitor mode to Fixed (`0x0131 [DD 4A 01]`, disabling Flexible oil life).
    #[inline]
    pub const fn set_oil_monitor_fixed() -> Self {
        Self::set_oil_monitor_mode(1)
    }

    /// Set PCM oil monitor mode to Flexible (`0x0131 [DD 4A 02]`).
    #[inline]
    pub const fn set_oil_monitor_flexible() -> Self {
        Self::set_oil_monitor_mode(2)
    }

    pub const fn set_oil_monitor_mode(mode: u8) -> Self {
        Self {
            action: MAINT_ACTION_SET_OIL_MONITOR_MODE,
            value_u8: mode,
            distance_u32: 0,
        }
    }
}
