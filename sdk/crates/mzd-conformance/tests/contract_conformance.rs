// SPDX-License-Identifier: GPL-3.0-or-later
//! Executable `/run/mzd/*` Contract Conformance Suite (`mzd-kit#9`).
//!
//! Every shared scenario speaks strictly to the public `/run/mzd/*` endpoints
//! (`state.shm`, `input.sock`, `hal.sock`, `healthy`) via `mzd-protocol` clients and executes
//! identically against BOTH:
//! 1. **Real trace-driven `mzdd-core` (`MzdRuntimeServer` + `MzdCoreEngine`)** with
//!    `allow_sim_inject = false` driven by real 20-byte Mazda3 VIP SPI wire frames decoded via
//!    `mzd-hal-mazda-gen1::vip::{VipFrame, VipLinkState, VipMessage}` and GPIO43 edges.
//! 2. **`mzd-vm`'s pure API-level mock (`SimServerHandle`)** driven strictly by normalized
//!    `CmdSimInject` API stimuli (zero Mazda hardware quirks).
//!
//! If either implementation drifts from `PROTOCOL_V1`, CI fails immediately.

use mzd_hal_mazda_gen1::vip::{
    encode_can_day_mode, VipFrame, VipLinkState, VipMessage, MSG_ALL_BUTTONS_RELEASED,
    MSG_AMP_STATUS_1, MSG_BSM_BLIND_SPOT_STATUS, MSG_CAN_DAY_MODE, MSG_CLUSTER_WARNINGS,
    MSG_COMMANDER_ROTARY_CCW, MSG_COMMANDER_ROTARY_CW, MSG_ENGINE_VEHICLE_THROTTLE,
    MSG_EPAS_CONTROL, MSG_GATEWAY_INFORMATION_1, MSG_GCC_TELEMETRY, MSG_HEC_DISP_CONFIG,
    MSG_HEC_DISP_STATUS, MSG_HEC_MULTI_SWITCH_FUEL, MSG_IGNITION_STATUS_5SEC,
    MSG_KEYLESS_CONTROL_STATUS, MSG_PARKING_ASSISTANCE, MSG_PARKING_SENSOR_INFO,
    MSG_PCM_WARNING_STATUS_1, MSG_PCM_WARNING_STATUS_2, MSG_POWERTRAIN_DATA,
    MSG_POWERTRAIN_WARNINGS, MSG_POWER_MODE, MSG_PT_BMS_INFO, MSG_RCM_AIRBAG_SEATBELT_STATUS,
    MSG_SMART_KEYLESS_KEY_ID, MSG_SYS_HELLO, MSG_SYS_POWER_STATE, MSG_TPMS_LAMP_CONTROL,
    MSG_TSR_CONTROL, MSG_VOLUME_ROTARY_CCW, MSG_VOLUME_ROTARY_CW, MSG_WIPER_LIGHTS_TURN_STATUS,
    MSG_YAW_RATE_BRAKE_CONTROL, STEERING_ANGLE_OFFSET_RAW, VIP_FRAME_LEN,
};
use mzd_protocol::{
    endpoint_path, AckStatus, AudioEqParam, AudioStream, BodyLightingWipersEvent, CarKey,
    DrmYieldReason, GnssFixObservation, GnssFixQuality, HalAck, HalClient, HalCommand, HalEvent,
    HalFlags, HalFrame, HalHello, HalOpcode, HudGuidanceSource, HudStatusEvent, IgnitionState,
    InputClient, InputKind, InputPhase, KeylessDriverEvent, MzdFlags, MzdHalHdr, MzdInputEvent,
    NightModePolicy, ParkingSensorsEvent, PowerPhase, PowertrainTelemetry, RadioBand,
    ReverseSource, RotaryId, SafetyAdasEvent, ShutdownReason, SimInject, StateShmReader,
    TimeObservation, TimeSource, UsbBundleInfo, UsbUpdateMode, VehicleCapabilitiesEvent,
    VehicleClockEvent, VehicleDynamicsEvent, VehicleGear, VehicleRegion, VehicleWarningsEvent,
    VolumeEventOrigin, VolumeUiEvent, AMP_MAX_VOLUME_BOSE, AMP_MAX_VOLUME_STANDARD,
    BODY_VALID_DOORS, BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD,
    BOOT_PROMPT_YIELD_TIMEOUT_MS, DOOR_AJAR_PASSENGER, DRM_YIELD_TIMEOUT_MS,
    DYNAMICS_VALID_BRAKE_PRESSURE, DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL,
    DYNAMICS_VALID_YAW, EXT_LAMP_HIGH_BEAM, EXT_LAMP_STOP, GUEST_CAP_BOOT_UI,
    GUEST_CAP_EXTENDED_TELEMETRY, GUEST_CAP_REVERSE_RENDER, GUEST_QUIESCE_BUDGET_MS, HAL_SOCK_FILE,
    HEALTHY_FILE, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER, HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED,
    HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE, INPUT_SOCK_FILE, KEYLESS_VALID_START_KEY,
    KEYLESS_VALID_STATUS, KEY_FLAG_GREEN, OCCUPANT_BUCKLE_DRIVER, PARKING_STATUS_ACTIVE,
    PARKING_STATUS_DISP_REQ, PARKING_VALID_SONAR_0114, PARKING_VALID_VIEW_0102, SAFETY_VALID_BSM,
    SAFETY_VALID_RCM, SAFETY_VALID_TPMS, STATE_SHM_FILE, VEHICLE_CLOCK_FLAG_HAS_GRT,
    VEHICLE_CLOCK_FLAG_HAS_IG_TIMER, VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEH_CAP_BLK_BF07,
    VEH_CAP_BLK_BF10, VEH_CAP_BLK_C103, VEH_CAP_BLK_C104, VEH_CAP_BLK_HEC_0134,
    VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AUTO_LIGHT_OFF, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM,
    VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP, VEH_CAP_FEAT_LHD, WARN_BMS, WARN_EPB_MALFUNCTION,
    WARN_LOW_FUEL, WARN_MIL, WARN_OVER_REV, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143,
    WARN_SRC_0157, WARN_SRC_0158, WARN_TPMS,
};
use mzd_vm::sim_server::SimServerHandle;
use mzdd_core::bus::HwBusEvent;
use mzdd_core::engine::{EngineConfig, MzdCoreEngine, WARNING_SET_DEBOUNCE_DEFAULT_MS};
use mzdd_core::gnss::GnssNmeaParser;
use mzdd_core::power::{PowerConfig, ACC_OFF_DEBOUNCE_MS};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer};
use mzdd_core::time::{civil_to_utc_ms, NmeaTimeParser};
use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_run_dir() -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(format!("/tmp/mzdc-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir conformance run_dir");
    dir
}

/// Abstract car-level stimulus translated by each backend driver into either real Mazda3 VIP/GPIO
/// hardware signals (`mzdd-core`) or normalized API-level `CmdSimInject` calls (`mzd-vm`).
#[derive(Debug, Clone)]
enum CarStimulus {
    VolumeKnob(i16),
    SwcVolUpTap,
    SwcVolDownTap,
    SwcMuteTap,
    CommanderRotary(i16),
    ButtonTap(CarKey),
    Reverse(bool),
    AccOffGenuine,
    AccOn,
    AmpProfile {
        bose_amp: bool,
    },
    Illumination {
        night_mode: bool,
        dimmer_level: u8,
    },
    WheelSpeed(u16),
    TimeObservation(TimeObservation),
    GnssFix(GnssFixObservation),
    UsbBundle(UsbBundleInfo),
    PowertrainThrottle {
        pcm_speed_kph_x100: u16,
        rpm: u16,
        accel_pedal_raw: u16,
    },
    PowertrainCoolantBaro {
        coolant_temp_c: i16,
        baro_kpa: u16,
    },
    PowertrainOdometerAmbient {
        odometer_km: u32,
        ambient_temp_c: i16,
    },
    PowertrainCanBatteryMv(u16),
    PowertrainFuelLevel(u8),
    PowertrainEpas {
        steering_deg_x10: Option<i16>,
        assist_power: u8,
        steering_torque: i8,
    },
    KeylessStartGreen {
        driver_id: u8,
    },
    BodyPassengerDoorHighBeamStop,
    SafetyBuckledBsmLeftTpms,
    VehicleClock {
        global_real_time_ds: u32,
        ig_on_timer_s: u16,
        power_mode_raw: u8,
    },
    VehicleCapabilitiesTrim,
    ParkingSensorsZoneAlert,
    VehicleDynamicsTurnAndBrake,
    HudStatusAndTsr,
    VehicleWarningsMultiSource,
}

trait ConformanceBackend {
    fn name(&self) -> &'static str;
    fn run_dir(&self) -> &Path;
    fn stimulate(&mut self, stim: CarStimulus);
    fn advance_ms(&mut self, delta_ms: u64);
}

// ── Backend 1: Real trace-driven `mzdd-core` + `MzdRuntimeServer` + VIP SPI decoder ──────────

enum TraceHwStim {
    VipWire([u8; VIP_FRAME_LEN]),
    GpioReverse(bool),
    GpioAcc(bool),
    WheelSpeed(u16),
    TimeObs(TimeObservation),
    GnssEpoch(GnssFixObservation, Option<TimeObservation>),
    UsbBundle(UsbBundleInfo),
    AdvanceAndTick(u64),
}

struct TraceInbox {
    queue: Mutex<(VecDeque<TraceHwStim>, u64)>,
    done_cv: Condvar,
}

struct RealMzddBackend {
    run_dir: PathBuf,
    inbox: Arc<TraceInbox>,
    wakeup: mzdd_core::server::WakeupHandle,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RealMzddBackend {
    fn start() -> Self {
        let run_dir = unique_run_dir();
        let guest_dir = run_dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            board_id: "mazda-gen1-trace".to_string(),
            bose_amp: true,
            has_backup_camera: true,
            has_hud: false,
            region: VehicleRegion::NorthAmerica,
            allow_sim_inject: false, // STRICT real-car hardware mode!
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            power: PowerConfig {
                prewake_enabled: false,
                init_acc_on: true,
                ..PowerConfig::default()
            },
            stock_backup_verified: true,
            ..EngineConfig::default()
        };
        let mut engine = MzdCoreEngine::new(cfg, rev);
        engine.set_hal_ready(true);
        let _ = engine.power.on_ignition(IgnitionState::Run, 0);
        let _ = engine.power.on_battery_mv(12_600, 0);
        let _ = engine.on_bus_alive(0);

        let mut server = MzdRuntimeServer::bind(&run_dir, guest_dir, engine)
            .expect("bind real MzdRuntimeServer");
        server.publish_shm();

        let clock_offset = server.clock_offset_handle();
        let wakeup = server.wakeup_handle();
        let inbox = Arc::new(TraceInbox {
            queue: Mutex::new((VecDeque::new(), 0)),
            done_cv: Condvar::new(),
        });
        let inbox_bg = Arc::clone(&inbox);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("conformance-mzdd".to_string())
            .spawn(move || {
                let mut vip_link = VipLinkState::new();
                while !stop_bg.load(Ordering::Acquire) {
                    server.wait_readable(5);
                    let mut agg = server.poll_sockets();

                    let mut batch = Vec::new();
                    {
                        let mut g = inbox_bg.queue.lock().unwrap();
                        while let Some(item) = g.0.pop_front() {
                            batch.push(item);
                        }
                    }

                    let processed = !batch.is_empty();
                    for item in batch {
                        match item {
                            TraceHwStim::VipWire(raw) => {
                                let VipFrame::Data(msg) = VipFrame::decode(&raw) else {
                                    panic!("conformance trace injected invalid VIP checksum frame");
                                };
                                let now_ms = server.monotonic_ms();
                                let bus_events = vip_link.handle_rx(msg, now_ms);
                                merge_step(
                                    &mut agg,
                                    server.engine.on_bus_events(&bus_events, now_ms),
                                );
                            }
                            TraceHwStim::GpioReverse(engaged) => {
                                let now_ms = server.monotonic_ms();
                                merge_step(&mut agg, server.engine.on_gpio43_edge(engaged, now_ms));
                            }
                            TraceHwStim::GpioAcc(acc_on) => {
                                let now_ms = server.monotonic_ms();
                                merge_step(&mut agg, server.engine.on_gpio106_acc(acc_on, now_ms));
                            }
                            TraceHwStim::WheelSpeed(speed_kph_x10) => {
                                let now_ms = server.monotonic_ms();
                                let gear = if speed_kph_x10 > 0 {
                                    VehicleGear::Drive
                                } else {
                                    VehicleGear::Park
                                };
                                merge_step(
                                    &mut agg,
                                    server.engine.on_bus_events(
                                        &[HwBusEvent::WheelSpeed {
                                            speed_kph_x10,
                                            gear,
                                        }],
                                        now_ms,
                                    ),
                                );
                            }
                            TraceHwStim::TimeObs(obs) => {
                                let now_ms = server.monotonic_ms();
                                merge_step(
                                    &mut agg,
                                    server
                                        .engine
                                        .on_bus_events(&[HwBusEvent::TimeObservation(obs)], now_ms),
                                );
                            }
                            TraceHwStim::GnssEpoch(mut fix, mut time_obs) => {
                                let now_ms = server.monotonic_ms();
                                fix.observed_mono_ms = now_ms;
                                if let Some(ref mut obs) = time_obs {
                                    obs.observed_mono_ms = now_ms;
                                }
                                merge_step(&mut agg, server.engine.on_gnss_epoch(fix, time_obs));
                            }
                            TraceHwStim::UsbBundle(info) => {
                                let now_ms = server.monotonic_ms();
                                merge_step(
                                    &mut agg,
                                    server.engine.on_usb_bundle_changed(
                                        info.present.then_some(info),
                                        now_ms,
                                    ),
                                );
                            }
                            TraceHwStim::AdvanceAndTick(delta_ms) => {
                                clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
                                let now_ms = server.monotonic_ms();
                                merge_step(&mut agg, server.engine.tick(now_ms));
                            }
                        }
                    }

                    let now_ms = server.monotonic_ms();
                    merge_step(&mut agg, server.engine.tick(now_ms));
                    if let Some(pid) = agg.evict_guest_pid.take() {
                        // In single-process conformance tests all clients share the test process
                        // PID, so drop the evicted primary peer connection rather than SIGKILLing self.
                        server.drop_clients_by_pid(pid);
                    }
                    server.dispatch_outputs(&mut agg);

                    if processed {
                        let mut g = inbox_bg.queue.lock().unwrap();
                        g.1 = g.1.wrapping_add(1);
                        inbox_bg.done_cv.notify_all();
                    }
                }
            })
            .expect("spawn mzdd conformance server");

        let mut backend = Self {
            run_dir,
            inbox,
            wakeup,
            stop,
            join: Some(join),
        };
        // Send real VIP MSG_SYS_HELLO (0x0002) frame to initialize bus liveness cleanly.
        backend.push_stim(TraceHwStim::VipWire(
            VipMessage::empty(MSG_SYS_HELLO).encode(),
        ));
        backend
    }

    fn push_stim(&mut self, stim: TraceHwStim) {
        let mut g = self.inbox.queue.lock().unwrap();
        let before = g.1;
        g.0.push_back(stim);
        drop(g);
        self.wakeup.wake();

        let mut g = self.inbox.queue.lock().unwrap();
        while g.1 == before {
            g = self.inbox.done_cv.wait(g).unwrap();
        }
    }

