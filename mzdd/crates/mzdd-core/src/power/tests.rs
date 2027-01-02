// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for typed [`PowerLifecycle`], [`SafeShutdownLatch`], and lifecycle safety interlocks.

use super::*;
use mzd_protocol::{
    AckStatus, CarKey, IgnitionState, InterlockBlock, ShutdownReason, GUEST_QUIESCE_BUDGET_MS,
    MAX_POWER_HOLD_MS,
};

#[test]
fn stealth_prewake_honors_45s_ceiling_and_quiesce_deadline() {
    assert_eq!(PREWAKE_DEFAULT_HOLD_MS, 45_000);
    assert!(
        PREWAKE_DEFAULT_HOLD_MS + u64::from(GUEST_QUIESCE_BUDGET_MS)
            <= u64::from(MAX_POWER_HOLD_MS)
    );
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(p.is_prewake_active());
    assert!(p.is_stealth_dark());
    assert_eq!(p.lifecycle(), PowerLifecycle::PreWake { started_ms: 0 });
    assert!(p.tick(44_900, false).is_empty());
    assert_eq!(
        p.tick(45_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::Quiescing {
            reason: ShutdownReason::AccOff,
            started_ms: 45_000,
            guest_acked: false,
            flush_pending: false,
            fade_pending: false,
            stealth_dark: true,
        }
    );
    assert!(p.is_stealth_dark());
    // At +250 ms guest quiesce timeout, transitions into AwaitingCanSleep (holding 0x0051='1'
    // until Public CAN Sleep 0x0041==2 or bounded safety deadline).
    assert!(p.tick(45_250, false).is_empty());
    assert!(p.is_awaiting_can_sleep());
    assert_eq!(
        p.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::PoweringDown {
            reason: ShutdownReason::AccOff,
            started_ms: 45_000,
            guest_acked: false,
            stealth_dark: true,
        }
    );
    assert!(p.is_stealth_dark());
    assert!(p.is_quiescing());
}

#[test]
fn gpio106_debouncer_rejects_glitches_and_sysfs_errors() {
    let mut deb = AccGpioDebouncer::new(false);
    assert!(!deb.confirmed_acc_on());
    for _ in 0..10 {
        assert_eq!(deb.sample_raw_high(Ok(true)), None);
    }
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert!(!deb.confirmed_acc_on());

    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Err(())), None);
    assert!(!deb.confirmed_acc_on());
}

#[test]
fn gpio106_debouncer_active_low_polarity_glitch_filter_and_edge_only() {
    let mut deb = AccGpioDebouncer::new(false);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), None);
    assert_eq!(deb.sample_raw_high(Ok(false)), Some(true));
    assert!(deb.confirmed_acc_on());

    for _ in 0..20 {
        assert_eq!(deb.sample_raw_high(Ok(false)), None);
    }
    for _ in 0..10 {
        assert_eq!(deb.sample_raw_high(Err(())), None);
    }
    assert!(deb.confirmed_acc_on());

    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
    assert_eq!(deb.sample_raw_high(Ok(true)), Some(false));
    assert!(!deb.confirmed_acc_on());
    assert_eq!(deb.sample_raw_high(Ok(true)), None);
}

#[test]
fn interlocks_and_early_boot_back_and_camera_power_policy() {
    let inp = InterlockInputs {
        reverse_active: false,
        acc_on: true,
        safe_shutdown: SafeShutdownLatch::None,
        vip_alive: true,
        speed_kph_x10: 0,
        battery_gate: BatteryFlashGate::Insufficient,
        stock_backup: StockBackupStatus::Verified,
    };
    assert_eq!(
        evaluate_lifecycle_interlock(inp, false),
        InterlockBlock::None
    );
    assert_eq!(
        evaluate_lifecycle_interlock(inp, true),
        InterlockBlock::LowBattery
    );
    let no_backup = InterlockInputs {
        stock_backup: StockBackupStatus::Unverified,
        ..inp
    };
    assert_eq!(
        evaluate_lifecycle_interlock(no_backup, false),
        InterlockBlock::UnverifiedBackup
    );
    assert_eq!(
        evaluate_usb_try_interlock(no_backup),
        InterlockBlock::None,
        "Try Live must not require internal stock backup or 11.0V flash gate"
    );

    let mut cam = CameraPowerPolicy::default();
    assert_eq!(cam.evaluate(0, false, false, true, 0), Some(true));
    assert_eq!(cam.evaluate(35_000, false, false, true, 250), None);
    assert_eq!(cam.evaluate(45_000, false, false, true, 250), Some(false));
    assert_eq!(cam.evaluate(46_000, false, false, true, 100), Some(true));
    assert_eq!(cam.evaluate(47_000, false, true, true, 0), Some(false));
    assert_eq!(cam.evaluate(47_100, true, true, false, 0), Some(true));
}

#[test]
fn early_boot_back_trigger_honors_hold_window_and_safety_blocks() {
    let mut trig = EarlyBootBackTrigger::new(false);
    assert!(!trig.on_key(CarKey::Nav, true, 100, false, 0));
    assert!(!trig.on_key(CarKey::Back, true, 100, true, 0));
    assert!(!trig.on_key(CarKey::Back, true, 100, false, 10));
    assert!(!trig.on_key(CarKey::Back, true, 200, false, 0));
    assert!(!trig.tick(600, false, 0));
    assert!(!trig.on_key(CarKey::Back, false, 600, false, 0));

    assert!(!trig.on_key(CarKey::Back, true, 2_000, false, 0));
    assert_eq!(
        trig.hold_deadline_ms(),
        Some(2_000 + EARLY_BOOT_BACK_HOLD_MS)
    );
    assert!(!trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS - 1, false, 0));
    assert!(trig.tick(2_000 + EARLY_BOOT_BACK_HOLD_MS, false, 0));
    assert!(!trig.is_armed());
    assert!(!trig.tick(4_000, false, 0));

    let mut mid_rev = EarlyBootBackTrigger::new(false);
    assert!(!mid_rev.on_key(CarKey::Back, true, 500, false, 0));
    assert!(!mid_rev.tick(1_000, true, 0));
    assert_eq!(mid_rev.hold_deadline_ms(), None);

    let mut already = EarlyBootBackTrigger::new(true);
    assert!(!already.on_key(CarKey::Back, true, 100, false, 0));
    assert!(!already.tick(1_500, false, 0));

    let mut late = EarlyBootBackTrigger::new(false);
    assert!(!late.on_key(CarKey::Back, true, EARLY_BOOT_BACK_WINDOW_MS + 1, false, 0));
    assert!(!late.is_armed());
}

