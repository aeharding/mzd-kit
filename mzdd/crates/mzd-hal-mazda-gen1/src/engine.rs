// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified `MzdCoreEngine` — 100% deterministic Mazda Gen-1 state machine shared 1:1 by
//! `mzdd` (real ARMv7 CMU daemon) and `mzdd-sim` (macOS/Linux `mzd-vm` simulator).
//!
//! Guarantees zero behavioral divergence between simulator and silicon across:
//! - 64-byte `/run/mzd/state.shm` (`MzdStateShm` / `MzdFlags`)
//! - 16-byte `/run/mzd/input.sock` (`MzdInputEvent`)
//! - Binary C-ABI + TLV `/run/mzd/hal.sock` (`HalHello`, `HalEvent`, `HalCommand`, `HalAck`)
//! - Crash-proof FMVSS 111 DRM-master Reverse failover & `CmdClaimDrmMaster` handoff
//! - Always-resident `Back + Nav` `5.0 s` escape hatch -> stock reboot

use crate::audio::{AudioController, AudioHwTarget};
use crate::backlight::BacklightController;
use crate::power::{
    evaluate_lifecycle_interlock, InterlockInputs, PowerAction, PowerConfig, PowerSupervisor,
    VIP_ALIVE_MAX_AGE_MS,
};
use crate::reverse::{DualSourceReverse, VipReverseDebouncer};
use crate::tuner::{OemBusTxPolicy, OemControls, TunerController};
use crate::vip::{
    CameraPowerPolicy, EscapeHatchDetector, VipDecodedEvent, VipLinkState, VipMessage,
    MSG_CAM_PWR_EN, MSG_MAP_NORMAL_MODE, MSG_MAP_POWERDOWN_READY, MSG_POWER_HOLD,
};
use mzd_protocol::{
    AckStatus, BluetoothDevice, CameraSignalState, CarKey, GuestStorageBacking, GuestStorageInfo,
    HalAck, HalCommand, HalEvent, HalHello, InputKind, InputPhase, InterlockBlock, MzdFlags,
    MzdInputEvent, ReverseSource, RotaryId, SimInject, StateSnapshot, VehicleGear, VideoStandard,
    INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM, INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
use std::sync::Arc;

/// Guest heartbeat liveness timeout (`3 s`) used to trigger crash-proof DRM failover in Reverse.
pub const GUEST_HEARTBEAT_TIMEOUT_MS: u64 = 3_000;

/// Hardware side effects requested by [`MzdCoreEngine`] for `mzdd`'s Linux I/O workers.
#[derive(Debug, Default)]
pub struct EngineStepOutput {
    pub hal_events: Vec<HalEvent>,
    pub input_events: Vec<MzdInputEvent>,
    pub vip_tx: Vec<VipMessage>,
    pub audio_hw: Option<AudioHwTarget>,
    pub desired_pwm: Option<u16>,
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

/// Complete Mazda Gen-1 platform engine shared 1:1 between `mzdd` and `mzdd-sim`.
pub struct MzdCoreEngine {
    cfg: EngineConfig,
    pub dual_rev: Arc<DualSourceReverse>,
    pub vip_debouncer: VipReverseDebouncer,
    pub vip_state: VipLinkState,
    pub backlight: BacklightController,
    pub audio: AudioController,
    pub tuner: TunerController,
    pub oem: OemControls,
    pub power: PowerSupervisor,
    pub cam_pwr: CameraPowerPolicy,
    pub escape_hatch: EscapeHatchDetector,

    // Live vehicle & camera state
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

    // Bluetooth platform state (owned by Layer 1)
    bt_adapter_name: String,
    bt_discoverable: bool,
    bt_pairable: bool,
    bt_remaining_s: u16,
    bt_devices: Vec<BluetoothDevice>,
    bt_fault: Option<String>,
    bt_ssp_active: Option<(String, String, u32)>,

    // Guest liveness & crash-proof DRM-master Reverse failover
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
            vip_state: VipLinkState::new(),
            backlight,
            audio,
            tuner: TunerController::default(),
            oem,
            power,
            cam_pwr: CameraPowerPolicy::default(),
            escape_hatch: EscapeHatchDetector::default(),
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

    /// Build the `HalHello` capability frame emitted immediately on every `hal.sock` `accept()`.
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

    /// Build the authoritative connect snapshot burst so new Guests have complete truth before Frame 0.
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

    /// Build the exact 64-byte `/run/mzd/state.shm` (`MZDS`) snapshot.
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

    fn interlock_inputs(&self, now_ms: u64) -> InterlockInputs {
        let vip_alive =
            self.cfg.allow_sim_inject || self.vip_state.is_vip_alive(now_ms, VIP_ALIVE_MAX_AGE_MS);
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
                PowerAction::SetPowerHold(h) => {
                    out.vip_tx.push(VipMessage::ascii_bool(MSG_POWER_HOLD, h));
                }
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
                    out.vip_tx
                        .push(VipMessage::new(MSG_MAP_POWERDOWN_READY, &[]));
                }
                PowerAction::SyncStealth {
                    stealth_dark,
                    stealth_muted,
                } => {
                    self.backlight.set_stealth_dark(stealth_dark);
                    self.audio.set_stealth_muted(stealth_muted);
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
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
                out.desired_pwm = Some(self.backlight.hardware_pwm());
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
                out.vip_tx.push(VipMessage::ascii_bool(MSG_CAM_PWR_EN, en));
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
            out.hal_events
                .push(self.backlight.to_hal_event(self.drm_failover_active));
        } else if !rev && self.drm_failover_active {
            self.drm_failover_active = false;
            out.drm_failover_changed = Some(false);
            out.hal_events
                .push(self.backlight.to_hal_event(self.drm_failover_active));
        }
    }

    /// Process a physical input event (LVDS touch or VIP rotary/key): applies wake-consumption,
    /// volume knob routing, `Back + Nav` `5.0 s` escape hatch, and annotates `MzdInputEvent::flags`.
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
                            out.vip_tx.extend(self.audio.set_mute(next_mute));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if key == CarKey::SwcVolUp {
                            out.vip_tx.extend(self.audio.adjust_volume(1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if key == CarKey::SwcVolDown {
                            out.vip_tx.extend(self.audio.adjust_volume(-1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                        } else if self.backlight.on_user_input("key", now_ms) {
                            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                            out.desired_pwm = Some(self.backlight.hardware_pwm());
                            out.hal_events
                                .push(self.backlight.to_hal_event(self.drm_failover_active));
                        }
                    }
                }
            }
            Ok(InputKind::Rotary) => {
                if ev.code == RotaryId::Volume as u8 {
                    out.vip_tx
                        .extend(self.audio.adjust_volume(i32::from(ev.x), now_ms));
                    out.audio_hw = Some(self.audio.hw_target());
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                } else if self.backlight.on_user_input("commander", now_ms) {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
            }
            Ok(InputKind::Touch) => {
                if ev.phase == InputPhase::Down as u8
                    && self.backlight.on_user_input("touch", now_ms)
                {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                }
            }
            Err(_) => {}
        }

        out.input_events.push(ev);
    }

    /// Process a decoded Renesas VIP SPI message.
    pub fn on_vip_message(&mut self, msg: VipMessage, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        let decoded = self.vip_state.handle_rx(msg, now_ms);
        for ev in decoded {
            match ev {
                VipDecodedEvent::Hello => {
                    self.set_hal_ready(true);
                    self.vip_state.enqueue_startup_handshake();
                }
                VipDecodedEvent::VbsReady => {
                    self.audio.tau_gate.on_vbs_ready(now_ms);
                }
                VipDecodedEvent::HeartbeatRequest => {}
                VipDecodedEvent::Input(inp) => {
                    self.process_input(inp, now_ms, &mut out);
                }
                VipDecodedEvent::ReverseRaw(raw) => {
                    if let Some(latched) = self.vip_debouncer.update(raw, now_ms) {
                        self.dual_rev.set_vip(latched);
                        self.sync_reverse_change(now_ms, &mut out);
                    }
                }
                VipDecodedEvent::AccChanged(on) => {
                    let acts = self.power.on_acc_changed(on, now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                    out.hal_events.push(self.lifecycle_event(now_ms));
                }
                VipDecodedEvent::IgnitionChanged(ign) => {
                    let acts = self.power.on_ignition(ign, now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                }
                VipDecodedEvent::SafeShutdown => {
                    let acts = self.power.on_safe_shutdown(now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(self.power.to_hal_event());
                }
                VipDecodedEvent::Illumination {
                    night_mode,
                    dimmer_level,
                } => {
                    if self
                        .backlight
                        .on_can_illumination(night_mode, dimmer_level, now_ms)
                    {
                        out.desired_pwm = Some(self.backlight.hardware_pwm());
                        out.hal_events
                            .push(self.backlight.to_hal_event(self.drm_failover_active));
                        out.hal_events.push(self.vehicle_event());
                    }
                }
                VipDecodedEvent::WheelSpeed {
                    speed_kph_x10,
                    gear,
                } => {
                    self.speed_kph_x10 = speed_kph_x10;
                    if gear != VehicleGear::Unknown {
                        self.gear = gear;
                    }
                    out.hal_events.push(self.vehicle_event());
                }
                VipDecodedEvent::BatteryMv(mv) => {
                    if self.power.on_battery_mv(mv, now_ms).is_some() {
                        out.hal_events.push(self.power.to_hal_event());
                        out.hal_events.push(self.lifecycle_event(now_ms));
                    }
                }
                VipDecodedEvent::DoorUnlockWake => {
                    let acts = self.power.on_door_unlock(now_ms);
                    self.apply_power_actions(acts, &mut out);
                    out.hal_events.push(HalEvent::DoorUnlockWake);
                    out.hal_events.push(self.power.to_hal_event());
                }
                VipDecodedEvent::AmpStatus2(st) => {
                    self.audio.on_amp_status_2(st, now_ms);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                VipDecodedEvent::AmpStatus1(st) => {
                    if let Some(bose) = st.bose_amp {
                        self.audio.set_bose_amp(bose);
                        out.hal_events.push(self.audio.to_hal_event(now_ms));
                    }
                }
                VipDecodedEvent::EntertainmentMute(muted) => {
                    let _ = self.audio.set_mute(muted);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                VipDecodedEvent::LastMode(lm) => {
                    self.audio.tau_gate.on_last_mode(lm);
                }
            }
        }
        while let Some(m) = self.vip_state.next_tx_frame() {
            out.vip_tx.push(m);
        }
        out
    }

    /// Notify engine of a `GPIO43` Reverse edge (from `mzd-rev-gpio`).
    pub fn on_gpio43_edge(&mut self, engaged: bool, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.dual_rev.set_gpio(engaged);
        self.sync_reverse_change(now_ms, &mut out);
        out
    }

    /// Apply RDS key/value pairs decoded from UART5 RS-485 `jciTds`.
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

    /// Periodic deterministic tick: backlight smooth ramps, VIP Reverse debounce, pre-wake & power
    /// ceilings, Bose TAU route fallback, `0x004b` camera keep-warm, `Back+Nav` 5 s escape hatch,
    /// and DRM failover watchdog.
    pub fn tick(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();

        if let Some(latched) = self.vip_debouncer.tick(now_ms) {
            self.dual_rev.set_vip(latched);
            self.sync_reverse_change(now_ms, &mut out);
        }

        if self.backlight.tick(now_ms) {
            out.desired_pwm = Some(self.backlight.hardware_pwm());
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
        let tau_frames = self.audio.tau_gate.poll_route(now_ms, audio_allowed);
        out.vip_tx.extend(tau_frames);

        if let Some(en) = self.cam_pwr.evaluate(
            now_ms,
            rev,
            self.power.quiescing || self.power.safe_shutdown_seen,
            self.cam_signal == CameraSignalState::Locked,
            self.speed_kph_x10,
        ) {
            out.vip_tx.push(VipMessage::ascii_bool(MSG_CAM_PWR_EN, en));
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

    /// Handle a single binary `HalCommand` received on `/run/mzd/hal.sock`.
    pub fn handle_command(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        let mut out = EngineStepOutput::default();
        let rev = self.dual_rev.is_effective_reverse();

        let ack = match cmd {
            HalCommand::SetVolume { level, stream } => {
                out.vip_tx
                    .extend(self.audio.set_volume(level, stream, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("volume updated", true)
            }
            HalCommand::AdjustVolume { delta } => {
                out.vip_tx.extend(self.audio.adjust_volume(delta, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("volume adjusted", true)
            }
            HalCommand::SetMute { muted } => {
                out.vip_tx.extend(self.audio.set_mute(muted));
                out.audio_hw = Some(self.audio.hw_target());
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                ok_ack("mute updated", false)
            }
            HalCommand::SetAudioFocus { stream, active } => {
                out.vip_tx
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
                Ok(vip) => {
                    if let Some(m) = vip {
                        out.vip_tx.push(m);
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
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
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
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.drm_failover_active));
                    ok_ack("brightness step updated", true)
                }
            }
            HalCommand::SetNightMode { mode } => {
                self.backlight.set_night_policy(mode, now_ms);
                out.desired_pwm = Some(self.backlight.hardware_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.drm_failover_active));
                ok_ack("night mode updated", true)
            }
            HalCommand::SetScreenOff { off } => {
                self.backlight.set_screen_off(off, now_ms);
                out.desired_pwm = Some(self.backlight.hardware_pwm());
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
                Ok(vip) => {
                    if let Some(m) = vip {
                        out.vip_tx.push(m);
                    }
                    out.hal_events.push(self.tuner.to_hal_event());
                    ok_ack("tuned", true)
                }
                Err(status) => err_ack(status, "invalid radio frequency"),
            },
            HalCommand::SeekRadio { up } => {
                if let Some(m) = self.tuner.seek(up) {
                    out.vip_tx.push(m);
                }
                out.hal_events.push(self.tuner.to_hal_event());
                ok_ack("seek issued", false)
            }
            HalCommand::SetHudNav { source, .. } => {
                if self.backlight.on_nav_maneuver(now_ms) {
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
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
                out.vip_tx.push(VipMessage::new(MSG_MAP_NORMAL_MODE, &[]));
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
                    out.desired_pwm = Some(self.backlight.hardware_pwm());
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

        // Guest connected & healthy -> Reverse does NOT trigger failover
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

        // Guest crashes (count -> 0) while Reverse active -> failover activates immediately!
        let out = eng.on_guest_count_changed(0, 250);
        assert_eq!(out.drm_failover_changed, Some(true));
        assert!(eng.snapshot(250).is_drm_failover());

        // Restarted Guest reconnects and sends ClaimDrmMaster -> failover cleanly releases!
        eng.on_guest_count_changed(1, 400);
        let (ack, claim_out) = eng.handle_command(HalCommand::ClaimDrmMaster, 405);
        assert_eq!(ack.status, AckStatus::Ok);
        assert_eq!(claim_out.drm_failover_changed, Some(false));
        assert!(!eng.snapshot(405).is_drm_failover());
    }
}