    fn inject_vip_hex(&mut self, hex: &str) {
        assert_eq!(hex.len(), VIP_FRAME_LEN * 2);
        let mut raw = [0u8; VIP_FRAME_LEN];
        for (i, slot) in raw.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        self.push_stim(TraceHwStim::VipWire(raw));
    }
}

impl Drop for RealMzddBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wakeup.wake();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl ConformanceBackend for RealMzddBackend {
    fn name(&self) -> &'static str {
        "real_mzdd_trace_driven"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(delta) => {
                let (msg_id, steps) = if delta >= 0 {
                    (MSG_VOLUME_ROTARY_CW, delta.clamp(1, 16) as u8)
                } else {
                    (MSG_VOLUME_ROTARY_CCW, (-delta).clamp(1, 16) as u8)
                };
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(msg_id, &[steps]).encode(),
                ));
            }
            CarStimulus::SwcVolUpTap => {
                self.push_stim(TraceHwStim::VipWire(VipMessage::new(0x008c, &[1]).encode()));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::empty(MSG_ALL_BUTTONS_RELEASED).encode(),
                ));
            }
            CarStimulus::SwcVolDownTap => {
                self.push_stim(TraceHwStim::VipWire(VipMessage::new(0x008b, &[1]).encode()));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::empty(MSG_ALL_BUTTONS_RELEASED).encode(),
                ));
            }
            CarStimulus::SwcMuteTap => {
                self.push_stim(TraceHwStim::VipWire(VipMessage::new(0x0090, &[1]).encode()));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::empty(MSG_ALL_BUTTONS_RELEASED).encode(),
                ));
            }
            CarStimulus::CommanderRotary(delta) => {
                let (msg_id, steps) = if delta >= 0 {
                    (MSG_COMMANDER_ROTARY_CW, delta.clamp(1, 16) as u8)
                } else {
                    (MSG_COMMANDER_ROTARY_CCW, (-delta).clamp(1, 16) as u8)
                };
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(msg_id, &[steps]).encode(),
                ));
            }
            CarStimulus::ButtonTap(key) => {
                let msg_id = match key {
                    CarKey::Home => 0x00b2,
                    CarKey::Back => 0x00b3,
                    CarKey::Nav => 0x00a8,
                    CarKey::Music => 0x00a7,
                    CarKey::Favorites => 0x00a9,
                    CarKey::CommanderPush => 0x00ab,
                    other => panic!("unmapped VIP button in conformance trace: {other:?}"),
                };
                self.push_stim(TraceHwStim::VipWire(VipMessage::new(msg_id, &[1]).encode()));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::empty(MSG_ALL_BUTTONS_RELEASED).encode(),
                ));
            }
            CarStimulus::Reverse(engaged) => {
                self.push_stim(TraceHwStim::GpioReverse(engaged));
            }
            CarStimulus::AccOffGenuine => {
                // Real Mazda3 hardware `GPIO106` (`DI_ACC_SENSE`) ACC-OFF + advance past 6 s
                // crank-sag debounce (VIP `0x0041`/`0x0044` are Public/Private CAN status, NOT ACC).
                self.push_stim(TraceHwStim::GpioAcc(false));
                self.push_stim(TraceHwStim::AdvanceAndTick(ACC_OFF_DEBOUNCE_MS));
            }
            CarStimulus::AccOn => {
                self.push_stim(TraceHwStim::GpioAcc(true));
            }
            CarStimulus::AmpProfile { bose_amp } => {
                // Real Mazda3 VIP `0x019c` (`AmpStatus1`: mask bit 2 = AmpTypes, val 1=Bose / 0=Std).
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_AMP_STATUS_1, &[0x04, u8::from(bose_amp)]).encode(),
                ));
            }
            CarStimulus::Illumination {
                night_mode,
                dimmer_level,
            } => {
                // Real Mazda3 VIP `0x00e0` (`MSG_CAN_DAY_MODE`: bit0=1 Day / bit0=0 Night,
                // byte1=dimmer — shared with `mzd-hal-mazda-gen1::vip::encode_can_day_mode`).
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_CAN_DAY_MODE,
                        &[encode_can_day_mode(night_mode), dimmer_level],
                    )
                    .encode(),
                ));
            }
            CarStimulus::WheelSpeed(speed_kph_x10) => {
                self.push_stim(TraceHwStim::WheelSpeed(speed_kph_x10));
            }
            CarStimulus::TimeObservation(obs) => {
                self.push_stim(TraceHwStim::TimeObs(obs));
            }
            CarStimulus::GnssFix(fix) => {
                self.push_stim(TraceHwStim::GnssEpoch(fix, None));
            }
            CarStimulus::UsbBundle(info) => {
                self.push_stim(TraceHwStim::UsbBundle(info));
            }
            CarStimulus::PowertrainThrottle {
                pcm_speed_kph_x100,
                rpm,
                accel_pedal_raw,
            } => {
                let spd = pcm_speed_kph_x100.to_le_bytes();
                let rpm_raw = (rpm / 2).to_le_bytes();
                let ped = accel_pedal_raw.to_le_bytes();
                let payload = [
                    0x2f, spd[0], spd[1], rpm_raw[0], rpm_raw[1], ped[0], ped[1], 0x03, 0x00, 0x00,
                    0x00, 0x03,
                ];
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_ENGINE_VEHICLE_THROTTLE, &payload).encode(),
                ));
            }
            CarStimulus::PowertrainCoolantBaro {
                coolant_temp_c,
                baro_kpa,
            } => {
                let cool_raw = (coolant_temp_c + 40).clamp(0, 254) as u8;
                let baro_raw = (baro_kpa / 2).min(254) as u8;
                let payload = [0x0f, cool_raw, 0x12, 0x34, baro_raw];
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_POWERTRAIN_DATA, &payload).encode(),
                ));
            }
            CarStimulus::PowertrainOdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => {
                let odo = odometer_km.to_le_bytes();
                let amb_raw = (ambient_temp_c + 40).clamp(0, 254) as u8;
                let payload = [0x01, 0xc0, odo[0], odo[1], odo[2], odo[3], amb_raw];
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_GCC_TELEMETRY, &payload).encode(),
                ));
            }
            CarStimulus::PowertrainCanBatteryMv(mv) => {
                let raw_v = (mv / 250).min(254) as u8;
                let payload = [0x00, 0xc0, 0x10, 0x00, 0x00, 0x00, 0x07, raw_v];
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_GCC_TELEMETRY, &payload).encode(),
                ));
            }
            CarStimulus::PowertrainFuelLevel(raw) => {
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_HEC_MULTI_SWITCH_FUEL, &[0x04, raw]).encode(),
                ));
            }
            CarStimulus::PowertrainEpas {
                steering_deg_x10,
                assist_power,
                steering_torque,
            } => {
                let trq_raw = (i16::from(steering_torque) + 128).clamp(0, 255) as u8;
                let msg = if let Some(deg_x10) = steering_deg_x10 {
                    let raw = (i32::from(STEERING_ANGLE_OFFSET_RAW) + i32::from(deg_x10)) as u16;
                    let ang = raw.to_le_bytes();
                    VipMessage::new(
                        MSG_EPAS_CONTROL,
                        &[0x07, ang[0], ang[1], assist_power, trq_raw],
                    )
                } else {
                    // Real-car `mask=0x7E` with trailing `0x0116[7..10]` bleed bytes.
                    VipMessage::new(
                        MSG_EPAS_CONTROL,
                        &[
                            0x7e,
                            assist_power,
                            trq_raw,
                            0x00,
                            0x00,
                            0x00,
                            0x00,
                            0x98,
                            0x00,
                            0x03,
                        ],
                    )
                };
                self.push_stim(TraceHwStim::VipWire(msg.encode()));
            }
            CarStimulus::KeylessStartGreen { driver_id } => {
                // Real 0x0105 (Key_Green_Cntrl p[4]=1) + 0x0176 (Eng_StartKey).
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_KEYLESS_CONTROL_STATUS,
                        &[0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_SMART_KEYLESS_KEY_ID, &[0x01, driver_id]).encode(),
                ));
            }
            CarStimulus::BodyPassengerDoorHighBeamStop => {
                // Real 0x0122 (Front-Psngr p[3]=1) + 0x0101 (High beam p[4]=1) + 0x0120 (Stop lamp p[6]=1).
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_GATEWAY_INFORMATION_1, &[0x01, 0, 0, 1, 0, 0]).encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_WIPER_LIGHTS_TURN_STATUS,
                        &[0x0f, 0, 0, 0, 1, 3, 0, 0, 1, 1, 3, 0, 0, 0, 0],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_TPMS_LAMP_CONTROL, &[0x01, 0, 0, 0, 0, 0, 1]).encode(),
                ));
            }
            CarStimulus::SafetyBuckledBsmLeftTpms => {
                // Settle IG-ON 5 s allowable gate (`0x0167 [01 05]`), then inject real 0x010D
                // (driver buckled p[9]=1) + 0x0110 (left BSM p[4]=1) + 0x0120 (TPMS display/lamp
                // p[2]=1, p[3]=1), and advance past the 1 s live-CAN warning Set debounce.
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]).encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_RCM_AIRBAG_SEATBELT_STATUS,
                        &[0x01, 6, 1, 0, 0, 0, 0, 2, 1, 1, 0],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_BSM_BLIND_SPOT_STATUS,
                        &[0x01, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 1, 0],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_TPMS_LAMP_CONTROL, &[0x01, 0, 1, 1, 0, 0, 1]).encode(),
                ));
                self.push_stim(TraceHwStim::AdvanceAndTick(WARNING_SET_DEBOUNCE_DEFAULT_MS));
            }
            CarStimulus::VehicleClock {
                global_real_time_ds,
                ig_on_timer_s,
                power_mode_raw,
            } => {
                // Real 0x0123 0xC000 (GlobalRealTime + pwMdeExtern_D_Actl + 14.0 V) + 0xBF00 (ig_OnTimer).
                let grt = global_real_time_ds.to_le_bytes();
                let ig = ig_on_timer_s.to_le_bytes();
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_GCC_TELEMETRY,
                        &[
                            0x00,
                            0xc0,
                            grt[0],
                            grt[1],
                            grt[2],
                            grt[3],
                            power_mode_raw,
                            0x38,
                        ],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_GCC_TELEMETRY,
                        &[0x00, 0xbf, 0x04, 0x3d, ig[0], ig[1], 0x85],
                    )
                    .encode(),
                ));
            }
            CarStimulus::VehicleCapabilitiesTrim => {
                // Real 0x0123 (BF07, BF10, C103, C104) + 0x0134 (HUD active) + 0x0101 (auto_light_off).
                for (msg_id, payload) in [
                    (
                        MSG_GCC_TELEMETRY,
                        &[0x07, 0xbf, 0, 0, 0, 0, 0x02, 0, 0, 0, 0][..],
                    ),
                    (
                        MSG_GCC_TELEMETRY,
                        &[0x10, 0xbf, 0x02, 0, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0][..],
                    ),
                    (
                        MSG_GCC_TELEMETRY,
                        &[0x03, 0xc1, 0x07, 0x36, 0x00, 0x00, 0x13, 0x02, 0x01][..],
                    ),
                    (MSG_GCC_TELEMETRY, &[0x04, 0xc1, 0xbd, 0x07][..]),
                    (
                        MSG_HEC_DISP_STATUS,
                        &[0xff, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0][..],
                    ),
                    (
                        MSG_WIPER_LIGHTS_TURN_STATUS,
                        &[0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0][..],
                    ),
                ] {
                    self.push_stim(TraceHwStim::VipWire(
                        VipMessage::new(msg_id, payload).encode(),
                    ));
                }
            }
            CarStimulus::ParkingSensorsZoneAlert => {
                // Real 0x0114 wire order [p3=FC, p4=FR, p5=FL, p6=RC, p7=RR, p8=RL] + 0x0102 view.
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_PARKING_SENSOR_INFO,
                        &[0x01, 1, 0, 2, 3, 1, 5, 6, 4, 2, 1],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_PARKING_ASSISTANCE, &[0x01, 0, 0, 0, 0, 0, 0, 4, 0, 5])
                        .encode(),
                ));
            }
            CarStimulus::VehicleDynamicsTurnAndBrake => {
                // Real 0x0116 (yaw=-0.6 deg/s, long=-0.45 m/s^2, brake=-19 kPa) + 0x0169 (lat=-0.82 m/s^2).
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(
                        MSG_YAW_RATE_BRAKE_CONTROL,
                        &[0x07, 0xa8, 0x27, 0x05, 0x03, 0x73, 0x0f, 0x98, 0x00, 0x03],
                    )
                    .encode(),
                ));
                self.push_stim(TraceHwStim::VipWire(
                    VipMessage::new(MSG_PT_BMS_INFO, &[0x02, 0x03, 0x4e, 0x0f]).encode(),
                ));
            }
            CarStimulus::HudStatusAndTsr => {
                // Real 0x0124 (hud_equipped=1) + 0x0134 (hud_active=1, raw type=1 -> ColorCombiner)
                // + 0x014F (tsr_mode=2, tsr_status=1).
                for (msg_id, payload) in [
                    (
                        MSG_HEC_DISP_CONFIG,
                        &[
                            0xff, 0x3f, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x0d, 0x01, 0x00, 0x19,
                            0x03, 0x00, 0x01, 0x00,
                        ][..],
                    ),
                    (
                        MSG_HEC_DISP_STATUS,
                        &[
                            0xff, 0x1f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01,
                            0x00, 0x01,
                        ][..],
                    ),
                    (MSG_TSR_CONTROL, &[0x01, 0x02, 0x01][..]),
                ] {
                    self.push_stim(TraceHwStim::VipWire(
                        VipMessage::new(msg_id, payload).encode(),
                    ));
                }
            }
            CarStimulus::VehicleWarningsMultiSource => {
                // Settle engine-running 5 s allowable gate (`0x0167 [01 05]`), then inject all
                // 5 VIP warning sources: 0x0157 (MIL + p[15]=1 suppressed), 0x0106 (BMS),
                // 0x0143 (blue cold coolant p[4]=3 + low fuel + TPMS=2), 0x0102 (EPB fault),
                // 0x0158 (over-rev + healthy p[4]=0x03 ignored), and advance past the 1 s set debounce.
                for (msg_id, payload) in [
                    (MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05][..]),
                    (
                        MSG_PCM_WARNING_STATUS_2,
                        &[0x01, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1][..],
                    ),
                    (
                        MSG_PCM_WARNING_STATUS_1,
                        &[0x01, 0x05, 0, 0, 0, 0, 0, 0x03, 0, 0, 1, 0, 0x09, 0][..],
                    ),
                    (
                        MSG_CLUSTER_WARNINGS,
                        &[0xff, 0x0f, 0, 0, 3, 0, 1, 0, 2, 0, 0, 0, 0][..],
                    ),
                    (
                        MSG_PARKING_ASSISTANCE,
                        &[0x01, 0, 1, 0, 0, 0, 0, 0, 0, 0][..],
                    ),
                    (
                        MSG_POWERTRAIN_WARNINGS,
                        &[0x1f, 0, 0, 1, 0x03, 0, 0x10, 0x02][..],
                    ),
                ] {
                    self.push_stim(TraceHwStim::VipWire(
                        VipMessage::new(msg_id, payload).encode(),
                    ));
                }
                self.push_stim(TraceHwStim::AdvanceAndTick(WARNING_SET_DEBOUNCE_DEFAULT_MS));
            }
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.push_stim(TraceHwStim::AdvanceAndTick(delta_ms));
    }
}

