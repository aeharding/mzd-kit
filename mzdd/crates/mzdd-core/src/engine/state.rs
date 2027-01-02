// SPDX-License-Identifier: GPL-3.0-or-later
//! Core [`MzdCoreEngine`] struct composing owning domain controllers and read-only accessors.

use super::audio_sync::AudioSyncState;
use super::bluetooth::{BluetoothController, RadioCoexController};
use super::camera::CameraController;
use super::drm::DrmFailoverController;
use super::guest_session::GuestSessionController;
use super::hud::HudController;
use super::telemetry::TelemetryController;
use super::types::{
    BtBackendUpdate, DrmFailoverMode, EngineConfig, EngineStepOutput, FirstCommanderRx,
};
use super::vip_diag::VipPowerDiagTracker;
use super::warnings::WarningController;
use crate::audio::AudioController;
use crate::backlight::BacklightController;
use crate::eco::EcoMaintenanceState;
use crate::flight::FlightRecorder;
use crate::hud::HudTxController;
use crate::power::{CameraPowerPolicy, EarlyBootBackTrigger, PowerSupervisor};
use crate::prefs::HwPrefs;
use crate::reverse::{DualSourceReverse, VipReverseDebouncer};
use crate::settings::PersistedHudPrefs;
use crate::time::TimeSourceRegistry;
use crate::tuner::{OemControls, TunerController};
use mzd_protocol::{
    BodyLightingWipersEvent, CameraSignalState, CapabilitySupport, GuestStorageBacking, HalEvent,
    HudStatusEvent, ParkingSensorsEvent, SafetyAdasEvent, UsbBundleInfo, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleWarningsEvent,
};
use std::path::Path;
use std::sync::Arc;

/// Complete deterministic Layer-1 engine shared 1:1 between `mzdd` and `mzd-vm`.
pub struct MzdCoreEngine {
    pub(super) cfg: EngineConfig,
    pub dual_rev: Arc<DualSourceReverse>,
    pub vip_debouncer: VipReverseDebouncer,
    pub backlight: BacklightController,
    pub audio: AudioController,
    pub tuner: TunerController,
    pub(super) fm_phase: super::radio::FmPhase,
    pub(super) fm_observed: Option<super::radio::FmObserved>,
    pub oem: OemControls,
    pub hud_tx: HudTxController,
    pub power: PowerSupervisor,
    pub cam_pwr: CameraPowerPolicy,
    pub early_boot_back: EarlyBootBackTrigger,
    pub flight: FlightRecorder,
    pub time_sources: TimeSourceRegistry,
    pub eco: EcoMaintenanceState,

    pub(super) telem: TelemetryController,
    pub(super) warnings: WarningController,
    pub(super) hud: HudController,
    pub(super) cam: CameraController,
    pub(super) bt: BluetoothController,
    pub(super) coex: RadioCoexController,
    pub(super) guest: GuestSessionController,
    pub(super) drm: DrmFailoverController,
    pub(super) audio_sync: AudioSyncState,
    pub(super) vip_diag: VipPowerDiagTracker,
}

