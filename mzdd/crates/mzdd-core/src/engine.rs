// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified board-agnostic `MzdCoreEngine` shared 1:1 by `mzdd` (hardware) and `mzdd-sim` (simulator).

use crate::audio::{AudioController, AudioHwTarget, CachedLastMode};
use crate::backlight::BacklightController;
use crate::bus::{HwBusCommand, HwBusEvent};
use crate::power::{
    evaluate_lifecycle_interlock, CameraPowerPolicy, EscapeHatchDetector, InterlockInputs,
    PowerAction, PowerConfig, PowerSupervisor, VIP_ALIVE_MAX_AGE_MS,
};
use crate::reverse::{DualSourceReverse, VipReverseDebouncer};
use crate::tuner::{OemBusTxPolicy, OemControls, TunerController};
use mzd_protocol::{
    AckStatus, BluetoothDevice, CameraSignalState, CarKey, GuestStorageBacking, GuestStorageInfo,
    HalAck, HalCommand, HalEvent, HalHello, InputKind, InputPhase, InterlockBlock, MzdFlags,
    MzdInputEvent, ReverseSource, RotaryId, SimInject, StateSnapshot, VehicleGear, VideoStandard,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
use std::sync::Arc;

/// Guest heartbeat liveness timeout (`3 s`) used to trigger crash-proof DRM failover in Reverse.
pub const GUEST_HEARTBEAT_TIMEOUT_MS: u64 = 3_000;

/// Side effects requested by [`MzdCoreEngine`] for the host server & Linux I/O workers.
#[derive(Debug, Default)]
pub struct EngineStepOutput {
    pub hal_events: Vec<HalEvent>,
    pub input_events: Vec<MzdInputEvent>,
    pub bus_tx: Vec<HwBusCommand>,
    pub audio_hw: Option<AudioHwTarget>,
    pub desired_pwm: Option<u16>,
    pub lvds_wake_requested: bool,
    pub sync_guest_storage: bool,
    pub request_reboot_stock: bool,
    pub request_uninstall: bool,
    pub request_usb_update: bool,
    pub drm_failover_changed: Option<bool>,
}

/// Configuration for [`MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub board_id: String,
    pub bose_amp: bool,
    pub allow_sim_inject: bool,
    pub guest_storage_path: String,
    pub guest_storage_backing: GuestStorageBacking,
    pub guest_storage_quota_bytes: u64,
    pub power: PowerConfig,
    pub oem_policy: OemBusTxPolicy,
    pub stock_backup_verified: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            board_id: "mazda-gen1-cmu".to_string(),
            bose_amp: true,
            allow_sim_inject: false,
            guest_storage_path: "/var/lib/mzd/guest/default".to_string(),
            guest_storage_backing: GuestStorageBacking::Memory,
            guest_storage_quota_bytes: 16 * 1024 * 1024,
            power: PowerConfig::default(),
            oem_policy: OemBusTxPolicy::default(),
            stock_backup_verified: false,
        }
    }
}

/// Complete deterministic Layer-1 engine shared 1:1 between `mzdd` and `mzdd-sim`.
pub struct MzdCoreEngine {
    cfg: EngineConfig,
    pub dual_rev: Arc<DualSourceReverse>,
    pub vip_debouncer: VipReverseDebouncer,
    pub backlight: BacklightController,
    pub audio: AudioController,
    pub tuner: TunerController,
    pub oem: OemControls,
    pub power: PowerSupervisor,
    pub cam_pwr: CameraPowerPolicy,
    pub escape_hatch: EscapeHatchDetector,

    bus_last_rx_ms: Option<u64>,
    speed_kph_x10: u16,
    steering_deg_x10: i16,
    gear: VehicleGear,
    parking_brake: bool,
    cam_signal: CameraSignalState,
    cam_standard: VideoStandard,
    cam_power_good: bool,
    boot_phase: u8,
    hal_ready: bool,
    wdi_seq: u32,

    bt_adapter_name: String,
    bt_discoverable: bool,
    bt_pairable: bool,
    bt_remaining_s: u16,
    bt_devices: Vec<BluetoothDevice>,
    bt_fault: Option<String>,
    bt_ssp_active: Option<(String, String, u32)>,

    guest_connected_count: usize,
    guest_last_heartbeat_ms: Option<u64>,
    drm_failover_active: bool,
    last_effective_reverse: bool,
    sim_input_seq: u32,
}

impl MzdCoreEngine {
    pub fn new(cfg: EngineConfig, dual_rev: Arc<DualSourceReverse>) -> Self {
        let stealth_boot = cfg.power.prewake_enabled && !cfg.power.init_acc_on;
        let init_rev = dual_rev.is_effective_reverse();
        let mut backlight = BacklightController::new(stealth_boot);
        if init_rev {
            backlight.set_reverse(true, 0);
        }
        let audio = AudioController::new(cfg.bose_amp, stealth_boot);
        let oem = OemControls::new(cfg.oem_policy);
        let power = PowerSupervisor::new(cfg.power);
        Self {
            cfg,
            dual_rev,
            vip_debouncer: VipReverseDebouncer::new(),
            backlight,
            audio,
            tuner: TunerController::default(),
            oem,
            power,
            cam_pwr: CameraPowerPolicy::default(),
            escape_hatch: EscapeHatchDetector::default(),
            bus_last_rx_ms: None,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Park,
            parking_brake: true,
            cam_signal: CameraSignalState::Unknown,
            cam_standard: VideoStandard::Ntsc,
            cam_power_good: true,
            boot_phase: 0,
            hal_ready: false,
            wdi_seq: 0,
            bt_adapter_name: "Mazda mzd-kit".to_string(),
            bt_discoverable: false,
            bt_pairable: false,
            bt_remaining_s: 0,
            bt_devices: Vec::new(),
            bt_fault: None,
            bt_ssp_active: None,
            guest_connected_count: 0,
            guest_last_heartbeat_ms: None,
            drm_failover_active: false,
            last_effective_reverse: init_rev,
            sim_input_seq: 0,
        }
    }