// ── Backend 2: `mzd-vm`'s Pure API-Level Mock (`SimServerHandle`) ────────────────────────────

struct MzdVmBackend {
    run_dir: PathBuf,
    _handle: SimServerHandle,
    clock_offset: Arc<AtomicU64>,
    injector: HalClient,
    inj_id: u32,
}

impl MzdVmBackend {
    fn start() -> Self {
        let run_dir = unique_run_dir();
        let clock_offset = Arc::new(AtomicU64::new(0));
        let handle = SimServerHandle::start_with_clock(&run_dir, Arc::clone(&clock_offset))
            .expect("start mzd-vm API mock");

        let mut injector =
            HalClient::connect(&endpoint_path(&run_dir, HAL_SOCK_FILE)).expect("connect injector");
        injector.set_nonblocking(true).expect("nb");
        // Drain connect burst on injector client cleanly.
        let _ = drain_connect_burst(&mut injector);

        Self {
            run_dir,
            _handle: handle,
            clock_offset,
            injector,
            inj_id: 50_000,
        }
    }

    fn send_inject(&mut self, inj: SimInject) {
        let id = self.inj_id;
        self.inj_id = self.inj_id.wrapping_add(1).max(1);
        self.injector
            .send_cmd(id, true, HalCommand::SimInject(inj))
            .expect("send SimInject");
        let ack = wait_for_ack(&mut self.injector, id, Duration::from_secs(2));
        assert_eq!(ack.status, AckStatus::Ok, "SimInject rejected: {ack:?}");
    }
}

impl Drop for MzdVmBackend {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.run_dir);
    }
}

impl ConformanceBackend for MzdVmBackend {
    fn name(&self) -> &'static str {
        "mzd_vm_api_mock"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(delta) => {
                self.send_inject(SimInject::Input(MzdInputEvent::rotary(
                    0,
                    RotaryId::Volume,
                    delta,
                    0,
                )));
            }
            CarStimulus::SwcVolUpTap => {
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcVolUp,
                    true,
                    0,
                )));
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcVolUp,
                    false,
                    0,
                )));
            }
            CarStimulus::SwcVolDownTap => {
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcVolDown,
                    true,
                    0,
                )));
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcVolDown,
                    false,
                    0,
                )));
            }
            CarStimulus::SwcMuteTap => {
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcMute,
                    true,
                    0,
                )));
                self.send_inject(SimInject::Input(MzdInputEvent::button(
                    0,
                    CarKey::SwcMute,
                    false,
                    0,
                )));
            }
            CarStimulus::CommanderRotary(delta) => {
                self.send_inject(SimInject::Input(MzdInputEvent::rotary(
                    0,
                    RotaryId::Commander,
                    delta,
                    0,
                )));
            }
            CarStimulus::ButtonTap(key) => {
                self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, true, 0)));
                self.send_inject(SimInject::Input(MzdInputEvent::button(0, key, false, 0)));
            }
            CarStimulus::Reverse(engaged) => {
                self.send_inject(SimInject::Reverse {
                    engaged,
                    source: ReverseSource::Gpio,
                });
            }
            CarStimulus::AccOffGenuine => {
                self.send_inject(SimInject::Acc {
                    on: false,
                    ignition: IgnitionState::Off,
                });
            }
            CarStimulus::AccOn => {
                self.send_inject(SimInject::Acc {
                    on: true,
                    ignition: IgnitionState::Run,
                });
            }
            CarStimulus::AmpProfile { bose_amp } => {
                self.send_inject(SimInject::AmpProfile { bose_amp });
            }
            CarStimulus::Illumination {
                night_mode,
                dimmer_level,
            } => {
                self.send_inject(SimInject::Illumination {
                    night_mode,
                    dimmer_level,
                });
            }
            CarStimulus::WheelSpeed(speed_kph_x10) => {
                self.send_inject(SimInject::Vehicle {
                    speed_kph_x10,
                    steering_deg_x10: 0,
                    gear: if speed_kph_x10 > 0 {
                        VehicleGear::Drive
                    } else {
                        VehicleGear::Park
                    },
                    parking_brake: speed_kph_x10 == 0,
                });
            }
            CarStimulus::TimeObservation(obs) => {
                self.send_inject(SimInject::TimeObservation(obs));
            }
            CarStimulus::GnssFix(fix) => {
                self.send_inject(SimInject::GnssFix(fix));
            }
            CarStimulus::UsbBundle(info) => {
                self.send_inject(SimInject::UsbBundle(info));
            }
            CarStimulus::PowertrainThrottle {
                pcm_speed_kph_x100,
                rpm,
                accel_pedal_raw,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    engine_rpm: Some(rpm),
                    pcm_speed_kph_x100: Some(pcm_speed_kph_x100),
                    accel_pedal_raw: Some(accel_pedal_raw),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainCoolantBaro {
                coolant_temp_c,
                baro_kpa,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    coolant_temp_c: Some(coolant_temp_c),
                    baro_kpa: Some(baro_kpa),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainOdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    odometer_km: Some(odometer_km),
                    ambient_temp_c: Some(ambient_temp_c),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainCanBatteryMv(mv) => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    can_battery_mv: Some(mv),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainFuelLevel(raw) => {
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    fuel_level_raw: Some(raw),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::PowertrainEpas {
                steering_deg_x10,
                assist_power,
                steering_torque,
            } => {
                if let Some(deg_x10) = steering_deg_x10 {
                    self.send_inject(SimInject::Vehicle {
                        speed_kph_x10: 0,
                        steering_deg_x10: deg_x10,
                        gear: VehicleGear::Park,
                        parking_brake: true,
                    });
                }
                self.send_inject(SimInject::Powertrain(PowertrainTelemetry {
                    steering_torque: Some(steering_torque),
                    epas_assist_power: Some(assist_power),
                    ..PowertrainTelemetry::default()
                }));
            }
            CarStimulus::KeylessStartGreen { driver_id } => {
                self.send_inject(SimInject::KeylessAndDriver(KeylessDriverEvent {
                    valid_mask: KEYLESS_VALID_STATUS | KEYLESS_VALID_START_KEY,
                    engine_start_key: u16::from(driver_id),
                    key_flags: KEY_FLAG_GREEN,
                    ..KeylessDriverEvent::default()
                }));
            }
            CarStimulus::BodyPassengerDoorHighBeamStop => {
                self.send_inject(SimInject::BodyLightingWipers(BodyLightingWipersEvent {
                    valid_mask: BODY_VALID_DOORS
                        | BODY_VALID_LIGHTS_WIPERS
                        | BODY_VALID_STOP_HAZARD,
                    doors_ajar_mask: DOOR_AJAR_PASSENGER,
                    exterior_lamp_mask: EXT_LAMP_HIGH_BEAM | EXT_LAMP_STOP,
                    headlight_mode: 3,
                    ..BodyLightingWipersEvent::default()
                }));
            }
            CarStimulus::SafetyBuckledBsmLeftTpms => {
                self.send_inject(SimInject::SafetyAndAdas(SafetyAdasEvent {
                    valid_mask: SAFETY_VALID_RCM | SAFETY_VALID_BSM | SAFETY_VALID_TPMS,
                    occupant_flags: OCCUPANT_BUCKLE_DRIVER,
                    pad_ind: 2,
                    ocs_status: 1,
                    bsm_warn_left: 1,
                    bsm_status: 2,
                    rcta_status: 1,
                    tpms_lamp: 1,
                    tpms_display: 1,
                    ..SafetyAdasEvent::default()
                }));
            }
            CarStimulus::VehicleClock {
                global_real_time_ds,
                ig_on_timer_s,
                power_mode_raw,
            } => {
                self.send_inject(SimInject::VehicleClock(VehicleClockEvent {
                    observed_mono_ms: 0,
                    global_real_time_ds,
                    ig_on_timer_s,
                    flags: VEHICLE_CLOCK_FLAG_HAS_GRT
                        | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
                        | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE,
                    power_mode_raw,
                }));
            }
            CarStimulus::VehicleCapabilitiesTrim => {
                self.send_inject(SimInject::VehicleCapabilities(VehicleCapabilitiesEvent {
                    observed_blocks_mask: VEH_CAP_BLK_BF07
                        | VEH_CAP_BLK_BF10
                        | VEH_CAP_BLK_C103
                        | VEH_CAP_BLK_C104
                        | VEH_CAP_BLK_HEC_0134
                        | VEH_CAP_BLK_WIPER_0101,
                    feature_flags: VEH_CAP_FEAT_BOSE
                        | VEH_CAP_FEAT_BSM
                        | VEH_CAP_FEAT_IELOOP
                        | VEH_CAP_FEAT_HUD_ACTIVE
                        | VEH_CAP_FEAT_AUTO_LIGHT_OFF
                        | VEH_CAP_FEAT_LHD,
                    vehicle_type: 0x0036,
                    tire_circumference_mm: 1981,
                    brand: 0x07,
                    body_style: 0x13,
                    fuel_capability: 0,
                    gearbox_type: 0x02,
                    amp_type: 2,
                    bsm_type: 2,
                    regen_type: 2,
                    ..VehicleCapabilitiesEvent::default()
                }));
            }
            CarStimulus::ParkingSensorsZoneAlert => {
                self.send_inject(SimInject::ParkingSensors(ParkingSensorsEvent {
                    valid_mask: PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102,
                    status_flags: PARKING_STATUS_ACTIVE | PARKING_STATUS_DISP_REQ,
                    sys_variation: 2,
                    zones: [1, 2, 3, 4, 5, 6],
                    camera_view_status: 5,
                    view_system_status: 4,
                }));
            }
            CarStimulus::VehicleDynamicsTurnAndBrake => {
                self.send_inject(SimInject::VehicleDynamics(VehicleDynamicsEvent {
                    valid_mask: DYNAMICS_VALID_YAW
                        | DYNAMICS_VALID_LONG_ACCEL
                        | DYNAMICS_VALID_BRAKE_PRESSURE
                        | DYNAMICS_VALID_LAT_ACCEL,
                    yaw_rate_sum_raw: 10_152,
                    long_accel_raw: 3955,
                    brake_pressure_raw: 152,
                    lat_accel_raw: 3918,
                    yaw_rate_deg_s_x10: -6,
                    lat_accel_cm_s2: -82,
                    long_accel_cm_s2: -45,
                    brake_pressure_kpa: -19,
                    yaw_sample_count: 5,
                    long_accel_qf: 3,
                    brake_pressure_qf: 3,
                    lat_accel_qf: 3,
                }));
            }
            CarStimulus::HudStatusAndTsr => {
                self.send_inject(SimInject::HudStatus(HudStatusEvent {
                    valid_mask: HUD_VALID_EQUIPPED
                        | HUD_VALID_ACTIVE
                        | HUD_VALID_TYPE
                        | HUD_VALID_TSR
                        | HUD_VALID_OWNER,
                    equipped: 1,
                    active: 1,
                    hud_type: HUD_TYPE_COLOR_COMBINER,
                    owner: HUD_OWNER_NONE,
                    tsr_mode: 2,
                    tsr_status: 1,
                }));
            }
            CarStimulus::VehicleWarningsMultiSource => {
                self.send_inject(SimInject::VehicleWarnings(VehicleWarningsEvent {
                    valid_mask: WARN_SRC_0157
                        | WARN_SRC_0106
                        | WARN_SRC_0143
                        | WARN_SRC_0102
                        | WARN_SRC_0158,
                    warning_bits_lo: WARN_MIL
                        | WARN_BMS
                        | WARN_LOW_FUEL
                        | WARN_TPMS
                        | WARN_EPB_MALFUNCTION
                        | WARN_OVER_REV,
                    coolant_warn_raw: 3,
                    tpms_state_raw: 2,
                    epb_disp_raw: 1,
                }));
            }
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
        // Wait briefly for the 5 ms mock loop to process one tick against the new clock offset.
        thread::sleep(Duration::from_millis(20));
    }
}

// ── Pure `/run/mzd/*` Client Helpers ─────────────────────────────────────────────────────────

fn connect_hal(run_dir: &Path) -> (HalClient, HalHello, Vec<HalEvent>) {
    let mut cli =
        HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE)).expect("connect hal.sock");
    cli.set_nonblocking(true).expect("nb");
    let (hello, initial) = drain_connect_burst(&mut cli);
    (cli, hello, initial)
}

fn drain_connect_burst(cli: &mut HalClient) -> (HalHello, Vec<HalEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut hello: Option<HalHello> = None;
    let mut events = Vec::with_capacity(9);
    while Instant::now() < deadline && (hello.is_none() || events.len() < 9) {
        match cli.try_recv() {
            Ok(Some(HalFrame::Hello(h))) => hello = Some(*h),
            Ok(Some(HalFrame::Event(ev))) => events.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("hal.sock connect burst failed: {e}"),
        }
    }
    (hello.expect("missing EvtHello in connect burst"), events)
}

/// Wrapper around a [`HalAck`] whose `status` has already been asserted by [`send_cmd_expect`].
struct VerifiedAck(HalAck);

impl std::ops::Deref for VerifiedAck {
    type Target = HalAck;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn send_cmd_expect(
    cli: &mut HalClient,
    id: u32,
    cmd: HalCommand,
    expected: AckStatus,
    ctx: &str,
) -> (VerifiedAck, Vec<HalEvent>) {
    cli.send_cmd(id, true, cmd)
        .unwrap_or_else(|e| panic!("[{ctx}] send_cmd id={id} failed: {e}"));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { id: got, ack })) if got == id => {
                assert_eq!(
                    ack.status, expected,
                    "[{ctx}] unexpected AckStatus for id={id}: {ack:?}"
                );
                return (VerifiedAck(ack), events);
            }
            Ok(Some(HalFrame::Event(ev))) => events.push(ev),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] recv ack id={id} failed: {e}"),
        }
    }
    panic!("[{ctx}] timed out waiting for Ack id={id}");
}

fn wait_for_ack(cli: &mut HalClient, id: u32, timeout: Duration) -> HalAck {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { id: got, ack })) if got == id => return ack,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("wait_for_ack id={id} failed: {e}"),
        }
    }
    panic!("timed out waiting for Ack id={id}");
}

fn recv_event_matching<T>(
    cli: &mut HalClient,
    timeout: Duration,
    mut pred: impl FnMut(&HalEvent) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(ev))) => {
                if let Some(found) = pred(&ev) {
                    return found;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("recv_event_matching failed: {e}"),
        }
    }
    panic!("timed out waiting for matching HalEvent");
}