impl MzdCoreEngine {
    pub fn new(cfg: EngineConfig, dual_rev: Arc<DualSourceReverse>) -> Self {
        let stealth_boot = cfg.power.prewake_enabled && !cfg.power.init_acc_on;
        let init_rev = dual_rev.is_effective_reverse();
        let mut backlight = BacklightController::new(stealth_boot);
        let mut audio = AudioController::new(cfg.bose_amp, stealth_boot);
        let mut flight = FlightRecorder::default();

        let (cam, hud_equipped, ieloop_equipped, hud_prefs) =
            Self::hydrate_prefs(&cfg, &mut backlight, &mut audio, &mut flight);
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

        let oem = Self::init_oem(&cfg, hud_equipped, hud_prefs, &mut flight);
        let mut eco = EcoMaintenanceState::new();
        if let Some(eq) = ieloop_equipped {
            eco.seed_ieloop_equipped(eq);
            flight.record(
                0,
                "eco",
                &format!("eco_hw hydrated persisted ieloop_equipped={eq}"),
            );
        }
        let mut power = PowerSupervisor::new(cfg.power);
        if cfg.virtual_cmu_profile {
            power.set_can_sleep_gate(false);
        }
        let mut tuner = TunerController::with_region(cfg.region);
        if !cfg.allow_sim_inject {
            tuner.clear_hardware_station();
        }
        let early_boot_back = EarlyBootBackTrigger::new(cfg.boot.boot_menu_already_ran);
        let bt = BluetoothController::new(&cfg.bt_adapter_name, cfg.allow_sim_inject);
        let warnings = WarningController::new(power.acc_on(), ieloop_equipped);
        let hud = HudController::new(hud_equipped, cfg.hw, cfg.region, cfg.oem_policy);
        let telem = TelemetryController::new(ieloop_equipped, cfg.allow_sim_inject);

        Self {
            cfg,
            dual_rev,
            vip_debouncer: VipReverseDebouncer::new(),
            backlight,
            audio,
            tuner,
            fm_phase: super::radio::FmPhase::Released,
            fm_observed: None,
            oem,
            hud_tx: HudTxController::default(),
            power,
            cam_pwr: CameraPowerPolicy::default(),
            early_boot_back,
            flight,
            time_sources: TimeSourceRegistry::default(),
            eco,
            telem,
            warnings,
            hud,
            cam,
            bt,
            coex: RadioCoexController::default(),
            guest: GuestSessionController::new(init_rev),
            drm: DrmFailoverController::default(),
            audio_sync: AudioSyncState::default(),
            vip_diag: VipPowerDiagTracker::default(),
        }
    }

    fn hydrate_prefs(
        cfg: &EngineConfig,
        backlight: &mut BacklightController,
        audio: &mut AudioController,
        flight: &mut FlightRecorder,
    ) -> (
        CameraController,
        Option<bool>,
        Option<bool>,
        PersistedHudPrefs,
    ) {
        if let Some(ref prefs_path) = cfg.hw_prefs_path {
            if let Ok(prefs) = HwPrefs::load_file(prefs_path, audio.max_volume()) {
                backlight.apply_prefs(&prefs);
                audio.apply_prefs(&prefs);
                flight.record(0, "prefs", "hydrated persisted hw-prefs");
                return (
                    CameraController::new(prefs.camera_ever_detected),
                    prefs.hud_equipped,
                    prefs.ieloop_equipped,
                    prefs.hud_settings_prefs(),
                );
            }
        }
        (
            CameraController::new(false),
            None,
            None,
            PersistedHudPrefs::default(),
        )
    }

    fn init_oem(
        cfg: &EngineConfig,
        hud_equipped: Option<bool>,
        hud_prefs: PersistedHudPrefs,
        flight: &mut FlightRecorder,
    ) -> OemControls {
        let explicit_hud_live = cfg.oem_policy.hud_live_tx;
        let mut oem_policy = cfg.oem_policy;
        if hud_equipped == Some(true)
            && oem_policy.hud_support == CapabilitySupport::Unsupported
            && !oem_policy.hud_live_tx
        {
            oem_policy.hud_support = CapabilitySupport::Verified;
            oem_policy.hud_live_tx = true;
            flight.record(0, "hud", "hud_hw hydrated persisted hud_equipped=true");
        }
        let mut oem = OemControls::new(oem_policy);
        if explicit_hud_live {
            oem.settings.confirm_hud_live_equipped(true);
        }
        if !hud_prefs.is_empty() {
            oem.settings.hydrate_persisted_hud(hud_prefs);
        }
        if hud_equipped == Some(true) || oem.policy.hud_support == CapabilitySupport::Verified {
            let _ = oem.sync_hud_settings(true, None, 0);
        }
        oem
    }

    /// True when guest storage is backed by durable storage (NOT Live-USB Try or volatile `Memory`).
    pub fn is_guest_storage_persistent(&self) -> bool {
        !self.cfg.boot.live_usb && self.cfg.guest_storage_backing != GuestStorageBacking::Memory
    }

