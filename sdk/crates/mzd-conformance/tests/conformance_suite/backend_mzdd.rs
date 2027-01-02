// SPDX-License-Identifier: GPL-3.0-or-later
//! Backend 1: Real trace-driven `mzdd-core` + `MzdRuntimeServer` + VIP SPI decoder.

use super::{unique_run_dir, CarStimulus, ConformanceBackend};
use mzd_hal_mazda_gen1::vip::{
    encode_can_day_mode, VipFrame, VipLinkState, VipMessage, MSG_ALL_BUTTONS_RELEASED,
    MSG_AMP_STATUS_1, MSG_BSM_BLIND_SPOT_STATUS, MSG_CAN_DAY_MODE, MSG_CLUSTER_WARNINGS,
    MSG_COMMANDER_ROTARY_CCW, MSG_COMMANDER_ROTARY_CW, MSG_ENGINE_VEHICLE_THROTTLE,
    MSG_EPAS_CONTROL, MSG_GATEWAY_INFORMATION_1, MSG_GCC_TELEMETRY, MSG_HEC_DISP_CONFIG,
    MSG_HEC_DISP_STATUS, MSG_HEC_MULTI_SWITCH_FUEL, MSG_IGNITION_STATUS_5SEC,
    MSG_KEYLESS_CONTROL_STATUS, MSG_PARKING_ASSISTANCE, MSG_PARKING_SENSOR_INFO,
    MSG_PCM_WARNING_STATUS_1, MSG_PCM_WARNING_STATUS_2, MSG_POWERTRAIN_DATA,
    MSG_POWERTRAIN_WARNINGS, MSG_PT_BMS_INFO, MSG_RCM_AIRBAG_SEATBELT_STATUS,
    MSG_SMART_KEYLESS_KEY_ID, MSG_SYS_HELLO, MSG_SYS_POWER_STATE, MSG_TPMS_LAMP_CONTROL,
    MSG_TSR_CONTROL, MSG_VOLUME_ROTARY_CCW, MSG_VOLUME_ROTARY_CW, MSG_WIPER_LIGHTS_TURN_STATUS,
    MSG_YAW_RATE_BRAKE_CONTROL, STEERING_ANGLE_OFFSET_RAW, VIP_FRAME_LEN,
};
use mzd_protocol::{
    CarKey, GnssFixObservation, IgnitionState, TimeObservation, UsbBundleInfo, VehicleGear,
    VehicleRegion,
};
use mzdd_core::bus::HwBusEvent;
use mzdd_core::engine::{
    EngineConfig, EngineStepOutput, MzdCoreEngine, WARNING_SET_DEBOUNCE_DEFAULT_MS,
};
use mzdd_core::power::{PowerConfig, ACC_OFF_DEBOUNCE_MS};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::{merge_step, MzdRuntimeServer};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