fn drain_input_until<F>(
    inp: &mut InputClient,
    timeout: Duration,
    mut stop_pred: F,
) -> Vec<MzdInputEvent>
where
    F: FnMut(&MzdInputEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match inp.try_recv() {
            Ok(Some(ev)) => {
                let done = stop_pred(&ev);
                out.push(ev);
                if done {
                    return out;
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("input.sock read failed: {e}"),
        }
    }
    panic!("timed out waiting for sentinel event on input.sock (received: {out:?})");
}

fn wait_shm_predicate(
    shm: &StateShmReader,
    timeout: Duration,
    mut pred: impl FnMut(&mzd_protocol::StateSnapshot) -> bool,
) -> mzd_protocol::StateSnapshot {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(s) = shm.try_read() {
            if pred(&s) {
                return s;
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    let last = shm.read();
    panic!("timed out waiting for state.shm predicate (last snapshot: {last:?})");
}

fn is_healthy_present(run_dir: &Path) -> bool {
    fs::symlink_metadata(endpoint_path(run_dir, HEALTHY_FILE))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn send_raw_unknown_opcode(hal_path: &Path) -> AckStatus {
    let mut cli = HalClient::connect(hal_path).expect("connect probe");
    cli.set_nonblocking(true).expect("nb");
    let _ = drain_connect_burst(&mut cli);

    let bad = MzdHalHdr::new(0x01FE, HalFlags::CMD | HalFlags::WANT_ACK, 0, 999, 0).to_le_bytes();
    let n = unsafe { libc::send(cli.raw_fd(), bad.as_ptr().cast(), bad.len(), 0) };
    assert_eq!(n as usize, bad.len());

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Ack { ack, .. })) => return ack.status,
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(mzd_protocol::ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return AckStatus::UnknownOpcode;
            }
            Err(e) => panic!("unknown opcode probe failed: {e}"),
        }
    }
    panic!("timed out waiting for UnknownOpcode rejection");
}

// ── Shared `/run/mzd/*` Conformance Scenarios (executed against BOTH backends!) ──────────────

fn scenario_connect_burst_hello_capabilities_and_unknown_opcode(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let snap = shm.try_read().expect("valid initial state.shm");
    assert!(snap.is_valid_header(), "[{ctx}]");
    assert!(snap.is_acc_on(), "[{ctx}]");
    assert!(snap.is_hal_ready(), "[{ctx}]");
    assert!(snap.has_flag(MzdFlags::BOSE_AMP), "[{ctx}]");
    assert!(!snap.is_guest_ready(), "[{ctx}]");
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");

    let (_hal, hello, initial) = connect_hal(b.run_dir());
    assert_eq!(hello.display, [800, 480], "[{ctx}]");
    assert!(!hello.board_id.is_empty(), "[{ctx}]");
    assert_eq!(hello.max_volume, AMP_MAX_VOLUME_BOSE, "[{ctx}]");
    assert_eq!(hello.region, VehicleRegion::NorthAmerica, "[{ctx}]");
    assert_eq!(
        hello.verified_eq_mask,
        AudioEqParam::verified_mask(true),
        "[{ctx}]"
    );
    assert_eq!(
        hello.audio_eq,
        AudioEqParam::canonical_descriptors(true, true),
        "[{ctx}]"
    );

    // Connect burst MUST contain all 9 initial snapshot events per PROTOCOL_V1 §6.1.
    assert_eq!(initial.len(), 9, "[{ctx}] expected 9 initial events");
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Power { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Display { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Audio { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Reverse { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Camera { .. })));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Vehicle { .. })));
    assert!(initial.iter().any(|e| matches!(e, HalEvent::Tuner { .. })));
    // Hardware-mode `mzdd` (`real_mzdd_trace_driven`, no live `bluetoothd`) MUST boot with
    // `bt_ready = false` until BlueZ bootstraps; simulator `mzd-vm` is immediately `bt_ready = true`.
    let expected_bt_ready = ctx != "real_mzdd_trace_driven";
    assert!(initial.iter().any(|e| matches!(
        e,
        HalEvent::Bluetooth {
            bt_ready,
            fault: None,
            ..
        } if *bt_ready == expected_bt_ready
    )));
    assert!(initial
        .iter()
        .any(|e| matches!(e, HalEvent::Lifecycle { .. })));

    // Unknown opcode 0x01FE fails closed with UnknownOpcode.
    let status = send_raw_unknown_opcode(&endpoint_path(b.run_dir(), HAL_SOCK_FILE));
    assert_eq!(status, AckStatus::UnknownOpcode, "[{ctx}]");
}

fn scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let v0 = shm.read().volume;
    b.stimulate(CarStimulus::VolumeKnob(3));

    let expected = (v0 + 3).min(AMP_MAX_VOLUME_BOSE);
    let snap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.volume == expected);
    assert_eq!(snap.volume, expected, "[{ctx}]");

    let ui: VolumeUiEvent = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(
        ui.user_initiated,
        "[{ctx}] knob turn must be user_initiated"
    );
    assert_eq!(ui.event_origin, VolumeEventOrigin::UserKnob, "[{ctx}]");
    assert_eq!(ui.display_stream, AudioStream::Media, "[{ctx}]");
    assert_eq!(ui.level, expected, "[{ctx}]");
    assert_eq!(ui.max_level, AMP_MAX_VOLUME_BOSE, "[{ctx}]");

    // Emit a Commander rotary sentinel and verify ZERO RotaryId::Volume ever arrived on input.sock!
    b.stimulate(CarStimulus::CommanderRotary(2));
    let rx_inputs = drain_input_until(&mut inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Rotary as u8 && ev.code == RotaryId::Commander as u8 && ev.x == 2
    });
    assert!(
        rx_inputs.iter().all(|ev| !ev.is_l1_volume_control()),
        "[{ctx}] L1-consumed volume knob MUST NEVER appear on input.sock: {rx_inputs:?}"
    );
    assert_eq!(
        rx_inputs.len(),
        1,
        "[{ctx}] expected only Commander sentinel"
    );
}

fn scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let media_before = shm.read().volume;

    // 1. Activate then end Nav focus -> Nav stays sticky-latched for 2,500 ms.
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: true,
        },
        AckStatus::Ok,
        ctx,
    );
    let nav_before = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.has_flag(MzdFlags::DUCKED)
    })
    .volume;

    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::SetAudioFocus {
            stream: AudioStream::Nav,
            active: false,
        },
        AckStatus::Ok,
        ctx,
    );

    // 2. SWC Vol+ adjusts latched Nav stream (not Media) and sets user_initiated=true.
    b.stimulate(CarStimulus::SwcVolUpTap);
    let up_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserSwc => Some(*u),
        _ => None,
    });
    assert!(up_ui.user_initiated, "[{ctx}]");
    assert_eq!(up_ui.display_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(up_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(up_ui.level, nav_before + 1, "[{ctx}]");

    // 3. SWC Mute toggles music_muted ONLY (display=Media) while preserving Nav latch!
    b.stimulate(CarStimulus::SwcMuteTap);
    let mute_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserMute => Some(*u),
        _ => None,
    });
    assert!(mute_ui.user_initiated, "[{ctx}]");
    assert!(mute_ui.music_muted, "[{ctx}]");
    assert_eq!(mute_ui.display_stream, AudioStream::Media, "[{ctx}]");
    assert_eq!(mute_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(mute_ui.level, media_before, "[{ctx}]");

    // 4. Subsequent SWC Vol- still adjusts latched Nav stream (Mute never broke latch!).
    b.stimulate(CarStimulus::SwcVolDownTap);
    let down_ui = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) if u.event_origin == VolumeEventOrigin::UserSwc => Some(*u),
        _ => None,
    });
    assert_eq!(down_ui.display_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(down_ui.latched_stream, AudioStream::Nav, "[{ctx}]");
    assert_eq!(down_ui.level, nav_before, "[{ctx}]");

    // 5. Sentinel Home button confirms ZERO SWC Vol/Mute raw events leaked onto input.sock.
    b.stimulate(CarStimulus::ButtonTap(CarKey::Home));
    let rx_inputs = drain_input_until(&mut inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Button as u8
            && ev.code == CarKey::Home as u8
            && ev.phase == InputPhase::Up as u8
    });
    assert!(
        rx_inputs.iter().all(|ev| !ev.is_l1_volume_control()),
        "[{ctx}] L1-consumed SWC volume/mute MUST NEVER appear on input.sock: {rx_inputs:?}"
    );
}

fn scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    let mut id = 10u32;
    for param in AudioEqParam::ALL {
        let (min, max) = param.bounds();
        if !param.is_supported_on(true) {
            // Bose uses AudioPilot (`0x84`) instead of non-Bose ALC (`SpeedVolume` `0x34`).
            send_cmd_expect(
                &mut hal,
                id,
                HalCommand::SetEq { param, value: max },
                AckStatus::Unsupported,
                ctx,
            );
            id += 1;
            continue;
        }
        send_cmd_expect(
            &mut hal,
            id,
            HalCommand::SetEq { param, value: min },
            AckStatus::Ok,
            ctx,
        );
        id += 1;
        send_cmd_expect(
            &mut hal,
            id,
            HalCommand::SetEq { param, value: max },
            AckStatus::Ok,
            ctx,
        );
        id += 1;
        send_cmd_expect(
            &mut hal,
            id,
            HalCommand::SetEq {
                param,
                value: min - 1,
            },
            AckStatus::InvalidValue,
            ctx,
        );
        id += 1;
        send_cmd_expect(
            &mut hal,
            id,
            HalCommand::SetEq {
                param,
                value: max + 1,
            },
            AckStatus::InvalidValue,
            ctx,
        );
        id += 1;
    }

    // Switch to non-Bose standard amp -> max_volume=63 (`AMP_MAX_VOLUME_STANDARD`), Bose-only EQ
    // returns Unsupported, and Standard-only `SpeedVolume` (ALC `0..=7`) becomes Verified.
    b.stimulate(CarStimulus::AmpProfile { bose_amp: false });
    let snap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.max_volume == AMP_MAX_VOLUME_STANDARD && !s.has_flag(MzdFlags::BOSE_AMP)
    });
    assert_eq!(snap.max_volume, AMP_MAX_VOLUME_STANDARD, "[{ctx}]");
    assert_eq!(snap.max_volume, 63, "[{ctx}]");

    let (alc_min, alc_max) = AudioEqParam::SpeedVolume.bounds();
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::SpeedVolume,
            value: alc_min,
        },
        AckStatus::Ok,
        ctx,
    );
    id += 1;
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::SpeedVolume,
            value: alc_max,
        },
        AckStatus::Ok,
        ctx,
    );
    id += 1;
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::SpeedVolume,
            value: alc_max + 1,
        },
        AckStatus::InvalidValue,
        ctx,
    );
    id += 1;

    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::Centerpoint,
            value: 1,
        },
        AckStatus::Unsupported,
        ctx,
    );
    id += 1;
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::Audiopilot,
            value: 1,
        },
        AckStatus::Unsupported,
        ctx,
    );
    id += 1;

    // Reverse inhibits SetEq cleanly.
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        &mut hal,
        id,
        HalCommand::SetEq {
            param: AudioEqParam::Bass,
            value: 0,
        },
        AckStatus::InhibitedByReverse,
        ctx,
    );
}

fn scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // Direct percent + out-of-range check
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::SetBrightness { percent: 80 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 80, "[{ctx}]");
    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::SetBrightness { percent: 101 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Canonical Stock 11-step absolute mapping (-5 -> 0%, 0 -> 50%, +5 -> 100%)
    send_cmd_expect(
        &mut hal,
        3,
        HalCommand::SetBrightnessStep { step: -5 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 0, "[{ctx}]");
    send_cmd_expect(
        &mut hal,
        4,
        HalCommand::SetBrightnessStep { step: 5 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");
    send_cmd_expect(
        &mut hal,
        5,
        HalCommand::SetBrightnessStep { step: 6 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Night trim step modifies Night regime independently of Day brightness (100%).
    send_cmd_expect(
        &mut hal,
        6,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Night,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_night_mode(), "[{ctx}]");
    send_cmd_expect(
        &mut hal,
        7,
        HalCommand::SetNightTrimStep { step: -3 },
        AckStatus::Ok,
        ctx,
    );
    assert_eq!(shm.read().backlight_pct, 20, "[{ctx}]");
    send_cmd_expect(
        &mut hal,
        8,
        HalCommand::SetNightTrimStep { step: -6 },
        AckStatus::InvalidValue,
        ctx,
    );

    // Returning to Day restores preserved Day brightness (100%).
    send_cmd_expect(
        &mut hal,
        9,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Day,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(!shm.read().is_night_mode(), "[{ctx}]");
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");

    // Auto night mode tracks vehicle illumination observation.
    send_cmd_expect(
        &mut hal,
        10,
        HalCommand::SetNightMode {
            mode: NightModePolicy::Auto,
        },
        AckStatus::Ok,
        ctx,
    );
    b.stimulate(CarStimulus::Illumination {
        night_mode: true,
        dimmer_level: 3,
    });
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_night_mode());
    b.stimulate(CarStimulus::Illumination {
        night_mode: false,
        dimmer_level: 8,
    });
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_night_mode());

    // #21 no-taste-bounds: arbitrary representable u16 screen-off timeout accepted.
    send_cmd_expect(
        &mut hal,
        11,
        HalCommand::SetScreenOffTimeout {
            seconds: 45,
            wake_for_nav: Some(true),
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        12,
        HalCommand::SetScreenOffTimeout {
            seconds: 0,
            wake_for_nav: None,
        },
        AckStatus::Ok,
        ctx,
    );

    // Wave 22C transient backlight scale (`0x0119`): returns Ok with `persisted = false`, leaves
    // user `backlight_pct` (100%) untouched, emits zero `HalEvent::Display` chatter, clamps
    // out-of-range inputs, and logs compact flight-recorder telemetry.
    let (ack_scale, scale_events) = send_cmd_expect(
        &mut hal,
        13,
        HalCommand::SetBacklightScale {
            scale_pct: 28,
            ramp_ms: 380,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !ack_scale.persisted,
        "[{ctx}] transient backlight scale must never persist"
    );
    assert!(
        !scale_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::Display { .. })),
        "[{ctx}] transient backlight scale must not emit Display event chatter"
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");

    let (ack_clamp, clamp_events) = send_cmd_expect(
        &mut hal,
        14,
        HalCommand::SetBacklightScale {
            scale_pct: 180,
            ramp_ms: 9_000,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(!ack_clamp.persisted, "[{ctx}]");
    assert!(
        !clamp_events
            .iter()
            .any(|ev| matches!(ev, HalEvent::Display { .. })),
        "[{ctx}] clamped backlight scale must not emit Display event chatter"
    );
    assert_eq!(shm.read().backlight_pct, 100, "[{ctx}]");

    let (_ack_rec, pre_ack_events) = send_cmd_expect(
        &mut hal,
        15,
        HalCommand::DumpFlightRecorder,
        AckStatus::Ok,
        ctx,
    );
    let rec: String = pre_ack_events
        .into_iter()
        .filter_map(|ev| match ev {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        rec.contains("scale=28% ramp=380ms"),
        "[{ctx}] missing 28% scale flight-recorder entry:\n{rec}"
    );
    assert!(
        rec.contains("scale=100% ramp=3000ms"),
        "[{ctx}] missing clamped 100%/3000ms flight-recorder entry:\n{rec}"
    );
}

fn scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // Part A: Cooperative CAP_REVERSE_RENDER = 0 Guest yields DRM cleanly without eviction.
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    let snap = shm.read();
    assert!(snap.is_guest_ready(), "[{ctx}]");
    assert_eq!(snap.boot_phase, 2, "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    b.stimulate(CarStimulus::Reverse(true));
    let yield_dl = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(yield_dl, DRM_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] DRM_FAILOVER must wait for CmdDrmYielded or 150 ms deadline"
    );

    send_cmd_expect(&mut guest, 2, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());
    assert!(
        shm.read().is_guest_ready(),
        "[{ctx}] cooperative Guest stays ready"
    );

    // Reverse exits -> DRM_FAILOVER clears and Guest regains display.
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });

    // Part B: Unresponsive CAP_REVERSE_RENDER = 0 Guest times out at 150 ms -> failover + healthy cleared.
    b.stimulate(CarStimulus::Reverse(true));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            ..
        } => Some(()),
        _ => None,
    });
    b.advance_ms(u64::from(DRM_YIELD_TIMEOUT_MS) + 10);
    let evicted = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_drm_failover() && !s.is_guest_ready()
    });
    assert!(evicted.is_drm_failover(), "[{ctx}]");
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");

    // Part C: Respawned Guest connects during Reverse -> CmdClaimDrmMaster clears DRM_FAILOVER
    //         synchronously BEFORE Ack::Ok!
    drop(guest);
    let (mut respawned, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut respawned,
        10,
        HalCommand::ClaimDrmMaster,
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] DRM_FAILOVER must be cleared before ClaimDrmMaster Ack::Ok"
    );

    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());
}