    pub fn hw_prefs_path(&self) -> Option<&Path> {
        self.cfg.hw_prefs_path.as_deref()
    }

    /// Latest `0x0123 0xC000` (`GlobalRealTime`) observation `(deciseconds, observed_mono_ms)`.
    /// Strictly passive telemetry ("signals, not decisions" — never mutates `CLOCK_REALTIME`).
    pub const fn last_global_real_time_ds(&self) -> Option<(u32, u64)> {
        self.telem.last_global_real_time_ds()
    }

    /// Latched `EvtVehicleClock` (`0x0025`) snapshot, if any valid `0xC000`/`0xBF00` field has arrived.
    pub const fn vehicle_clock(&self) -> VehicleClockEvent {
        self.telem.vehicle_clock()
    }

    /// Latched `EvtVehicleCapabilities` (`0x0018`) snapshot accumulated from `0x0123`/`0x0134`/`0x0101`.
    pub const fn vehicle_capabilities(&self) -> VehicleCapabilitiesEvent {
        self.telem.vehicle_capabilities()
    }

    /// Latched `EvtParkingSensors` (`0x001C`) snapshot accumulated from `0x0114`/`0x0102`.
    pub const fn parking_sensors(&self) -> ParkingSensorsEvent {
        self.telem.parking_sensors()
    }

    /// Latched `EvtVehicleDynamics` (`0x001D`) snapshot accumulated from `0x0116`/`0x0169`.
    pub const fn vehicle_dynamics(&self) -> VehicleDynamicsEvent {
        self.telem.vehicle_dynamics()
    }

    /// Latched `EvtHudStatus` (`0x0020`) snapshot accumulated from `0x0124`/`0x0134`/`0x014F` and
    /// Layer 1 HUD guidance ownership state.
    pub const fn hud_status(&self) -> HudStatusEvent {
        self.hud.status()
    }

    /// Latched `EvtVehicleWarnings` (`0x0022`) snapshot accumulated from
    /// `0x0157`/`0x0106`/`0x0143`/`0x0102`/`0x0158`.
    pub const fn vehicle_warnings(&self) -> VehicleWarningsEvent {
        self.warnings.vehicle_warnings()
    }

    /// Latched `EvtBodyLightingWipers` (`0x001A`) snapshot accumulated from `0x0122`/`0x0101`/`0x0102`.
    pub const fn body_lighting_wipers(&self) -> BodyLightingWipersEvent {
        self.warnings.body_lighting_wipers()
    }

    /// Latched `EvtSafetyAndAdas` (`0x001B`) snapshot accumulated from `0x010C`/`0x0106`/`0x0102`/`0x0120`.
    pub const fn safety_adas(&self) -> SafetyAdasEvent {
        self.warnings.safety_adas()
    }

    /// Current rear backup camera signal lock state (`Unknown`, `NoSignal`, `Locked`).
    pub const fn camera_signal(&self) -> CameraSignalState {
        self.cam.signal()
    }

    /// True when this engine runs under `mzd-vm`'s virtual CMU simulator profile.
    pub const fn is_virtual_cmu(&self) -> bool {
        self.cfg.virtual_cmu_profile
    }

    /// Current observed vehicle shifter gear.
    pub const fn vehicle_gear(&self) -> mzd_protocol::VehicleGear {
        self.telem.gear()
    }

    /// Current observed vehicle speed in tenths of a km/h.
    pub const fn vehicle_speed_kph_x10(&self) -> u16 {
        self.telem.speed_kph_x10()
    }

    /// Current observed parking brake state.
    pub const fn vehicle_parking_brake(&self) -> bool {
        self.telem.parking_brake()
    }

    /// Virtual-CMU-only helper: keep observed gear at `Reverse` while staging a non-reverse
    /// destination gear via `SimInject::Vehicle` during active Reverse.
    pub fn sim_set_lock_gear_in_reverse(&mut self, lock: bool) {
        if self.cfg.virtual_cmu_profile {
            self.telem.sim_set_lock_gear_in_reverse(lock);
        }
    }

