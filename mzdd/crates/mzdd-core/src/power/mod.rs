// SPDX-License-Identifier: GPL-3.0-or-later
//! ACC / Door-Open Stealth Pre-Wake (`0.002 A` Battery Safety), Bounded `PowerHold` (`<= 50 s`),
//! `<= 250 ms` ACC-OFF Quiesce, Smart Camera Power Policy, Early-Boot `Hold Back` Trigger,
//! and Double-Checked Fail-Closed Lifecycle Safety Interlocks.

mod battery;
mod interlocks;
mod shutdown;
mod supervisor;
#[cfg(test)]
mod tests;

pub use interlocks::{
    evaluate_lifecycle_interlock, evaluate_usb_try_interlock, verify_stock_backup,
    AccGpioDebouncer, BatteryFlashGate, CameraPowerPolicy, EarlyBootBackTrigger, InterlockInputs,
    StockBackupStatus, EARLY_BOOT_BACK_HOLD_MS, EARLY_BOOT_BACK_WINDOW_MS,
};
pub use mzd_protocol::{
    DisplayPowerMode, PowerPhase, CRITICAL_BATTERY_MV, LOW_BATTERY_CUTOFF_MV,
    LOW_BATTERY_HYSTERESIS_MV, MIN_PLAUSIBLE_BATTERY_MV, MIN_SAFE_BATTERY_MV,
};
pub use supervisor::PowerSupervisor;

use mzd_protocol::{
    ShutdownReason, BATTERY_FRESH_TTL_MS,
    UNCALIBRATED_POWER_HOLD_MS as PROTO_UNCALIBRATED_POWER_HOLD_MS,
};

/// Starter-crank ride-through ACC-OFF debounce (`3.0 s`): comfortably spans real Mazda3
/// Skyactiv-G starter cranking (`700–1,500 ms`, where the BCM sheds the ACC sense line
/// `GPIO106=1`) while genuine engine-off parking still tears down AP/CarPlay/LVDS cleanly
/// well inside Renesas VIP's `53 s` power-cut ceiling.
pub const ACC_OFF_DEBOUNCE_MS: u64 = 3_000;
/// Crank-inrush debounce (`3.0 s`) for VIP `MSG_SAFE_SHUTDOWN` (`0x00E1`) when received
/// during `Running` or `AccOffDebounce`. Starter inrush can briefly dip the 12 V rail and
/// trigger a transient `0x00E1`; genuine ACC-OFF or sustained `<= CRITICAL_BATTERY_MV`
/// still enters `Quiescing(LowVoltage)` with `>= 50 s` margin inside VIP's `53 s` ceiling.
pub const SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS: u64 = 3_000;
/// Default Door-Open Stealth Pre-Wake hold (`45 s`): comfortably covers slow entry/loading while
/// staying strictly inside `MAX_POWER_HOLD_MS` (`50 s`) and Mazda Gen-1's `53 s` VIP hardware
/// power-cut ceiling so the `<= 250 ms` clean RO `p4` quiesce + `PowerdownReady` always completes.
pub const PREWAKE_DEFAULT_HOLD_MS: u64 = 45_000;
/// Consecutive identical `5 ms` `GPIO106` (`DI_ACC_SENSE`) samples (`15 ms`) required before
/// emitting an ACC edge to the core engine (rejects contact bounce / EMI glitches).
pub const GPIO106_DEBOUNCE_SAMPLES: u8 = 3;
/// Consecutive samples `< LOW_BATTERY_CUTOFF_MV` required before ending ACC-OFF power hold.
pub const LOW_BATTERY_DEBOUNCE_SAMPLES: u8 = 2;
/// Conservative ACC-OFF power-hold ceiling (`45 s`) when calibrated ATOD telemetry has not been
/// observed (strictly inside Mazda Gen-1's `53 s` VIP hardware power-cut ceiling).
pub const UNCALIBRATED_POWER_HOLD_MS: u64 = PROTO_UNCALIBRATED_POWER_HOLD_MS as u64;
/// Renesas VIP `0x0041` (`PublicCanStatus`) state value reporting Public HS-CAN Active.
pub const PUBLIC_CAN_STATE_ACTIVE: u8 = 1;
/// Renesas VIP `0x0041` (`PublicCanStatus`) state value reporting Public HS-CAN Sleep.
pub const PUBLIC_CAN_STATE_SLEEP: u8 = 2;
/// Stock `CanInactiveTimeout` (`60 s`) bounding the `AwaitingCanSleep` wait when Public HS-CAN
/// is confirmed Active (`0x0041 == 1`, e.g. doors open after parking).
pub const CAN_SLEEP_WAIT_TIMEOUT_MS: u64 = 60_000;
/// Bounded `CLOCK_MONOTONIC` safety timeout (`10 s`) when `0x0041` has never reported Active
/// or Sleep (e.g. bench CMU or car whose CAN never reports Sleep), further clamped strictly
/// inside `VIP_POWER_CUT_CEILING_MS` so `p3` RO remount always completes before PMIC power cut.
pub const CAN_SLEEP_UNKNOWN_TIMEOUT_MS: u64 = 10_000;
pub const VIP_ALIVE_MAX_AGE_MS: u64 = 5_000;
pub const BATTERY_MAX_AGE_MS: u64 = BATTERY_FRESH_TTL_MS as u64;