fn scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // 1. Opt-out Guest (`GUEST_CAP_REVERSE_RENDER`) gets full zero-interference control while live
    //    (no EvtYieldDrmMaster, no eviction, no DRM_FAILOVER even after seconds in Reverse).
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );

    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    b.advance_ms(5_000);
    let live = shm.read();
    assert!(live.is_reverse(), "[{ctx}]");
    assert!(live.is_guest_ready(), "[{ctx}] opt-out Guest stays ready");
    assert!(
        !live.is_drm_failover(),
        "[{ctx}] no DRM failover while opt-out Guest is alive"
    );

    // Ensure no EvtYieldDrmMaster was emitted to the opt-out Guest.
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] CAP_REVERSE_RENDER=1 Guest must NOT receive EvtYieldDrmMaster"
        );
    }

    // 2. Guest crashes (closes socket) during Reverse -> healthy & GUEST_READY clear,
    //    but DRM_FAILOVER MUST STAY 0 (true zero interference even across crashes!).
    drop(guest);
    let after_crash = wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_guest_ready());
    assert!(
        !after_crash.is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must NOT arm DRM_FAILOVER on Guest crash"
    );
    assert!(!is_healthy_present(b.run_dir()), "[{ctx}]");
    b.advance_ms(5_000);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must stay DRM_FAILOVER=0 after crash timeout"
    );

    // Toggling Reverse off and back on with 0 Guests connected still preserves opt-out!
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] CAP_REVERSE_RENDER=1 must stay DRM_FAILOVER=0 across Reverse re-entry"
    );

    // 3. Respawned Guest connects during Reverse -> CmdGuestReady(GUEST_CAP_REVERSE_RENDER)
    //    restores GUEST_READY & healthy with zero DRM interference.
    let (mut respawned, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut respawned,
        10,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_guest_ready(), "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");
    assert!(!shm.read().is_drm_failover(), "[{ctx}]");

    // 4. Only explicit CmdGuestReady(caps = 0) re-enables safe-by-default automatic Reverse takeover!
    send_cmd_expect(
        &mut respawned,
        11,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    let dl = recv_event_matching(&mut respawned, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Reverse,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(dl, DRM_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
    send_cmd_expect(
        &mut respawned,
        12,
        HalCommand::DrmYielded,
        AckStatus::Ok,
        ctx,
    );
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());

    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });
}

fn scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER,
        },
        AckStatus::Ok,
        ctx,
    );

    // 1. Reverse power safety (#11 contract): PowerHold(false) and PowerdownReady inhibited in Reverse!
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::PowerHold { hold: false },
        AckStatus::InhibitedByReverse,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::PowerdownReady,
        AckStatus::InhibitedByReverse,
        ctx,
    );
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());

    // 2. Genuine ACC-OFF triggers QUIESCING + EvtShutdownRequested(AccOff, 250 ms).
    b.stimulate(CarStimulus::AccOffGenuine);
    let dl = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::ShutdownRequested {
            reason: ShutdownReason::AccOff,
            deadline_ms,
        } => Some(*deadline_ms),
        _ => None,
    });
    assert_eq!(dl, GUEST_QUIESCE_BUDGET_MS, "[{ctx}]");
    let qsnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_acc_on() && s.has_flag(MzdFlags::QUIESCING)
    });
    assert_eq!(qsnap.power_phase, PowerPhase::Quiescing as u8, "[{ctx}]");

    // 3. Guest flushes and sends CmdPowerdownReady -> Ack::Ok + PoweringDown phase.
    send_cmd_expect(
        &mut guest,
        4,
        HalCommand::PowerdownReady,
        AckStatus::Ok,
        ctx,
    );
    let psnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.power_phase == PowerPhase::PoweringDown as u8
    });
    assert!(!psnap.is_power_hold_active(), "[{ctx}]");

    // 4. ACC returning ON wakes cleanly back to Running.
    b.stimulate(CarStimulus::AccOn);
    let rsnap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_acc_on() && s.power_phase == PowerPhase::Running as u8
    });
    assert!(!rsnap.has_flag(MzdFlags::QUIESCING), "[{ctx}]");
}

fn scenario_tuner_na_bounds_and_seek(b: &mut dyn ConformanceBackend) {
    let ctx = b.name();
    let (mut hal, hello, _) = connect_hal(b.run_dir());
    // The real trace backend has no active tuner. Only the simulator can
    // acknowledge and report a channel without actual TAU readback.
    let supported = hello.has_tuner;
    let valid_status = if supported {
        AckStatus::Ok
    } else {
        AckStatus::DisabledByPolicy
    };

    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 97_500,
        },
        valid_status,
        ctx,
    );
    if supported {
        let freq = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::Tuner {
                band: RadioBand::Fm,
                freq_khz,
                station,
                ..
            } => {
                assert!(
                    station.is_none(),
                    "[{ctx}] direct tune must clear stale RDS"
                );
                Some(*freq_khz)
            }
            _ => None,
        });
        assert_eq!(freq, 97_500, "[{ctx}]");
    }

    // Off-grid NA FM (even 100 kHz) rejected.
    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::TuneRadio {
            band: RadioBand::Fm,
            freq_khz: 97_600,
        },
        AckStatus::InvalidValue,
        ctx,
    );

    // AM valid + invalid + seek up (+10 kHz).
    send_cmd_expect(
        &mut hal,
        3,
        HalCommand::TuneRadio {
            band: RadioBand::Am,
            freq_khz: 1_000,
        },
        valid_status,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        4,
        HalCommand::TuneRadio {
            band: RadioBand::Am,
            freq_khz: 1_005,
        },
        AckStatus::InvalidValue,
        ctx,
    );
    send_cmd_expect(
        &mut hal,
        5,
        HalCommand::SeekRadio { up: true },
        valid_status,
        ctx,
    );
    if supported {
        let sought = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
            HalEvent::Tuner {
                band: RadioBand::Am,
                freq_khz: 1_010,
                ..
            } => Some(1_010u32),
            _ => None,
        });
        assert_eq!(sought, 1_010, "[{ctx}]");
    }
}

fn scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();

    // Primary Guest becomes ready first.
    let (mut guest, _, _) = connect_hal(b.run_dir());
    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    // 1. BT pairing sets BT_PAIRING_ACTIVE and defers Wi-Fi coex priority cleanly.
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::BtStartPairing,
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_bt_pairing_active(), "[{ctx}]");
    send_cmd_expect(
        &mut guest,
        4,
        HalCommand::SetRadioCoex {
            wifi_priority: true,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        5,
        HalCommand::BtCancelPairing,
        AckStatus::Ok,
        ctx,
    );
    assert!(!shm.read().is_bt_pairing_active(), "[{ctx}]");
    while matches!(guest.try_recv(), Ok(Some(_))) {}

    // 2. Secondary diagnostic utility client pulls unicast flight recorder BEFORE Ack::Ok,
    //    Primary Guest receives ZERO flight-recorder frames, and utility disconnect keeps
    //    GUEST_READY + `healthy` intact!
    let (mut diag, _, _) = connect_hal(b.run_dir());
    let (_ack, pre_ack_events) = send_cmd_expect(
        &mut diag,
        9,
        HalCommand::DumpFlightRecorder,
        AckStatus::Ok,
        ctx,
    );
    let log_text: String = pre_ack_events
        .into_iter()
        .filter_map(|ev| match ev {
            HalEvent::FlightRecorder { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        log_text.contains("CmdGuestReady"),
        "[{ctx}] unicast EvtFlightRecorder must arrive BEFORE Ack::Ok (got: {log_text:?})"
    );
    assert_eq!(
        guest.try_recv().unwrap(),
        None,
        "[{ctx}] primary Guest must NOT receive another client's unicast EvtFlightRecorder"
    );

    drop(diag);
    b.advance_ms(20);
    assert!(
        shm.read().is_guest_ready() && is_healthy_present(b.run_dir()),
        "[{ctx}] transient utility client disconnect must NOT clear GUEST_READY or healthy"
    );
}

fn scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // 1. Report GNSS (2026) and RTC (1975-06-15 — proves ZERO opinionated year bounds!)
    //    independently without picking a winner in Layer 1.
    let gnss_in = TimeObservation {
        source: TimeSource::Gnss,
        valid: true,
        observed_mono_ms: 1_234,
        utc_ms: Some(1_765_315_200_000),
        utc_offset_min: None,
        dst_offset_min: None,
        uncertainty_ms: Some(100),
    };
    let rtc_1975 = TimeObservation {
        source: TimeSource::Rtc,
        valid: true,
        observed_mono_ms: 1_250,
        utc_ms: Some(172_065_600_000), // 1975-06-15T12:00:00Z
        utc_offset_min: Some(-360),
        dst_offset_min: Some(60),
        uncertainty_ms: Some(1_000),
    };

    b.stimulate(CarStimulus::TimeObservation(gnss_in));
    let got_gnss = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss => Some(*o),
        _ => None,
    });
    assert_eq!(got_gnss, gnss_in, "[{ctx}]");

    b.stimulate(CarStimulus::TimeObservation(rtc_1975));
    let got_rtc = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Rtc => Some(*o),
        _ => None,
    });
    assert_eq!(got_rtc, rtc_1975, "[{ctx}]");

    // 2. Newly connecting Guest immediately receives replay of BOTH independent sources
    //    preserving original observed_mono_ms!
    let (mut late_cli, _, _) = connect_hal(b.run_dir());
    let mut replayed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && replayed.len() < 2 {
        match late_cli.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::TimeObservation(o)))) => replayed.push(o),
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] late client replay failed: {e}"),
        }
    }
    assert!(
        replayed.contains(&gnss_in) && replayed.contains(&rtc_1975),
        "[{ctx}] late client must replay both GNSS and RTC observations (got: {replayed:?})"
    );

    // 3. Explicit invalidation on GNSS emits valid=false while leaving RTC intact!
    let gnss_lost = TimeObservation::invalid(TimeSource::Gnss, 2_500);
    b.stimulate(CarStimulus::TimeObservation(gnss_lost));
    let got_inv = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss && !o.valid => Some(*o),
        _ => None,
    });
    assert_eq!(got_inv, gnss_lost, "[{ctx}]");
}

fn sample_usb_bundle(sha: &str, name: &str) -> UsbBundleInfo {
    UsbBundleInfo {
        present: true,
        can_install: true,
        has_initramfs: true,
        schema: 1,
        kernel_bytes: 4_194_304,
        initramfs_bytes: 2_097_152,
        total_bytes: 6_291_456,
        name: name.to_string(),
        version: "0.5.0".to_string(),
        board: "mazda-gen1-imx6q".to_string(),
        sha256: sha.to_string(),
        bundle_dir: "/run/mzd/usb-bundle/sda1".to_string(),
    }
}

fn send_raw_legacy_0b_usb_update(cli: &mut HalClient, id: u32) -> HalAck {
    let hdr = MzdHalHdr::new(
        HalOpcode::CmdUsbUpdate as u16,
        HalFlags::CMD | HalFlags::WANT_ACK,
        0,
        id,
        0,
    )
    .to_le_bytes();
    let n = unsafe { libc::send(cli.raw_fd(), hdr.as_ptr().cast(), hdr.len(), 0) };
    assert_eq!(n as usize, hdr.len());
    wait_for_ack(cli, id, Duration::from_secs(2))
}