    pub fn set_hal_ready(&mut self, ready: bool) {
        self.hal_ready = ready;
        if ready && self.boot_phase == 0 {
            self.boot_phase = 1;
        }
    }

    pub fn set_stock_backup_verified(&mut self, verified: bool) {
        self.cfg.stock_backup_verified = verified;
    }

    pub fn is_drm_failover_active(&self) -> bool {
        self.drm_failover_active
    }

    pub fn desired_backlight_pwm(&self) -> u16 {
        self.backlight.hardware_pwm()
    }

    /// True once DRM modeset is active (either Guest flipped Frame 0 via `CmdGuestReady`
    /// (`boot_phase >= 2`) or `mzdd` itself owns KMS via `DRM_FAILOVER`).
    ///
    /// Keeping LVDS PWM at `0` until DRM pixel clock lock prevents pre-Frame-0 garbage flashes
    /// and ensures the Mazda3 Display MCU never ignores premature UART1 wake/PWM frames.
    pub fn is_display_modeset_ready(&self) -> bool {
        self.boot_phase >= 2 || self.drm_failover_active
    }

    /// Effective hardware LVDS PWM gated strictly on post-DRM modeset (`0` until `CmdGuestReady`
    /// or `DRM_FAILOVER`).
    pub fn effective_lvds_pwm(&self) -> u16 {
        if self.is_display_modeset_ready() {
            self.backlight.hardware_pwm()
        } else {
            0
        }
    }

    pub fn guest_connected_count(&self) -> usize {
        self.guest_connected_count
    }

