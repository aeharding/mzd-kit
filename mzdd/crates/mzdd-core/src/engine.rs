// SPDX-License-Identifier: GPL-3.0-or-later
//! Unified board-agnostic `MzdCoreEngine` shared 1:1 by `mzdd` (hardware) and `mzdd-sim` (simulator).

use crate::audio::{AudioController, AudioHwTarget, CachedLastMode};
use crate::backlight::BacklightController;
use crate::bus::{HwBusCommand, HwBusEvent};
use crate::flight::{FlightRecorder, FLIGHT_RECORDER_CHUNK_BYTES};
use crate::power::{
    evaluate_lifecycle_interlock, CameraPowerPolicy, EscapeHatchDetector, InterlockInputs,
    PowerAction, PowerConfig, PowerSupervisor, VIP_ALIVE_MAX_AGE_MS,
};
use crate::prefs::HwPrefs;
use crate::reverse::{DualSourceReverse, VipReverseDebouncer};
use crate::tuner::{OemBusTxPolicy, OemControls, TunerController};
use mzd_protocol::{
    AckStatus, AudioStream, BluetoothDevice, CameraSignalState, CarKey, DrmYieldReason,
    GuestStorageBacking, GuestStorageInfo, HalAck, HalCommand, HalEvent, HalHello, InputKind,
    InputPhase, InterlockBlock, MzdFlags, MzdInputEvent, ReverseSource, RotaryId, SimInject,
    StateSnapshot, VehicleGear, VehicleRegion, VideoStandard, VolumeEventOrigin,
    GUEST_CAP_REVERSE_RENDER, INPUT_FLAG_L1_CONSUMED, INPUT_FLAG_REVERSE_ACTIVE, INPUT_FLAG_SIM,
    INPUT_FLAG_STEALTH_DARK, INPUT_FLAG_WAKE_CONSUMED,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Guest heartbeat liveness timeout (`3 s`) used to trigger crash-proof DRM failover in Reverse.
pub const GUEST_HEARTBEAT_TIMEOUT_MS: u64 = 3_000;
/// Cooperative `EvtYieldDrmMaster` -> `CmdDrmYielded` deadline (`150 ms`) before `SIGKILL` eviction.
pub const DRM_YIELD_TIMEOUT_MS: u64 = 150;
/// Steady-state `CmdReversePresented` watchdog (`250 ms`) for `CAP_REVERSE_RENDER=1` Guests.
pub const REVERSE_PRESENT_TIMEOUT_MS: u64 = 250;
/// GC2000 EGL + cold Frame-1 shader/atlas init grace (`1,500 ms`) following `CmdClaimDrmMaster`.
pub const REVERSE_POST_CLAIM_GRACE_MS: u64 = 1_500;
/// Consecutive crashes without `CmdGuestReady` (outside Reverse) before showing recovery banner.
pub const CRASH_LOOP_BANNER_THRESHOLD: u8 = 3;

/// Active rendering mode for `mzdd`'s zero-Mesa DRM-master failover worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DrmFailoverMode {
    #[default]
    Off,
    ReverseCamera,
    CrashLoopBanner {
        crashes: u8,
    },
}

/// Side effects requested by [`MzdCoreEngine`] for the host server & Linux I/O workers.
#[derive(Debug, Default)]
pub struct EngineStepOutput {
    pub hal_events: Vec<HalEvent>,
    /// Unicast events sent strictly to the requesting client BEFORE `Ack` (e.g. `EvtFlightRecorder`).
    pub unicast_events: Vec<HalEvent>,
    pub input_events: Vec<MzdInputEvent>,
    pub bus_tx: Vec<HwBusCommand>,
    pub audio_hw: Option<AudioHwTarget>,
    pub desired_pwm: Option<u16>,
    pub lvds_wake_requested: bool,
    pub sync_guest_storage: bool,
    pub persist_hw_prefs: bool,
    pub healthy_file_state: Option<bool>,
    pub radio_coex_wifi_priority: Option<bool>,
    pub evict_guest_pid: Option<libc::pid_t>,
    pub request_reboot_stock: bool,
    pub request_uninstall: bool,
    pub request_usb_update: bool,
    pub drm_failover_changed: Option<bool>,
    pub drm_failover_mode: Option<DrmFailoverMode>,
}

/// Configuration for [`MzdCoreEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub board_id: String,
    pub bose_amp: bool,
    pub has_backup_camera: bool,
    pub has_hud: bool,
    pub region: VehicleRegion,
    pub boot1_bytes: u64,
    pub allow_sim_inject: bool,
    pub guest_storage_path: String,
    pub guest_storage_backing: GuestStorageBacking,
    pub guest_storage_quota_bytes: u64,
    pub hw_prefs_path: Option<PathBuf>,
    pub power: PowerConfig,
    pub oem_policy: OemBusTxPolicy,
    pub stock_backup_verified: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            board_id: "mazda-gen1-cmu".to_string(),
            bose_amp: true,
            has_backup_camera: true,
            has_hud: false,
            region: VehicleRegion::Unknown,
            boot1_bytes: 0,
            allow_sim_inject: false,
            guest_storage_path: "/var/lib/mzd/guest/default".to_string(),
            guest_storage_backing: GuestStorageBacking::Memory,
            guest_storage_quota_bytes: 16 * 1024 * 1024,
            hw_prefs_path: None,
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
    pub flight: FlightRecorder,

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
    bt_pairing_deadline_ms: Option<u64>,
    bt_devices: Vec<BluetoothDevice>,
    bt_fault: Option<String>,
    bt_ssp_active: Option<(String, String, u32)>,

    // Fork B: CarPlay-blind single-writer radio coex state (`wifi_priority=true` -> `bt_coex_state=0`)
    requested_wifi_priority: bool,
    effective_wifi_priority: bool,

    // Fork A & Fork C: Guest readiness, SO_PEERCRED PID, DRM/Reverse watchdogs & crash recovery
    guest_connected_count: usize,
    primary_guest_id: Option<u64>,
    primary_guest_pid: Option<libc::pid_t>,
    guest_ready: bool,
    guest_caps: u32,
    guest_drm_yielded: bool,
    guest_last_heartbeat_ms: Option<u64>,
    last_drm_claim_ms: Option<u64>,
    drm_yield_deadline_ms: Option<u64>,
    reverse_ack_deadline_ms: Option<u64>,
    consec_crashes_without_ready: u8,
    drm_failover_mode: DrmFailoverMode,
    last_effective_reverse: bool,
    sim_input_seq: u32,
}