fn scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let mut inp = InputClient::connect(&endpoint_path(b.run_dir(), INPUT_SOCK_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady { caps: 0 },
        AckStatus::Ok,
        ctx,
    );
    assert!(shm.read().is_guest_ready(), "[{ctx}]");
    assert!(is_healthy_present(b.run_dir()), "[{ctx}]");

    // Part A: Uncooperative default (`GUEST_CAP_BOOT_UI == 0`) Guest ignores BootPrompt past
    // 500 ms -> NON-LETHAL! Guest stays alive, GUEST_READY=1, healthy intact, DRM_FAILOVER=0.
    let bundle_a = sample_usb_bundle(&"a".repeat(64), "Greenlight OS A");
    b.stimulate(CarStimulus::UsbBundle(bundle_a.clone()));

    let mut saw_bundle = false;
    let mut saw_yield = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && (!saw_bundle || !saw_yield) {
        match guest.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::UsbBundleReady(info)))) if info == bundle_a => {
                saw_bundle = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::YieldDrmMaster {
                reason: DrmYieldReason::BootPrompt,
                deadline_ms,
            }))) => {
                assert_eq!(deadline_ms, BOOT_PROMPT_YIELD_TIMEOUT_MS as u16, "[{ctx}]");
                saw_yield = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] recv failed: {e}"),
        }
    }
    assert!(
        saw_bundle && saw_yield,
        "[{ctx}] expected EvtUsbBundleReady + EvtYieldDrmMaster(BootPrompt)"
    );
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] BootPrompt must wait for CmdDrmYielded"
    );

    b.advance_ms(u64::from(BOOT_PROMPT_YIELD_TIMEOUT_MS) + 25);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] uncooperative BootPrompt timeout must NOT take DRM"
    );
    assert!(
        shm.read().is_guest_ready() && is_healthy_present(b.run_dir()),
        "[{ctx}] BootPrompt timeout MUST BE NON-LETHAL (never evict Guest)"
    );
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::GuestHeartbeat { seq: 1 },
        AckStatus::Ok,
        ctx,
    );

    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if !info.present => Some(()),
        _ => None,
    });

    // Part B: Cooperative yield -> DRM_FAILOVER=1 (outside Reverse), non-volume input isolated
    // from Guest while volume knob still works in Layer 1, and FMVSS 111 Reverse preempts cleanly
    // with zero second yield and zero red-light re-pop after Reverse exits.
    let bundle_b = sample_usb_bundle(&"b".repeat(64), "Greenlight OS B");
    b.stimulate(CarStimulus::UsbBundle(bundle_b));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            ..
        } => Some(()),
        _ => None,
    });
    send_cmd_expect(&mut guest, 3, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    let prompt_snap = wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_drm_failover() && !s.is_reverse()
    });
    assert!(prompt_snap.is_guest_ready(), "[{ctx}]");

    // Non-volume Commander/Home input is consumed by hosted prompt (not forwarded to Guest),
    // while Layer-1 volume knob still works!
    let v0 = shm.read().volume;
    b.stimulate(CarStimulus::CommanderRotary(2));
    b.stimulate(CarStimulus::ButtonTap(CarKey::Home));
    b.stimulate(CarStimulus::VolumeKnob(1));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.volume == (v0 + 1).min(AMP_MAX_VOLUME_BOSE)
    });

    // Reverse preempts BootPrompt immediately (no second EvtYieldDrmMaster required!).
    while matches!(guest.try_recv(), Ok(Some(_))) {}
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        s.is_reverse() && s.is_drm_failover()
    });
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] already-yielded Guest must NOT get a second EvtYieldDrmMaster on Reverse preemption"
        );
    }

    // Reverse exits -> returns cleanly to Guest with NO re-pop of the preempted BootPrompt.
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| {
        !s.is_reverse() && !s.is_drm_failover()
    });
    b.advance_ms(50);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] preempted BootPrompt must stay dismissed until USB re-insert"
    );

    // Emit sentinel Commander rotary after prompt exited -> verify NONE of the input sent during
    // BootPrompt leaked onto input.sock!
    b.stimulate(CarStimulus::CommanderRotary(3));
    let rx_inputs = drain_input_until(&mut inp, Duration::from_secs(1), |ev| {
        ev.kind == InputKind::Rotary as u8 && ev.code == RotaryId::Commander as u8 && ev.x == 3
    });
    assert_eq!(
        rx_inputs.len(),
        1,
        "[{ctx}] non-volume input during BootPrompt MUST NOT leak to input.sock: {rx_inputs:?}"
    );

    // Part C: USB unplug and vehicle motion both preempt an active BootPrompt immediately.
    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    let bundle_c = sample_usb_bundle(&"c".repeat(64), "Greenlight OS C");
    b.stimulate(CarStimulus::UsbBundle(bundle_c));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            ..
        } => Some(()),
        _ => None,
    });
    send_cmd_expect(&mut guest, 4, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());

    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_drm_failover());

    let bundle_d = sample_usb_bundle(&"d".repeat(64), "Greenlight OS D");
    b.stimulate(CarStimulus::UsbBundle(bundle_d));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::BootPrompt,
            ..
        } => Some(()),
        _ => None,
    });
    send_cmd_expect(&mut guest, 5, HalCommand::DrmYielded, AckStatus::Ok, ctx);
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_drm_failover());

    // Motion preempts immediately and stopping at a red light does not re-pop.
    b.stimulate(CarStimulus::WheelSpeed(150));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_drm_failover());
    b.stimulate(CarStimulus::WheelSpeed(0));
    b.advance_ms(50);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] stopping after motion preemption must not re-pop dismissed BootPrompt"
    );
}

fn scenario_usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes(
    b: &mut dyn ConformanceBackend,
) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut guest, _, _) = connect_hal(b.run_dir());

    send_cmd_expect(
        &mut guest,
        1,
        HalCommand::GuestReady {
            caps: GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );

    // Without a verified USB bundle, CmdUsbUpdate rejects fail-closed with BadRequest.
    send_cmd_expect(
        &mut guest,
        2,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BadRequest,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        3,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::BadRequest,
        ctx,
    );

    // Insert verified USB bundle -> opt-out Guest receives EvtUsbBundleReady + Lifecycle
    // with ZERO EvtYieldDrmMaster and ZERO DRM_FAILOVER!
    let bundle = sample_usb_bundle(&"e".repeat(64), "Custom OS 1.0");
    b.stimulate(CarStimulus::UsbBundle(bundle.clone()));
    let got_bundle = recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
        _ => None,
    });
    assert_eq!(got_bundle, bundle, "[{ctx}]");

    b.advance_ms(1_000);
    assert!(
        !shm.read().is_drm_failover(),
        "[{ctx}] GUEST_CAP_BOOT_UI=1 must have zero DRM interference"
    );
    while let Ok(Some(frame)) = guest.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::YieldDrmMaster { .. })),
            "[{ctx}] GUEST_CAP_BOOT_UI=1 must NOT receive EvtYieldDrmMaster"
        );
    }

    // Newly connecting client receives EvtUsbBundleReady replay on connect!
    let (mut late_cli, _, initial) = connect_hal(b.run_dir());
    let mut replayed = initial.iter().find_map(|ev| match ev {
        HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
        _ => None,
    });
    if replayed.is_none() {
        replayed = Some(recv_event_matching(
            &mut late_cli,
            Duration::from_secs(1),
            |ev| match ev {
                HalEvent::UsbBundleReady(info) if info.present => Some(info.clone()),
                _ => None,
            },
        ));
    }
    assert_eq!(replayed.as_ref(), Some(&bundle), "[{ctx}]");
    drop(late_cli);

    // Parked + healthy battery: Try, Install, and legacy 0-byte CmdUsbUpdate all succeed.
    send_cmd_expect(
        &mut guest,
        4,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::Ok,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        5,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::Ok,
        ctx,
    );
    let legacy_ack = send_raw_legacy_0b_usb_update(&mut guest, 6);
    assert_eq!(
        legacy_ack.status,
        AckStatus::Ok,
        "[{ctx}] legacy 0-byte CmdUsbUpdate must default to Install and succeed when parked"
    );

    // Motion interlock blocks BOTH Try and Install!
    b.stimulate(CarStimulus::WheelSpeed(200));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.speed_kph_x10 == 200);
    send_cmd_expect(
        &mut guest,
        7,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );
    send_cmd_expect(
        &mut guest,
        8,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Reverse interlock blocks Try cleanly even when speed is 0.
    b.stimulate(CarStimulus::WheelSpeed(0));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.speed_kph_x10 == 0);
    b.stimulate(CarStimulus::Reverse(true));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| s.is_reverse());
    send_cmd_expect(
        &mut guest,
        9,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BlockedByInterlock,
        ctx,
    );
    b.stimulate(CarStimulus::Reverse(false));
    wait_shm_predicate(&shm, Duration::from_secs(1), |s| !s.is_reverse());

    // After USB removal, CmdUsbUpdate returns BadRequest again.
    b.stimulate(CarStimulus::UsbBundle(UsbBundleInfo::absent()));
    recv_event_matching(&mut guest, Duration::from_secs(1), |ev| match ev {
        HalEvent::UsbBundleReady(info) if !info.present => Some(()),
        _ => None,
    });
    send_cmd_expect(
        &mut guest,
        10,
        HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Try,
        },
        AckStatus::BadRequest,
        ctx,
    );
}

// ── Test Macro: Run Every Conformance Scenario Against BOTH Real `mzdd` & `mzd-vm` ───────────

macro_rules! conformance_test {
    ($name:ident, $scenario:ident) => {
        mod $name {
            use super::*;

            #[test]
            fn against_real_mzdd_trace_driven() {
                let mut backend = RealMzddBackend::start();
                $scenario(&mut backend);
            }

            #[test]
            fn against_mzd_vm_api_mock() {
                let mut backend = MzdVmBackend::start();
                $scenario(&mut backend);
            }
        }
    };
}

conformance_test!(
    connect_burst_hello_capabilities_and_unknown_opcode,
    scenario_connect_burst_hello_capabilities_and_unknown_opcode
);
conformance_test!(
    volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input,
    scenario_volume_up_3_via_knob_updates_shm_and_volume_ui_without_raw_input
);
conformance_test!(
    swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input,
    scenario_swc_volume_and_music_only_mute_preserve_nav_latch_without_raw_input
);
conformance_test!(
    audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit,
    scenario_audio_eq_canonical_ranges_bose_gating_and_reverse_inhibit
);
conformance_test!(
    display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout,
    scenario_display_brightness_steps_night_trim_auto_mode_and_unbounded_timeout
);
conformance_test!(
    reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout,
    scenario_reverse_drm_handover_default_guest_cooperative_yield_and_150ms_timeout
);
conformance_test!(
    reverse_drm_opt_out_zero_interference_across_crash_and_re_enable,
    scenario_reverse_drm_opt_out_zero_interference_across_crash_and_re_enable
);
conformance_test!(
    acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit,
    scenario_acc_off_shutdown_request_powerdown_ready_and_reverse_power_inhibit
);
conformance_test!(tuner_na_bounds_and_seek, scenario_tuner_na_bounds_and_seek);
conformance_test!(
    bluetooth_pairing_coex_override_and_unicast_flight_recorder,
    scenario_bluetooth_pairing_coex_override_and_unicast_flight_recorder
);
conformance_test!(
    time_observations_multi_source_replay_invalidation_and_1975_bounds,
    scenario_time_observations_multi_source_replay_invalidation_and_1975_bounds
);
conformance_test!(
    usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption,
    scenario_usb_bundle_default_non_lethal_yield_cooperative_prompt_and_preemption
);
conformance_test!(
    usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes,
    scenario_usb_bundle_opt_out_guest_cap_boot_ui_zero_interference_and_update_modes
);

/// Scenario 11: Additive `EvtPowertrain` (`0x0016`) incremental merge across all 5 Tier-1 sources,
/// `steering_deg_x10` propagation to `state.shm` + `EvtVehicle`, and initial-connect replay.
fn scenario_powertrain_telemetry_merge_replay_and_steering_angle<B: ConformanceBackend>(b: &mut B) {
    let ctx = b.name();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, init) = connect_hal(b.run_dir());

    // Before any powertrain frame arrives, connect burst omits EvtPowertrain.
    assert!(
        !init.iter().any(|e| matches!(e, HalEvent::Powertrain(_))),
        "[{ctx}] fresh backend should not replay empty EvtPowertrain"
    );

    // 1. PCM throttle frame (0x015B): 25.06 km/h, 1478 RPM, pedal=145.
    b.stimulate(CarStimulus::PowertrainThrottle {
        pcm_speed_kph_x100: 2_506,
        rpm: 1_478,
        accel_pedal_raw: 145,
    });
    let pt1 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.engine_rpm == Some(1_478) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt1.pcm_speed_kph_x100, Some(2_506));
    assert_eq!(pt1.accel_pedal_raw, Some(145));
    assert_eq!(pt1.coolant_temp_c, None);

    // 2. Coolant + baro (0x0107), odometer + ambient (0x0123 0xC001), CAN battery (0x0123 0xC000), fuel (0x011B).
    b.stimulate(CarStimulus::PowertrainCoolantBaro {
        coolant_temp_c: 85,
        baro_kpa: 98,
    });
    b.stimulate(CarStimulus::PowertrainOdometerAmbient {
        odometer_km: 123_456,
        ambient_temp_c: -2,
    });
    b.stimulate(CarStimulus::PowertrainCanBatteryMv(14_500));
    b.stimulate(CarStimulus::PowertrainFuelLevel(60));

    let pt2 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.fuel_level_raw == Some(60) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt2.engine_rpm, Some(1_478));
    assert_eq!(pt2.coolant_temp_c, Some(85));
    assert_eq!(pt2.baro_kpa, Some(98));
    assert_eq!(pt2.odometer_km, Some(123_456));
    assert_eq!(pt2.ambient_temp_c, Some(-2));
    assert_eq!(pt2.can_battery_mv, Some(14_500));

    // 3. EPAS frame without bit 0 angle (`mask=0x7E` with bleed) updates torque/power, preserves steering=0.
    b.stimulate(CarStimulus::PowertrainEpas {
        steering_deg_x10: None,
        assist_power: 10,
        steering_torque: -34,
    });
    let pt3 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.steering_torque == Some(-34) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt3.epas_assist_power, Some(10));
    assert_eq!(shm.read().steering_deg_x10, 0);

    // 4. EPAS frame with valid steering angle (-24.5 deg) updates state.shm + EvtVehicle + EvtPowertrain.
    b.stimulate(CarStimulus::PowertrainEpas {
        steering_deg_x10: Some(-245),
        assist_power: 6,
        steering_torque: 32,
    });
    let pt4 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::Powertrain(pt) if pt.steering_torque == Some(32) => Some(*pt),
        _ => None,
    });
    assert_eq!(pt4.epas_assist_power, Some(6));
    assert_eq!(shm.read().steering_deg_x10, -245);

    // 5. Newly connecting client receives full merged EvtPowertrain snapshot in connect burst.
    let (mut cli2, _, init2) = connect_hal(b.run_dir());
    let replayed = init2
        .iter()
        .find_map(|ev| match ev {
            HalEvent::Powertrain(pt) => Some(*pt),
            _ => None,
        })
        .or_else(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(HalFrame::Event(HalEvent::Powertrain(pt)))) = cli2.try_recv() {
                    return Some(pt);
                }
                thread::sleep(Duration::from_millis(2));
            }
            None
        })
        .unwrap_or_else(|| panic!("[{ctx}] late-connecting client missed EvtPowertrain replay"));
    assert_eq!(replayed, pt4);
}

conformance_test!(
    powertrain_telemetry_merge_replay_and_steering_angle,
    scenario_powertrain_telemetry_merge_replay_and_steering_angle
);