    pub fn on_guest_count_changed(&mut self, count: usize, now_ms: u64) -> EngineStepOutput {
        self.guest_connected_count = count;
        if count == 0 {
            self.guest_last_heartbeat_ms = None;
        }
        let mut out = EngineStepOutput::default();
        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    pub fn on_wdi_kick(&mut self, seq: u32, uptime_ms: u64) -> HalEvent {
        self.wdi_seq = seq;
        HalEvent::WatchdogHeartbeat { seq, uptime_ms }
    }

    pub fn build_hello(&self) -> HalHello {
        HalHello {
            board_id: self.cfg.board_id.clone(),
            display: [800, 480],
            has_backup_camera: true,
            has_carplay: true,
            has_tuner: true,
            hud_support: self.oem.policy.hud_support,
            hud_live_tx_enabled: self.oem.policy.hud_live_tx,
            bose_amp: self.audio.is_bose(),
            max_volume: self.audio.max_volume(),
            audio_eq: self.audio.eq_descriptors(),
            vehicle_settings: self.oem.setting_descriptors(),
            guest_storage: GuestStorageInfo {
                path: self.cfg.guest_storage_path.clone(),
                backing: self.cfg.guest_storage_backing,
                quota_bytes: self.cfg.guest_storage_quota_bytes,
            },
        }
    }

    pub fn initial_events(&self, now_ms: u64) -> Vec<HalEvent> {
        vec![
            self.power.to_hal_event(),
            self.backlight.to_hal_event(self.drm_failover_active),
            self.audio.to_hal_event(now_ms),
            HalEvent::Reverse {
                engaged: self.dual_rev.is_effective_reverse(),
                source: self.dual_rev.primary_source(),
            },
            HalEvent::Camera {
                signal: self.cam_signal,
                standard: self.cam_standard,
                power_good: self.cam_power_good,
            },
            self.vehicle_event(),
            self.tuner.to_hal_event(),
            self.bluetooth_event(),
            self.lifecycle_event(now_ms),
        ]
    }

    pub fn snapshot(&self, now_ms: u64) -> StateSnapshot {
        let rev_gpio = self.dual_rev.is_gpio_reverse();
        let rev_vip = self.dual_rev.is_vip_reverse();
        let rev_eff = self.dual_rev.is_effective_reverse();
        let mut flags = 0u32;
        if rev_gpio {
            flags |= MzdFlags::REVERSE_GPIO;
        }
        if rev_vip {
            flags |= MzdFlags::REVERSE_VIP;
        }
        if rev_eff {
            flags |= MzdFlags::REVERSE_ACTIVE;
        }
        if self.power.acc_on {
            flags |= MzdFlags::ACC_ON;
        }
        if self.power.stealth_dark {
            flags |= MzdFlags::STEALTH_DARK;
        }
        if self.backlight.effective_night_mode() {
            flags |= MzdFlags::NIGHT_MODE;
        }
        if self.backlight.is_screen_off() {
            flags |= MzdFlags::SCREEN_OFF;
        }
        if self.audio.is_muted_for_state() {
            flags |= MzdFlags::MUTED;
        }
        if self.audio.is_bose() {
            flags |= MzdFlags::BOSE_AMP;
        }
        if self.drm_failover_active {
            flags |= MzdFlags::DRM_FAILOVER;
        }
        if self.power.prewake_active {
            flags |= MzdFlags::PREWAKE_ACTIVE;
        }
        if self.power.quiescing {
            flags |= MzdFlags::QUIESCING;
        }
        if self.hal_ready {
            flags |= MzdFlags::HAL_READY;
        }
        if self.parking_brake {
            flags |= MzdFlags::PARKING_BRAKE;
        }
        if self.audio.is_ducked() {
            flags |= MzdFlags::DUCKED;
        }
        if self.cam_signal == CameraSignalState::Locked {
            flags |= MzdFlags::CAMERA_LOCKED;
        }

        let latched = self.audio.latched_stream(now_ms);
        StateSnapshot {
            magic: mzd_protocol::MZD_STATE_MAGIC,
            version: mzd_protocol::MZD_STATE_VERSION,
            size_bytes: mzd_protocol::MZD_STATE_SIZE,
            seq: 0,
            flags,
            mono_ms: now_ms,
            battery_mv: self.power.battery_mv.unwrap_or(0),
            speed_kph_x10: self.speed_kph_x10,
            steering_deg_x10: self.steering_deg_x10,
            backlight_pct: self.backlight.backlight_pct(),
            scrim_alpha: self.backlight.scrim_alpha(),
            volume: self.audio.stream_volume(latched),
            max_volume: self.audio.max_volume(),
            active_stream: self.audio.active_stream() as u8,
            gear: self.gear as u8,
            ignition: self.power.ignition as u8,
            camera_sig_state: self.cam_signal as u8,
            boot_phase: self.boot_phase,
            _pad: 0,
            _reserved: [0; 24],
        }
    }

    fn vehicle_event(&self) -> HalEvent {
        HalEvent::Vehicle {
            speed_kph_x10: self.speed_kph_x10,
            gear: self.gear,
            parking_brake: self.parking_brake,
            steering_deg_x10: self.steering_deg_x10,
            night_mode: self.backlight.effective_night_mode(),
            dimmer_level: self.backlight.dimmer_level(),
        }
    }

    fn bluetooth_event(&self) -> HalEvent {
        HalEvent::Bluetooth {
            adapter_name: self.bt_adapter_name.clone(),
            discoverable: self.bt_discoverable,
            remaining_s: self.bt_remaining_s,
            pairable: self.bt_pairable,
            devices: self.bt_devices.clone(),
            fault: self.bt_fault.clone(),
        }
    }

    fn is_vip_alive(&self, now_ms: u64) -> bool {
        self.cfg.allow_sim_inject
            || self
                .bus_last_rx_ms
                .is_some_and(|t| now_ms.saturating_sub(t) <= VIP_ALIVE_MAX_AGE_MS)
    }

    fn interlock_inputs(&self, now_ms: u64) -> InterlockInputs {
        let vip_alive = self.is_vip_alive(now_ms);
        let battery_safe = self.power.is_battery_fresh_and_safe(now_ms)
            || (self.cfg.allow_sim_inject
                && self
                    .power
                    .battery_mv
                    .is_some_and(|mv| mv >= crate::power::MIN_SAFE_BATTERY_MV));
        InterlockInputs {
            reverse_active: self.dual_rev.is_effective_reverse(),
            acc_on: self.power.acc_on,
            safe_shutdown_seen: self.power.safe_shutdown_seen,
            vip_alive,
            speed_kph_x10: self.speed_kph_x10,
            battery_safe,
            stock_backup_ok: self.cfg.stock_backup_verified,
        }
    }

    fn lifecycle_event(&self, now_ms: u64) -> HalEvent {
        let inp = self.interlock_inputs(now_ms);
        let reboot_block = evaluate_lifecycle_interlock(inp, false);
        let flash_block = evaluate_lifecycle_interlock(inp, true);
        let block = if reboot_block != InterlockBlock::None {
            reboot_block
        } else {
            flash_block
        };
        HalEvent::Lifecycle {
            storage: self.cfg.guest_storage_backing,
            can_reboot_stock: reboot_block == InterlockBlock::None,
            can_uninstall: flash_block == InterlockBlock::None,
            usb_update_ready: false,
            first_boot_notice: false,
            interlock_block: block,
        }
    }

    fn apply_power_actions(&mut self, actions: Vec<PowerAction>, out: &mut EngineStepOutput) {
        for a in actions {
            match a {
                PowerAction::SetPowerHold(h) => out.bus_tx.push(HwBusCommand::PowerHold(h)),
                PowerAction::EmitShutdown {
                    reason,
                    deadline_ms,
                } => {
                    out.sync_guest_storage = true;
                    out.hal_events.push(HalEvent::ShutdownRequested {
                        reason,
                        deadline_ms,
                    });
                }
                PowerAction::SignalPowerdownReady => {
                    out.sync_guest_storage = true;
                    out.bus_tx.push(HwBusCommand::PowerdownReady);
                }
                PowerAction::SyncStealth {
                    stealth_dark,
                    stealth_muted,
                } => {
                    self.backlight.set_stealth_dark(stealth_dark);
                    self.audio.set_stealth_muted(stealth_muted);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
            }
        }
    }

    fn sync_reverse_change(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev_now = self.dual_rev.is_effective_reverse();
        if rev_now != self.last_effective_reverse {
            self.last_effective_reverse = rev_now;
            if self.backlight.set_reverse(rev_now, now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.drm_failover_active));
            }
            out.hal_events.push(HalEvent::Reverse {
                engaged: rev_now,
                source: self.dual_rev.primary_source(),
            });
            out.hal_events.push(self.lifecycle_event(now_ms));
            if let Some(en) = self.cam_pwr.evaluate(
                now_ms,
                rev_now,
                self.power.quiescing || self.power.safe_shutdown_seen,
                self.cam_signal == CameraSignalState::Locked,
                self.speed_kph_x10,
            ) {
                out.bus_tx.push(HwBusCommand::CameraPower(en));
            }
            self.evaluate_drm_failover(now_ms, out);
        }
    }