/// Maximum plausible byte length of a verified Stock `TOOB` backup image (`32 MiB`).
/// Exact sector geometry is validated dynamically from Sector 0 `"TOOB"` entries (supporting
/// `74.00.324A` `7,784` sectors, 4A ADR `74.00.333A` `7,786` / `7,791` sectors, etc.).
pub const MAX_STOCK_FFX00_BACKUP_BYTES: u64 = 32 * 1024 * 1024;
pub const DEFAULT_STOCK_BACKUP_PATH: &str = "/lib/stock/ffx00-stock.bin";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerAction {
    SetPowerHold(bool),
    EmitShutdown {
        reason: ShutdownReason,
        deadline_ms: u32,
    },
    SignalPowerdownReady,
    ClearPowerdownReady,
    SyncStealth {
        stealth_dark: bool,
        stealth_muted: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerConfig {
    pub prewake_enabled: bool,
    pub prewake_timeout_ms: u64,
    pub init_acc_on: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            prewake_enabled: false,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: true,
        }
    }
}

/// Exhaustive power lifecycle state owned by [`PowerSupervisor`].
///
/// Replaces overlapping boolean flags (`prewake_active`, `stealth_dark`, `quiescing`,
/// `guest_powerdown_acked`, `powerdown_sent`) and loose `Option<u64>` timestamps so
/// contradictory phase combinations cannot exist at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLifecycle {
    /// Door-open stealth pre-wake while `ACC OFF` (`stealth_dark == true`).
    PreWake { started_ms: u64 },
    /// Normal ACC-ON driving/bench execution (`stealth_dark == false`).
    Running,
    /// Bounded `ACC_OFF_DEBOUNCE_MS` (`3 s`) starter-crank ride-through window while `ACC OFF`.
    /// Carries `stealth_dark` if Reverse paused a stealth `PreWake` quiesce.
    AccOffDebounce { started_ms: u64, stealth_dark: bool },
    /// Bounded guest-requested post-drive `PowerHold` while `ACC OFF`.
    PowerHold {
        started_ms: u64,
        battery_anchor_ms: u64,
    },
    /// Clean guest storage flush (`<= GUEST_QUIESCE_BUDGET_MS`) before VIP CAN-sleep gate.
    Quiescing {
        reason: ShutdownReason,
        started_ms: u64,
        guest_acked: bool,
        flush_pending: bool,
        fade_pending: bool,
        stealth_dark: bool,
    },
    /// Guest quiesce & LVDS fade complete; holding `0x0043='1'` and `0x0030` heartbeats until
    /// Public HS-CAN reports Sleep (`0x0041 == 2`) or the `CLOCK_MONOTONIC` safety timeout fires,
    /// then transitioning atomically to `PoweringDown` (`0x0051='1'` + `0x0043='0'`).
    AwaitingCanSleep {
        reason: ShutdownReason,
        started_ms: u64,
        entered_ms: u64,
        guest_acked: bool,
        stealth_dark: bool,
    },
    /// `PowerdownReady` already sent to VIP and hardware power hold released.
    /// Retains the originating quiesce metadata so a mid-storage-barrier GPIO wake or Reverse
    /// edge can retract an unqueued release back into `Quiescing` with its exact deadline.
    PoweringDown {
        reason: ShutdownReason,
        started_ms: u64,
        guest_acked: bool,
        stealth_dark: bool,
    },
}