    /// Virtual-CMU-only helper: replace latched `EvtVehicleCapabilities` state directly.
    pub fn sim_set_vehicle_capabilities(&mut self, caps: VehicleCapabilitiesEvent) {
        if self.cfg.virtual_cmu_profile {
            self.telem.sim_set_vehicle_capabilities(caps);
        }
    }

    /// Virtual-CMU-only helper: replace latched `EvtParkingSensors` state directly.
    pub fn sim_set_parking_sensors(&mut self, parking: ParkingSensorsEvent) {
        if self.cfg.virtual_cmu_profile {
            self.telem.sim_set_parking_sensors(parking);
        }
    }

    /// True once a real OEM backup camera (`CameraSignalState::Locked`) has ever been observed
    /// on this vehicle (either hydrated from `hw-prefs.cfg` or latched in this boot).
    pub const fn camera_ever_detected(&self) -> bool {
        self.cam.ever_detected()
    }

    /// Ingest live camera lock-state transitions observed from `/run/mzd/camera.shm` (`mzd-cam`).
    pub fn on_camera_signal_state(
        &mut self,
        signal: CameraSignalState,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        if self
            .cam
            .on_signal_state(signal, now_ms, &mut self.flight, &mut out)
        {
            self.sync_camera_power(now_ms, &mut out);
        }
        out
    }

    /// Apply an authoritative update from the host BlueZ 5 D-Bus worker and emit `HalEvent::Bluetooth`
    /// / `HalEvent::BtSspRequest` / `HalEvent::BtSspCleared` / `HalEvent::BtDeviceBonded` /
    /// `HalEvent::BtPairingEnded` whenever observable state changes.
    pub fn on_bt_backend_update(
        &mut self,
        update: BtBackendUpdate,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.bt
            .on_backend_update(update, now_ms, &mut self.coex, &mut self.flight, &mut out);
        out
    }

    /// Recommended reactor `epoll`/`poll` sleep timeout (ms): `<= 10 ms` (100 Hz) while ramping,
    /// `<= 20 ms` while a cooperative `EvtYieldDrmMaster` / post-ACC TAU wake / deadline is armed
    /// (clamped to the shorter of ramp cadence and earliest deadline), `100 ms` when idle.
    pub fn next_poll_timeout_ms(&self, now_ms: u64) -> i32 {
        let mut base: i32 =
            if self.power.awaiting_quiesce_flush() || self.backlight.is_power_sleep_settling() {
                5
            } else if self.backlight.has_active_ramp() {
                10
            } else {
                100
            };
        if let Some(deadline) = self.power.quiesce_deadline_ms() {
            base = base.min(deadline.saturating_sub(now_ms).clamp(1, 100) as i32);
        }
        let audio_allowed = self.is_tau_audio_allowed();
        let [drm_rev, drm_prompt, drm_menu] = self.drm.yield_deadlines();
        let mut earliest: Option<u64> = None;
        for cand in [
            drm_rev,
            drm_prompt,
            drm_menu,
            self.bt.confirm_deadline_ms(),
            self.early_boot_back.hold_deadline_ms(),
            self.audio.tau_gate.next_deadline_ms(audio_allowed),
            self.fm_next_deadline_ms(now_ms),
            self.telem.dynamics_flush_deadline_ms(),
            self.eco.next_release_deadline_ms(),
        ]
        .into_iter()
        .flatten()
        {
            earliest = Some(earliest.map_or(cand, |cur| cur.min(cand)));
        }
        if let Some(dl) = earliest {
            return (dl.saturating_sub(now_ms).clamp(1, 20) as i32).min(base);
        }
        base
    }

    pub fn set_hal_ready(&mut self, ready: bool) {
        self.guest.set_hal_ready(ready, &mut self.flight);
    }