#[test]
fn acc_only_mode_stays_awake_on_ignition_off_and_genuine_acc_off_still_shuts_down() {
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: false,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    assert!(p.acc_on());

    assert!(p.on_ignition(IgnitionState::Off, 1_000).is_empty());
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Off);
    assert!(!p.is_quiescing());
    assert!(p.tick(15_000, false).is_empty());

    assert!(p.on_acc_changed(false, 20_000).is_empty());
    assert!(!p.acc_on());
    assert!(p.tick(20_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
    assert_eq!(
        p.tick(20_000 + ACC_OFF_DEBOUNCE_MS, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_quiescing());

    let wake = p.on_ignition(IgnitionState::Run, 20_000 + ACC_OFF_DEBOUNCE_MS + 100);
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Run);
    assert!(!p.is_quiescing());
    assert!(wake.contains(&PowerAction::SetPowerHold(true)));
}

#[test]
fn flash_battery_guard_is_11v_while_acc_off_cutoffs_stay_unchanged() {
    assert_eq!(MIN_SAFE_BATTERY_MV, 11_000);
    assert_eq!(LOW_BATTERY_CUTOFF_MV, 11_900);
    assert_eq!(CRITICAL_BATTERY_MV, 11_500);

    let mut p = PowerSupervisor::new(PowerConfig::default());
    assert!(!p.is_battery_fresh_and_safe(1_000));

    assert_eq!(p.on_battery_mv(10_999, 1_000), Some(10_999));
    assert!(!p.is_battery_fresh_and_safe(1_000));

    assert_eq!(p.on_battery_mv(11_000, 2_000), Some(11_000));
    assert!(p.is_battery_fresh_and_safe(2_000));
    assert!(!p.is_battery_fresh_and_safe(2_000 + BATTERY_MAX_AGE_MS + 1));
}

#[test]
fn gpio106_acc_off_ignores_lagging_can_ignition_frames() {
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.on_ignition(IgnitionState::Run, 1_000);
    assert!(p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Run);

    assert!(p.on_gpio106_acc(false, 10_000, false).is_empty());
    assert!(!p.acc_on());
    assert_eq!(p.ignition, IgnitionState::Off);
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);

    for (ts, ign) in [
        (10_100u64, IgnitionState::Run),
        (10_200, IgnitionState::Acc),
        (10_350, IgnitionState::Start),
        (10_450, IgnitionState::Run),
    ] {
        assert!(p.on_ignition(ign, ts).is_empty());
        assert!(!p.acc_on());
        assert_eq!(p.ignition, IgnitionState::Off);
        assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    }

    assert!(p.tick(10_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
    assert_eq!(
        p.tick(10_000 + ACC_OFF_DEBOUNCE_MS, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_quiescing());
    assert!(p
        .on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 50)
        .is_empty());
    assert!(p.is_quiescing());

    let wake = p.on_gpio106_acc(true, 10_000 + ACC_OFF_DEBOUNCE_MS + 100, false);
    assert!(p.acc_on());
    assert!(!p.is_quiescing());
    assert!(wake.contains(&PowerAction::SetPowerHold(true)));
    let _ = p.on_ignition(IgnitionState::Run, 10_000 + ACC_OFF_DEBOUNCE_MS + 200);
    assert_eq!(p.ignition, IgnitionState::Run);
}

#[test]
fn stealth_prewake_ignores_lagging_can_ignition_frames() {
    let mut pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(pw.is_prewake_active());
    assert!(pw.is_stealth_dark());
    for ign in [IgnitionState::Acc, IgnitionState::Run, IgnitionState::Start] {
        assert!(pw.on_ignition(ign, 500).is_empty());
        assert!(pw.is_prewake_active());
        assert!(pw.is_stealth_dark());
        assert_eq!(pw.ignition, IgnitionState::Off);
    }
    let pw_wake = pw.on_gpio106_acc(true, 2_000, false);
    assert!(!pw.is_prewake_active());
    assert!(!pw.is_stealth_dark());
    assert!(pw.acc_on());
    assert!(pw_wake.contains(&PowerAction::SyncStealth {
        stealth_dark: false,
        stealth_muted: false,
    }));
}

#[test]
fn safe_shutdown_ignores_lagging_can_ignition_frames() {
    let mut ss = PowerSupervisor::new(PowerConfig::default());
    let _ = ss.on_gpio106_acc(true, 100, false);
    let _ = ss.on_battery_sample(11_400, 900, false);
    assert!(ss.on_safe_shutdown(1_000).is_empty());
    assert_eq!(
        ss.safe_shutdown(),
        SafeShutdownLatch::PendingCrankDebounce { armed_at_ms: 1_000 }
    );
    assert!(ss.on_ignition(IgnitionState::Run, 1_100).is_empty());
    assert!(ss.is_safe_shutdown_pending());
    let ss_fire = ss.tick(1_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, false);
    assert_eq!(ss.safe_shutdown(), SafeShutdownLatch::Confirmed);
    assert!(ss.is_quiescing());
    assert!(ss_fire.contains(&PowerAction::EmitShutdown {
        reason: ShutdownReason::LowVoltage,
        deadline_ms: GUEST_QUIESCE_BUDGET_MS,
    }));
    assert!(ss.on_ignition(IgnitionState::Run, 4_100).is_empty());
    assert!(ss.is_quiescing());

    let mut ss_pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    let ss_pw_acts = ss_pw.on_safe_shutdown(1_000);
    assert_eq!(ss_pw.safe_shutdown(), SafeShutdownLatch::Confirmed);
    assert!(ss_pw.is_quiescing());
    assert!(ss_pw_acts.contains(&PowerAction::EmitShutdown {
        reason: ShutdownReason::LowVoltage,
        deadline_ms: GUEST_QUIESCE_BUDGET_MS,
    }));
    assert!(ss_pw.on_ignition(IgnitionState::Run, 1_100).is_empty());
    assert!(ss_pw.is_quiescing());
}

#[test]
fn starter_crank_rides_through_koeo_low_voltage_and_transient_safe_shutdown() {
    assert_eq!(ACC_OFF_DEBOUNCE_MS, 3_000);
    assert_eq!(SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, 3_000);

    // (a) KOEO 11,463 mV + GPIO106 ACC drop for 1,200 ms (9.8 V sag) + recovery: zero shutdown.
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let (acc_v, acts_v) = p.on_battery_sample(11_463, 1_000, false);
    assert_eq!(acc_v, Some(11_463));
    assert!(acts_v.is_empty());
    assert!(p.on_gpio106_acc(false, 2_000, false).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    let (_, sag_acts) = p.on_battery_sample(9_800, 2_400, false);
    assert!(sag_acts.is_empty());
    assert!(p.tick(3_100, false).is_empty());
    let rec = p.on_gpio106_acc(true, 3_200, false);
    assert_eq!(p.lifecycle(), PowerLifecycle::Running);
    assert!(rec.iter().all(|a| !matches!(
        a,
        PowerAction::EmitShutdown { .. } | PowerAction::SignalPowerdownReady
    )));
    assert!(p.tick(10_000, false).is_empty());

    // (b) VIP 0x00E1 during 1,200 ms starter crank + ACC recovery cancels cleanly.
    let mut p2 = PowerSupervisor::new(PowerConfig::default());
    let _ = p2.on_battery_sample(11_463, 1_000, false);
    assert!(p2.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p2.on_safe_shutdown(2_100).is_empty());
    assert!(p2.is_safe_shutdown_pending());
    assert!(p2.tick(3_000, false).is_empty());
    let rec2 = p2.on_gpio106_acc(true, 3_200, false);
    assert_eq!(p2.lifecycle(), PowerLifecycle::Running);
    assert_eq!(p2.safe_shutdown(), SafeShutdownLatch::None);
    assert!(rec2.iter().all(|a| !matches!(
        a,
        PowerAction::EmitShutdown { .. } | PowerAction::SignalPowerdownReady
    )));

    // (b2) Transient 0x00E1 while ACC stays ON & voltage recovers (> 11.5 V) cancels at +3 s.
    let mut p2b = PowerSupervisor::new(PowerConfig::default());
    let _ = p2b.on_battery_sample(11_400, 1_000, false);
    assert!(p2b.on_safe_shutdown(2_000).is_empty());
    let _ = p2b.on_battery_sample(14_100, 3_500, false);
    assert!(p2b
        .tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS - 1, false)
        .is_empty());
    assert!(p2b
        .tick(2_000 + SAFE_SHUTDOWN_CRANK_DEBOUNCE_MS, false)
        .is_empty());
    assert_eq!(p2b.safe_shutdown(), SafeShutdownLatch::None);
    assert_eq!(p2b.lifecycle(), PowerLifecycle::Running);
}

#[test]
fn genuine_safe_shutdown_and_park_fire_in_all_phases() {
    // 0x00E1 during genuine ACC-OFF -> LowVoltage at 3 s.
    let mut p3 = PowerSupervisor::new(PowerConfig::default());
    let _ = p3.on_battery_sample(12_600, 1_000, false);
    assert!(p3.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p3.on_safe_shutdown(2_100).is_empty());
    assert!(p3.tick(4_999, false).is_empty());
    assert_eq!(
        p3.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during PreWake -> immediate LowVoltage.
    let mut p4 = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert_eq!(
        p4.on_safe_shutdown(1_000),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during Running with sustained <= 11.5 V -> LowVoltage at +3 s.
    let mut p5 = PowerSupervisor::new(PowerConfig::default());
    let _ = p5.on_battery_sample(11_200, 1_000, false);
    assert!(p5.on_safe_shutdown(2_000).is_empty());
    assert!(p5.tick(4_999, false).is_empty());
    assert_eq!(
        p5.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // 0x00E1 during post-drive PowerHold (after 3 s AccOffDebounce) -> immediate LowVoltage.
    let mut p6 = PowerSupervisor::new(PowerConfig::default());
    let _ = p6.set_client_power_hold(true, 100);
    let _ = p6.on_battery_sample(12_600, 200, false);
    assert!(p6.on_gpio106_acc(false, 1_000, false).is_empty());
    assert_eq!(p6.power_phase(), PowerPhase::AccOffDebounce);
    assert!(p6.tick(1_000 + ACC_OFF_DEBOUNCE_MS, false).is_empty());
    assert_eq!(p6.power_phase(), PowerPhase::PowerHold);
    assert_eq!(
        p6.on_safe_shutdown(4_500),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Genuine park (ACC OFF >= 3 s, healthy battery) -> clean AccOff.
    let mut p7 = PowerSupervisor::new(PowerConfig::default());
    let _ = p7.on_battery_sample(12_600, 1_000, false);
    assert!(p7.on_gpio106_acc(false, 2_000, false).is_empty());
    assert!(p7.tick(4_999, false).is_empty());
    assert_eq!(
        p7.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
}

#[test]
fn safe_shutdown_fails_closed_without_fresh_healthy_battery_and_tracks_ignition() {
    // Absent battery fails closed to LowVoltage at +3 s.
    let mut p_nobatt = PowerSupervisor::new(PowerConfig::default());
    assert!(p_nobatt.on_safe_shutdown(2_000).is_empty());
    assert!(p_nobatt.tick(4_999, false).is_empty());
    assert_eq!(
        p_nobatt.tick(5_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(p_nobatt.safe_shutdown(), SafeShutdownLatch::Confirmed);

    // Stale battery (> BATTERY_MAX_AGE_MS) fails closed to LowVoltage at +3 s.
    let mut p_stale = PowerSupervisor::new(PowerConfig::default());
    let _ = p_stale.on_battery_sample(12_600, 1_000, false);
    assert!(p_stale.on_safe_shutdown(20_000).is_empty());
    assert!(p_stale.tick(22_999, false).is_empty());
    assert_eq!(
        p_stale.tick(23_000, false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Reverse-deferred expiry with absent battery also fails closed.
    let mut p_rev_nobatt = PowerSupervisor::new(PowerConfig::default());
    assert!(p_rev_nobatt
        .on_safe_shutdown_with_reverse(2_000, true)
        .is_empty());
    assert!(p_rev_nobatt.tick(5_000, true).is_empty());
    assert!(p_rev_nobatt.has_deferred_shutdown());
    assert_eq!(
        p_rev_nobatt.on_reverse_changed(false, 5_100),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::LowVoltage,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    // Pending 0x00E1 preserves change-driven Start -> Run updates without cancelling 0x00E1.
    let mut p_ign = PowerSupervisor::new(PowerConfig::default());
    let _ = p_ign.on_ignition(IgnitionState::Start, 1_000);
    assert!(p_ign.on_safe_shutdown(2_000).is_empty());
    assert!(p_ign.on_ignition(IgnitionState::Run, 2_500).is_empty());
    assert_eq!(p_ign.ignition, IgnitionState::Run);
    assert!(p_ign.is_safe_shutdown_pending());
    let _ = p_ign.on_battery_sample(14_100, 3_000, false);
    assert!(p_ign.tick(5_000, false).is_empty());
    assert_eq!(p_ign.safe_shutdown(), SafeShutdownLatch::None);
    assert_eq!(p_ign.ignition, IgnitionState::Run);
}

fn complete_can_sleep_powerdown(p: &mut PowerSupervisor) {
    assert_eq!(
        p.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
}

#[test]
fn power_lifecycle_preserves_stealth_dark_across_reverse_pause_and_guest_ack() {
    // Stealth PreWake -> Quiescing -> Reverse pause preserves stealth_dark -> Reverse release -> PoweringDown.
    let mut p = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert_eq!(p.tick(45_000, false).len(), 1);
    assert!(p.is_stealth_dark());
    assert!(p.on_reverse_changed(true, 45_050).is_empty());
    assert!(!p.is_quiescing() && p.is_stealth_dark() && p.has_deferred_shutdown());

    // Guest powerdown-ready in Reverse fails closed with InhibitedByReverse.
    assert_eq!(
        p.on_guest_powerdown_ready_checked(45_070, true),
        Err(AckStatus::InhibitedByReverse)
    );
    assert_eq!(
        p.set_client_power_hold_checked(false, 45_080, true),
        Err(AckStatus::InhibitedByReverse)
    );

    // Reverse release re-enters Quiescing with stealth_dark still true; guest ack + CAN sleep completes PoweringDown.
    assert_eq!(
        p.on_reverse_changed(false, 45_100),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert!(p.is_stealth_dark());
    assert!(p
        .on_guest_powerdown_ready_checked(45_110, false)
        .unwrap()
        .is_empty());
    complete_can_sleep_powerdown(&mut p);
    assert_eq!(
        p.lifecycle(),
        PowerLifecycle::PoweringDown {
            reason: ShutdownReason::AccOff,
            started_ms: 45_100,
            guest_acked: true,
            stealth_dark: true,
        }
    );

    // Reverse exit after expired pending 0x00E1 with healthy ACC-ON cancels cleanly via SSOT helper.
    let mut rev_ok = PowerSupervisor::new(PowerConfig::default());
    let _ = rev_ok.on_battery_sample(14_100, 1_000, true);
    assert!(rev_ok.on_safe_shutdown_with_reverse(2_000, true).is_empty());
    assert!(rev_ok.on_reverse_changed(false, 5_000).is_empty());
    assert_eq!(
        (rev_ok.safe_shutdown(), rev_ok.lifecycle()),
        (SafeShutdownLatch::None, PowerLifecycle::Running)
    );

    // Dying-alternator Quiescing while acc_on == true never regresses to AccOffDebounce on ACC OFF.
    let mut alt = PowerSupervisor::new(PowerConfig::default());
    let _ = alt.on_battery_sample(11_200, 1_000, false);
    assert!(alt.on_safe_shutdown(2_000).is_empty());
    assert_eq!(alt.tick(5_000, false).len(), 1);
    assert!(alt.acc_on() && alt.is_quiescing());
    assert!(alt.on_gpio106_acc(false, 5_050, false).is_empty());
    assert!(!alt.acc_on() && alt.is_quiescing() && alt.power_phase() == PowerPhase::Quiescing);
}

#[test]
fn door_unlock_blocked_in_prewake_power_hold_quiescing_powering_down_and_safe_shutdown() {
    // 1. Active PreWake: duplicate unlock cannot extend the original 45 s timer.
    let mut pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(pw.on_door_unlock(30_000).is_empty());
    assert_eq!(
        (pw.lifecycle(), pw.prewake_elapsed_ms(30_000)),
        (PowerLifecycle::PreWake { started_ms: 0 }, Some(30_000))
    );
    assert!(!pw.tick(45_000, false).is_empty() && pw.is_quiescing());

    // 2. Quiescing, AwaitingCanSleep & PoweringDown: door unlock cannot cancel shutdown.
    assert!(pw.on_door_unlock(45_050).is_empty() && pw.power_phase() == PowerPhase::Quiescing);
    assert!(pw.tick(45_250, false).is_empty() && pw.is_awaiting_can_sleep());
    assert!(pw.on_door_unlock(45_255).is_empty());
    complete_can_sleep_powerdown(&mut pw);
    assert_eq!(pw.power_phase(), PowerPhase::PoweringDown);
    assert!(pw.on_door_unlock(45_400).is_empty() && pw.power_phase() == PowerPhase::PoweringDown);

    // 3. Post-drive PowerHold: door unlock cannot supersede AccOffDebounce (when armed) or PowerHold.
    let mut ph = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    let _ = ph.set_client_power_hold(true, 1_000);
    let _ = ph.on_gpio106_acc(false, 2_000, false);
    assert!(ph.on_door_unlock(2_500).is_empty() && ph.power_phase() == PowerPhase::AccOffDebounce);
    assert!(ph.tick(2_000 + ACC_OFF_DEBOUNCE_MS, false).is_empty());
    assert!(ph.on_door_unlock(6_000).is_empty());
    assert_eq!(
        (ph.power_phase(), ph.is_stealth_dark()),
        (PowerPhase::PowerHold, false)
    );

    // 4. Pending SafeShutdown blocks door unlock in AccOffDebounce; clean AccOffDebounce permits PreWake.
    let mut ss = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    let _ = ss.on_safe_shutdown(1_000);
    let _ = ss.on_gpio106_acc(false, 1_500, false);
    assert!(ss.on_door_unlock(1_600).is_empty() && ss.power_phase() == PowerPhase::AccOffDebounce);

    let mut clean = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    let _ = clean.on_gpio106_acc(false, 5_000, false);
    assert!(!clean.on_door_unlock(5_200).is_empty());
    assert_eq!(
        clean.lifecycle(),
        PowerLifecycle::PreWake { started_ms: 5_200 }
    );
}

#[test]
fn quiesce_flush_only_arms_on_acc_off_and_retract_preserves_original_deadline() {
    // 1. AccOff quiesce: begin_quiesce_flush defers PowerdownReady until poll_quiesce_flush(true)
    //    or hard GUEST_QUIESCE_BUDGET_MS deadline.
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.on_gpio106_acc(false, 1_000, false);
    assert!(!p.tick(1_000 + ACC_OFF_DEBOUNCE_MS, false).is_empty());
    p.begin_quiesce_flush();
    assert_eq!(
        p.quiesce_deadline_ms(),
        Some(1_000 + ACC_OFF_DEBOUNCE_MS + u64::from(GUEST_QUIESCE_BUDGET_MS))
    );
    assert!(p
        .on_guest_powerdown_ready_checked(1_000 + ACC_OFF_DEBOUNCE_MS + 10, false)
        .unwrap()
        .is_empty());
    assert!(p.awaiting_quiesce_flush());
    assert!(p.guest_powerdown_acked());
    assert!(p.tick(1_000 + ACC_OFF_DEBOUNCE_MS + 100, false).is_empty());

    p.poll_quiesce_flush(true);
    assert!(!p.awaiting_quiesce_flush());
    let _ = p.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    let t_sig = 1_000 + ACC_OFF_DEBOUNCE_MS + 105;
    let rel = p.tick(t_sig, false);
    assert_eq!(
        rel,
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(p.power_phase(), PowerPhase::PoweringDown);

    // Retracting an unqueued release restores exact Quiescing reason, deadline, and power hold.
    p.retract_unqueued_powerdown(true);
    assert_eq!(p.power_phase(), PowerPhase::Quiescing);
    assert!(p.is_power_hold_active());
    assert_eq!(p.quiesce_reason(), Some(ShutdownReason::AccOff));
    assert_eq!(
        p.quiesce_deadline_ms(),
        Some(1_000 + ACC_OFF_DEBOUNCE_MS + u64::from(GUEST_QUIESCE_BUDGET_MS))
    );

    // 2. LowVoltage quiesce: begin_quiesce_flush MUST NOT arm flush_pending; guest ack releases
    //    immediately on the same tick.
    let mut lv = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(!lv.on_safe_shutdown(1_000).is_empty());
    lv.begin_quiesce_flush();
    let lv_rel = lv.on_guest_powerdown_ready_checked(1_010, false).unwrap();
    assert_eq!(
        lv_rel,
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert!(!lv.awaiting_quiesce_flush());
}

#[test]
fn sim_door_unlock_allows_acc_off_quiescing_and_powering_down() {
    let sim_cfg = PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    };

    // 1. Virtual-CMU instant AccOff jumps directly into Quiescing(AccOff): on_sim_door_unlock
    //    transitions to PreWake, while duplicate unlock in PreWake is rejected.
    let mut p = PowerSupervisor::new(sim_cfg);
    let _ = p.on_sim_acc_changed(false, IgnitionState::Off, 1_000, false, true);
    assert_eq!(p.power_phase(), PowerPhase::Quiescing);
    assert_eq!(p.quiesce_reason(), Some(ShutdownReason::AccOff));
    // Real-hardware on_door_unlock STILL rejects Quiescing(AccOff).
    assert!(p.on_door_unlock(1_050).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::Quiescing);

    let wake = p.on_sim_door_unlock(1_100);
    assert_eq!(
        wake,
        vec![PowerAction::SyncStealth {
            stealth_dark: true,
            stealth_muted: true,
        }]
    );
    assert_eq!(p.lifecycle(), PowerLifecycle::PreWake { started_ms: 1_100 });
    assert_eq!(p.display_power_mode(), DisplayPowerMode::StealthDark);
    assert!(p.on_sim_door_unlock(5_000).is_empty());
    assert_eq!(p.lifecycle(), PowerLifecycle::PreWake { started_ms: 1_100 });

    // 2. PoweringDown(AccOff) (power hold already released): on_sim_door_unlock re-asserts
    //    SetPowerHold(true) and enters PreWake, while real-hardware on_door_unlock rejects.
    let mut pd = PowerSupervisor::new(sim_cfg);
    pd.set_can_sleep_gate(false);
    let _ = pd.on_sim_acc_changed(false, IgnitionState::Off, 1_000, false, true);
    let _ = pd.on_guest_powerdown_ready(1_010);
    assert_eq!(pd.power_phase(), PowerPhase::PoweringDown);
    assert!(!pd.is_power_hold_active());
    assert!(pd.on_door_unlock(1_200).is_empty());
    let wake_pd = pd.on_sim_door_unlock(1_250);
    assert_eq!(
        wake_pd,
        vec![
            PowerAction::SyncStealth {
                stealth_dark: true,
                stealth_muted: true,
            },
            PowerAction::SetPowerHold(true),
        ]
    );
    assert_eq!(
        pd.lifecycle(),
        PowerLifecycle::PreWake { started_ms: 1_250 }
    );
    assert!(pd.is_power_hold_active());
}

#[test]
fn sim_door_unlock_rejects_power_hold_low_voltage_safe_shutdown_and_deferred_reverse() {
    let sim_cfg = PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    };

    let mut ph = PowerSupervisor::new(sim_cfg);
    let _ = ph.set_client_power_hold(true, 500);
    let _ = ph.on_sim_acc_changed(false, IgnitionState::Off, 1_000, false, true);
    assert_eq!(ph.power_phase(), PowerPhase::PowerHold);
    assert!(ph.on_sim_door_unlock(1_100).is_empty());

    let mut ss = PowerSupervisor::new(sim_cfg);
    let _ = ss.on_sim_acc_changed(false, IgnitionState::Off, 1_000, false, true);
    let _ = ss.on_safe_shutdown(1_050);
    assert!(ss.on_sim_door_unlock(1_100).is_empty());

    let mut rev_def = PowerSupervisor::new(sim_cfg);
    let _ = rev_def.on_sim_acc_changed(false, IgnitionState::Off, 1_000, true, true);
    assert!(rev_def.has_deferred_shutdown());
    assert!(rev_def.on_sim_door_unlock(1_100).is_empty());

    let mut low_batt = PowerSupervisor::new(sim_cfg);
    let _ = low_batt.on_battery_mv(LOW_BATTERY_CUTOFF_MV - 100, 500);
    let _ = low_batt.on_sim_acc_changed(false, IgnitionState::Off, 1_000, false, true);
    assert!(low_batt.on_sim_door_unlock(1_100).is_empty());

    // LowVoltage quiesce (even if voltage recovers above cutoff and safe_shutdown was never seen)
    // MUST still reject on_sim_door_unlock because reason != ShutdownReason::AccOff.
    let mut lv_reason = PowerSupervisor::new(sim_cfg);
    let _ = lv_reason.set_client_power_hold(true, 100);
    let _ = lv_reason.on_sim_acc_changed(false, IgnitionState::Off, 200, false, true);
    let _ = lv_reason.on_battery_sample(LOW_BATTERY_CUTOFF_MV - 100, 300, false);
    let _ = lv_reason.on_battery_sample(LOW_BATTERY_CUTOFF_MV - 100, 400, false);
    assert_eq!(lv_reason.quiesce_reason(), Some(ShutdownReason::LowVoltage));
    let _ = lv_reason.on_battery_sample(12_600, 450, false);
    assert!(!lv_reason.is_safe_shutdown_seen());
    assert!(lv_reason.on_sim_door_unlock(500).is_empty());
}

#[test]
fn power_hold_rides_through_starter_crank_and_anchors_deadline_to_acc_off() {
    // 1. Pre-armed CmdPowerHold(true) MUST still ride through a < 3 s starter-crank ACC drop
    //    (including transient 0x00E1 + crank voltage dip) without entering PowerHold or blanking!
    let mut crank = PowerSupervisor::new(PowerConfig::default());
    let _ = crank.set_client_power_hold(true, 100);
    let _ = crank.on_battery_sample(12_500, 200, false);
    assert!(crank.on_gpio106_acc(false, 1_000, false).is_empty());
    assert_eq!(crank.power_phase(), PowerPhase::AccOffDebounce);
    assert_eq!(crank.display_power_mode(), DisplayPowerMode::Awake);
    assert!(!crank.is_post_drive_hold_active());
    assert!(crank.on_safe_shutdown(1_200).is_empty());
    assert!(crank.on_battery_sample(11_400, 1_300, false).1.is_empty());
    assert_eq!(crank.power_phase(), PowerPhase::AccOffDebounce);
    assert!(crank.tick(2_100, false).is_empty());
    let _ = crank.on_gpio106_acc(true, 2_200, false);
    let _ = crank.on_battery_sample(14_100, 2_300, false);
    assert_eq!(crank.power_phase(), PowerPhase::Running);
    assert_eq!(crank.display_power_mode(), DisplayPowerMode::Awake);
    assert_eq!(crank.safe_shutdown(), SafeShutdownLatch::None);

    // 2. Genuine ACC OFF: transitions AccOffDebounce -> PowerHold at +3 s, with deadline anchored
    //    strictly to acc_off_since_ms (t=10_000 -> expires at 60_000, NEVER 63_000!).
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.set_client_power_hold(true, 500);
    let _ = p.on_battery_sample(12_600, 9_500, false);
    assert!(p.on_gpio106_acc(false, 10_000, false).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    assert!(p.tick(10_000 + ACC_OFF_DEBOUNCE_MS - 1, false).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    assert!(p.tick(10_000 + ACC_OFF_DEBOUNCE_MS, false).is_empty());
    assert_eq!(p.power_phase(), PowerPhase::PowerHold);
    assert_eq!(p.display_power_mode(), DisplayPowerMode::Quiescing);
    assert_eq!(p.acc_off_since_ms(), Some(10_000));
    for t in [20_000u64, 30_000, 40_000, 50_000, 59_999] {
        let _ = p.on_battery_sample(12_600, t, false);
        assert!(p.tick(t, false).is_empty());
        assert_eq!(p.power_phase(), PowerPhase::PowerHold);
    }
    assert_eq!(
        p.tick(10_000 + u64::from(MAX_POWER_HOLD_MS), false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(p.power_phase(), PowerPhase::Quiescing);
}

#[test]
fn power_hold_after_reverse_release_stays_anchored_to_acc_off_deadline() {
    // Reverse held across ACC OFF for 15 s still anchors PowerHold deadline to acc_off_since_ms,
    // and Reverse held >= 50 s exits straight to Quiescing(AccOff) on Reverse release.
    let mut rev_mid = PowerSupervisor::new(PowerConfig::default());
    let _ = rev_mid.set_client_power_hold(true, 100);
    let _ = rev_mid.on_battery_sample(12_600, 9_500, true);
    let _ = rev_mid.on_gpio106_acc(false, 10_000, true);
    let _ = rev_mid.on_battery_sample(12_600, 24_500, true);
    assert!(rev_mid.on_reverse_changed(false, 25_000).is_empty());
    assert_eq!(rev_mid.power_phase(), PowerPhase::PowerHold);
    assert_eq!(rev_mid.acc_off_since_ms(), Some(10_000));
    for t in [35_000u64, 45_000, 55_000, 59_999] {
        let _ = rev_mid.on_battery_sample(12_600, t, false);
        assert!(rev_mid.tick(t, false).is_empty());
        assert_eq!(rev_mid.power_phase(), PowerPhase::PowerHold);
    }
    assert_eq!(
        rev_mid.tick(10_000 + u64::from(MAX_POWER_HOLD_MS), false),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );

    let mut rev_over = PowerSupervisor::new(PowerConfig::default());
    let _ = rev_over.set_client_power_hold(true, 100);
    let _ = rev_over.on_battery_sample(12_600, 9_500, true);
    let _ = rev_over.on_gpio106_acc(false, 10_000, true);
    let _ = rev_over.on_battery_sample(12_600, 64_500, true);
    assert_eq!(
        rev_over.on_reverse_changed(false, 65_000),
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(rev_over.power_phase(), PowerPhase::Quiescing);
}

#[test]
fn quiesce_fade_gating_honors_250ms_ceiling_and_never_delays_low_voltage_or_thermal() {
    // 1. AccOff: fade_pending holds early Guest ack until poll_quiesce_fade(true),
    //    and hard 250 ms budget ALWAYS forces finish_powerdown even if fade never completes.
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.on_gpio106_acc(false, 1_000, false);
    let _ = p.tick(1_000 + ACC_OFF_DEBOUNCE_MS, false);
    p.set_quiesce_fade_pending(true);
    assert!(p.awaiting_quiesce_fade());
    assert!(p
        .on_guest_powerdown_ready(1_000 + ACC_OFF_DEBOUNCE_MS + 10)
        .is_empty());
    assert!(p.tick(1_000 + ACC_OFF_DEBOUNCE_MS + 200, false).is_empty());
    p.poll_quiesce_fade(true);
    assert!(!p.awaiting_quiesce_fade());
    let _ = p.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    let t_sig = 1_000 + ACC_OFF_DEBOUNCE_MS + 210;
    assert_eq!(
        p.tick(t_sig, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );

    let mut p_cap = PowerSupervisor::new(PowerConfig::default());
    let _ = p_cap.on_gpio106_acc(false, 1_000, false);
    let _ = p_cap.tick(1_000 + ACC_OFF_DEBOUNCE_MS, false);
    let _ = p_cap.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    p_cap.set_quiesce_fade_pending(true);
    assert!(p_cap
        .on_guest_powerdown_ready(1_000 + ACC_OFF_DEBOUNCE_MS + 20)
        .is_empty());
    let t_cap = 1_000 + ACC_OFF_DEBOUNCE_MS + u64::from(GUEST_QUIESCE_BUDGET_MS);
    assert_eq!(
        p_cap.tick(t_cap, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );

    // 2. LowVoltage and Thermal unconditionally reject set_quiesce_fade_pending(true) (0 ms delay).
    for reason in [ShutdownReason::LowVoltage, ShutdownReason::Thermal] {
        let mut em = PowerSupervisor::new(PowerConfig::default());
        let _ = em.begin_quiesce(reason, 5_000);
        em.set_quiesce_fade_pending(true);
        assert!(
            !em.awaiting_quiesce_fade(),
            "{reason:?} must never arm fade_pending"
        );
        assert_eq!(
            em.on_guest_powerdown_ready(5_010),
            vec![
                PowerAction::SignalPowerdownReady,
                PowerAction::SetPowerHold(false),
            ]
        );
    }
}

#[test]
fn acc_ever_on_stays_false_across_idle_prewake_and_latches_on_real_acc() {
    // 1. Idle Door-Open Stealth Pre-Wake: lagging CAN ignition, Reverse pause, and timeout
    //    all keep `acc_ever_on() == false` so prior real-drive prev-shutdown is preserved.
    let mut idle_pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(!idle_pw.acc_ever_on());
    assert!(idle_pw.on_ignition(IgnitionState::Run, 1_000).is_empty());
    assert!(!idle_pw.acc_ever_on());
    let _ = idle_pw.on_reverse_changed(true, 2_000);
    let _ = idle_pw.on_reverse_changed(false, 3_000);
    let _ = idle_pw.tick(PREWAKE_DEFAULT_HOLD_MS, false);
    let _ = idle_pw.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    let _ = idle_pw.on_guest_powerdown_ready_checked(PREWAKE_DEFAULT_HOLD_MS + 10, false);
    assert_eq!(idle_pw.power_phase(), PowerPhase::PoweringDown);
    assert!(!idle_pw.acc_ever_on());

    // 2. Pre-Wake promoted by genuine GPIO106 ACC-ON latches `acc_ever_on() == true` forever,
    //    even after later ACC-OFF -> PoweringDown.
    let mut driven_pw = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    assert!(!driven_pw.acc_ever_on());
    let _ = driven_pw.on_gpio106_acc(true, 5_000, false);
    assert!(driven_pw.acc_ever_on());
    let _ = driven_pw.on_gpio106_acc(false, 10_000, false);
    let _ = driven_pw.tick(10_000 + ACC_OFF_DEBOUNCE_MS, false);
    let _ = driven_pw.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    let _ = driven_pw.on_guest_powerdown_ready_checked(10_000 + ACC_OFF_DEBOUNCE_MS + 10, false);
    assert_eq!(driven_pw.power_phase(), PowerPhase::PoweringDown);
    assert!(driven_pw.acc_ever_on());

    // 3. Normal ACC-ON boot stays `acc_ever_on() == true` even if door unlock re-enters PreWake
    //    during ACC-OFF debounce.
    let mut normal = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: true,
    });
    assert!(normal.acc_ever_on());
    let _ = normal.on_gpio106_acc(false, 1_000, false);
    let _ = normal.on_door_unlock(1_500);
    assert!(normal.is_prewake_active());
    assert!(normal.acc_ever_on());
}

#[test]
fn verify_stock_backup_accepts_dynamic_74_324a_and_4a_adr_74_333a_toob_geometries() {
    use std::fs;

    fn make_toob_sector(end_excl: u32, kernel_start: u32) -> [u8; 512] {
        let mut s0 = [0u8; 512];
        s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
        s0[4..8].copy_from_slice(&2u32.to_le_bytes());
        let k_secs = end_excl - kernel_start - 1;
        // Entry 0: type=0 kernel
        s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
        s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
        s0[0x48..0x4c].copy_from_slice(&(k_secs * 512).to_le_bytes());
        s0[0x4c..0x50].copy_from_slice(&kernel_start.to_le_bytes());
        s0[0x50..0x54].copy_from_slice(&k_secs.to_le_bytes());
        // Entry 1: type=1 initrd
        s0[0x54..0x58].copy_from_slice(&1u32.to_le_bytes());
        s0[0x58..0x5c].copy_from_slice(&20u32.to_le_bytes());
        s0[0x5c..0x60].copy_from_slice(&512u32.to_le_bytes());
        s0[0x60..0x64].copy_from_slice(&(end_excl - 1).to_le_bytes());
        s0[0x64..0x68].copy_from_slice(&1u32.to_le_bytes());
        s0
    }

    let dir = std::env::temp_dir().join(format!("mzdd-stock-bak-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // NA/EU 74.00.324A (7,784 / 7,789 sectors) AND 4A ADR 74.00.333A (7,786 / 7,791 sectors) pass.
    for (entries_end, file_secs) in [(7_784u32, 7_784u32), (7_786, 7_786), (7_786, 7_791)] {
        let p = dir.join(format!("stock-{entries_end}-{file_secs}.bin"));
        let mut img = vec![0u8; (file_secs as usize) * 512];
        img[..512].copy_from_slice(&make_toob_sector(entries_end, 1));
        fs::write(&p, &img).unwrap();
        assert!(
            verify_stock_backup(&p),
            "expected valid Stock TOOB ({entries_end}/{file_secs} sectors) to pass"
        );
    }

    // Truncated file, Stage 1 TOOB (kernel start >= 512), and non-TOOB zeros fail closed.
    let trunc = dir.join("trunc.bin");
    let mut t_img = vec![0u8; 7_780 * 512];
    t_img[..512].copy_from_slice(&make_toob_sector(7_786, 1));
    fs::write(&trunc, &t_img).unwrap();
    assert!(!verify_stock_backup(&trunc));

    let stage1 = dir.join("stage1.bin");
    let mut s1_img = vec![0u8; 8_220 * 512];
    s1_img[..512].copy_from_slice(&make_toob_sector(8_220, 8_208));
    fs::write(&stage1, &s1_img).unwrap();
    assert!(!verify_stock_backup(&stage1));

    let zeros = dir.join("zeros.bin");
    fs::write(&zeros, vec![0u8; 7_784 * 512]).unwrap();
    assert!(!verify_stock_backup(&zeros));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn can_sleep_gated_shutdown_handshake_and_safety_timeouts() {
    // 1. Public CAN Active (0x0041 == 1): holds AwaitingCanSleep past T+3.25 s until 60 s safety
    //    timeout (or earlier 0x0041 == 2), then emits ONE atomic [0x0051='1', 0x0043='0'] transition.
    let mut p = PowerSupervisor::new(PowerConfig::default());
    assert!(p
        .on_public_can_status(PUBLIC_CAN_STATE_ACTIVE, false)
        .is_empty());
    let _ = p.on_gpio106_acc(false, 1_000, false);
    let q0 = 1_000 + ACC_OFF_DEBOUNCE_MS;
    assert_eq!(p.tick(q0, false).len(), 1);
    assert!(p
        .on_guest_powerdown_ready_checked(q0 + 50, false)
        .unwrap()
        .is_empty());
    assert!(p.is_awaiting_can_sleep());
    let dl = q0 + 50 + CAN_SLEEP_WAIT_TIMEOUT_MS;
    assert_eq!(p.quiesce_deadline_ms(), Some(dl));
    assert!(p.tick(dl - 1, false).is_empty());
    assert_eq!(
        p.tick(dl, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(p.power_phase(), PowerPhase::PoweringDown);

    // 2. Rising ACC-ON clears stale PublicCanStatus == Sleep(2) & emits ClearPowerdownReady!
    let wake = p.on_gpio106_acc(true, 100_000, false);
    assert!(wake.contains(&PowerAction::ClearPowerdownReady));
    assert!(wake.contains(&PowerAction::SetPowerHold(true)));
    assert_eq!(p.public_can_state(), None);

    // 3. Unknown CAN (0x0041 never seen): bounded by 10 s safety timeout (and clamped inside 52 s
    //    of acc_off_anchor after a 45 s PreWake!).
    let mut unk = PowerSupervisor::new(PowerConfig::default());
    let _ = unk.on_gpio106_acc(false, 2_000, false);
    let uq0 = 2_000 + ACC_OFF_DEBOUNCE_MS;
    let _ = unk.tick(uq0, false);
    assert!(unk
        .on_guest_powerdown_ready_checked(uq0 + 20, false)
        .unwrap()
        .is_empty());
    let udl = uq0 + 20 + CAN_SLEEP_UNKNOWN_TIMEOUT_MS;
    assert_eq!(unk.quiesce_deadline_ms(), Some(udl));
    assert!(unk.tick(udl - 1, false).is_empty());
    assert_eq!(
        unk.tick(udl, false),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );

    let mut pw_clamp = PowerSupervisor::new(PowerConfig {
        prewake_enabled: true,
        prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
        init_acc_on: false,
    });
    let _ = pw_clamp.tick(PREWAKE_DEFAULT_HOLD_MS, false);
    assert!(pw_clamp
        .on_guest_powerdown_ready_checked(PREWAKE_DEFAULT_HOLD_MS + 50, false)
        .unwrap()
        .is_empty());
    assert_eq!(pw_clamp.quiesce_deadline_ms(), Some(52_000));
}

#[test]
fn can_sleep_recovery_and_emergency_bypass() {
    let q0 = 1_000 + ACC_OFF_DEBOUNCE_MS;

    // 1. Reverse during AwaitingCanSleep pauses cleanly without emitting ClearPowerdownReady.
    let mut rev_wait = PowerSupervisor::new(PowerConfig::default());
    let _ = rev_wait.on_public_can_status(PUBLIC_CAN_STATE_ACTIVE, false);
    let _ = rev_wait.on_gpio106_acc(false, 1_000, false);
    let _ = rev_wait.tick(q0, false);
    assert!(rev_wait
        .on_guest_powerdown_ready_checked(q0 + 20, false)
        .unwrap()
        .is_empty());
    assert!(rev_wait.is_awaiting_can_sleep());
    assert!(rev_wait.on_reverse_changed(true, q0 + 50).is_empty());
    assert!(rev_wait.has_deferred_shutdown());

    // 2. Emergency SafeShutdown (0x00E1) preempts AwaitingCanSleep immediately (0 ms delay).
    let mut em = PowerSupervisor::new(PowerConfig::default());
    let _ = em.on_public_can_status(PUBLIC_CAN_STATE_ACTIVE, false);
    let _ = em.on_gpio106_acc(false, 1_000, false);
    let _ = em.tick(q0, false);
    assert!(em
        .on_guest_powerdown_ready_checked(q0 + 20, false)
        .unwrap()
        .is_empty());
    assert!(em.is_awaiting_can_sleep());
    assert_eq!(
        em.on_safe_shutdown(q0 + 30),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(
        (em.power_phase(), em.quiesce_reason()),
        (PowerPhase::PoweringDown, Some(ShutdownReason::LowVoltage))
    );
}

#[test]
fn reverse_during_powering_down_clears_powerdown_ready_reasserts_hold_and_resumes_shutdown() {
    let q0 = 1_000 + ACC_OFF_DEBOUNCE_MS;
    let mut p = PowerSupervisor::new(PowerConfig::default());
    let _ = p.on_gpio106_acc(false, 1_000, false);
    let _ = p.tick(q0, false);
    let _ = p.on_public_can_status(PUBLIC_CAN_STATE_SLEEP, false);
    assert_eq!(
        p.on_guest_powerdown_ready_checked(q0 + 20, false).unwrap(),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(p.power_phase(), PowerPhase::PoweringDown);
    assert!(!p.is_power_hold_active());

    // Engaging Reverse during PoweringDown (FMVSS 111) cancels 0x0051, reasserts 0x0043='1'
    // (re-enabling VIP heartbeats), exits PoweringDown so p3 RW can resume, and arms deferral.
    let rev_on = p.on_reverse_changed(true, q0 + 150);
    assert_eq!(
        rev_on,
        vec![
            PowerAction::ClearPowerdownReady,
            PowerAction::SetPowerHold(true),
        ]
    );
    assert!(!p.is_quiescing());
    assert_eq!(p.power_phase(), PowerPhase::AccOffDebounce);
    assert!(p.is_power_hold_active());
    assert!(p.has_deferred_shutdown());

    // Exiting Reverse re-enters Quiescing and cleanly completes shutdown again.
    let rev_off = p.on_reverse_changed(false, q0 + 500);
    assert_eq!(
        rev_off,
        vec![PowerAction::EmitShutdown {
            reason: ShutdownReason::AccOff,
            deadline_ms: GUEST_QUIESCE_BUDGET_MS,
        }]
    );
    assert_eq!(
        p.on_guest_powerdown_ready_checked(q0 + 520, false).unwrap(),
        vec![
            PowerAction::SignalPowerdownReady,
            PowerAction::SetPowerHold(false),
        ]
    );
    assert_eq!(p.power_phase(), PowerPhase::PoweringDown);
}