/// Scenario 14: Additive extended telemetry (`EvtKeylessAndDriver` `0x0019`,
/// `EvtBodyLightingWipers` `0x001A`, `EvtSafetyAndAdas` `0x001B`) strictly gated on
/// `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in clients receive
/// live updates AND latched connect snapshots on `CmdGuestReady`.
fn scenario_extended_keyless_body_safety_gating_and_latched_replay<B: ConformanceBackend>(
    b: &mut B,
) {
    let ctx = b.name();

    // 1. Legacy client (no GUEST_CAP_EXTENDED_TELEMETRY) connects and sends CmdGuestReady(0x0003).
    let (mut legacy, _, legacy_init) = connect_hal(b.run_dir());
    assert!(
        !legacy_init.iter().any(|e| matches!(
            e,
            HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
                | HalEvent::VehicleClock(_)
        )),
        "[{ctx}] connect burst must never include 0x0019..=0x001B or 0x0025"
    );
    let (_ack_leg, leg_events) = send_cmd_expect(
        &mut legacy,
        101,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !leg_events.iter().any(|e| matches!(
            e,
            HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
                | HalEvent::VehicleClock(_)
        )),
        "[{ctx}] legacy CmdGuestReady must never receive 0x0019..=0x001B or 0x0025"
    );

    // 2. Opted-in client declares GUEST_CAP_EXTENDED_TELEMETRY.
    let (mut opt_in, _, opt_init) = connect_hal(b.run_dir());
    assert!(
        !opt_init.iter().any(|e| matches!(
            e,
            HalEvent::KeylessAndDriver(_)
                | HalEvent::BodyLightingWipers(_)
                | HalEvent::SafetyAndAdas(_)
                | HalEvent::VehicleClock(_)
        )),
        "[{ctx}] pre-opt-in connect burst must never include 0x0019..=0x001B or 0x0025"
    );
    let _ = send_cmd_expect(
        &mut opt_in,
        102,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}
    while matches!(legacy.try_recv(), Ok(Some(_))) {}

    // 3. Stimulate Keyless, Body, and Safety transitions -> opted-in receives all 3 live!
    b.stimulate(CarStimulus::KeylessStartGreen { driver_id: 2 });
    let got_k = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::KeylessAndDriver(k) if k.driver_id() == Some(2) && k.is_key_green() => Some(*k),
        _ => None,
    });
    assert_eq!(got_k.driver_id(), Some(2), "[{ctx}]");

    b.stimulate(CarStimulus::BodyPassengerDoorHighBeamStop);
    let got_b = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::BodyLightingWipers(bv)
            if bv.passenger_door_ajar() && bv.is_high_beam() && bv.is_brake_lamp_on() =>
        {
            Some(*bv)
        }
        _ => None,
    });
    assert!(got_b.any_door_ajar(), "[{ctx}]");

    b.stimulate(CarStimulus::SafetyBuckledBsmLeftTpms);
    let got_s = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::SafetyAndAdas(sv)
            if sv.driver_seatbelt_buckled() == Some(true)
                && sv.is_bsm_left_alert()
                && sv.is_tpms_warning() =>
        {
            Some(*sv)
        }
        _ => None,
    });
    assert!(got_s.is_tpms_warning(), "[{ctx}]");

    b.stimulate(CarStimulus::VehicleClock {
        global_real_time_ds: 0xc060_bc9f,
        ig_on_timer_s: 342,
        power_mode_raw: 7,
    });
    let got_vc = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleClock(vc)
            if vc.global_real_time_ds() == Some(0xc060_bc9f)
                && vc.ig_on_timer_s() == Some(342)
                && vc.power_mode_raw() == Some(7) =>
        {
            Some(*vc)
        }
        _ => None,
    });
    // Offline Guest-side GlobalRealTimeAnchor reconstruction works identically on both backends!
    let anchor =
        mzd_protocol::time_helper::GlobalRealTimeAnchor::new(1_775_835_045_000, 0xc060_bc3b)
            .expect("valid anchor");
    let obs = anchor
        .reconstruct_time_observation(&got_vc, 250)
        .expect("reconstruct VehicleBus UTC");
    assert_eq!(obs.source, TimeSource::VehicleBus, "[{ctx}]");
    assert_eq!(obs.utc_ms, Some(1_775_835_055_000), "[{ctx}]");

    // Verify legacy client received ZERO extended telemetry events (0x0019..=0x001B, 0x0025)!
    thread::sleep(Duration::from_millis(30));
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(
            !matches!(
                frame,
                HalFrame::Event(
                    HalEvent::KeylessAndDriver(_)
                        | HalEvent::BodyLightingWipers(_)
                        | HalEvent::SafetyAndAdas(_)
                        | HalEvent::VehicleClock(_)
                )
            ),
            "[{ctx}] legacy client must NEVER receive 0x0019..=0x001B or 0x0025: {frame:?}"
        );
    }

    // 4. Late-connecting opted-in client receives all 4 latched snapshots on CmdGuestReady!
    let (mut late, _, _) = connect_hal(b.run_dir());
    late.send_cmd(
        103,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let (mut saw_k, mut saw_b, mut saw_s, mut saw_vc, mut saw_ack) =
        (false, false, false, false, false);
    while Instant::now() < deadline && !(saw_k && saw_b && saw_s && saw_vc && saw_ack) {
        match late.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::KeylessAndDriver(k)))) => {
                assert!(!saw_ack, "[{ctx}] Keyless replay must precede Ack::Ok");
                assert_eq!(k.driver_id(), Some(2), "[{ctx}]");
                assert!(k.is_key_green(), "[{ctx}]");
                saw_k = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::BodyLightingWipers(bv)))) => {
                assert!(!saw_ack, "[{ctx}] Body replay must precede Ack::Ok");
                assert!(bv.passenger_door_ajar(), "[{ctx}]");
                assert!(bv.is_high_beam(), "[{ctx}]");
                assert!(bv.is_brake_lamp_on(), "[{ctx}]");
                saw_b = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::SafetyAndAdas(sv)))) => {
                assert!(!saw_ack, "[{ctx}] Safety replay must precede Ack::Ok");
                assert_eq!(sv.driver_seatbelt_buckled(), Some(true), "[{ctx}]");
                assert!(sv.is_bsm_left_alert(), "[{ctx}]");
                assert!(sv.is_tpms_warning(), "[{ctx}]");
                saw_s = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::VehicleClock(vc)))) => {
                assert!(!saw_ack, "[{ctx}] VehicleClock replay must precede Ack::Ok");
                assert_eq!(vc.global_real_time_ds(), Some(0xc060_bc9f), "[{ctx}]");
                assert_eq!(vc.ig_on_timer_s(), Some(342), "[{ctx}]");
                assert_eq!(vc.power_mode_raw(), Some(7), "[{ctx}]");
                saw_vc = true;
            }
            Ok(Some(HalFrame::Ack { id: 103, ack })) => {
                assert_eq!(ack.status, AckStatus::Ok, "[{ctx}]");
                saw_ack = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] late opt-in recv failed: {e}"),
        }
    }
    assert!(
        saw_k && saw_b && saw_s && saw_vc && saw_ack,
        "[{ctx}] late opted-in client missing latched replay: k={saw_k} b={saw_b} s={saw_s} vc={saw_vc} ack={saw_ack}"
    );
}

conformance_test!(
    extended_keyless_body_safety_gating_and_latched_replay,
    scenario_extended_keyless_body_safety_gating_and_latched_replay
);

/// Scenario 15: Additive Tier-2 extended telemetry (`EvtVehicleCapabilities` `0x0018`,
/// `EvtParkingSensors` `0x001C`, `EvtVehicleDynamics` `0x001D`) strictly gated on
/// `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in clients receive
/// live calibrated parity (zone reordering, factory IMU/brake scaling, as-built blocks) AND
/// latched pre-`Ack::Ok` replay on `CmdGuestReady`.
fn scenario_extended_capabilities_parking_dynamics_gating_and_replay<B: ConformanceBackend>(
    b: &mut B,
) {
    let ctx = b.name();

    // 1. Legacy client (no GUEST_CAP_EXTENDED_TELEMETRY) must never receive 0x0018 / 0x001C / 0x001D.
    let (mut legacy, _, legacy_init) = connect_hal(b.run_dir());
    assert!(
        !legacy_init.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(_)
                | HalEvent::ParkingSensors(_)
                | HalEvent::VehicleDynamics(_)
        )),
        "[{ctx}] connect burst must never include 0x0018 / 0x001C / 0x001D"
    );
    let (_ack_leg, leg_events) = send_cmd_expect(
        &mut legacy,
        201,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !leg_events.iter().any(|e| matches!(
            e,
            HalEvent::VehicleCapabilities(_)
                | HalEvent::ParkingSensors(_)
                | HalEvent::VehicleDynamics(_)
        )),
        "[{ctx}] legacy CmdGuestReady must never receive 0x0018 / 0x001C / 0x001D"
    );

    // 2. Opted-in client declares GUEST_CAP_EXTENDED_TELEMETRY.
    let (mut opt_in, _, _) = connect_hal(b.run_dir());
    let _ = send_cmd_expect(
        &mut opt_in,
        202,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}
    while matches!(legacy.try_recv(), Ok(Some(_))) {}

    // 3. Stimulate VehicleCapabilities, ParkingSensors, and VehicleDynamics -> opted-in receives all 3 live!
    b.stimulate(CarStimulus::VehicleCapabilitiesTrim);
    let got_cap = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleCapabilities(c)
            if c.has_bose_amp() == Some(true)
                && c.has_bsm() == Some(true)
                && c.has_ieloop() == Some(true)
                && c.has_hud_active() == Some(true)
                && c.is_lhd() == Some(true)
                && c.tire_circumference_mm() == Some(1981)
                && c.has_feature(VEH_CAP_FEAT_AUTO_LIGHT_OFF) =>
        {
            Some(*c)
        }
        _ => None,
    });
    assert_eq!(got_cap.brand, 0x07, "[{ctx}]");
    assert_eq!(got_cap.vehicle_type, 0x0036, "[{ctx}]");
    assert_eq!(got_cap.gearbox_type, 0x02, "[{ctx}]");

    b.stimulate(CarStimulus::ParkingSensorsZoneAlert);
    let got_park = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::ParkingSensors(p)
            if p.has_sonar()
                && p.has_view()
                && p.is_active()
                && p.is_display_requested()
                && p.zones == [1, 2, 3, 4, 5, 6]
                && p.view_system_status == 4
                && p.camera_view_status == 5 =>
        {
            Some(*p)
        }
        _ => None,
    });
    assert_eq!(got_park.front_zones(), Some([1, 2, 3]), "[{ctx}]");
    assert_eq!(got_park.rear_zones(), Some([4, 5, 6]), "[{ctx}]");

    b.stimulate(CarStimulus::VehicleDynamicsTurnAndBrake);
    let got_dyn = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleDynamics(d)
            if d.yaw_rate_deg_s_x10() == Some(-6)
                && d.long_accel_cm_s2() == Some(-45)
                && d.brake_pressure_kpa() == Some(-19)
                && d.lat_accel_cm_s2() == Some(-82) =>
        {
            Some(*d)
        }
        _ => None,
    });
    assert_eq!(got_dyn.yaw_sample_count, 5, "[{ctx}]");
    assert_eq!(got_dyn.brake_pressure_raw, 152, "[{ctx}]");

    // Verify legacy client received ZERO 0x0018 / 0x001C / 0x001D events!
    thread::sleep(Duration::from_millis(30));
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(
            !matches!(
                frame,
                HalFrame::Event(
                    HalEvent::VehicleCapabilities(_)
                        | HalEvent::ParkingSensors(_)
                        | HalEvent::VehicleDynamics(_)
                )
            ),
            "[{ctx}] legacy client must NEVER receive 0x0018 / 0x001C / 0x001D: {frame:?}"
        );
    }

    // 4. Late-connecting opted-in client receives all 3 latched snapshots strictly BEFORE Ack::Ok!
    let (mut late, _, _) = connect_hal(b.run_dir());
    late.send_cmd(
        203,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let (mut saw_cap, mut saw_park, mut saw_dyn, mut saw_ack) = (false, false, false, false);
    while Instant::now() < deadline && !(saw_cap && saw_park && saw_dyn && saw_ack) {
        match late.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::VehicleCapabilities(c)))) => {
                assert!(
                    !saw_ack,
                    "[{ctx}] VehicleCapabilities replay must precede Ack::Ok"
                );
                assert_eq!(c.tire_circumference_mm(), Some(1981), "[{ctx}]");
                assert_eq!(c.has_bose_amp(), Some(true), "[{ctx}]");
                saw_cap = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::ParkingSensors(p)))) => {
                assert!(
                    !saw_ack,
                    "[{ctx}] ParkingSensors replay must precede Ack::Ok"
                );
                assert_eq!(p.zones, [1, 2, 3, 4, 5, 6], "[{ctx}]");
                assert_eq!(p.camera_view_status, 5, "[{ctx}]");
                saw_park = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::VehicleDynamics(d)))) => {
                assert!(
                    !saw_ack,
                    "[{ctx}] VehicleDynamics replay must precede Ack::Ok"
                );
                assert_eq!(d.yaw_rate_deg_s_x10(), Some(-6), "[{ctx}]");
                assert_eq!(d.lat_accel_cm_s2(), Some(-82), "[{ctx}]");
                saw_dyn = true;
            }
            Ok(Some(HalFrame::Ack { id: 203, ack })) => {
                assert_eq!(ack.status, AckStatus::Ok, "[{ctx}]");
                saw_ack = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] late opt-in recv failed: {e}"),
        }
    }
    assert!(
        saw_cap && saw_park && saw_dyn && saw_ack,
        "[{ctx}] late opted-in client missing latched replay: cap={saw_cap} park={saw_park} dyn={saw_dyn} ack={saw_ack}"
    );
}

conformance_test!(
    extended_capabilities_parking_dynamics_gating_and_replay,
    scenario_extended_capabilities_parking_dynamics_gating_and_replay
);

/// Scenario 16: Additive read-only `EvtHudStatus` (`0x0020`) and `EvtVehicleWarnings` (`0x0022`)
/// strictly gated on `GUEST_CAP_EXTENDED_TELEMETRY`: legacy clients never receive them; opted-in
/// clients receive live HUD type/TSR/owner transitions + 5-source warning aggregation (with cold
/// blue coolant distinct from overheat) AND latched pre-`Ack::Ok` replay on `CmdGuestReady`.
fn scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay<B: ConformanceBackend>(
    b: &mut B,
) {
    let ctx = b.name();

    // 1. Legacy client (no GUEST_CAP_EXTENDED_TELEMETRY) must never receive 0x0020 or 0x0022.
    let (mut legacy, _, legacy_init) = connect_hal(b.run_dir());
    assert!(
        !legacy_init
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(_) | HalEvent::VehicleWarnings(_))),
        "[{ctx}] connect burst must never include 0x0020 / 0x0022"
    );
    let (_ack_leg, leg_events) = send_cmd_expect(
        &mut legacy,
        211,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI,
        },
        AckStatus::Ok,
        ctx,
    );
    assert!(
        !leg_events
            .iter()
            .any(|e| matches!(e, HalEvent::HudStatus(_) | HalEvent::VehicleWarnings(_))),
        "[{ctx}] legacy CmdGuestReady must never receive 0x0020 / 0x0022"
    );

    // 2. Opted-in client declares GUEST_CAP_EXTENDED_TELEMETRY.
    let (mut opt_in, _, _) = connect_hal(b.run_dir());
    let _ = send_cmd_expect(
        &mut opt_in,
        212,
        HalCommand::GuestReady {
            caps: GUEST_CAP_REVERSE_RENDER | GUEST_CAP_BOOT_UI | GUEST_CAP_EXTENDED_TELEMETRY,
        },
        AckStatus::Ok,
        ctx,
    );
    while matches!(opt_in.try_recv(), Ok(Some(_))) {}
    while matches!(legacy.try_recv(), Ok(Some(_))) {}

    // 3. Stimulate EvtHudStatus (0x0124 + 0x0134 + 0x014F) + HUD owner lifecycle!
    b.stimulate(CarStimulus::HudStatusAndTsr);
    let got_hud = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h)
            if h.is_equipped() == Some(true)
                && h.is_active() == Some(true)
                && h.hud_type() == Some(HUD_TYPE_COLOR_COMBINER)
                && h.tsr() == Some((2, 1))
                && h.owner == HUD_OWNER_NONE =>
        {
            Some(*h)
        }
        _ => None,
    });
    assert_eq!(got_hud.guidance_owner(), None, "[{ctx}]");

    let _ = send_cmd_expect(
        &mut opt_in,
        213,
        HalCommand::SetHudNav {
            source: HudGuidanceSource::Carplay,
            maneuver: "Left".into(),
            distance_m: 150,
            road: Some("Main St".into()),
            speed_limit_kph: None,
        },
        AckStatus::Ok,
        ctx,
    );
    let _ = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h) if h.guidance_owner() == Some(HudGuidanceSource::Carplay) => {
            Some(*h)
        }
        _ => None,
    });
    let _ = send_cmd_expect(
        &mut opt_in,
        214,
        HalCommand::ClearHud {
            source: HudGuidanceSource::Carplay,
        },
        AckStatus::Ok,
        ctx,
    );
    let _ = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::HudStatus(h) if h.owner == HUD_OWNER_NONE => Some(*h),
        _ => None,
    });

    // 4. Stimulate EvtVehicleWarnings across all 5 VIP sources!
    let expected_bits =
        WARN_MIL | WARN_BMS | WARN_LOW_FUEL | WARN_TPMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV;
    let all_srcs = WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;
    b.stimulate(CarStimulus::VehicleWarningsMultiSource);
    let got_warn = recv_event_matching(&mut opt_in, Duration::from_secs(1), |ev| match ev {
        HalEvent::VehicleWarnings(w)
            if w.valid_mask == all_srcs
                && w.active_warning_bits() == expected_bits
                && w.is_coolant_cold()
                && !w.is_coolant_overheat()
                && w.tpms_state_raw == 2
                && w.epb_disp_raw == 1 =>
        {
            Some(*w)
        }
        _ => None,
    });
    assert_eq!(got_warn.active_warning_count(), 6, "[{ctx}]");

    // Verify legacy client received ZERO 0x0020 or 0x0022 events!
    thread::sleep(Duration::from_millis(30));
    while let Ok(Some(frame)) = legacy.try_recv() {
        assert!(
            !matches!(
                frame,
                HalFrame::Event(HalEvent::HudStatus(_) | HalEvent::VehicleWarnings(_))
            ),
            "[{ctx}] legacy client must NEVER receive 0x0020 / 0x0022: {frame:?}"
        );
    }

    // 5. Late-connecting opted-in client receives BOTH latched snapshots strictly BEFORE Ack::Ok!
    let (mut late, _, _) = connect_hal(b.run_dir());
    late.send_cmd(
        215,
        true,
        HalCommand::GuestReady {
            caps: GUEST_CAP_EXTENDED_TELEMETRY,
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let (mut saw_hud, mut saw_warn, mut saw_ack) = (false, false, false);
    while Instant::now() < deadline && !(saw_hud && saw_warn && saw_ack) {
        match late.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::HudStatus(h)))) => {
                assert!(!saw_ack, "[{ctx}] HudStatus replay must precede Ack::Ok");
                assert_eq!(h.hud_type(), Some(HUD_TYPE_COLOR_COMBINER), "[{ctx}]");
                assert_eq!(h.tsr(), Some((2, 1)), "[{ctx}]");
                assert_eq!(h.owner, HUD_OWNER_NONE, "[{ctx}]");
                saw_hud = true;
            }
            Ok(Some(HalFrame::Event(HalEvent::VehicleWarnings(w)))) => {
                assert!(
                    !saw_ack,
                    "[{ctx}] VehicleWarnings replay must precede Ack::Ok"
                );
                assert_eq!(w.active_warning_bits(), expected_bits, "[{ctx}]");
                assert!(w.is_coolant_cold(), "[{ctx}]");
                saw_warn = true;
            }
            Ok(Some(HalFrame::Ack { id: 215, ack })) => {
                assert_eq!(ack.status, AckStatus::Ok, "[{ctx}]");
                saw_ack = true;
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(2)),
            Err(e) => panic!("[{ctx}] late opt-in recv failed: {e}"),
        }
    }
    assert!(
        saw_hud && saw_warn && saw_ack,
        "[{ctx}] late opted-in client missing latched replay: hud={saw_hud} warn={saw_warn} ack={saw_ack}"
    );
}