    fn evaluate_drm_failover(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev = self.dual_rev.is_effective_reverse();
        let guest_unhealthy = self.guest_connected_count == 0
            || self
                .guest_last_heartbeat_ms
                .is_some_and(|hb| now_ms.saturating_sub(hb) >= GUEST_HEARTBEAT_TIMEOUT_MS);
        let want_failover = rev && guest_unhealthy;
        if want_failover && !self.drm_failover_active {
            self.drm_failover_active = true;
            out.drm_failover_changed = Some(true);
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.drm_failover_active));
        } else if !rev && self.drm_failover_active {
            self.drm_failover_active = false;
            out.drm_failover_changed = Some(false);
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.drm_failover_active));
        }
    }

    pub fn process_input(
        &mut self,
        mut ev: MzdInputEvent,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let rev = self.dual_rev.is_effective_reverse();
        if rev {
            ev.flags |= INPUT_FLAG_REVERSE_ACTIVE;
        }
        if self.power.stealth_dark && !rev {
            ev.flags |= INPUT_FLAG_STEALTH_DARK;
        }

        match InputKind::try_from(ev.kind) {
            Ok(InputKind::Button) => {
                if let Ok(key) = CarKey::try_from(ev.code) {
                    let pressed = ev.phase == InputPhase::Down as u8;
                    self.escape_hatch.on_key(key, pressed, now_ms);
                    if pressed {
                        if key == CarKey::SwcMute {
                            let next_mute = !self.audio.is_muted_for_state();
                            out.bus_tx.extend(self.audio.set_mute(next_mute));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if key == CarKey::SwcVolUp {
                            out.bus_tx.extend(self.audio.adjust_volume(1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if key == CarKey::SwcVolDown {
                            out.bus_tx.extend(self.audio.adjust_volume(-1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if self.backlight.on_user_input("key", now_ms) {
                            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                            out.desired_pwm = Some(self.effective_lvds_pwm());
                            out.hal_events
                                .push(self.backlight.to_hal_event(self.drm_failover_active));
                        }
                    }
                }
            }
            Ok(InputKind::Rotary) => {
                if ev.code == RotaryId::Volume as u8 {
                    out.bus_tx
                        .extend(self.audio.adjust_volume(i32::from(ev.x), now_ms));
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                } else if self.backlight.on_user_input("commander", now_ms) {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
            }
            Ok(InputKind::Touch) => {
                if ev.phase == InputPhase::Down as u8
                    && self.backlight.on_user_input("touch", now_ms)
                {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
            }
            Err(_) => {}
        }

        out.input_events.push(ev);
    }

    /// Record a live VIP link heartbeat/ACK frame so `StaleVip` clears immediately even when VIP
    /// only replies with `ACK` frames between data bursts.
    pub fn on_bus_alive(&mut self, now_ms: u64) -> EngineStepOutput {
        let was_alive = self.is_vip_alive(now_ms);
        self.bus_last_rx_ms = Some(now_ms);
        let mut out = EngineStepOutput::default();
        if !was_alive {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    /// Process normalized hardware bus events emitted by a board HAL adapter.
    pub fn on_bus_events(&mut self, events: &[HwBusEvent], now_ms: u64) -> EngineStepOutput {
        let was_alive = self.is_vip_alive(now_ms);
        self.bus_last_rx_ms = Some(now_ms);
        let mut out = EngineStepOutput::default();
        let mut need_lifecycle = !was_alive;
        for ev in events {
            match ev {
                HwBusEvent::BusHello => {
                    self.set_hal_ready(true);
                }
                HwBusEvent::VbsReady => {
                    self.audio.tau_gate.on_vbs_ready(now_ms);
                }
                HwBusEvent::HeartbeatRequest => {}
                HwBusEvent::Input(inp) => {
                    self.process_input(*inp, now_ms, &mut out);
                }
                HwBusEvent::ReverseRaw(raw) => {
                    if let Some(latched) = self.vip_debouncer.update(*raw, now_ms) {
                        self.dual_rev.set_vip(latched);
                        self.sync_reverse_change(now_ms, &mut out);
                    }
                }
                HwBusEvent::AccChanged(on) => {
                    let acts = self.power.on_acc_changed(*on, now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                    need_lifecycle = true;
                }
                HwBusEvent::IgnitionChanged(ign) => {
                    let prev_acc = self.power.acc_on;
                    let acts = self.power.on_ignition(*ign, now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                    if self.power.acc_on != prev_acc {
                        need_lifecycle = true;
                    }
                }
                HwBusEvent::SafeShutdown => {
                    let acts = self.power.on_safe_shutdown(now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                }
                HwBusEvent::Illumination {
                    night_mode,
                    dimmer_level,
                } => {
                    if self
                        .backlight
                        .on_can_illumination(*night_mode, *dimmer_level, now_ms)
                    {
                        out.desired_pwm = Some(self.effective_lvds_pwm());
                        out.hal_events
                            .push(self.backlight.to_hal_event(self.drm_failover_active));
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                HwBusEvent::WheelSpeed {
                    speed_kph_x10,
                    gear,
                } => {
                    self.speed_kph_x10 = *speed_kph_x10;
                    if *gear != VehicleGear::Unknown {
                        self.gear = *gear;
                    }
                    out.hal_events.push(self.vehicle_event());
                }
                HwBusEvent::BatteryMv(mv) => {
                    if self.power.on_battery_mv(*mv, now_ms).is_some() {
                        out.hal_events.push(self.power.to_hal_event());
                        need_lifecycle = true;
                    }
                }
                HwBusEvent::DoorUnlockWake => {
                    let acts = self.power.on_door_unlock(now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(HalEvent::DoorUnlockWake);
                    out.hal_events.push(self.power.to_hal_event());
                }
                HwBusEvent::AmpVolumeStatus {
                    stream,
                    volume,
                    sw_mute,
                } => {
                    self.audio
                        .on_amp_volume_status(*stream, *volume, *sw_mute, now_ms);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                HwBusEvent::AmpTrim { bose_amp } => {
                    self.audio.set_bose_amp(*bose_amp);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                HwBusEvent::EntertainmentMute(muted) => {
                    let _ = self.audio.set_mute(*muted);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                HwBusEvent::LastMode {
                    ent_muted,
                    active_src,
                    prev_src,
                    broadcast_src,
                    current_src,
                } => {
                    self.audio.tau_gate.on_last_mode(CachedLastMode {
                        ent_muted: *ent_muted,
                        active_src: *active_src,
                        prev_src: *prev_src,
                        broadcast_src: *broadcast_src,
                        current_src: *current_src,
                    });
                }
            }
        }
        if need_lifecycle {
            out.hal_events.push(self.lifecycle_event(now_ms));
        }
        out
    }

    pub fn on_gpio43_edge(&mut self, engaged: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.dual_rev.set_gpio(engaged);
        self.sync_reverse_change(now_ms, &mut out);
        out
    }

    pub fn on_rds_pairs(&mut self, pairs: &[(String, String)]) -> Option<HalEvent> {
        let mut changed = false;
        for (k, v) in pairs {
            match k.as_str() {
                "PS" => {
                    self.tuner.station = Some(v.clone());
                    changed = true;
                }
                "RT" => {
                    self.tuner.radio_text = Some(v.clone());
                    changed = true;
                }
                "PTY" => {
                    self.tuner.pty = Some(v.clone());
                    changed = true;
                }
                _ => {}
            }
        }
        changed.then(|| self.tuner.to_hal_event())
    }

    pub fn tick(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();

        if let Some(latched) = self.vip_debouncer.tick(now_ms) {
            self.dual_rev.set_vip(latched);
            self.sync_reverse_change(now_ms, &mut out);
        }

        if self.backlight.tick(now_ms) {
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events
                .push(self.backlight.to_hal_event(self.drm_failover_active));
        }

        let rev = self.dual_rev.is_effective_reverse();
        let p_acts = self.power.tick(now_ms, rev);
        if !p_acts.is_empty() {
            self.apply_power_actions(p_acts, &mut out);
            out.hal_events.push(self.power.to_hal_event());
        }

        let audio_allowed = !self.power.stealth_dark && self.power.acc_on;
        out.bus_tx
            .extend(self.audio.tau_gate.poll_route(now_ms, audio_allowed));

        if let Some(en) = self.cam_pwr.evaluate(
            now_ms,
            rev,
            self.power.quiescing || self.power.safe_shutdown_seen,
            self.cam_signal == CameraSignalState::Locked,
            self.speed_kph_x10,
        ) {
            out.bus_tx.push(HwBusCommand::CameraPower(en));
        }

        if self
            .escape_hatch
            .check_trigger(now_ms, rev, self.power.acc_on, self.speed_kph_x10)
        {
            let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), false);
            if block == InterlockBlock::None {
                out.request_reboot_stock = true;
            }
        }

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    pub fn handle_command(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        let mut out = EngineStepOutput::default();
        let rev = self.dual_rev.is_effective_reverse();

        let ack = match cmd {
            HalCommand::SetVolume { level, stream } => {
                out.bus_tx
                    .extend(self.audio.set_volume(level, stream, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("volume updated", true)
            }
            HalCommand::AdjustVolume { delta } => {
                out.bus_tx.extend(self.audio.adjust_volume(delta, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("volume adjusted", true)
            }
            HalCommand::SetMute { muted } => {
                out.bus_tx.extend(self.audio.set_mute(muted));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("mute updated", false)
            }
            HalCommand::SetAudioFocus { stream, active } => {
                out.bus_tx
                    .extend(self.audio.set_focus(stream, active, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("focus updated", false)
            }
            HalCommand::SetVolumeHudHold { active } => {
                self.audio.set_volume_hud_hold(active);
                ok_ack("volume hud hold updated", false)
            }
            HalCommand::SetEq { param, value } => match self.audio.set_eq(param, value, rev) {
                Ok(cmd_tx) => {
                    if let Some(m) = cmd_tx {
                        out.bus_tx.push(m);
                    }
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    ok_ack("eq updated", true)
                }
                Err(status) => err_ack(status, "eq rejected"),
            },
            HalCommand::SetBrightness { percent } => {
                if percent > 100 {
                    err_ack(AckStatus::InvalidValue, "percent must be 0..=100")
                } else {
                    self.backlight.set_percent(percent, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                    ok_ack("brightness updated", true)
                }
            }
            HalCommand::SetBrightnessStep { step } => {
                if !(-5..=5).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "step must be -5..=5")
                } else {
                    self.backlight.set_stock_step(step, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                    ok_ack("brightness step updated", true)
                }
            }
            HalCommand::SetNightMode { mode } => {
                self.backlight.set_night_policy(mode, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.drm_failover_active));
                ok_ack("night mode updated", true)
            }
            HalCommand::SetScreenOff { off } => {
                self.backlight.set_screen_off(off, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.drm_failover_active));
                ok_ack("screen_off updated", false)
            }
            HalCommand::SetScreenOffTimeout {
                seconds,
                wake_for_nav,
            } => {
                if !matches!(seconds, 0 | 15 | 30 | 60 | 120) {
                    err_ack(AckStatus::InvalidValue, "timeout must be 0|15|30|60|120")
                } else {
                    self.backlight
                        .set_auto_screen_off(seconds, wake_for_nav, now_ms);
                    ok_ack("auto screen-off updated", true)
                }
            }
            HalCommand::ClaimDrmMaster => {
                self.guest_last_heartbeat_ms = Some(now_ms);
                if self.drm_failover_active {
                    self.drm_failover_active = false;
                    out.drm_failover_changed = Some(false);
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
                ok_ack("drm master yielded to guest", false)
            }
            HalCommand::TuneRadio { band, freq_khz } => match self.tuner.tune(band, freq_khz) {
                Ok(cmd_tx) => {
                    if let Some(m) = cmd_tx {
                        out.bus_tx.push(m);
                    }
                    out.hal_events.push(self.tuner.to_hal_event());
                    ok_ack("tuned", true)
                }
                Err(status) => err_ack(status, "invalid radio frequency"),
            },
            HalCommand::SeekRadio { up } => {
                if let Some(m) = self.tuner.seek(up) {
                    out.bus_tx.push(m);
                }
                out.hal_events.push(self.tuner.to_hal_event());
                ok_ack("seek issued", false)
            }
            HalCommand::SetHudNav { source, .. } => {
                if self.backlight.on_nav_maneuver(now_ms) {
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
                match self.oem.set_hud_nav(source, rev) {
                    Ok(()) => ok_ack("hud guidance updated", false),
                    Err(status) => err_ack(status, "hud guidance rejected"),
                }
            }
            HalCommand::SetHudBrightness { percent } => {
                match self.oem.set_hud_brightness(percent, rev) {
                    Ok(()) => ok_ack("hud brightness updated", true),
                    Err(status) => err_ack(status, "hud brightness rejected"),
                }
            }
            HalCommand::ClearHud { source } => match self.oem.clear_hud(source) {
                Ok(()) => ok_ack("hud cleared", false),
                Err(status) => err_ack(status, "hud clear rejected"),
            },
            HalCommand::SetVehicleSetting { key, value } => {
                match self.oem.set_vehicle_setting(&key, value, rev) {
                    Ok(()) => {
                        out.hal_events.push(HalEvent::VehicleSetting { key, value });
                        ok_ack("vehicle setting updated", true)
                    }
                    Err(status) => err_ack(status, "vehicle setting rejected"),
                }
            }
            HalCommand::BtStartPairing => {
                self.bt_discoverable = true;
                self.bt_pairable = true;
                self.bt_remaining_s = 120;
                self.bt_fault = None;
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bluetooth pairing started", false)
            }
            HalCommand::BtCancelPairing => {
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bluetooth pairing cancelled", false)
            }
            HalCommand::BtRespondSsp { accepted, .. } => {
                if let Some((addr, name, _)) = self.bt_ssp_active.take() {
                    if accepted && !self.bt_devices.iter().any(|d| d.address == addr) {
                        self.bt_devices.push(BluetoothDevice {
                            address: addr,
                            name,
                            connected: true,
                            connecting: false,
                        });
                    }
                    out.hal_events.push(HalEvent::BtSspCleared);
                    out.hal_events.push(self.bluetooth_event());
                }
                ok_ack("ssp response handled", false)
            }
            HalCommand::BtConnect { address } => {
                for d in &mut self.bt_devices {
                    d.connected = d.address == address;
                    d.connecting = false;
                }
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt connect requested", false)
            }
            HalCommand::BtDisconnect { address } => {
                for d in &mut self.bt_devices {
                    if d.address == address {
                        d.connected = false;
                        d.connecting = false;
                    }
                }
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt disconnect requested", false)
            }
            HalCommand::BtForget { address } => {
                self.bt_devices.retain(|d| d.address != address);
                out.hal_events.push(self.bluetooth_event());
                ok_ack("bt device forgotten", true)
            }
            HalCommand::BtClearAll => {
                self.bt_devices.clear();
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                out.hal_events.push(self.bluetooth_event());
                ok_ack("all bt pairings cleared", true)
            }
            HalCommand::PowerHold { hold } => {
                let acts = self.power.set_client_power_hold(hold, now_ms);
                self.apply_power_actions(acts, &mut out);
                out.hal_events.push(self.power.to_hal_event());
                ok_ack("power hold updated", false)
            }
            HalCommand::GuestReady => {
                self.boot_phase = 2;
                self.guest_last_heartbeat_ms = Some(now_ms);
                out.bus_tx.push(HwBusCommand::NormalMode);
                // Guest has completed DRM modeset + Frame 0 flip -> wake LVDS panel & apply PWM!
                out.lvds_wake_requested = true;
                out.desired_pwm = Some(self.effective_lvds_pwm());
                ok_ack("normal mode signaled", false)
            }
            HalCommand::PowerdownReady => {
                let acts = self.power.on_guest_powerdown_ready();
                self.apply_power_actions(acts, &mut out);
                ok_ack("powerdown ready recorded", false)
            }
            HalCommand::GuestHeartbeat { .. } => {
                self.guest_last_heartbeat_ms = Some(now_ms);
                ok_ack("heartbeat ok", false)
            }
            HalCommand::SyncGuestStorage => {
                out.sync_guest_storage = true;
                ok_ack("guest storage sync queued", true)
            }
            HalCommand::RebootStock => {
                let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), false);
                if block == InterlockBlock::None {
                    out.request_reboot_stock = true;
                    ok_ack("rebooting to stock", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "reboot_stock blocked")
                }
            }
            HalCommand::Uninstall => {
                let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
                if block == InterlockBlock::None {
                    out.request_uninstall = true;
                    ok_ack("uninstall scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "uninstall blocked")
                }
            }
            HalCommand::UsbUpdate => {
                let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
                if block == InterlockBlock::None {
                    out.request_usb_update = true;
                    ok_ack("usb_update scheduled", false)
                } else {
                    err_ack(AckStatus::BlockedByInterlock, "usb_update blocked")
                }
            }
            HalCommand::CameraTestPattern { .. } => {
                if rev {
                    err_ack(AckStatus::InhibitedByReverse, "blocked in reverse")
                } else if self.speed_kph_x10 > 0 {
                    err_ack(AckStatus::BlockedByInterlock, "blocked while moving")
                } else if !self.cfg.allow_sim_inject {
                    err_ack(AckStatus::DisabledByPolicy, "bench diagnostic only")
                } else {
                    ok_ack("test pattern toggled", false)
                }
            }
            HalCommand::SimInject(inj) => {
                if !self.cfg.allow_sim_inject {
                    err_ack(AckStatus::Unsupported, "sim_inject disabled on hardware")
                } else {
                    self.apply_sim_inject(inj, now_ms, &mut out);
                    ok_ack("sim injected", false)
                }
            }
        };

        (ack, out)
    }

    fn apply_sim_inject(&mut self, inj: SimInject, now_ms: u64, out: &mut EngineStepOutput) {
        match inj {
            SimInject::Reverse { engaged, source } => {
                match source {
                    ReverseSource::Gpio => {
                        self.dual_rev.set_gpio(engaged);
                    }
                    ReverseSource::Vip => {
                        self.dual_rev.set_vip(engaged);
                    }
                    ReverseSource::Sim => {
                        self.dual_rev.set_sim(engaged);
                    }
                }
                self.sync_reverse_change(now_ms, out);
            }
            SimInject::Acc { on, ignition } => {
                let acts = self.power.on_ignition(ignition, now_ms);
                self.apply_power_actions(acts, out);
                let acts2 = self.power.on_acc_changed(on, now_ms);
                self.apply_power_actions(acts2, out);
                out.hal_events.push(self.power.to_hal_event());
                out.hal_events.push(self.lifecycle_event(now_ms));
            }
            SimInject::DoorUnlockWake => {
                let acts = self.power.on_door_unlock(now_ms);
                self.apply_power_actions(acts, out);
                out.hal_events.push(HalEvent::DoorUnlockWake);
                out.hal_events.push(self.power.to_hal_event());
            }
            SimInject::BatteryMv { mv } => {
                let _ = self.power.on_battery_mv(mv, now_ms);
                out.hal_events.push(self.power.to_hal_event());
                out.hal_events.push(self.lifecycle_event(now_ms));
            }
            SimInject::Vehicle {
                speed_kph_x10,
                steering_deg_x10,
                gear,
                parking_brake,
            } => {
                self.speed_kph_x10 = speed_kph_x10;
                self.steering_deg_x10 = steering_deg_x10;
                self.gear = gear;
                self.parking_brake = parking_brake;
                out.hal_events.push(self.vehicle_event());
                out.hal_events.push(self.lifecycle_event(now_ms));
            }
            SimInject::Illumination {
                night_mode,
                dimmer_level,
            } => {
                if self
                    .backlight
                    .on_can_illumination(night_mode, dimmer_level, now_ms)
                {
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
                out.hal_events.push(self.vehicle_event());
            }
            SimInject::Input(mut ev) => {
                self.sim_input_seq = self.sim_input_seq.wrapping_add(1);
                ev.seq = self.sim_input_seq;
                if ev.ts_ms == 0 {
                    ev.ts_ms = now_ms as u32;
                }
                ev.flags |= INPUT_FLAG_SIM;
                self.process_input(ev, now_ms, out);
            }
            SimInject::Tuner {
                band,
                freq_khz,
                signal,
                stereo,
                station,
                radio_text,
            } => {
                self.tuner.band = band;
                self.tuner.freq_khz = freq_khz;
                self.tuner.signal = signal;
                self.tuner.stereo = stereo;
                self.tuner.station = station;
                self.tuner.radio_text = radio_text;
                out.hal_events.push(self.tuner.to_hal_event());
            }
            SimInject::AmpProfile { bose_amp } => {
                self.audio.set_bose_amp(bose_amp);
                out.hal_events.push(self.audio.to_hal_event(now_ms));
            }
            SimInject::CameraSignal {
                signal,
                standard,
                power_good,
            } => {
                self.cam_signal = signal;
                self.cam_standard = standard;
                self.cam_power_good = power_good;
                out.hal_events.push(HalEvent::Camera {
                    signal,
                    standard,
                    power_good,
                });
            }
        }
    }
}

fn ok_ack(detail: &str, persisted: bool) -> HalAck {
    HalAck {
        status: AckStatus::Ok,
        detail: detail.to_string(),
        persisted,
    }
}

fn err_ack(status: AckStatus, detail: &str) -> HalAck {
    HalAck {
        status,
        detail: detail.to_string(),
        persisted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_hardware_engine_rejects_sim_inject_fail_closed() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let (ack, out) = eng.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Sim,
            }),
            100,
        );
        assert_eq!(ack.status, AckStatus::Unsupported);
        assert!(out.hal_events.is_empty());
        assert!(!eng.snapshot(100).is_reverse());
    }

    #[test]
    fn crash_proof_drm_failover_activates_on_guest_disconnect_in_reverse_and_yields_on_claim() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        eng.on_guest_count_changed(1, 100);
        let _ = eng.handle_command(HalCommand::GuestHeartbeat { seq: 1 }, 100);
        let _ = eng.handle_command(
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            }),
            200,
        );
        assert!(eng.snapshot(200).is_reverse());
        assert!(!eng.snapshot(200).is_drm_failover());

        let out = eng.on_guest_count_changed(0, 250);
        assert_eq!(out.drm_failover_changed, Some(true));
        assert!(eng.snapshot(250).is_drm_failover());

        eng.on_guest_count_changed(1, 400);
        let (ack, claim_out) = eng.handle_command(HalCommand::ClaimDrmMaster, 405);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(claim_out.drm_failover_changed, Some(false));
        assert!(!eng.snapshot(405).is_drm_failover());
    }

    #[test]
    fn vip_alive_and_battery_mv_clear_stale_vip_and_low_battery_interlocks() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: false,
            stock_backup_verified: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        // Before any VIP frame arrives, Lifecycle must fail-closed with StaleVip.
        assert!(matches!(
            eng.lifecycle_event(100),
            HalEvent::Lifecycle {
                can_reboot_stock: false,
                interlock_block: InterlockBlock::StaleVip,
                ..
            }
        ));

        // First VIP ACK clears StaleVip immediately and transitions flash block to LowBattery.
        let out_alive = eng.on_bus_alive(200);
        assert!(out_alive.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: false,
                interlock_block: InterlockBlock::LowBattery,
                ..
            }
        )));

        // Valid ATOD battery voltage clears LowBattery and updates state.shm.battery_mv.
        let out_bat = eng.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 250);
        assert_eq!(eng.snapshot(250).battery_mv, 13_796);
        assert!(out_bat.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: true,
                interlock_block: InterlockBlock::None,
                ..
            }
        )));

        // When BatteryMv arrives as the very first VIP event on a stale engine, emit ONE
        // deduplicated HalEvent::Lifecycle (InterlockBlock::None) — never a stale LowBattery first!
        let mut fresh = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: false,
                stock_backup_verified: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        let first_bat = fresh.on_bus_events(&[HwBusEvent::BatteryMv(13_796)], 300);
        let lc_events: Vec<&HalEvent> = first_bat
            .hal_events
            .iter()
            .filter(|e| matches!(e, HalEvent::Lifecycle { .. }))
            .collect();
        assert_eq!(lc_events.len(), 1);
        assert!(matches!(
            lc_events[0],
            HalEvent::Lifecycle {
                can_reboot_stock: true,
                can_uninstall: true,
                interlock_block: InterlockBlock::None,
                ..
            }
        ));
    }

    #[test]
    fn lvds_pwm_stays_dark_until_guest_ready_or_drm_failover_and_requests_post_drm_wake() {
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            allow_sim_inject: true,
            ..Default::default()
        };
        let mut eng = MzdCoreEngine::new(cfg, rev);

        // Before CmdGuestReady (and !drm_failover): LVDS stays dark (0) even though backlight
        // target is non-zero -> prevents pre-Frame-0 flash and premature Display MCU wake!
        assert!(eng.desired_backlight_pwm() > 0);
        assert!(!eng.is_display_modeset_ready());
        assert_eq!(eng.effective_lvds_pwm(), 0);

        // Brightness commands before GuestReady update backlight policy but keep LVDS dark (0).
        let (ack_b, b_out) = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 50);
        assert_eq!(ack_b.status, AckStatus::Ok);
        assert_eq!(eng.effective_lvds_pwm(), 0);
        assert_eq!(b_out.desired_pwm, Some(0));

        // On CmdGuestReady (after Guest drmModeSetCrtc + Frame 0 flip), LVDS unlocks to target PWM
        // and explicitly requests post-DRM cold wake!
        let (ack_r, ready_out) = eng.handle_command(HalCommand::GuestReady, 100);
        assert_eq!(ack_r.status, AckStatus::Ok);
        assert!(eng.is_display_modeset_ready());
        assert!(ready_out.lvds_wake_requested);
        let target_pwm = eng.desired_backlight_pwm();
        assert!(target_pwm > 0);
        assert_eq!(eng.effective_lvds_pwm(), target_pwm);
        assert_eq!(ready_out.desired_pwm, Some(target_pwm));

        // Cold-boot Reverse failover with no Guest ALSO unlocks LVDS PWM for FMVSS 111!
        let mut cold_rev = MzdCoreEngine::new(
            EngineConfig {
                allow_sim_inject: true,
                ..Default::default()
            },
            Arc::new(DualSourceReverse::new()),
        );
        assert_eq!(cold_rev.effective_lvds_pwm(), 0);
        let rev_out = cold_rev.on_gpio43_edge(true, 10);
        assert_eq!(rev_out.drm_failover_changed, Some(true));
        assert!(cold_rev.is_display_modeset_ready());
        assert!(cold_rev.effective_lvds_pwm() > 0);
        assert_eq!(rev_out.desired_pwm, Some(cold_rev.effective_lvds_pwm()));
    }
}