    pub fn set_stock_backup_verified(&mut self, verified: bool) {
        self.cfg.stock_backup_verified = verified;
    }

    pub fn drm_failover_mode(&self) -> DrmFailoverMode {
        self.drm.mode()
    }

    pub fn is_drm_failover_active(&self) -> bool {
        self.drm.is_active()
    }

    /// True while Layer 1 is waiting for a connected Guest to yield DRM master (or expire the
    /// `150 ms` `Recovery` eviction deadline) before launching `/bin/mzd-boot menu`.
    pub fn is_boot_menu_yield_pending(&self) -> bool {
        self.drm.is_boot_menu_yield_pending()
    }

    pub fn is_guest_ready(&self) -> bool {
        self.guest.is_ready()
    }

    /// True while a Guest has opted out of `mzdd` automatic Reverse DRM takeover
    /// (`CAP_REVERSE_RENDER = 1`). Persists across Guest crash/disconnect until an explicit
    /// `CmdGuestReady` clears bit 0.
    pub fn is_reverse_render_opt_out(&self) -> bool {
        self.guest.reverse_render_opt_out()
    }

    /// True while a Guest has opted out of `mzdd`'s hosted USB OS prompt (`GUEST_CAP_BOOT_UI = 1`).
    pub fn is_boot_ui_opt_out(&self) -> bool {
        self.guest.boot_ui_opt_out()
    }

    /// Currently verified removable USB OS bundle, if any.
    pub fn current_usb_bundle(&self) -> Option<&UsbBundleInfo> {
        self.guest.usb_bundle()
    }

    /// Mark the background Bluetooth D-Bus worker unavailable (e.g. thread spawn failure) so
    /// subsequent `CmdBt*` commands fail closed with `AckStatus::Unsupported` instead of `Ok`.
    pub fn mark_bt_worker_unavailable(&mut self, reason: &str) {
        self.bt.mark_worker_unavailable(reason);
    }

    pub fn effective_wifi_priority(&self) -> bool {
        self.coex.effective_wifi_priority()
    }

    pub fn desired_backlight_pwm(&self) -> u16 {
        self.backlight.hardware_pwm()
    }

    /// True once DRM modeset is active (either Guest flipped Frame 0 via `CmdGuestReady`
    /// (`boot_phase >= 2`) or `mzdd` itself owns KMS via `DRM_FAILOVER`).
    pub fn is_display_modeset_ready(&self) -> bool {
        self.guest.boot_phase() >= 2 || self.is_drm_failover_active()
    }

    /// Effective hardware LVDS PWM gated strictly on post-DRM modeset (`0` until `CmdGuestReady`
    /// or `DRM_FAILOVER`, and `0` whenever `display_power_mode()` is not `Awake` unless FMVSS 111
    /// Reverse is engaged or an ACC-OFF / `PowerHold` graceful fade-out is actively descending).
    pub fn effective_lvds_pwm(&self) -> u16 {
        if !self.is_display_modeset_ready() {
            return 0;
        }
        if !self.power.display_power_mode().is_awake()
            && !self.dual_rev.is_effective_reverse()
            && !self.backlight.is_power_sleep_fading_out()
        {
            return 0;
        }
        self.backlight.hardware_pwm()
    }

    pub fn guest_connected_count(&self) -> usize {
        self.guest.connected_count()
    }

    pub fn set_input_client_count(&mut self, count: usize) {
        self.guest.set_input_client_count(count);
    }

    pub fn input_client_count(&self) -> usize {
        self.guest.input_client_count()
    }

    pub fn first_commander_rx(&self) -> Option<FirstCommanderRx> {
        self.guest.first_commander_rx()
    }

    pub fn on_wdi_kick(&mut self, seq: u32, uptime_ms: u64) -> HalEvent {
        self.guest.on_wdi_kick(seq, uptime_ms)
    }

    pub fn bt_adapter_name(&self) -> &str {
        self.bt.adapter_name()
    }

    pub fn bt_ready(&self) -> bool {
        self.bt.is_ready()
    }
}