conformance_test!(
    extended_hud_status_and_vehicle_warnings_gating_and_replay,
    scenario_extended_hud_status_and_vehicle_warnings_gating_and_replay
);

/// Scenario 12: Additive `CmdEnterBootMenu` (`0x0169`) fails closed when moving or in Reverse and
/// succeeds cleanly when parked with ACC ON.
fn scenario_enter_boot_menu_interlock_and_parked_handover<B: ConformanceBackend>(b: &mut B) {
    let ctx = b.name();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // Moving -> blocked by interlock.
    b.stimulate(CarStimulus::WheelSpeed(150));
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::EnterBootMenu,
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Stopped but in Reverse -> blocked by interlock.
    b.stimulate(CarStimulus::WheelSpeed(0));
    b.stimulate(CarStimulus::Reverse(true));
    send_cmd_expect(
        &mut hal,
        2,
        HalCommand::EnterBootMenu,
        AckStatus::BlockedByInterlock,
        ctx,
    );

    // Parked & non-Reverse -> accepted cleanly.
    b.stimulate(CarStimulus::Reverse(false));
    send_cmd_expect(&mut hal, 3, HalCommand::EnterBootMenu, AckStatus::Ok, ctx);
}

conformance_test!(
    enter_boot_menu_interlock_and_parked_handover,
    scenario_enter_boot_menu_interlock_and_parked_handover
);

/// Scenario 13: Additive `EvtGnssFix` (`0x0017`) + verified `TLV_NMEA_SENTENCE` (`0x0019`)
/// delivery and late-connecting client snapshot replay across both `mzdd` and `mzd-vm`.
fn scenario_gnss_fix_event_nmea_tlvs_and_connect_replay<B: ConformanceBackend>(b: &mut B) {
    let ctx = b.name();
    let (mut hal, _, init) = connect_hal(b.run_dir());

    // Fresh backend without any GNSS epoch omits EvtGnssFix from connect burst.
    assert!(
        !init.iter().any(|e| matches!(e, HalEvent::GnssFix(_))),
        "[{ctx}] fresh backend should not replay empty EvtGnssFix"
    );

    let gga_body = "GPGGA,123519.000,4304.3800,N,08924.0700,W,1,08,0.9,265.4,M,-34.2,M,,";
    let gga_csum = gga_body.bytes().fold(0u8, |acc, c| acc ^ c);
    let gga = format!("${gga_body}*{gga_csum:02X}");

    let rmc_body = "GPRMC,123519.000,A,4304.3800,N,08924.0700,W,12.5,180.5,100426,,,A";
    let rmc_csum = rmc_body.bytes().fold(0u8, |acc, c| acc ^ c);
    let rmc = format!("${rmc_body}*{rmc_csum:02X}");

    let sample = GnssFixObservation {
        fix_quality: GnssFixQuality::Gps,
        satellites: 8,
        hdop_e2: Some(90),
        lat_e7: Some(430_730_000),
        lon_e7: Some(-894_011_667),
        alt_mm: Some(265_400),
        geoid_sep_mm: Some(-34_200),
        speed_cm_s: Some(643),
        heading_mdeg: Some(180_500),
        utc_ms: civil_to_utc_ms(2026, 4, 10, 12, 35, 19, 0),
        observed_mono_ms: 1_234,
        nmea_sentences: vec![gga.clone(), rmc.clone()],
    };

    b.stimulate(CarStimulus::GnssFix(sample.clone()));
    let got = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::GnssFix(fix) if fix.fix_quality == GnssFixQuality::Gps => Some(fix.clone()),
        _ => None,
    });
    assert_eq!(got.satellites, 8, "[{ctx}]");
    assert_eq!(got.lat_e7, sample.lat_e7, "[{ctx}]");
    assert_eq!(got.lon_e7, sample.lon_e7, "[{ctx}]");
    assert_eq!(got.alt_mm, sample.alt_mm, "[{ctx}]");
    assert_eq!(got.geoid_sep_mm, sample.geoid_sep_mm, "[{ctx}]");
    assert_eq!(got.speed_cm_s, sample.speed_cm_s, "[{ctx}]");
    assert_eq!(got.heading_mdeg, sample.heading_mdeg, "[{ctx}]");
    assert_eq!(got.hdop_e2, sample.hdop_e2, "[{ctx}]");
    assert_eq!(got.utc_ms, sample.utc_ms, "[{ctx}]");
    assert_eq!(
        got.nmea_sentences,
        vec![gga.clone(), rmc.clone()],
        "[{ctx}]"
    );

    // Newly connecting client receives the cached EvtGnssFix snapshot in its connect burst.
    let (mut cli2, _, init2) = connect_hal(b.run_dir());
    let replayed = init2
        .iter()
        .find_map(|ev| match ev {
            HalEvent::GnssFix(fix) => Some(fix.clone()),
            _ => None,
        })
        .or_else(|| {
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(HalFrame::Event(HalEvent::GnssFix(fix)))) = cli2.try_recv() {
                    return Some(fix);
                }
                thread::sleep(Duration::from_millis(2));
            }
            None
        })
        .unwrap_or_else(|| panic!("[{ctx}] late-connecting client missed EvtGnssFix replay"));
    assert_eq!(replayed.fix_quality, GnssFixQuality::Gps, "[{ctx}]");
    assert_eq!(replayed.lat_e7, sample.lat_e7, "[{ctx}]");
    assert_eq!(replayed.nmea_sentences, vec![gga, rmc], "[{ctx}]");
}

conformance_test!(
    gnss_fix_event_nmea_tlvs_and_connect_replay,
    scenario_gnss_fix_event_nmea_tlvs_and_connect_replay
);

// ── Hardware-Specific Trace Proof: Mazda Quirks Are Absorbed Below `/run/mzd/*` ──────────────

#[test]
fn mzdd_absorbs_mazda_hardware_quirks_below_api() {
    let mut b = RealMzddBackend::start();
    let shm = StateShmReader::open(&endpoint_path(b.run_dir(), STATE_SHM_FILE)).unwrap();
    let (mut hal, _, _) = connect_hal(b.run_dir());

    // 1. Hardware `mzdd` ALWAYS rejects `0x0F00 CmdSimInject` fail-closed with `Unsupported`.
    send_cmd_expect(
        &mut hal,
        1,
        HalCommand::SimInject(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Sim,
        }),
        AckStatus::Unsupported,
        "mzdd-quirks",
    );
    assert!(!shm.read().is_reverse());

    // 2. Real Mazda3 Bose 0x019b double boot burst (< 500 ms) updates state silently
    //    (`EvtVolumeUi.user_initiated == false` — zero unsolicited popup!).
    b.inject_vip_hex("9b0104821000090000000000000000000000003b");
    let u1 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(!u1.user_initiated);
    assert_eq!(u1.event_origin, VolumeEventOrigin::HardwareSync);
    assert_eq!(u1.level, 9);

    b.advance_ms(48);
    b.inject_vip_hex("9b0104821001090000000000000000000000003c");
    let u2 = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::VolumeUi(u) => Some(*u),
        _ => None,
    });
    assert!(!u2.user_initiated);
    assert!(u2.music_muted);

    // 3. Transient VIP Reverse glitch (120 ms < 180 ms entry debounce) NEVER leaks to state.shm!
    b.inject_vip_hex("c0000801000100010001000000000000000000cc"); // byte[3]=1
    b.advance_ms(120);
    assert!(!shm.read().is_reverse());
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(0x00c0, &[0, 1, 0, 0]).encode(),
    ));
    b.advance_ms(100);
    assert!(!shm.read().is_reverse());

    // 4. Public/Private CAN status (`0x0041 [0x02]` / `0x0044 [0x02]`) MUST NEVER drop `acc_on`
    //    or trigger shutdown; brief hardware `GPIO106` ACC dropout (< ACC_OFF_DEBOUNCE_MS = 500 ms)
    //    NEVER emits EvtShutdownRequested!
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(MSG_SYS_POWER_STATE, &[0x02]).encode(),
    ));
    b.push_stim(TraceHwStim::VipWire(
        VipMessage::new(MSG_POWER_MODE, &[0x02]).encode(),
    ));
    assert!(
        shm.read().is_acc_on(),
        "0x0041/0x0044 CAN bus status frames must NEVER drop acc_on"
    );
    b.push_stim(TraceHwStim::GpioAcc(false));
    b.advance_ms(ACC_OFF_DEBOUNCE_MS.saturating_sub(100));
    assert!(!shm.read().has_flag(MzdFlags::QUIESCING));
    b.push_stim(TraceHwStim::GpioAcc(true));
    assert!(shm.read().is_acc_on());
    while let Ok(Some(frame)) = hal.try_recv() {
        assert!(
            !matches!(frame, HalFrame::Event(HalEvent::ShutdownRequested { .. })),
            "brief ACC dropout (< ACC_OFF_DEBOUNCE_MS) must NEVER emit EvtShutdownRequested"
        );
    }

    // 5. GNSS NMEA-0183 1024-week GPS rollover (2006 -> unfolded to 2026) absorbed below API
    //    for BOTH EvtTimeObservation(Gnss) AND EvtGnssFix (0x0017) with unfolded $GPRMC TLV!
    let mut nmea = NmeaTimeParser::default();
    let body = "GPRMC,153045.250,A,4304.38,N,08924.07,W,0.0,0.0,250806,,,A";
    let csum = body.bytes().fold(0u8, |acc, c| acc ^ c);
    let sentence = format!("${body}*{csum:02X}\r\n");
    let parsed = nmea.push_bytes(sentence.as_bytes(), 9_000);
    assert_eq!(parsed.len(), 1);
    b.push_stim(TraceHwStim::TimeObs(parsed[0]));
    let got_gnss = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::TimeObservation(o) if o.source == TimeSource::Gnss => Some(*o),
        _ => None,
    });
    assert!(got_gnss.valid);
    assert_eq!(
        got_gnss.utc_ms,
        civil_to_utc_ms(2026, 4, 10, 15, 30, 45, 250)
    );

    // 6. Full STA8088 NMEA epoch ($GPRMC+$GPGGA+$GPVTG+$PSTM*) emits both unfolded EvtGnssFix
    //    and EvtTimeObservation(Gnss) while silently ignoring proprietary $PSTM* frames.
    let mut gnss_parser = GnssNmeaParser::default();
    let frame = |body: &str| {
        let c = body.bytes().fold(0u8, |acc, b| acc ^ b);
        format!("${body}*{c:02X}\r\n")
    };
    let stream = format!(
        "{}{}{}{}",
        frame("GPRMC,153046.000,A,4304.3800,N,08924.0700,W,12.5,180.5,250806,,,A"),
        frame("GPGGA,153046.000,4304.3800,N,08924.0700,W,1,08,0.9,265.4,M,-34.2,M,,"),
        frame("GPVTG,180.5,T,,M,12.5,N,23.15,K,A"),
        frame("PSTMCPU,12.3,-1,98"),
    );
    let mut epochs = gnss_parser.push_bytes(stream.as_bytes(), 10_000);
    gnss_parser.flush_pending(&mut epochs);
    assert_eq!(epochs.len(), 1);
    let ep = epochs.pop().unwrap();
    b.push_stim(TraceHwStim::GnssEpoch(ep.fix, ep.time_obs));
    let got_fix = recv_event_matching(&mut hal, Duration::from_secs(1), |ev| match ev {
        HalEvent::GnssFix(fix) if fix.fix_quality == GnssFixQuality::Gps => Some(fix.clone()),
        _ => None,
    });
    assert_eq!(got_fix.satellites, 8);
    assert_eq!(got_fix.utc_ms, civil_to_utc_ms(2026, 4, 10, 15, 30, 46, 0));
    assert_eq!(got_fix.nmea_sentences.len(), 3);
    assert!(
        got_fix
            .nmea_sentences
            .iter()
            .any(|s| s.starts_with("$GPRMC,") && s.contains(",100426,")),
        "rolled-over $GPRMC date must be unfolded in TLV: {:?}",
        got_fix.nmea_sentences
    );
    assert!(
        !got_fix
            .nmea_sentences
            .iter()
            .any(|s| s.starts_with("$PSTM")),
        "proprietary $PSTM* must never leak into TLV_NMEA_SENTENCE"
    );
}