impl MzdCoreEngine {
    pub fn new(cfg: EngineConfig, dual_rev: Arc<DualSourceReverse>) -> Self {
        let stealth_boot = cfg.power.prewake_enabled && !cfg.power.init_acc_on;
        let init_rev = dual_rev.is_effective_reverse();
        let mut backlight = BacklightController::new(stealth_boot);
        let mut audio = AudioController::new(cfg.bose_amp, stealth_boot);
        let mut flight = FlightRecorder::default();

        if let Some(ref prefs_path) = cfg.hw_prefs_path {
            if let Ok(prefs) = HwPrefs::load_file(prefs_path, audio.max_volume()) {
                backlight.apply_prefs(&prefs);
                audio.apply_prefs(&prefs);
                flight.record(0, "prefs", "hydrated persisted hw-prefs");
            }
        }
        if init_rev {
            backlight.set_reverse(true, 0);
        }
        flight.record(
            0,
            "boot",
            &format!(
                "engine init board={} bose={} rev={} acc={} prewake={}",
                cfg.board_id,
                cfg.bose_amp,
                init_rev,
                cfg.power.init_acc_on,
                cfg.power.prewake_enabled
            ),
        );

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
            flight,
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
            bt_pairing_deadline_ms: None,
            bt_devices: Vec::new(),
            bt_fault: None,
            bt_ssp_active: None,
            requested_wifi_priority: false,
            effective_wifi_priority: false,
            guest_connected_count: 0,
            primary_guest_id: None,
            primary_guest_pid: None,
            guest_ready: false,
            guest_caps: 0,
            guest_drm_yielded: false,
            guest_last_heartbeat_ms: None,
            last_drm_claim_ms: None,
            drm_yield_deadline_ms: None,
            reverse_ack_deadline_ms: None,
            consec_crashes_without_ready: 0,
            drm_failover_mode: DrmFailoverMode::Off,
            last_effective_reverse: init_rev,
            sim_input_seq: 0,
        }
    }

    pub fn hw_prefs_path(&self) -> Option<&Path> {
        self.cfg.hw_prefs_path.as_deref()
    }

    /// Snapshot current single-owner display & audio HW policies for atomic persistence.
    pub fn export_hw_prefs(&self) -> HwPrefs {
        let mut prefs = HwPrefs {
            night_mode: self.backlight.night_policy(),
            day_pct: self.backlight.day_percent(),
            night_pct: self.backlight.night_percent(),
            night_trim_step: self.backlight.night_trim_step(),
            screen_off_timeout_s: self.backlight.auto_off_timeout_s(),
            wake_for_nav: self.backlight.wake_for_nav(),
            media_vol: self.audio.media_volume(),
            nav_vol: self.audio.nav_volume(),
            call_vol: self.audio.call_volume(),
            music_muted: self.audio.is_music_muted(),
            eq: self.audio.eq_values().clone(),
        };
        prefs.sanitize(self.audio.max_volume());
        prefs
    }

    pub fn set_hal_ready(&mut self, ready: bool) {
        self.hal_ready = ready;
        if ready && self.boot_phase == 0 {
            self.boot_phase = 1;
            self.flight.record(0, "boot", "hal_ready boot_phase=1");
        }
    }

    pub fn set_stock_backup_verified(&mut self, verified: bool) {
        self.cfg.stock_backup_verified = verified;
    }

    pub fn drm_failover_mode(&self) -> DrmFailoverMode {
        self.drm_failover_mode
    }

    pub fn is_drm_failover_active(&self) -> bool {
        self.drm_failover_mode != DrmFailoverMode::Off
    }

    pub fn is_guest_ready(&self) -> bool {
        self.guest_ready
    }

    pub fn effective_wifi_priority(&self) -> bool {
        self.effective_wifi_priority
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
        self.boot_phase >= 2 || self.is_drm_failover_active()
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

    /// Recommended reactor `epoll`/`poll` sleep timeout (ms): `<= 16 ms` while ramping,
    /// `<= 20 ms` while a Fork C DRM/Reverse watchdog is armed, `100 ms` when idle.
    pub fn next_poll_timeout_ms(&self, now_ms: u64) -> i32 {
        if self.backlight.is_ramping() {
            return 16;
        }
        let next_deadline = match (self.drm_yield_deadline_ms, self.reverse_ack_deadline_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(dl) = next_deadline {
            return dl.saturating_sub(now_ms).clamp(1, 20) as i32;
        }
        100
    }

    pub fn guest_connected_count(&self) -> usize {
        self.guest_connected_count
    }

    pub fn on_guest_count_changed(&mut self, count: usize, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest_connected_count = count;
        if count == 0 {
            if self.guest_ready {
                self.guest_ready = false;
                out.healthy_file_state = Some(false);
            }
            self.primary_guest_id = None;
            self.primary_guest_pid = None;
            self.guest_caps = 0;
            self.guest_drm_yielded = false;
            self.drm_yield_deadline_ms = None;
            self.reverse_ack_deadline_ms = None;
            self.guest_last_heartbeat_ms = None;
        }
        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    /// Track peer disconnect with crash-loop classification and Fork A `/run/mzd/healthy` cleanup.
    pub fn on_peer_disconnected(
        &mut self,
        client_id: u64,
        sent_guest_lifecycle: bool,
        sent_utility_cmd: bool,
        remaining_clients: usize,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.guest_connected_count = remaining_clients;

        let is_primary = self.primary_guest_id == Some(client_id);
        let crashed_unready_guest = if is_primary {
            let was_ready = self.guest_ready;
            self.primary_guest_id = None;
            self.primary_guest_pid = None;
            self.guest_ready = false;
            self.guest_caps = 0;
            self.guest_drm_yielded = false;
            self.drm_yield_deadline_ms = None;
            self.reverse_ack_deadline_ms = None;
            self.guest_last_heartbeat_ms = None;
            if was_ready {
                out.healthy_file_state = Some(false);
                self.flight.record(
                    now_ms,
                    "guest",
                    "primary guest disconnected (cleared healthy)",
                );
                false
            } else {
                true
            }
        } else if self.primary_guest_id.is_none()
            && remaining_clients == 0
            && (sent_guest_lifecycle || !sent_utility_cmd)
        {
            self.guest_last_heartbeat_ms = None;
            true
        } else {
            false
        };

        if crashed_unready_guest {
            self.consec_crashes_without_ready = self.consec_crashes_without_ready.saturating_add(1);
            self.flight.record(
                now_ms,
                "fault",
                &format!(
                    "guest exited before CmdGuestReady (consecutive={})",
                    self.consec_crashes_without_ready
                ),
            );
        }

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
            has_backup_camera: self.cfg.has_backup_camera,
            has_carplay: true,
            has_tuner: true,
            has_hud: self.cfg.has_hud
                || self.oem.policy.hud_support != mzd_protocol::CapabilitySupport::Unsupported,
            hud_support: self.oem.policy.hud_support,
            hud_live_tx_enabled: self.oem.policy.hud_live_tx,
            bose_amp: self.audio.is_bose(),
            max_volume: self.audio.max_volume(),
            region: self.cfg.region,
            boot1_bytes: self.cfg.boot1_bytes,
            verified_eq_mask: self.audio.verified_eq_mask(),
            verified_bcm_mask: self.oem.verified_bcm_mask(),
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
            self.backlight.to_hal_event(self.is_drm_failover_active()),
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
        if self.is_drm_failover_active() {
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
        if self.guest_ready {
            flags |= MzdFlags::GUEST_READY;
        }
        if self.bt_discoverable || self.bt_pairable {
            flags |= MzdFlags::BT_PAIRING_ACTIVE;
        }
        if matches!(
            self.drm_failover_mode,
            DrmFailoverMode::CrashLoopBanner { .. }
        ) {
            flags |= MzdFlags::CRASH_RECOVERY;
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
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
            }
        }
    }

    fn set_failover_mode(
        &mut self,
        mode: DrmFailoverMode,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.drm_failover_mode == mode {
            return;
        }
        let was_active = self.is_drm_failover_active();
        self.drm_failover_mode = mode;
        let now_active = self.is_drm_failover_active();
        if was_active != now_active {
            out.drm_failover_changed = Some(now_active);
        }
        out.drm_failover_mode = Some(mode);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events.push(self.backlight.to_hal_event(now_active));
        self.flight.record(
            now_ms,
            "drm",
            &format!("failover_mode={mode:?} active={now_active}"),
        );
    }

    fn evict_primary_guest(&mut self, reason: &str, now_ms: u64, out: &mut EngineStepOutput) {
        let own_pid = unsafe { libc::getpid() };
        if let Some(pid) = self.primary_guest_pid {
            if pid > 1 && pid != own_pid {
                out.evict_guest_pid = Some(pid);
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("evicting guest pid={pid} reason={reason}"),
                );
            } else {
                self.flight.record(
                    now_ms,
                    "watchdog",
                    &format!("skip unsafe kill pid={pid} reason={reason}"),
                );
            }
        } else {
            self.flight.record(
                now_ms,
                "watchdog",
                &format!("evicting guest (no SO_PEERCRED pid) reason={reason}"),
            );
        }
        if self.guest_ready {
            self.guest_ready = false;
            out.healthy_file_state = Some(false);
        }
        self.primary_guest_id = None;
        self.primary_guest_pid = None;
        self.guest_caps = 0;
        self.guest_drm_yielded = false;
        self.drm_yield_deadline_ms = None;
        self.reverse_ack_deadline_ms = None;
    }

    fn sync_radio_coex(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let pairing = self.bt_discoverable || self.bt_pairable;
        let want_wifi_prio = if pairing {
            false
        } else {
            self.requested_wifi_priority
        };
        if want_wifi_prio != self.effective_wifi_priority {
            self.effective_wifi_priority = want_wifi_prio;
            out.radio_coex_wifi_priority = Some(want_wifi_prio);
            self.flight.record(
                now_ms,
                "coex",
                &format!(
                    "wifi_priority={} (bt_coex_state={}, pairing_override={})",
                    u8::from(want_wifi_prio),
                    u8::from(!want_wifi_prio),
                    u8::from(pairing)
                ),
            );
        }
    }

    fn sync_reverse_change(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        let rev_now = self.dual_rev.is_effective_reverse();
        if rev_now != self.last_effective_reverse {
            self.last_effective_reverse = rev_now;
            self.flight.record(
                now_ms,
                "reverse",
                &format!(
                    "engaged={rev_now} source={:?}",
                    self.dual_rev.primary_source()
                ),
            );
            if self.backlight.set_reverse(rev_now, now_ms) {
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
        if !rev {
            self.drm_yield_deadline_ms = None;
            self.reverse_ack_deadline_ms = None;
            self.guest_drm_yielded = false;
            if self.consec_crashes_without_ready >= CRASH_LOOP_BANNER_THRESHOLD
                && self.guest_connected_count == 0
                && !self.guest_ready
            {
                self.set_failover_mode(
                    DrmFailoverMode::CrashLoopBanner {
                        crashes: self.consec_crashes_without_ready,
                    },
                    now_ms,
                    out,
                );
            } else if self.drm_failover_mode == DrmFailoverMode::ReverseCamera {
                self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
            }
            return;
        }

        // HW Reverse active (FMVSS 111 takes absolute priority over recovery banner or wedged Guests)
        if self.guest_connected_count == 0 {
            self.drm_yield_deadline_ms = None;
            self.reverse_ack_deadline_ms = None;
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
            return;
        }

        if self.guest_ready {
            if (self.guest_caps & GUEST_CAP_REVERSE_RENDER) == 0 {
                // Fail-safe default (CAP_REVERSE_RENDER=0): mzdd owns Reverse camera presentation.
                if self.drm_failover_mode == DrmFailoverMode::ReverseCamera {
                    return;
                }
                if self.guest_drm_yielded {
                    self.drm_yield_deadline_ms = None;
                    self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                    return;
                }
                match self.drm_yield_deadline_ms {
                    None => {
                        self.drm_yield_deadline_ms =
                            Some(now_ms.saturating_add(DRM_YIELD_TIMEOUT_MS));
                        out.hal_events.push(HalEvent::YieldDrmMaster {
                            reason: DrmYieldReason::Reverse,
                            deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
                        });
                        self.flight.record(
                            now_ms,
                            "drm",
                            "emitted EvtYieldDrmMaster(Reverse, 150ms)",
                        );
                    }
                    Some(deadline) if now_ms >= deadline => {
                        self.evict_primary_guest("drm_yield_timeout_150ms", now_ms, out);
                        self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                    }
                    Some(_) => {}
                }
            } else {
                // Camera-capable Guest (CAP_REVERSE_RENDER=1): armed strictly post-CmdGuestReady!
                if self.drm_failover_mode == DrmFailoverMode::ReverseCamera {
                    return;
                }
                let hb_stale = self
                    .guest_last_heartbeat_ms
                    .is_some_and(|hb| now_ms.saturating_sub(hb) >= GUEST_HEARTBEAT_TIMEOUT_MS);
                if hb_stale {
                    self.evict_primary_guest("heartbeat_timeout_in_reverse", now_ms, out);
                    self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                    return;
                }
                match self.reverse_ack_deadline_ms {
                    None => {
                        let deadline = if let Some(claim_ms) = self.last_drm_claim_ms {
                            if now_ms.saturating_sub(claim_ms) < REVERSE_POST_CLAIM_GRACE_MS {
                                claim_ms
                                    .saturating_add(REVERSE_POST_CLAIM_GRACE_MS)
                                    .max(now_ms.saturating_add(REVERSE_PRESENT_TIMEOUT_MS))
                            } else {
                                now_ms.saturating_add(REVERSE_PRESENT_TIMEOUT_MS)
                            }
                        } else {
                            now_ms.saturating_add(REVERSE_PRESENT_TIMEOUT_MS)
                        };
                        self.reverse_ack_deadline_ms = Some(deadline);
                    }
                    Some(deadline) if now_ms >= deadline => {
                        self.evict_primary_guest("reverse_presented_watchdog_timeout", now_ms, out);
                        self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
                    }
                    Some(_) => {}
                }
            }
            return;
        }

        // Guest is connected but has NOT yet sent `CmdGuestReady`:
        // preserve existing failover if active (upgrading CrashLoopBanner -> ReverseCamera),
        // or arm ReverseCamera if pre-ready heartbeat went stale.
        let hb_stale = self
            .guest_last_heartbeat_ms
            .is_some_and(|hb| now_ms.saturating_sub(hb) >= GUEST_HEARTBEAT_TIMEOUT_MS);
        if hb_stale || self.drm_failover_mode != DrmFailoverMode::Off {
            self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, out);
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
                    if matches!(key, CarKey::SwcMute | CarKey::SwcVolUp | CarKey::SwcVolDown) {
                        ev.flags |= INPUT_FLAG_L1_CONSUMED;
                    }
                    if pressed {
                        if key == CarKey::SwcMute {
                            let next_mute = !self.audio.is_music_muted();
                            out.bus_tx.extend(self.audio.set_mute(next_mute));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.persist_hw_prefs = true;
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                            // Mute is music-only: always display Media while preserving latched_stream!
                            out.hal_events
                                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                                    AudioStream::Media,
                                    now_ms,
                                    true,
                                    VolumeEventOrigin::UserMute,
                                )));
                        } else if key == CarKey::SwcVolUp {
                            let target = self.audio.latched_stream(now_ms);
                            out.bus_tx.extend(self.audio.adjust_volume(1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.persist_hw_prefs = true;
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                            out.hal_events
                                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                                    target,
                                    now_ms,
                                    true,
                                    VolumeEventOrigin::UserSwc,
                                )));
                        } else if key == CarKey::SwcVolDown {
                            let target = self.audio.latched_stream(now_ms);
                            out.bus_tx.extend(self.audio.adjust_volume(-1, now_ms));
                            out.audio_hw = Some(self.audio.hw_target());
                            out.persist_hw_prefs = true;
                            out.hal_events.push(self.audio.to_hal_event(now_ms));
                            out.hal_events
                                .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                                    target,
                                    now_ms,
                                    true,
                                    VolumeEventOrigin::UserSwc,
                                )));
                        } else if self.backlight.on_user_input("key", now_ms) {
                            ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                            out.desired_pwm = Some(self.effective_lvds_pwm());
                            out.hal_events
                                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                        }
                    }
                }
            }
            Ok(InputKind::Rotary) => {
                if ev.code == RotaryId::Volume as u8 {
                    ev.flags |= INPUT_FLAG_L1_CONSUMED;
                    let target = self.audio.latched_stream(now_ms);
                    out.bus_tx
                        .extend(self.audio.adjust_volume(i32::from(ev.x), now_ms));
                    out.audio_hw = Some(self.audio.hw_target());
                    out.persist_hw_prefs = true;
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    out.hal_events
                        .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                            target,
                            now_ms,
                            true,
                            VolumeEventOrigin::UserKnob,
                        )));
                } else if self.backlight.on_user_input("commander", now_ms) {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                }
            }
            Ok(InputKind::Touch) => {
                if ev.phase == InputPhase::Down as u8
                    && self.backlight.on_user_input("touch", now_ms)
                {
                    ev.flags |= INPUT_FLAG_WAKE_CONSUMED;
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
                    self.flight.record(now_ms, "vip", "MSG_SYS_HELLO");
                }
                HwBusEvent::VbsReady => {
                    self.audio.tau_gate.on_vbs_ready(now_ms);
                    self.flight.record(now_ms, "vip", "MSG_VBS_READY");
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
                    self.flight
                        .record(now_ms, "power", &format!("acc_changed={on}"));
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
                    self.flight.record(now_ms, "power", "safe_shutdown");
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
                            .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
                    let ui = self
                        .audio
                        .on_amp_volume_status(*stream, *volume, *sw_mute, now_ms);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    out.hal_events.push(HalEvent::VolumeUi(ui));
                }
                HwBusEvent::AmpTrim { bose_amp } => {
                    self.audio.set_bose_amp(*bose_amp);
                    self.flight
                        .record(now_ms, "audio", &format!("amp_trim bose={bose_amp}"));
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                }
                HwBusEvent::EntertainmentMute(muted) => {
                    let _ = self.audio.set_mute(*muted);
                    out.hal_events.push(self.audio.to_hal_event(now_ms));
                    out.hal_events
                        .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                            AudioStream::Media,
                            now_ms,
                            false,
                            VolumeEventOrigin::HardwareSync,
                        )));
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
                .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
        }

        if let Some(deadline) = self.bt_pairing_deadline_ms {
            if now_ms >= deadline {
                self.bt_pairing_deadline_ms = None;
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.sync_radio_coex(now_ms, &mut out);
                out.hal_events.push(self.bluetooth_event());
            } else {
                let rem_s = (deadline.saturating_sub(now_ms) / 1_000) as u16;
                if rem_s != self.bt_remaining_s {
                    self.bt_remaining_s = rem_s;
                    out.hal_events.push(self.bluetooth_event());
                }
            }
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
                self.flight
                    .record(now_ms, "escape", "BACK 5s hold -> reboot_stock");
                out.request_reboot_stock = true;
            }
        }

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    fn is_authorized_primary_guest(&self, client_id: u64, peer_pid: Option<libc::pid_t>) -> bool {
        if let Some(primary_id) = self.primary_guest_id {
            if client_id != primary_id {
                return false;
            }
        }
        if let (Some(primary_pid), Some(caller_pid)) = (self.primary_guest_pid, peer_pid) {
            if caller_pid != primary_pid {
                return false;
            }
        }
        true
    }

    pub fn handle_command(&mut self, cmd: HalCommand, now_ms: u64) -> (HalAck, EngineStepOutput) {
        self.handle_command_from_peer(cmd, None, 0, now_ms)
    }

    pub fn handle_command_from_peer(
        &mut self,
        cmd: HalCommand,
        peer_pid: Option<libc::pid_t>,
        client_id: u64,
        now_ms: u64,
    ) -> (HalAck, EngineStepOutput) {
        let mut out = EngineStepOutput::default();
        let rev = self.dual_rev.is_effective_reverse();

        let ack = match cmd {
            HalCommand::SetVolume { level, stream } => {
                let target = stream.unwrap_or_else(|| self.audio.latched_stream(now_ms));
                out.bus_tx
                    .extend(self.audio.set_volume(level, stream, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        target,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserKnob,
                    )));
                ok_ack("volume updated", true)
            }
            HalCommand::AdjustVolume { delta } => {
                let target = self.audio.latched_stream(now_ms);
                out.bus_tx.extend(self.audio.adjust_volume(delta, now_ms));
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        target,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserKnob,
                    )));
                ok_ack("volume adjusted", true)
            }
            HalCommand::SetMute { muted } => {
                out.bus_tx.extend(self.audio.set_mute(muted));
                out.audio_hw = Some(self.audio.hw_target());
                out.persist_hw_prefs = true;
                out.hal_events.push(self.audio.to_hal_event(now_ms));
                out.hal_events
                    .push(HalEvent::VolumeUi(self.audio.volume_ui_event(
                        AudioStream::Media,
                        now_ms,
                        true,
                        VolumeEventOrigin::UserMute,
                    )));
                ok_ack("mute updated", true)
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
                    out.persist_hw_prefs = true;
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
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    ok_ack("brightness updated", true)
                }
            }
            HalCommand::SetBrightnessStep { step } => {
                if !(-5..=5).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "step must be -5..=5")
                } else {
                    self.backlight.set_stock_step(step, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    ok_ack("brightness step updated", true)
                }
            }
            HalCommand::SetNightTrimStep { step } => {
                if !(-5..=5).contains(&step) {
                    err_ack(AckStatus::InvalidValue, "night trim step must be -5..=5")
                } else {
                    self.backlight.set_night_trim_step(step, now_ms);
                    out.desired_pwm = Some(self.effective_lvds_pwm());
                    out.persist_hw_prefs = true;
                    out.hal_events
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                    self.flight.record(
                        now_ms,
                        "display",
                        &format!("night_trim_step={step} pwm={}", self.effective_lvds_pwm()),
                    );
                    ok_ack("night trim step updated", true)
                }
            }
            HalCommand::SetNightMode { mode } => {
                self.backlight.set_night_policy(mode, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.persist_hw_prefs = true;
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
                ok_ack("night mode updated", true)
            }
            HalCommand::SetScreenOff { off } => {
                self.backlight.set_screen_off(off, now_ms);
                out.desired_pwm = Some(self.effective_lvds_pwm());
                out.hal_events
                    .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
                    out.persist_hw_prefs = true;
                    ok_ack("auto screen-off updated", true)
                }
            }
            HalCommand::ClaimDrmMaster => {
                if client_id != 0 {
                    self.primary_guest_id = Some(client_id);
                }
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                self.last_drm_claim_ms = Some(now_ms);
                self.guest_drm_yielded = false;
                self.drm_yield_deadline_ms = None;
                if self.is_drm_failover_active() {
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
                }
                if rev && self.guest_ready && (self.guest_caps & GUEST_CAP_REVERSE_RENDER) != 0 {
                    // Full 1,500 ms GC2000 EGL/shader cold-init grace immediately after CmdClaimDrmMaster!
                    let grace_deadline = now_ms.saturating_add(REVERSE_POST_CLAIM_GRACE_MS);
                    self.reverse_ack_deadline_ms = Some(
                        self.reverse_ack_deadline_ms
                            .map_or(grace_deadline, |cur| cur.max(grace_deadline)),
                    );
                }
                self.flight
                    .record(now_ms, "drm", "guest claimed DRM master");
                ok_ack("drm master yielded to guest", false)
            }
            HalCommand::DrmYielded => {
                if !self.is_authorized_primary_guest(client_id, peer_pid) {
                    err_ack(AckStatus::BadRequest, "drm yield requires primary guest")
                } else {
                    if client_id != 0 && self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(client_id);
                    }
                    if peer_pid.is_some() && self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_drm_yielded = true;
                    self.drm_yield_deadline_ms = None;
                    self.flight
                        .record(now_ms, "drm", "guest confirmed CmdDrmYielded");
                    if rev {
                        self.set_failover_mode(DrmFailoverMode::ReverseCamera, now_ms, &mut out);
                    }
                    ok_ack("drm yield acknowledged", false)
                }
            }
            HalCommand::ReversePresented => {
                if !self.is_authorized_primary_guest(client_id, peer_pid) {
                    err_ack(
                        AckStatus::BadRequest,
                        "reverse presented requires primary guest",
                    )
                } else {
                    if self.guest_last_heartbeat_ms.is_some() {
                        self.guest_last_heartbeat_ms = Some(now_ms);
                    }
                    if rev
                        && self.guest_ready
                        && (self.guest_caps & GUEST_CAP_REVERSE_RENDER) != 0
                        && !self.is_drm_failover_active()
                    {
                        let next_deadline = now_ms.saturating_add(REVERSE_PRESENT_TIMEOUT_MS);
                        // Never let an early Frame-0 CmdReversePresented shorten an active
                        // post-claim GC2000 cold-init grace window!
                        self.reverse_ack_deadline_ms = Some(
                            self.reverse_ack_deadline_ms
                                .map_or(next_deadline, |cur| cur.max(next_deadline)),
                        );
                    }
                    ok_ack("reverse frame acknowledged", false)
                }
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
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
            HalCommand::SetVehicleSetting { key_id, key, value } => {
                match self.oem.set_vehicle_setting(key_id, &key, value, rev) {
                    Ok((resolved_id, resolved_key)) => {
                        out.hal_events.push(HalEvent::VehicleSetting {
                            key_id: resolved_id,
                            key: resolved_key,
                            value,
                        });
                        ok_ack("vehicle setting updated", true)
                    }
                    Err(status) => err_ack(status, "vehicle setting rejected"),
                }
            }
            HalCommand::BtStartPairing => {
                self.bt_discoverable = true;
                self.bt_pairable = true;
                self.bt_remaining_s = 120;
                self.bt_pairing_deadline_ms = Some(now_ms.saturating_add(120_000));
                self.bt_fault = None;
                self.sync_radio_coex(now_ms, &mut out);
                out.hal_events.push(self.bluetooth_event());
                self.flight.record(now_ms, "bt", "pairing started (120s)");
                ok_ack("bluetooth pairing started", false)
            }
            HalCommand::BtCancelPairing => {
                self.bt_discoverable = false;
                self.bt_pairable = false;
                self.bt_remaining_s = 0;
                self.bt_pairing_deadline_ms = None;
                self.sync_radio_coex(now_ms, &mut out);
                out.hal_events.push(self.bluetooth_event());
                self.flight.record(now_ms, "bt", "pairing cancelled");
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
                self.bt_pairing_deadline_ms = None;
                self.sync_radio_coex(now_ms, &mut out);
                out.hal_events.push(self.bluetooth_event());
                ok_ack("all bt pairings cleared", true)
            }
            HalCommand::SetRadioCoex { wifi_priority } => {
                self.requested_wifi_priority = wifi_priority;
                self.sync_radio_coex(now_ms, &mut out);
                if wifi_priority && !self.effective_wifi_priority {
                    ok_ack("radio coex deferred while bt pairing active", false)
                } else {
                    ok_ack("radio coex updated", false)
                }
            }
            HalCommand::PowerHold { hold } => {
                let acts = self.power.set_client_power_hold(hold, now_ms);
                self.apply_power_actions(acts, &mut out);
                out.hal_events.push(self.power.to_hal_event());
                ok_ack("power hold updated", false)
            }
            HalCommand::GuestReady { caps } => {
                if client_id != 0 {
                    self.primary_guest_id = Some(client_id);
                }
                if peer_pid.is_some() {
                    self.primary_guest_pid = peer_pid;
                }
                self.boot_phase = 2;
                self.guest_ready = true;
                self.guest_caps = caps;
                self.guest_drm_yielded = false;
                self.consec_crashes_without_ready = 0;
                if self.guest_last_heartbeat_ms.is_some() {
                    self.guest_last_heartbeat_ms = Some(now_ms);
                }
                out.healthy_file_state = Some(true);
                out.bus_tx.push(HwBusCommand::NormalMode);
                if matches!(
                    self.drm_failover_mode,
                    DrmFailoverMode::CrashLoopBanner { .. }
                ) {
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
                }
                // Guest has completed DRM modeset + Frame 0 flip -> wake LVDS panel & apply PWM!
                out.lvds_wake_requested = true;
                out.desired_pwm = Some(self.effective_lvds_pwm());
                self.flight.record(
                    now_ms,
                    "guest",
                    &format!(
                        "CmdGuestReady caps=0x{caps:08X} pid={:?}",
                        self.primary_guest_pid
                    ),
                );
                // If HW Reverse is already active, immediately enforce Fork C policy!
                self.evaluate_drm_failover(now_ms, &mut out);
                ok_ack("normal mode signaled", false)
            }
            HalCommand::PowerdownReady => {
                let acts = self.power.on_guest_powerdown_ready();
                self.apply_power_actions(acts, &mut out);
                self.flight.record(now_ms, "power", "guest PowerdownReady");
                ok_ack("powerdown ready recorded", false)
            }
            HalCommand::GuestHeartbeat { .. } => {
                if !self.is_authorized_primary_guest(client_id, peer_pid) {
                    err_ack(
                        AckStatus::BadRequest,
                        "guest heartbeat requires primary guest",
                    )
                } else {
                    if client_id != 0 && self.primary_guest_id.is_none() {
                        self.primary_guest_id = Some(client_id);
                    }
                    if peer_pid.is_some() && self.primary_guest_pid.is_none() {
                        self.primary_guest_pid = peer_pid;
                    }
                    self.guest_last_heartbeat_ms = Some(now_ms);
                    ok_ack("heartbeat ok", false)
                }
            }
            HalCommand::SyncGuestStorage => {
                out.sync_guest_storage = true;
                ok_ack("guest storage sync queued", true)
            }
            HalCommand::RebootStock => {
                let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), false);
                if block == InterlockBlock::None {
                    self.flight.record(now_ms, "lifecycle", "CmdRebootStock ok");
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
            HalCommand::DumpFlightRecorder => {
                let chunks = self.flight.dump_chunks(FLIGHT_RECORDER_CHUNK_BYTES);
                let total_chunks = chunks.len().min(u16::MAX as usize) as u16;
                let total_entries = self.flight.total_entries();
                let dropped_entries = self.flight.dropped_entries();
                for (idx, text) in chunks.into_iter().take(u16::MAX as usize).enumerate() {
                    out.unicast_events.push(HalEvent::FlightRecorder {
                        chunk_index: idx as u16,
                        total_chunks,
                        total_entries,
                        dropped_entries,
                        text,
                    });
                }
                ok_ack("flight recorder dumped", false)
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
                        .push(self.backlight.to_hal_event(self.is_drm_failover_active()));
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
        let (ack_r, ready_out) = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 100);
        assert_eq!(ack_r.status, AckStatus::Ok);
        assert!(eng.is_display_modeset_ready());
        assert!(ready_out.lvds_wake_requested);
        assert_eq!(ready_out.healthy_file_state, Some(true));
        assert!(eng.snapshot(100).is_guest_ready());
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

    #[test]
    fn fork_b_radio_coex_single_writer_and_unconditional_bt_pairing_override() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        assert!(!eng.effective_wifi_priority());

        // Guest requests Wi-Fi priority -> bt_coex_state = 0
        let (ack1, out1) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            100,
        );
        assert_eq!(ack1.status, AckStatus::Ok);
        assert_eq!(out1.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());

        // BtStartPairing unconditionally overrides coex back to bt_coex_state = 1!
        let (ack2, out2) = eng.handle_command(HalCommand::BtStartPairing, 200);
        assert_eq!(ack2.status, AckStatus::Ok);
        assert_eq!(out2.radio_coex_wifi_priority, Some(false));
        assert!(!eng.effective_wifi_priority());
        assert!(eng.snapshot(200).is_bt_pairing_active());

        // Even if Guest re-requests wifi_priority=true during pairing, override holds!
        let (ack3, out3) = eng.handle_command(
            HalCommand::SetRadioCoex {
                wifi_priority: true,
            },
            300,
        );
        assert_eq!(ack3.status, AckStatus::Ok);
        assert_eq!(out3.radio_coex_wifi_priority, None);
        assert!(!eng.effective_wifi_priority());

        // Cancelling pairing cleanly restores requested wifi_priority=true!
        let (ack4, out4) = eng.handle_command(HalCommand::BtCancelPairing, 400);
        assert_eq!(ack4.status, AckStatus::Ok);
        assert_eq!(out4.radio_coex_wifi_priority, Some(true));
        assert!(eng.effective_wifi_priority());
        assert!(!eng.snapshot(400).is_bt_pairing_active());
    }

    #[test]
    fn fork_c_cap_reverse_render_zero_cooperative_yield_and_150ms_eviction() {
        // A. Cooperative CAP_REVERSE_RENDER=0 Guest yields DRM master in < 5 ms and recovers on exit
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        eng.on_guest_count_changed(1, 50);
        let peer_pid = unsafe { libc::getpid() } + 10_000;
        let (ack, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(peer_pid),
            1,
            100,
        );
        assert_eq!(ack.status, AckStatus::Ok);

        // Engage Reverse -> emits EvtYieldDrmMaster(Reverse, 150ms), does NOT evict immediately
        let out_rev = eng.on_gpio43_edge(true, 1_000);
        assert!(out_rev.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::Reverse,
                deadline_ms: 150
            }
        )));
        assert_eq!(out_rev.evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Guest confirms CmdDrmYielded at +4 ms -> ReverseCamera failover arms cleanly!
        let (yack, yout) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer_pid), 1, 1_004);
        assert_eq!(yack.status, AckStatus::Ok);
        assert_eq!(yout.evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
        assert!(eng.snapshot(1_004).is_drm_failover());

        // Reverse exits -> drm_failover disarms so Guest regains DRM master!
        let out_exit = eng.on_gpio43_edge(false, 4_000);
        assert_eq!(out_exit.drm_failover_changed, Some(false));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // B. Unresponsive CAP_REVERSE_RENDER=0 Guest evicted via SO_PEERCRED at 150 ms
        let rev2 = Arc::new(DualSourceReverse::new());
        let mut eng2 = MzdCoreEngine::new(EngineConfig::default(), rev2);
        eng2.on_guest_count_changed(1, 50);
        let _ = eng2.handle_command_from_peer(
            HalCommand::GuestReady { caps: 0 },
            Some(peer_pid),
            1,
            100,
        );
        let _ = eng2.on_gpio43_edge(true, 1_000);
        assert_eq!(eng2.tick(1_149).evict_guest_pid, None);
        let evict = eng2.tick(1_150);
        assert_eq!(evict.evict_guest_pid, Some(peer_pid));
        assert_eq!(evict.healthy_file_state, Some(false));
        assert_eq!(eng2.drm_failover_mode(), DrmFailoverMode::ReverseCamera);

        // C. Safety guard: PID <= 1 and own PID are NEVER populated in evict_guest_pid!
        let own_pid = unsafe { libc::getpid() };
        for unsafe_pid in [1, own_pid] {
            let mut safe_eng =
                MzdCoreEngine::new(EngineConfig::default(), Arc::new(DualSourceReverse::new()));
            safe_eng.on_guest_count_changed(1, 10);
            let _ = safe_eng.handle_command_from_peer(
                HalCommand::GuestReady { caps: 0 },
                Some(unsafe_pid),
                1,
                20,
            );
            let _ = safe_eng.on_gpio43_edge(true, 100);
            let t = safe_eng.tick(260);
            assert_eq!(t.evict_guest_pid, None);
            assert_eq!(safe_eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
        }
    }

    #[test]
    fn fork_c_cap_reverse_render_one_250ms_steady_and_1500ms_post_claim_grace() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let peer1 = unsafe { libc::getpid() } + 20_001;
        let peer2 = peer1 + 1;

        eng.on_guest_count_changed(1, 50);
        let _ = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer1),
            1,
            100,
        );

        // Reverse engages -> NO EvtYieldDrmMaster, arms 250 ms steady-state watchdog
        let out_rev = eng.on_gpio43_edge(true, 1_000);
        assert!(!out_rev
            .hal_events
            .iter()
            .any(|e| matches!(e, HalEvent::YieldDrmMaster { .. })));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        assert!(eng.next_poll_timeout_ms(1_000) <= 20);

        // CmdReversePresented at t=1100 refreshes deadline to t=1350
        let (pack, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer1), 1, 1_100);
        assert_eq!(pack.status, AckStatus::Ok);
        assert_eq!(eng.tick(1_349).evict_guest_pid, None);

        // Wedged at t=1350 -> SIGKILL eviction + ReverseCamera failover!
        let evict = eng.tick(1_350);
        assert_eq!(evict.evict_guest_pid, Some(peer1));
        assert_eq!(evict.healthy_file_state, Some(false));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);

        // Recovered Guest connects in Reverse -> CmdClaimDrmMaster at t=1500 + CmdGuestReady at t=1520
        // MUST receive full 1,500 ms GC2000 EGL/shader cold-init grace (until t=3000)!
        eng.on_guest_count_changed(1, 1_500);
        let (_, claim_out) =
            eng.handle_command_from_peer(HalCommand::ClaimDrmMaster, Some(peer2), 2, 1_500);
        assert_eq!(claim_out.drm_failover_changed, Some(false));
        let _ = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer2),
            2,
            1_520,
        );
        // At t=2999 (1,499 ms post-claim), GC2000 grace still protects Guest!
        assert_eq!(eng.tick(2_999).evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        // At t=3000 (1,500 ms post-claim grace exhausted without CmdReversePresented) -> evict + failover!
        let evict2 = eng.tick(3_000);
        assert_eq!(evict2.evict_guest_pid, Some(peer2));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }

    #[test]
    fn frame0_reverse_presented_never_shortens_post_claim_grace_and_steady_state_stays_250ms() {
        // Exact millisecond reproduction of live i.MX6Q Vivante GC2000 respawn mid-Reverse:
        // ClaimDrmMaster @ 88_312ms -> DisplayBackend::open (+374ms) -> CmdGuestReady + Frame-0
        // CmdReversePresented @ 88_686ms -> cold GC2000 Frame-1 completes at +650ms (89_336ms)!
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let peer = unsafe { libc::getpid() } + 20_300;

        // Active Reverse failover prior to respawn
        let _ = eng.on_gpio43_edge(true, 88_000);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);

        eng.on_guest_count_changed(1, 88_310);
        let (ack_claim, claim_out) =
            eng.handle_command_from_peer(HalCommand::ClaimDrmMaster, Some(peer), 1, 88_312);
        assert_eq!(ack_claim.status, AckStatus::Ok);
        assert_eq!(claim_out.drm_failover_changed, Some(false));

        // +374 ms later: CmdGuestReady + immediate Frame-0 CmdReversePresented (+0 ms)
        let (ack_ready, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer),
            1,
            88_686,
        );
        assert_eq!(ack_ready.status, AckStatus::Ok);
        let (ack_f0, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer), 1, 88_686);
        assert_eq!(ack_f0.status, AckStatus::Ok);

        // At +251 ms (88_937 ms, where old bug evicted the primary Guest!) and +649 ms (89_335 ms):
        // post-claim grace (88_312 + 1_500 = 89_812 ms) MUST NOT be shortened!
        assert_eq!(eng.tick(88_937).evict_guest_pid, None);
        assert_eq!(eng.tick(89_335).evict_guest_pid, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Cold Frame-1 completes at +650 ms (89_336 ms) -> Guest survives cleanly!
        let (ack_f1, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer), 1, 89_336);
        assert_eq!(ack_f1.status, AckStatus::Ok);

        // Once steady state passes the 1_500 ms post-claim window (t = 89_700 -> deadline 89_950),
        // steady-state silence > 250 ms MUST evict strictly at +250 ms!
        let (ack_ss, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer), 1, 89_700);
        assert_eq!(ack_ss.status, AckStatus::Ok);
        assert_eq!(eng.tick(89_949).evict_guest_pid, None);
        let evict = eng.tick(89_950);
        assert_eq!(evict.evict_guest_pid, Some(peer));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }

    #[test]
    fn gpio43_reverse_release_logs_source_gpio_in_flight_recorder_and_hal_event() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        let enter = eng.on_gpio43_edge(true, 1_000);
        assert!(enter.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Reverse {
                engaged: true,
                source: ReverseSource::Gpio
            }
        )));

        let exit = eng.on_gpio43_edge(false, 2_000);
        assert!(exit.hal_events.iter().any(|e| matches!(
            e,
            HalEvent::Reverse {
                engaged: false,
                source: ReverseSource::Gpio
            }
        )));

        let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, 2_001);
        let log: String = dump
            .unicast_events
            .into_iter()
            .filter_map(|e| match e {
                HalEvent::FlightRecorder { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            log.contains("[reverse] engaged=true source=Gpio"),
            "flight log:\n{log}"
        );
        assert!(
            log.contains("[reverse] engaged=false source=Gpio"),
            "GPIO43 release must log source=Gpio (not source=Sim):\n{log}"
        );
        assert!(
            !log.contains("engaged=false source=Sim"),
            "flight log:\n{log}"
        );
    }

    #[test]
    fn non_primary_peer_cannot_forge_drm_yield_reverse_ack_or_heartbeat() {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);
        let peer1 = unsafe { libc::getpid() } + 10_200;
        let peer2 = peer1 + 1;

        eng.on_guest_count_changed(2, 50);
        let (ack_ready, _) = eng.handle_command_from_peer(
            HalCommand::GuestReady {
                caps: GUEST_CAP_REVERSE_RENDER,
            },
            Some(peer1),
            1,
            100,
        );
        assert_eq!(ack_ready.status, AckStatus::Ok);
        let (hb1, _) = eng.handle_command_from_peer(
            HalCommand::GuestHeartbeat { seq: 1 },
            Some(peer1),
            1,
            150,
        );
        assert_eq!(hb1.status, AckStatus::Ok);

        // Engage Reverse -> arms 250 ms CmdReversePresented watchdog (deadline = 1_250)
        let _ = eng.on_gpio43_edge(true, 1_000);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        // Second client (client_id=2, peer_pid=peer2) MUST NOT be able to forge DrmYielded,
        // ReversePresented, or GuestHeartbeat!
        let (yield_spoof, yield_out) =
            eng.handle_command_from_peer(HalCommand::DrmYielded, Some(peer2), 2, 1_050);
        assert_eq!(yield_spoof.status, AckStatus::BadRequest);
        assert_eq!(yield_out.drm_failover_mode, None);
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);

        let (rev_spoof, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer2), 2, 1_100);
        assert_eq!(rev_spoof.status, AckStatus::BadRequest);

        // Even matching client_id with a different SO_PEERCRED PID MUST fail closed!
        let (pid_spoof, _) =
            eng.handle_command_from_peer(HalCommand::ReversePresented, Some(peer2), 1, 1_120);
        assert_eq!(pid_spoof.status, AckStatus::BadRequest);

        let (hb_spoof, _) = eng.handle_command_from_peer(
            HalCommand::GuestHeartbeat { seq: 99 },
            Some(peer2),
            2,
            1_150,
        );
        assert_eq!(hb_spoof.status, AckStatus::BadRequest);

        // Because every spoofed ReversePresented was rejected, wedged primary Guest peer1 MUST
        // still be evicted on exact 250 ms deadline (t = 1_250)!
        let evict = eng.tick(1_250);
        assert_eq!(evict.evict_guest_pid, Some(peer1));
        assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::ReverseCamera);
    }

    #[test]
    fn crash_loop_recovery_banner_arms_after_three_unready_crashes_and_yields_to_reverse_and_ready()
    {
        let rev = Arc::new(DualSourceReverse::new());
        let mut eng = MzdCoreEngine::new(EngineConfig::default(), rev);

        // 2 crashes without CmdGuestReady -> still Off
        for cid in 1..=2u64 {
            eng.on_guest_count_changed(1, cid * 100);
            let out = eng.on_peer_disconnected(cid, true, false, 0, cid * 100 + 20);
            assert_eq!(out.drm_failover_mode, None);
            assert_eq!(eng.drm_failover_mode(), DrmFailoverMode::Off);
        }

        // 3rd crash without CmdGuestReady -> CrashLoopBanner(3) arms + unlocks LVDS PWM!
        eng.on_guest_count_changed(1, 300);
        let out3 = eng.on_peer_disconnected(3, false, false, 0, 320);
        assert_eq!(
            out3.drm_failover_mode,
            Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
        );
        assert!(eng.snapshot(320).is_crash_recovery());
        assert!(eng.snapshot(320).is_drm_failover());
        assert!(eng.effective_lvds_pwm() > 0);

        // Shifting into Reverse immediately upgrades CrashLoopBanner -> ReverseCamera!
        let out_rev = eng.on_gpio43_edge(true, 400);
        assert_eq!(
            out_rev.drm_failover_mode,
            Some(DrmFailoverMode::ReverseCamera)
        );
        let out_exit = eng.on_gpio43_edge(false, 500);
        assert_eq!(
            out_exit.drm_failover_mode,
            Some(DrmFailoverMode::CrashLoopBanner { crashes: 3 })
        );

        // Recovered Guest sends CmdGuestReady -> clears CrashLoopBanner and resets crash counter!
        eng.on_guest_count_changed(1, 600);
        let (_, ready_out) =
            eng.handle_command_from_peer(HalCommand::GuestReady { caps: 0 }, None, 4, 620);
        assert_eq!(ready_out.drm_failover_mode, Some(DrmFailoverMode::Off));
        assert!(!eng.snapshot(620).is_crash_recovery());
    }

    #[test]
    fn night_trim_step_stock_curve_and_hw_prefs_persistence_hydrate_on_reboot() {
        let dir = std::env::temp_dir().join(format!("mzd-eng-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prefs_path = dir.join("hw-prefs.cfg");

        let cfg = EngineConfig {
            hw_prefs_path: Some(prefs_path.clone()),
            ..EngineConfig::default()
        };
        let mut eng = MzdCoreEngine::new(cfg.clone(), Arc::new(DualSourceReverse::new()));
        let _ = eng.handle_command(HalCommand::GuestReady { caps: 0 }, 10);

        // Set Day brightness = 80%, then switch to Night mode and set NightTrimStep = -5 (exact 10 PWM)
        let _ = eng.handle_command(HalCommand::SetBrightness { percent: 80 }, 20);
        assert_eq!(eng.backlight.day_percent(), 80);

        let (ack_nt, out_nt) = eng.handle_command(HalCommand::SetNightTrimStep { step: -5 }, 30);
        assert_eq!(ack_nt.status, AckStatus::Ok);
        assert!(out_nt.persist_hw_prefs);
        // Day brightness must stay untouched!
        assert_eq!(eng.backlight.day_percent(), 80);

        let _ = eng.handle_command(
            HalCommand::SetNightMode {
                mode: mzd_protocol::NightModePolicy::Night,
            },
            40,
        );
        // Stock 74.00.324A Night step -5 == exact 10 PWM (lowest flicker-free LED duty, NOT 0 off!)
        assert_eq!(
            eng.effective_lvds_pwm(),
            crate::backlight::STOCK_NIGHT_CURVE[0]
        );
        assert_eq!(eng.effective_lvds_pwm(), 10);

        // Out-of-range night trim step rejected fail-closed!
        let (bad_ack, _) = eng.handle_command(HalCommand::SetNightTrimStep { step: -6 }, 50);
        assert_eq!(bad_ack.status, AckStatus::InvalidValue);

        let _ = eng.handle_command(
            HalCommand::SetVolume {
                level: 33,
                stream: Some(AudioStream::Media),
            },
            60,
        );
        eng.export_hw_prefs()
            .save_file_atomic(&prefs_path)
            .expect("save prefs");

        // Fresh engine cold boot hydrates persisted night mode, night trim, day %, & volume!
        let eng2 = MzdCoreEngine::new(cfg, Arc::new(DualSourceReverse::new()));
        assert_eq!(eng2.backlight.day_percent(), 80);
        assert_eq!(eng2.backlight.night_trim_step(), Some(-5));
        assert!(eng2.backlight.effective_night_mode());
        assert_eq!(eng2.audio.media_volume(), 33);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