impl PowerLifecycle {
    #[inline]
    pub const fn to_power_phase(self) -> PowerPhase {
        match self {
            Self::PreWake { .. } => PowerPhase::PreWake,
            Self::Running => PowerPhase::Running,
            Self::AccOffDebounce { .. } => PowerPhase::AccOffDebounce,
            Self::PowerHold { .. } => PowerPhase::PowerHold,
            Self::Quiescing { .. } | Self::AwaitingCanSleep { .. } => PowerPhase::Quiescing,
            Self::PoweringDown { .. } => PowerPhase::PoweringDown,
        }
    }

    /// Normalized Layer-1 display power mode (`Awake | StealthDark | Quiescing`).
    ///
    /// Absorbs `< 3 s` starter-crank `AccOffDebounce { stealth_dark: false }` dips as `Awake`
    /// while mapping `PreWake` (and stealth-paused `AccOffDebounce { stealth_dark: true }`) to
    /// `StealthDark`, and `PowerHold | Quiescing | AwaitingCanSleep | PoweringDown` to `Quiescing`.
    #[inline]
    pub const fn display_power_mode(self) -> DisplayPowerMode {
        match self {
            Self::Running
            | Self::AccOffDebounce {
                stealth_dark: false,
                ..
            } => DisplayPowerMode::Awake,
            Self::PreWake { .. }
            | Self::AccOffDebounce {
                stealth_dark: true, ..
            } => DisplayPowerMode::StealthDark,
            Self::PowerHold { .. }
            | Self::Quiescing { .. }
            | Self::AwaitingCanSleep { .. }
            | Self::PoweringDown { .. } => DisplayPowerMode::Quiescing,
        }
    }

    #[inline]
    pub const fn is_prewake(self) -> bool {
        matches!(self, Self::PreWake { .. })
    }

    #[inline]
    pub const fn is_stealth_dark(self) -> bool {
        match self {
            Self::PreWake { .. } => true,
            Self::Running | Self::PowerHold { .. } => false,
            Self::AccOffDebounce { stealth_dark, .. }
            | Self::Quiescing { stealth_dark, .. }
            | Self::AwaitingCanSleep { stealth_dark, .. }
            | Self::PoweringDown { stealth_dark, .. } => stealth_dark,
        }
    }

    /// True once clean shutdown quiescing has started, including `AwaitingCanSleep` and `PoweringDown`.
    #[inline]
    pub const fn is_quiescing(self) -> bool {
        matches!(
            self,
            Self::Quiescing { .. } | Self::AwaitingCanSleep { .. } | Self::PoweringDown { .. }
        )
    }

    #[inline]
    pub const fn is_awaiting_can_sleep(self) -> bool {
        matches!(self, Self::AwaitingCanSleep { .. })
    }

    #[inline]
    pub const fn is_powering_down(self) -> bool {
        matches!(self, Self::PoweringDown { .. })
    }

    #[inline]
    pub const fn is_post_drive_hold(self) -> bool {
        matches!(self, Self::PowerHold { .. })
    }
}

/// Explicit state of VIP `MSG_SAFE_SHUTDOWN` (`0x00E1`) supervision.
///
/// Replaces loose `(safe_shutdown_seen, safe_shutdown_since_ms)` state so a crank-debounced
/// `0x00E1` can never lose its debounce timestamp or drift out of sync with confirmation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SafeShutdownLatch {
    #[default]
    None,
    PendingCrankDebounce {
        armed_at_ms: u64,
    },
    Confirmed,
}

impl SafeShutdownLatch {
    #[inline]
    pub const fn is_seen(self) -> bool {
        !matches!(self, Self::None)
    }

    #[inline]
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::PendingCrankDebounce { .. })
    }

    #[inline]
    pub const fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }

    /// Escalate a pending crank-debounce latch to `Confirmed`, returning `true` if it was pending.
    #[inline]
    pub(crate) fn confirm_if_pending(&mut self) -> bool {
        if matches!(self, Self::PendingCrankDebounce { .. }) {
            *self = Self::Confirmed;
            true
        } else {
            false
        }
    }
}