pub enum TraceHwStim {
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

pub struct RealMzddBackend {
    run_dir: PathBuf,
    inbox: Arc<TraceInbox>,
    wakeup: mzdd_core::server::WakeupHandle,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

fn apply_trace_hw_stim(
    item: TraceHwStim,
    server: &mut MzdRuntimeServer,
    vip_link: &mut VipLinkState,
    clock_offset: &AtomicU64,
    agg: &mut EngineStepOutput,
) {
    match item {
        TraceHwStim::VipWire(raw) => {
            let VipFrame::Data(msg) = VipFrame::decode(&raw) else {
                panic!("conformance trace injected invalid VIP checksum frame");
            };
            let now_ms = server.monotonic_ms();
            let bus_events = vip_link.handle_rx(msg, now_ms);
            merge_step(agg, server.engine.on_bus_events(&bus_events, now_ms));
        }
        TraceHwStim::GpioReverse(engaged) => {
            let now_ms = server.monotonic_ms();
            merge_step(agg, server.engine.on_gpio43_edge(engaged, now_ms));
        }
        TraceHwStim::GpioAcc(acc_on) => {
            let now_ms = server.monotonic_ms();
            merge_step(agg, server.engine.on_gpio106_acc(acc_on, now_ms));
        }
        TraceHwStim::WheelSpeed(speed_kph_x10) => {
            let now_ms = server.monotonic_ms();
            let gear = if speed_kph_x10 > 0 {
                VehicleGear::Drive
            } else {
                VehicleGear::Park
            };
            let ev = [HwBusEvent::WheelSpeed {
                speed_kph_x10,
                gear,
            }];
            merge_step(agg, server.engine.on_bus_events(&ev, now_ms));
        }
        TraceHwStim::TimeObs(obs) => {
            let now_ms = server.monotonic_ms();
            merge_step(
                agg,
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
            merge_step(agg, server.engine.on_gnss_epoch(fix, time_obs));
        }
        TraceHwStim::UsbBundle(info) => {
            let now_ms = server.monotonic_ms();
            merge_step(
                agg,
                server
                    .engine
                    .on_usb_bundle_changed(info.present.then_some(info), now_ms),
            );
        }
        TraceHwStim::AdvanceAndTick(delta_ms) => {
            clock_offset.fetch_add(delta_ms, Ordering::AcqRel);
            let now_ms = server.monotonic_ms();
            merge_step(agg, server.engine.tick(now_ms));
        }
    }
}

fn run_mzdd_server_loop(
    mut server: MzdRuntimeServer,
    clock_offset: Arc<AtomicU64>,
    inbox: Arc<TraceInbox>,
    stop: Arc<AtomicBool>,
) {
    let mut vip_link = VipLinkState::new();
    while !stop.load(Ordering::Acquire) {
        server.wait_readable(5);
        let mut agg = server.poll_sockets();

        let mut batch = Vec::new();
        {
            let mut g = inbox.queue.lock().unwrap();
            while let Some(item) = g.0.pop_front() {
                batch.push(item);
            }
        }

        let processed = !batch.is_empty();
        for item in batch {
            apply_trace_hw_stim(item, &mut server, &mut vip_link, &clock_offset, &mut agg);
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
            let mut g = inbox.queue.lock().unwrap();
            g.1 = g.1.wrapping_add(1);
            inbox.done_cv.notify_all();
        }
    }
}

impl RealMzddBackend {
    pub fn start() -> Self {
        let run_dir = unique_run_dir();
        let guest_dir = run_dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            board_id: "mazda-gen1-trace".to_string(),
            bose_amp: true,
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
            .spawn(move || run_mzdd_server_loop(server, clock_offset, inbox_bg, stop_bg))
            .expect("spawn mzdd conformance server");

        let mut backend = Self {
            run_dir,
            inbox,
            wakeup,
            stop,
            join: Some(join),
        };
        // Send real VIP MSG_SYS_HELLO (0x0002) frame to initialize bus liveness cleanly.
        backend.push_vip(MSG_SYS_HELLO, &[]);
        backend
    }

    pub fn push_stim(&mut self, stim: TraceHwStim) {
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

    fn push_vip(&mut self, msg_id: u16, payload: &[u8]) {
        let msg = if payload.is_empty() {
            VipMessage::empty(msg_id)
        } else {
            VipMessage::new(msg_id, payload)
        };
        self.push_stim(TraceHwStim::VipWire(msg.encode()));
    }

    fn push_vip_tap(&mut self, msg_id: u16) {
        self.push_vip(msg_id, &[1]);
        self.push_vip(MSG_ALL_BUTTONS_RELEASED, &[]);
    }

    pub fn inject_vip_hex(&mut self, hex: &str) {
        assert_eq!(hex.len(), VIP_FRAME_LEN * 2);
        let mut raw = [0u8; VIP_FRAME_LEN];
        for (i, slot) in raw.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        self.push_stim(TraceHwStim::VipWire(raw));
    }

    fn stimulate_input(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(delta) => {
                let (msg_id, steps) = if delta >= 0 {
                    (MSG_VOLUME_ROTARY_CW, delta.clamp(1, 16) as u8)
                } else {
                    (MSG_VOLUME_ROTARY_CCW, (-delta).clamp(1, 16) as u8)
                };
                self.push_vip(msg_id, &[steps]);
            }
            CarStimulus::SwcVolUpTap => self.push_vip_tap(0x008c),
            CarStimulus::SwcVolDownTap => self.push_vip_tap(0x008b),
            CarStimulus::SwcMuteTap => self.push_vip_tap(0x0090),
            CarStimulus::CommanderRotary(delta) => {
                let (msg_id, steps) = if delta >= 0 {
                    (MSG_COMMANDER_ROTARY_CW, delta.clamp(1, 16) as u8)
                } else {
                    (MSG_COMMANDER_ROTARY_CCW, (-delta).clamp(1, 16) as u8)
                };
                self.push_vip(msg_id, &[steps]);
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
                self.push_vip_tap(msg_id);
            }
            _ => unreachable!("non-input stimulus routed to stimulate_input"),
        }
    }

    fn stimulate_powertrain(&mut self, stim: CarStimulus) {
        match stim {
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
                self.push_vip(MSG_ENGINE_VEHICLE_THROTTLE, &payload);
            }
            CarStimulus::PowertrainCoolantBaro {
                coolant_temp_c,
                baro_kpa,
            } => {
                let cool_raw = (coolant_temp_c + 40).clamp(0, 254) as u8;
                let baro_raw = (baro_kpa / 2).min(254) as u8;
                self.push_vip(MSG_POWERTRAIN_DATA, &[0x0f, cool_raw, 0x12, 0x34, baro_raw]);
            }
            CarStimulus::PowertrainOdometerAmbient {
                odometer_km,
                ambient_temp_c,
            } => {
                let odo = odometer_km.to_le_bytes();
                let amb_raw = (ambient_temp_c + 40).clamp(0, 254) as u8;
                let payload = [0x01, 0xc0, odo[0], odo[1], odo[2], odo[3], amb_raw];
                self.push_vip(MSG_GCC_TELEMETRY, &payload);
            }
            CarStimulus::PowertrainCanBatteryMv(mv) => {
                let raw_v = (mv / 250).min(254) as u8;
                self.push_vip(
                    MSG_GCC_TELEMETRY,
                    &[0x00, 0xc0, 0x10, 0x00, 0x00, 0x00, 0x07, raw_v],
                );
            }
            CarStimulus::PowertrainFuelLevel(raw) => {
                self.push_vip(MSG_HEC_MULTI_SWITCH_FUEL, &[0x04, raw]);
            }
            CarStimulus::PowertrainEpas {
                steering_deg_x10,
                assist_power,
                steering_torque,
            } => {
                let trq_raw = (i16::from(steering_torque) + 128).clamp(0, 255) as u8;
                if let Some(deg_x10) = steering_deg_x10 {
                    let raw = (i32::from(STEERING_ANGLE_OFFSET_RAW) + i32::from(deg_x10)) as u16;
                    let ang = raw.to_le_bytes();
                    self.push_vip(
                        MSG_EPAS_CONTROL,
                        &[0x07, ang[0], ang[1], assist_power, trq_raw],
                    );
                } else {
                    // Real-car `mask=0x7E` with trailing `0x0116[7..10]` bleed bytes.
                    self.push_vip(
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
                    );
                }
            }
            _ => unreachable!("non-powertrain stimulus routed to stimulate_powertrain"),
        }
    }

    fn stimulate_extended_tier1(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::KeylessStartGreen { driver_id } => {
                // Real 0x0105 (Key_Green_Cntrl p[4]=1) + 0x0176 (Eng_StartKey).
                self.push_vip(
                    MSG_KEYLESS_CONTROL_STATUS,
                    &[0x01, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                );
                self.push_vip(MSG_SMART_KEYLESS_KEY_ID, &[0x01, driver_id]);
            }
            CarStimulus::BodyPassengerDoorHighBeamStop => {
                // Real 0x0122 (Front-Psngr p[3]=1) + 0x0101 (High beam p[4]=1) + 0x0120 (Stop lamp p[6]=1).
                self.push_vip(MSG_GATEWAY_INFORMATION_1, &[0x01, 0, 0, 1, 0, 0]);
                self.push_vip(
                    MSG_WIPER_LIGHTS_TURN_STATUS,
                    &[0x0f, 0, 0, 0, 1, 3, 0, 0, 1, 1, 3, 0, 0, 0, 0],
                );
                self.push_vip(MSG_TPMS_LAMP_CONTROL, &[0x01, 0, 0, 0, 0, 0, 1]);
            }
            CarStimulus::SafetyBuckledBsmLeftTpms => {
                // Settle IG-ON 5 s allowable gate (`0x0167 [01 05]`), then inject real 0x010D
                // (driver buckled p[9]=1) + 0x0110 (left BSM p[4]=1) + 0x0120 (TPMS display/lamp
                // p[2]=1, p[3]=1), and advance past the 1 s live-CAN warning Set debounce.
                self.push_vip(MSG_IGNITION_STATUS_5SEC, &[0x01, 0x05]);
                self.push_vip(
                    MSG_RCM_AIRBAG_SEATBELT_STATUS,
                    &[0x01, 6, 1, 0, 0, 0, 0, 2, 1, 1, 0],
                );
                self.push_vip(
                    MSG_BSM_BLIND_SPOT_STATUS,
                    &[0x01, 0, 0, 0, 1, 2, 0, 0, 0, 0, 0, 0, 1, 0],
                );
                self.push_vip(MSG_TPMS_LAMP_CONTROL, &[0x01, 0, 1, 1, 0, 0, 1]);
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
                self.push_vip(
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
                );
                self.push_vip(
                    MSG_GCC_TELEMETRY,
                    &[0x00, 0xbf, 0x04, 0x3d, ig[0], ig[1], 0x85],
                );
            }
            _ => unreachable!("non-tier1 stimulus routed to stimulate_extended_tier1"),
        }
    }

    fn stimulate_extended_tier2(&mut self, stim: CarStimulus) {
        match stim {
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
                    self.push_vip(msg_id, payload);
                }
            }
            CarStimulus::ParkingSensorsZoneAlert => {
                // Real 0x0114 wire order [p3=FC, p4=FR, p5=FL, p6=RC, p7=RR, p8=RL] + 0x0102 view.
                self.push_vip(
                    MSG_PARKING_SENSOR_INFO,
                    &[0x01, 1, 0, 2, 3, 1, 5, 6, 4, 2, 1],
                );
                self.push_vip(MSG_PARKING_ASSISTANCE, &[0x01, 0, 0, 0, 0, 0, 0, 4, 0, 5]);
            }
            CarStimulus::VehicleDynamicsTurnAndBrake => {
                // Real 0x0116 (yaw=-0.6 deg/s, long=-0.45 m/s^2, brake=-19 kPa) + 0x0169 (lat=-0.82 m/s^2).
                self.push_vip(
                    MSG_YAW_RATE_BRAKE_CONTROL,
                    &[0x07, 0xa8, 0x27, 0x05, 0x03, 0x73, 0x0f, 0x98, 0x00, 0x03],
                );
                self.push_vip(MSG_PT_BMS_INFO, &[0x02, 0x03, 0x4e, 0x0f]);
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
                    self.push_vip(msg_id, payload);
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
                    self.push_vip(msg_id, payload);
                }
                self.push_stim(TraceHwStim::AdvanceAndTick(WARNING_SET_DEBOUNCE_DEFAULT_MS));
            }
            _ => unreachable!("non-tier2 stimulus routed to stimulate_extended_tier2"),
        }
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
    fn simulates_tuner(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "real_mzdd_trace_driven"
    }

    fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    fn stimulate(&mut self, stim: CarStimulus) {
        match stim {
            CarStimulus::VolumeKnob(_)
            | CarStimulus::SwcVolUpTap
            | CarStimulus::SwcVolDownTap
            | CarStimulus::SwcMuteTap
            | CarStimulus::CommanderRotary(_)
            | CarStimulus::ButtonTap(_) => self.stimulate_input(stim),
            CarStimulus::Reverse(engaged) => {
                self.push_stim(TraceHwStim::GpioReverse(engaged));
            }
            CarStimulus::AccOffGenuine => {
                // Real Mazda3 hardware `GPIO106` (`DI_ACC_SENSE`) ACC-OFF + advance past 3 s
                // crank-sag debounce + real-car `T+3.7 s` Public HS-CAN Sleep (`0x0041 = [2, 0]`).
                self.push_stim(TraceHwStim::GpioAcc(false));
                self.push_stim(TraceHwStim::AdvanceAndTick(ACC_OFF_DEBOUNCE_MS));
                self.push_vip(MSG_SYS_POWER_STATE, &[0x02, 0x00]);
            }
            CarStimulus::AccOn => {
                self.push_stim(TraceHwStim::GpioAcc(true));
            }
            CarStimulus::AmpProfile { bose_amp } => {
                // Real Mazda3 VIP `0x019c` (`AmpStatus1`: mask bit 2 = AmpTypes, val 1=Bose / 0=Std).
                self.push_vip(MSG_AMP_STATUS_1, &[0x04, u8::from(bose_amp)]);
            }
            CarStimulus::Illumination {
                night_mode,
                dimmer_level,
            } => {
                // Real Mazda3 VIP `0x00e0` (`MSG_CAN_DAY_MODE`: bit0=1 Day / bit0=0 Night,
                // byte1=dimmer — shared with `mzd-hal-mazda-gen1::vip::encode_can_day_mode`).
                self.push_vip(
                    MSG_CAN_DAY_MODE,
                    &[encode_can_day_mode(night_mode), dimmer_level],
                );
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
            CarStimulus::PowertrainThrottle { .. }
            | CarStimulus::PowertrainCoolantBaro { .. }
            | CarStimulus::PowertrainOdometerAmbient { .. }
            | CarStimulus::PowertrainCanBatteryMv(_)
            | CarStimulus::PowertrainFuelLevel(_)
            | CarStimulus::PowertrainEpas { .. } => self.stimulate_powertrain(stim),
            CarStimulus::KeylessStartGreen { .. }
            | CarStimulus::BodyPassengerDoorHighBeamStop
            | CarStimulus::SafetyBuckledBsmLeftTpms
            | CarStimulus::VehicleClock { .. } => self.stimulate_extended_tier1(stim),
            CarStimulus::VehicleCapabilitiesTrim
            | CarStimulus::ParkingSensorsZoneAlert
            | CarStimulus::VehicleDynamicsTurnAndBrake
            | CarStimulus::HudStatusAndTsr
            | CarStimulus::VehicleWarningsMultiSource => self.stimulate_extended_tier2(stim),
        }
    }

    fn advance_ms(&mut self, delta_ms: u64) {
        self.push_stim(TraceHwStim::AdvanceAndTick(delta_ms));
    }
}
