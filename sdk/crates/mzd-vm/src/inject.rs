// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-ergonomic virtual CMU event injection (`0x0F00` `CmdSimInject` binary C-ABI).
//!
//! Uses canonical `mzd-protocol` types (`CarKey`, `InputPhase`, `RotaryId`, `SimInject`,
//! `HalClient`) so every injected frame matches `sdk/include/mzd.h` and `mzdd-sim` bit-for-bit.
#![forbid(unsafe_code)]

use crate::render::capture_screenshot;
use mzd_protocol::{
    AckStatus, BODY_VALID_DOORS, BODY_VALID_FBCM, BODY_VALID_LIGHTS_WIPERS, BODY_VALID_STOP_HAZARD,
    BSM_RCTA_BSM_OFF, BSM_RCTA_OFF, BluetoothDevice, BodyLightingWipersEvent, CameraSignalState,
    CarKey, DCDC_FLAG_CAPA_DCHRG, DCDC_FLAG_CTL_START, DCDC_FLAG_DIR_CNNCT_RLY,
    DCDC_FLAG_FORCED_TERM, DCDC_FLAG_RSTRT_SWTCH, DOOR_AJAR_DRIVER, DOOR_AJAR_PASSENGER,
    DOOR_AJAR_REAR_LEFT, DOOR_AJAR_REAR_RIGHT, DYNAMICS_VALID_BRAKE_PRESSURE,
    DYNAMICS_VALID_LAT_ACCEL, DYNAMICS_VALID_LONG_ACCEL, DYNAMICS_VALID_YAW, EEM_VALID_CLUSTER_AVG,
    EEM_VALID_DCDC, EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_BARS,
    EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN, EEM_VALID_REGEN_EQUIP, EEM_VALID_UNITS,
    EXT_LAMP_FRONT_FOG, EXT_LAMP_HIGH_BEAM, EXT_LAMP_PARK, EXT_LAMP_REAR_FOG, EXT_LAMP_STOP,
    EnergyEconomyEvent, HAL_SOCK_FILE, HEALTHY_FILE, HUD_OWNER_NONE, HUD_TYPE_COLOR_COMBINER,
    HUD_TYPE_J78_WINDSHIELD, HUD_TYPE_MONO_COMBINER, HUD_TYPE_NONE, HUD_VALID_ACTIVE,
    HUD_VALID_EQUIPPED, HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE, HalAck, HalClient,
    HalCommand, HalFrame, HudGuidanceSource, HudStatusEvent, IgnitionState, InputPhase,
    KEY_FLAG_BATTERY_LOW, KEY_FLAG_GREEN, KEY_FLAG_NOT_FOUND, KEYLESS_VALID_START_KEY,
    KEYLESS_VALID_STATUS, KeylessDriverEvent, MAINT_VALID_FUEL_TYPE, MAINT_VALID_MAINT_WRENCH,
    MAINT_VALID_OIL_DTR_ACTIVE, MAINT_VALID_OIL_DTR_PCT, MAINT_VALID_OIL_DTR_RESET_ECHO,
    MAINT_VALID_OIL_DTR_WARN, MAINT_VALID_OIL_LEVEL_MONITOR, MAINT_VALID_OIL_LEVEL_SENS_WARN,
    MAINT_VALID_OLS_VARIANT, MaintenanceEvent, MzdInputEvent, OCCUPANT_AIRBAG_WARN,
    OCCUPANT_BUCKLE_DRIVER, OCCUPANT_BUCKLE_PASSENGER, PARKING_STATUS_ACTIVE,
    PARKING_STATUS_DISP_REQ, PARKING_STATUS_ERROR, PARKING_VALID_SONAR_0114,
    PARKING_VALID_VIEW_0102, ParkingSensorsEvent, PowertrainTelemetry, RadioBand, ReverseSource,
    RotaryId, SAFETY_VALID_BSM, SAFETY_VALID_RCM, SAFETY_VALID_TPMS, STATE_SHM_FILE,
    SafetyAdasEvent, SimInject, StateShmReader, TURN_HAZARD_HAZARD, TURN_HAZARD_LEFT,
    TURN_HAZARD_RIGHT, TimeObservation, TimeSource, UsbBundleInfo, VEH_CAP_BLK_BF01,
    VEH_CAP_BLK_BF04, VEH_CAP_BLK_BF05, VEH_CAP_BLK_BF06, VEH_CAP_BLK_BF07, VEH_CAP_BLK_BF10,
    VEH_CAP_BLK_BF11_P1, VEH_CAP_BLK_BF11_P2, VEH_CAP_BLK_C103, VEH_CAP_BLK_C104,
    VEH_CAP_BLK_HEC_0134, VEH_CAP_BLK_WIPER_0101, VEH_CAP_FEAT_AA_OEM, VEH_CAP_FEAT_AUTO_LIGHT_OFF,
    VEH_CAP_FEAT_BISG, VEH_CAP_FEAT_BOSE, VEH_CAP_FEAT_BSM, VEH_CAP_FEAT_CARPLAY_OEM,
    VEH_CAP_FEAT_DRIVER_ID_UI, VEH_CAP_FEAT_FSC_LKA, VEH_CAP_FEAT_HUD_ACTIVE, VEH_CAP_FEAT_IELOOP,
    VEH_CAP_FEAT_LHD, VEH_CAP_FEAT_MRCC_PCS, VEH_CAP_FEAT_PSM, VEH_CAP_FEAT_REAR_WIDE_VIEW,
    VEH_CAP_FEAT_TOP_VIEW, VEHICLE_CLOCK_FLAG_HAS_GRT, VEHICLE_CLOCK_FLAG_HAS_IG_TIMER,
    VEHICLE_CLOCK_FLAG_HAS_POWER_MODE, VEHICLE_CLOCK_GRT_SNA, VEHICLE_CLOCK_IG_TIMER_SNA,
    VEHICLE_CLOCK_POWER_MODE_SNA, VehicleCapabilitiesEvent, VehicleClockEvent,
    VehicleDynamicsEvent, VehicleGear, VehicleWarningsEvent, VideoStandard, WARN_ACTIVE_BONNET,
    WARN_AFTER_RUN_COOL, WARN_AWD_4X4, WARN_BATTERY_CHARGING, WARN_BMS, WARN_BRAKE_SW_FAIL,
    WARN_COOLANT_TEMP_HIGH, WARN_DPF, WARN_EPB_MALFUNCTION, WARN_EPB_RED, WARN_ETC,
    WARN_EVP_MALFUNCTION, WARN_FREEZE_ICE, WARN_FUEL_CAP_OFF, WARN_FUEL_FILTER, WARN_GLOBAL_CONFIG,
    WARN_GLOWPLUG, WARN_LOW_FUEL, WARN_MIL, WARN_OIL_DETERIORATE, WARN_OIL_LEVEL,
    WARN_OIL_LEVEL_PT, WARN_OIL_PRESSURE, WARN_OIL_PSOL, WARN_OVER_REV, WARN_REGEN_BRK_FAIL,
    WARN_RUNFLAT, WARN_SEDIMENT, WARN_SRC_0102, WARN_SRC_0106, WARN_SRC_0143, WARN_SRC_0157,
    WARN_SRC_0158, WARN_TPMS, endpoint_path,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Default timeout (`10 s`) for script `wait-ready` when no explicit `timeout_ms` is given.
pub const DEFAULT_WAIT_READY_TIMEOUT_MS: u64 = 10_000;

/// Single-source-of-truth specification for one `mzd-vm inject` / `--script` DSL command.
///
/// Consumed directly by `mzd-vm --help` and `xtask docs` (`docs/BUILD_AN_OS.md`) so the CLI
/// help output, parser, and documentation stay mechanically synchronized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptCommandDoc {
    pub command: &'static str,
    pub syntax: &'static str,
    pub summary: &'static str,
}

/// Complete `mzd-vm inject` / `--script` command reference (single source of truth).
pub const SCRIPT_COMMANDS: &[ScriptCommandDoc] = &[
    ScriptCommandDoc {
        command: "wait-ready",
        syntax: "wait-ready [timeout_ms]",
        summary: "Wait for Guest CmdGuestReady / healthy (default 10000 ms)",
    },
    ScriptCommandDoc {
        command: "reverse",
        syntax: "reverse <on|off> [gpio|vip|sim|both]",
        summary: "Toggle FMVSS 111 Reverse signal & trigger DRM failover",
    },
    ScriptCommandDoc {
        command: "acc",
        syntax: "acc <on|off> [off|acc|run|on|start]",
        summary: "Set ACC power rail and ignition state (ACC off triggers EvtShutdownRequested)",
    },
    ScriptCommandDoc {
        command: "door-wake",
        syntax: "door-wake",
        summary: "Emit Door-Open Stealth Pre-Wake (EvtDoorUnlockWake)",
    },
    ScriptCommandDoc {
        command: "battery",
        syntax: "battery <millivolts>",
        summary: "Inject 12 V automotive battery voltage (0..=20000 mV)",
    },
    ScriptCommandDoc {
        command: "vehicle",
        syntax: "vehicle <kph> <steer_deg> <park|reverse|neutral|drive|low> [brake_on|brake_off]",
        summary: "Inject vehicle speed, steering angle, gear, and parking brake",
    },
    ScriptCommandDoc {
        command: "powertrain",
        syntax: "powertrain [--rpm N] [--speed KPH] [--pedal N] [--coolant C] [--baro KPA] [--odo KM] [--ambient C] [--batt-mv MV] [--fuel N] [--torque N] [--epas N] [--reset]",
        summary: "Merge (or --reset) EvtPowertrain fields (RPM, PCM speed, temps, odometer)",
    },
    ScriptCommandDoc {
        command: "night",
        syntax: "night <on|off> [dimmer_0_100]",
        summary: "Set CAN illumination night mode and dimmer level (0..=100)",
    },
    ScriptCommandDoc {
        command: "dial",
        syntax: "dial <commander|volume> <delta>",
        summary: "Rotate Commander or Volume dial by signed detent delta",
    },
    ScriptCommandDoc {
        command: "button",
        syntax: "button <key> [down|up|tap]",
        summary: "Press/release/tap a CarKey (nav|home|music|back|fav|select|up|down|left|right|swc-vol-up|swc-vol-down|swc-mute|swc-next|swc-prev|swc-voice|swc-answer|swc-hangup)",
    },
    ScriptCommandDoc {
        command: "touch",
        syntax: "touch <down|move|up|cancel> <x> <y> [slot]",
        summary: "Inject 800x480 touchscreen event (slot 0..=3)",
    },
    ScriptCommandDoc {
        command: "bose",
        syntax: "bose <on|off>",
        summary: "Switch Bose vs Standard amp profile (re-broadcasts HalHello + EvtAudio)",
    },
    ScriptCommandDoc {
        command: "camera",
        syntax: "camera <unknown|no-signal|locked> [ntsc|pal]",
        summary: "Set backup camera decoder lock state & video standard",
    },
    ScriptCommandDoc {
        command: "tuner",
        syntax: "tuner <fm|am> <freq_khz> [station]",
        summary: "Inject FM/AM tuner frequency and optional RDS PS station name",
    },
    ScriptCommandDoc {
        command: "time",
        syntax: "time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [utc_off_min] [dst_min] [unc_ms]",
        summary: "Inject a normalized EvtTimeObservation sample",
    },
    ScriptCommandDoc {
        command: "vehicle-clock",
        syntax: "vehicle-clock [--grt-ds N] [--ig-timer N] [--power-mode N] [--mono-ms N] [--reset]",
        summary: "Merge (or --reset) BCM GlobalRealTime / IG-on timer EvtVehicleClock (0x0025) fields",
    },
    ScriptCommandDoc {
        command: "eco",
        syntax: "eco [--bars 0..6] [--regen-bar 0..10] [--cap-to-elec on|off] [--avg-fuel RAW] [--dist-unit km|mi|1|2] [--fuel-unit l100km|kml|1|2] [--soc 0..100] [--regen-ctl 0..2] [--regen-w W] [--load-w W] [--regen-type N] [--fuel-type N] [--ctl-start|--dir-rly|--forced-term|--rstrt-swtch|--capa-dchrg on|off] [--out-u N] [--over-u N] [--reset]",
        summary: "Merge (or --reset) i-ELOOP / Fuel Economy / DC-DC EvtEnergyEconomy fields",
    },
    ScriptCommandDoc {
        command: "maintenance",
        syntax: "maintenance [--oil-life 0..100|sna] [--oil-warn on|off] [--oil-active on|off] [--oil-reset-echo on|off] [--oil-level N] [--oil-level-warn on|off] [--wrench on|off] [--fuel-type N] [--ols-variant N] [--reset]",
        summary: "Merge (or --reset) oil-life & wrench EvtMaintenance fields",
    },
    ScriptCommandDoc {
        command: "keyless",
        syntax: "keyless [--driver 0..5|unknown] [--tx-no N] [--door-lock N] [--key-green|--key-batt-low|--key-not-found on|off] [--reset]",
        summary: "Merge per VIP source group (0x0105 / 0x0176; or --reset) EvtKeylessAndDriver fields — pass co-grouped flags in one command",
    },
    ScriptCommandDoc {
        command: "body",
        syntax: "body [--door-drv|--door-psngr|--door-rl|--door-rr|--turn-left|--turn-right|--hazard|--high-beam|--front-fog|--rear-fog|--park-lamps|--brake-lamp|--rear-wiper on|off] [--headlight-mode N] [--front-wiper N] [--washer-fluid N] [--brake-fluid N] [--oil-press-warn N] [--reset]",
        summary: "Merge per VIP source group (0x0122 doors / 0x0101 lights+wipers / 0x0120 stop+hazard / 0x0162 FBCM; or --reset) EvtBodyLightingWipers fields — pass co-grouped flags in one command",
    },
    ScriptCommandDoc {
        command: "safety",
        syntax: "safety [--belt-drv|--belt-psngr|--airbag-warn|--bsm-off|--rcta-off|--tpms-buzz on|off] [--bsm-left N] [--bsm-right N] [--bsm-status N] [--rcta-status N] [--tpms-lamp N] [--tpms-disp N] [--reset]",
        summary: "Merge per VIP source group (0x010D RCM / 0x0110 BSM+RCTA / 0x0120 TPMS; or --reset) EvtSafetyAndAdas fields — pass co-grouped flags in one command",
    },
    ScriptCommandDoc {
        command: "capabilities",
        syntax: "capabilities [--bose|--bsm|--ieloop|--bisg|--hud-active|--psm|--mrcc|--fsc-lka|--auto-light-off|--carplay-oem|--aa-oem|--top-view|--rear-wide|--driver-id-ui|--lhd on|off] [--hud-type N] [--tire-mm N] [--brand N] [--vehicle-type N] [--body-style N] [--fuel-cap N] [--gearbox N] [--dest N] [--drive N] [--reset]",
        summary: "Merge per GCC/HEC block (0x0123 / 0x0134 / 0x0101; or --reset) EvtVehicleCapabilities (0x0018) fields",
    },
    ScriptCommandDoc {
        command: "parking",
        syntax: "parking [--active|--error|--disp-req on|off] [--sys-var N] [--zones FL,FC,FR,RL,RC,RR] [--cam-view N] [--view-sys N] [--reset]",
        summary: "Merge per source group (0x0114 sonar / 0x0102 view; or --reset) EvtParkingSensors (0x001C) fields",
    },
    ScriptCommandDoc {
        command: "dynamics",
        syntax: "dynamics [--yaw DEG_S] [--long-accel M_S2] [--lat-accel M_S2] [--brake-kpa KPA] [--reset]",
        summary: "Merge calibrated IMU/brake EvtVehicleDynamics (0x001D) sensors (or --reset)",
    },
    ScriptCommandDoc {
        command: "hud-status",
        syntax: "hud-status [--equipped on|off] [--active on|off] [--type none|mono|color|j78|0..3] [--owner none|native|carplay|guest|0..2] [--tsr-mode N] [--tsr-status N] [--reset]",
        summary: "Merge (or --reset) Active Driving Display & TSR EvtHudStatus (0x0020) fields",
    },
    ScriptCommandDoc {
        command: "warnings",
        syntax: "warnings [--mil|--glowplug|--battery|--fuel-cap|--oil-pressure|--fuel-filter|--oil-dtr|--dpf|--sediment|--oil-level|--etc|--after-run-cool|--global-config|--oil-psol|--brake-sw|--bms|--regen-brk|--coolant-high|--freeze|--low-fuel|--tpms|--awd|--epb-red|--epb-fault|--bonnet|--evp|--runflat|--oil-level-pt|--over-rev on|off] [--coolant-raw N] [--tpms-raw N] [--epb-raw N] [--clear] [--reset]",
        summary: "Merge per VIP source (0x0157 / 0x0106 / 0x0143 / 0x0102 / 0x0158; or --clear / --reset) EvtVehicleWarnings (0x0022) telltales",
    },
    ScriptCommandDoc {
        command: "bt-ssp",
        syntax: "bt-ssp <clear | <address> <passkey> [name...]>",
        summary: "Emit EvtBtSspRequest pairing prompt or clear with EvtBtSspCleared",
    },
    ScriptCommandDoc {
        command: "bt-device",
        syntax: "bt-device <clear | <address> <name...> [connected|connecting|paired]>",
        summary: "Replace simulated Bluetooth paired-device list (supports multi-word/quoted names) and emit EvtBluetooth",
    },
    ScriptCommandDoc {
        command: "usb-bundle",
        syntax: "usb-bundle <insert [name] [--version V] [--dir PATH] [--sha256 HEX] [--no-install] | remove>",
        summary: "Simulate inserting or removing a verified USB OS bundle",
    },
    ScriptCommandDoc {
        command: "screenshot",
        syntax: "screenshot <FILE.png>",
        summary: "Capture current 800x480 framebuffer (display.shm / camera.shm) to PNG",
    },
    ScriptCommandDoc {
        command: "sleep",
        syntax: "sleep <ms>",
        summary: "Pause script execution for <ms> milliseconds",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimAction {
    Inject(SimInject),
    ButtonTap(CarKey),
    SleepMs(u64),
    Screenshot(PathBuf),
    WaitReady { timeout_ms: u64 },
}

impl SimAction {
    /// Expand this action into one or more canonical [`HalCommand::SimInject`] commands.
    pub fn to_commands(&self) -> Vec<HalCommand> {
        match self {
            SimAction::Inject(inj) => vec![HalCommand::SimInject(inj.clone())],
            SimAction::ButtonTap(key) => vec![
                HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(0, *key, true, 0))),
                HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(0, *key, false, 0))),
            ],
            SimAction::SleepMs(_) | SimAction::Screenshot(_) | SimAction::WaitReady { .. } => {
                Vec::new()
            }
        }
    }
}

/// Parse one command tokenized by whitespace (from CLI args, REPL line, or scenario script).
pub fn parse_command(tokens: &[&str]) -> Result<SimAction, String> {
    let Some(&cmd) = tokens.first() else {
        return Err("empty inject command".to_string());
    };
    match cmd {
        "reverse" => {
            let engaged = parse_on_off(tokens.get(1).copied(), "reverse")?;
            let source = match tokens.get(2).copied().unwrap_or("sim") {
                "gpio" => ReverseSource::Gpio,
                "vip" => ReverseSource::Vip,
                "sim" | "both" => ReverseSource::Sim,
                other => return Err(format!("invalid reverse source '{other}' (gpio|vip|sim)")),
            };
            Ok(SimAction::Inject(SimInject::Reverse { engaged, source }))
        }
        "acc" => {
            let on = parse_on_off(tokens.get(1).copied(), "acc")?;
            let ignition = match tokens.get(2).copied() {
                Some("off") => IgnitionState::Off,
                Some("acc") => IgnitionState::Acc,
                Some("on" | "run") => IgnitionState::Run,
                Some("start") => IgnitionState::Start,
                Some(other) => {
                    return Err(format!(
                        "invalid ignition state '{other}' (off|acc|run|start)"
                    ));
                }
                None => {
                    if on {
                        IgnitionState::Run
                    } else {
                        IgnitionState::Off
                    }
                }
            };
            Ok(SimAction::Inject(SimInject::Acc { on, ignition }))
        }
        "door-wake" | "door_wake" => Ok(SimAction::Inject(SimInject::DoorUnlockWake)),
        "battery" => {
            let raw = tokens
                .get(1)
                .ok_or_else(|| "usage: battery <millivolts>".to_string())?;
            let mv: u16 = raw
                .parse()
                .map_err(|_| format!("invalid battery_mv '{raw}'"))?;
            Ok(SimAction::Inject(SimInject::BatteryMv { mv }))
        }
        "vehicle" => {
            if tokens.len() < 4 {
                return Err(
                    "usage: vehicle <kph> <steer_deg> <park|reverse|neutral|drive|low> [brake_on|brake_off]"
                        .to_string(),
                );
            }
            let kph: f32 = tokens[1]
                .parse()
                .map_err(|_| format!("invalid kph '{}'", tokens[1]))?;
            if !(0.0..=300.0).contains(&kph) {
                return Err(format!("speed out of range (0..300 kph): {kph}"));
            }
            let steer: f32 = tokens[2]
                .parse()
                .map_err(|_| format!("invalid steer_deg '{}'", tokens[2]))?;
            if !(-720.0..=720.0).contains(&steer) {
                return Err(format!("steering out of range (-720..720 deg): {steer}"));
            }
            let gear = match tokens[3] {
                "unknown" => VehicleGear::Unknown,
                "park" | "p" | "P" => VehicleGear::Park,
                "reverse" | "r" | "R" => VehicleGear::Reverse,
                "neutral" | "n" | "N" => VehicleGear::Neutral,
                "drive" | "d" | "D" => VehicleGear::Drive,
                "low" | "l" | "L" => VehicleGear::Low,
                other => return Err(format!("invalid gear '{other}'")),
            };
            let parking_brake = match tokens.get(4).copied().unwrap_or("brake_off") {
                "brake_on" | "on" | "1" => true,
                "brake_off" | "off" | "0" => false,
                other => return Err(format!("invalid parking brake '{other}'")),
            };
            Ok(SimAction::Inject(SimInject::Vehicle {
                speed_kph_x10: (kph * 10.0).round() as u16,
                steering_deg_x10: (steer * 10.0).round() as i16,
                gear,
                parking_brake,
            }))
        }
        "night" => {
            let night_mode = parse_on_off(tokens.get(1).copied(), "night")?;
            let dimmer_level = match tokens.get(2) {
                Some(s) => s
                    .parse::<u8>()
                    .map_err(|_| format!("invalid dimmer level '{s}' (0..100)"))?
                    .min(100),
                None => {
                    if night_mode {
                        35
                    } else {
                        85
                    }
                }
            };
            Ok(SimAction::Inject(SimInject::Illumination {
                night_mode,
                dimmer_level,
            }))
        }
        "dial" => {
            if tokens.len() < 3 {
                return Err("usage: dial <commander|volume> <delta>".to_string());
            }
            let id = match tokens[1] {
                "commander" | "cmd" => RotaryId::Commander,
                "volume" | "vol" => RotaryId::Volume,
                other => return Err(format!("invalid dial '{other}' (commander|volume)")),
            };
            let delta: i16 = tokens[2]
                .parse()
                .map_err(|_| format!("invalid dial delta '{}'", tokens[2]))?;
            Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::rotary(
                0, id, delta, 0,
            ))))
        }
        "button" => {
            if tokens.len() < 2 {
                return Err("usage: button <key> [down|up|tap]".to_string());
            }
            let key = parse_car_key(tokens[1])?;
            match tokens.get(2).copied().unwrap_or("tap") {
                "tap" => Ok(SimAction::ButtonTap(key)),
                "down" => Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::button(
                    0, key, true, 0,
                )))),
                "up" => Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::button(
                    0, key, false, 0,
                )))),
                other => Err(format!("invalid button phase '{other}' (down|up|tap)")),
            }
        }
        "touch" => {
            if tokens.len() < 4 {
                return Err("usage: touch <down|move|up|cancel> <x> <y> [slot]".to_string());
            }
            let phase = match tokens[1] {
                "up" => InputPhase::Up,
                "down" => InputPhase::Down,
                "move" => InputPhase::Move,
                "cancel" => InputPhase::Cancel,
                other => return Err(format!("invalid touch phase '{other}'")),
            };
            let x: i16 = tokens[2]
                .parse()
                .map_err(|_| format!("invalid touch x '{}'", tokens[2]))?;
            let y: i16 = tokens[3]
                .parse()
                .map_err(|_| format!("invalid touch y '{}'", tokens[3]))?;
            let slot: u8 = match tokens.get(4) {
                Some(s) => s.parse().map_err(|_| format!("invalid touch slot '{s}'"))?,
                None => 0,
            };
            Ok(SimAction::Inject(SimInject::Input(MzdInputEvent::touch(
                0, slot, phase, x, y, 0,
            ))))
        }
        "bose" => {
            let bose_amp = parse_on_off(tokens.get(1).copied(), "bose")?;
            Ok(SimAction::Inject(SimInject::AmpProfile { bose_amp }))
        }
        "camera" => {
            let signal = match tokens.get(1).copied() {
                Some("unknown") => CameraSignalState::Unknown,
                Some("no-signal" | "nosignal" | "none") => CameraSignalState::NoSignal,
                Some("locked" | "lock" | "ok") => CameraSignalState::Locked,
                Some(other) => {
                    return Err(format!(
                        "invalid camera signal '{other}' (unknown|no-signal|locked)"
                    ));
                }
                None => {
                    return Err("usage: camera <unknown|no-signal|locked> [ntsc|pal]".to_string());
                }
            };
            let standard = match tokens.get(2).copied().unwrap_or("ntsc") {
                "ntsc" => VideoStandard::Ntsc,
                "pal" => VideoStandard::Pal,
                "unknown" => VideoStandard::Unknown,
                other => return Err(format!("invalid video standard '{other}' (ntsc|pal)")),
            };
            Ok(SimAction::Inject(SimInject::CameraSignal {
                signal,
                standard,
                power_good: signal == CameraSignalState::Locked,
            }))
        }
        "tuner" => {
            let band = match tokens.get(1).copied() {
                Some("fm" | "FM") => RadioBand::Fm,
                Some("am" | "AM") => RadioBand::Am,
                Some(other) => return Err(format!("invalid tuner band '{other}' (fm|am)")),
                None => return Err("usage: tuner <fm|am> <freq_khz> [station]".to_string()),
            };
            let raw_freq = tokens
                .get(2)
                .ok_or_else(|| "usage: tuner <fm|am> <freq_khz> [station]".to_string())?;
            let freq_khz: u32 = raw_freq
                .parse()
                .map_err(|_| format!("invalid tuner freq_khz '{raw_freq}'"))?;
            let station = tokens.get(3).map(|s| (*s).to_string());
            Ok(SimAction::Inject(SimInject::Tuner {
                band,
                freq_khz,
                signal: 85,
                stereo: band == RadioBand::Fm,
                station,
                radio_text: None,
            }))
        }
        "time" => {
            if tokens.len() < 3 {
                return Err(
                    "usage: time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [utc_offset_min] [dst_offset_min] [uncertainty_ms]"
                        .to_string(),
                );
            }
            let source = match tokens[1] {
                "gnss" | "gps" => TimeSource::Gnss,
                "rtc" => TimeSource::Rtc,
                "vehicle-bus" | "vehicle_bus" | "bus" => TimeSource::VehicleBus,
                "sim" => TimeSource::Sim,
                "unknown" => TimeSource::Unknown,
                other => {
                    return Err(format!(
                        "invalid time source '{other}' (gnss|rtc|vehicle-bus|sim)"
                    ));
                }
            };
            let obs = if tokens[2].eq_ignore_ascii_case("invalid")
                || tokens[2].eq_ignore_ascii_case("none")
            {
                TimeObservation::invalid(source, 0)
            } else {
                let utc_ms: i64 = tokens[2]
                    .parse()
                    .map_err(|_| format!("invalid utc_ms '{}' (i64 or 'invalid')", tokens[2]))?;
                let parse_opt_i16 =
                    |tok: Option<&&str>, name: &str| -> Result<Option<i16>, String> {
                        match tok.copied() {
                            None | Some("-" | "none") => Ok(None),
                            Some(s) => s
                                .parse::<i16>()
                                .map(Some)
                                .map_err(|_| format!("invalid {name} '{s}'")),
                        }
                    };
                let utc_offset_min = parse_opt_i16(tokens.get(3), "utc_offset_min")?;
                let dst_offset_min = parse_opt_i16(tokens.get(4), "dst_offset_min")?;
                let uncertainty_ms = match tokens.get(5).copied() {
                    None | Some("-" | "none") => None,
                    Some(s) => Some(
                        s.parse::<u32>()
                            .map_err(|_| format!("invalid uncertainty_ms '{s}'"))?,
                    ),
                };
                TimeObservation {
                    source,
                    valid: true,
                    observed_mono_ms: 0,
                    utc_ms: Some(utc_ms),
                    utc_offset_min,
                    dst_offset_min,
                    uncertainty_ms,
                }
            };
            Ok(SimAction::Inject(SimInject::TimeObservation(obs)))
        }
        "usb-bundle" | "usb_bundle" => {
            let sub = tokens.get(1).copied().ok_or_else(|| {
                "usage: usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install] | remove>"
                    .to_string()
            })?;
            match sub {
                "remove" | "removed" | "eject" | "clear" | "off" => Ok(SimAction::Inject(
                    SimInject::UsbBundle(UsbBundleInfo::absent()),
                )),
                "insert" | "ready" | "on" => {
                    let mut name = "Simulated OS".to_string();
                    let mut version = String::new();
                    let mut board = "mazda-gen1-imx6q".to_string();
                    let mut sha256 = "0".repeat(64);
                    let mut bundle_dir = "/run/mzd/usb-bundle/sim".to_string();
                    let mut can_install = true;
                    let mut i = 2;
                    while i < tokens.len() {
                        match tokens[i] {
                            "--name" => {
                                i += 1;
                                name = tokens
                                    .get(i)
                                    .ok_or_else(|| "--name requires value".to_string())?
                                    .to_string();
                            }
                            "--version" => {
                                i += 1;
                                version = tokens
                                    .get(i)
                                    .ok_or_else(|| "--version requires value".to_string())?
                                    .to_string();
                            }
                            "--board" => {
                                i += 1;
                                board = tokens
                                    .get(i)
                                    .ok_or_else(|| "--board requires value".to_string())?
                                    .to_string();
                            }
                            "--sha256" => {
                                i += 1;
                                sha256 = tokens
                                    .get(i)
                                    .ok_or_else(|| "--sha256 requires value".to_string())?
                                    .to_string();
                            }
                            "--dir" | "--path" => {
                                i += 1;
                                bundle_dir = tokens
                                    .get(i)
                                    .ok_or_else(|| "--dir requires path".to_string())?
                                    .to_string();
                            }
                            "--no-install" => can_install = false,
                            "--can-install" => can_install = true,
                            other if i == 2 && !other.starts_with('-') => {
                                name = other.to_string();
                            }
                            other => {
                                return Err(format!("unknown usb-bundle option '{other}'"));
                            }
                        }
                        i += 1;
                    }
                    Ok(SimAction::Inject(SimInject::UsbBundle(UsbBundleInfo {
                        present: true,
                        can_install,
                        has_initramfs: true,
                        schema: 1,
                        kernel_bytes: 4 * 1024 * 1024,
                        initramfs_bytes: 2 * 1024 * 1024,
                        total_bytes: 6 * 1024 * 1024,
                        name,
                        version,
                        board,
                        sha256,
                        bundle_dir,
                    })))
                }
                other => Err(format!(
                    "invalid usb-bundle action '{other}' (expected insert|remove)"
                )),
            }
        }
        "energy-economy" | "energy_economy" | "eco" => {
            let mut eem = EnergyEconomyEvent {
                regen_bar_lvl: 0xFF,
                cap_charge_bar_lvl: 0xFF,
                cap_to_elec_active: 0xFF,
                energy_flow_state: 0xFF,
                cap_soc_level: 0xFF,
                cap_soc_pct_warn: 0xFF,
                regen_ctl_stat: 0xFF,
                dcdc_flags: 0xFF,
                svd_fuel_rate_raw: 0xFFFF,
                svd_fuel_ieloop_raw: 0xFFFF,
                regen_power_iel_raw: 0xFFFF,
                elec_load_iel_raw: 0xFFFF,
                ..EnergyEconomyEvent::default()
            };
            let mut dcdc_flags_explicit = false;
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--bars" | "--cap-bar" => {
                        i += 1;
                        let v = tokens
                            .get(i)
                            .ok_or_else(|| "--bars requires 0..=6".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --bars".to_string())?;
                        if v > 6 {
                            return Err(format!("--bars out of range (0..=6): {v}"));
                        }
                        eem.cap_charge_bar_lvl = v;
                        eem.valid_mask |= EEM_VALID_IELOOP_BARS;
                    }
                    "--regen-bar" => {
                        i += 1;
                        let v = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-bar requires 0..=10".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --regen-bar".to_string())?;
                        if v > 10 {
                            return Err(format!("--regen-bar out of range (0..=10): {v}"));
                        }
                        eem.regen_bar_lvl = v;
                        eem.valid_mask |= EEM_VALID_IELOOP_BARS;
                    }
                    "--cap-to-elec" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--cap-to-elec")?;
                        eem.cap_to_elec_active = u8::from(on);
                        eem.valid_mask |= EEM_VALID_IELOOP_BARS;
                    }
                    "--avg-fuel" => {
                        i += 1;
                        let raw_s = tokens
                            .get(i)
                            .ok_or_else(|| "--avg-fuel requires 0..=16100 or sna".to_string())?;
                        eem.cluster_avg_fuel_raw = if raw_s.eq_ignore_ascii_case("sna") {
                            0xFFFF
                        } else {
                            raw_s
                                .parse::<u16>()
                                .map_err(|_| format!("invalid --avg-fuel '{raw_s}'"))?
                        };
                        eem.valid_mask |= EEM_VALID_CLUSTER_AVG;
                    }
                    "--dist-unit" => {
                        i += 1;
                        let raw_s = tokens
                            .get(i)
                            .ok_or_else(|| "--dist-unit requires km|mi|1|2".to_string())?;
                        eem.dist_unit_cfg = match *raw_s {
                            "1" | "km" | "metric" => 1,
                            "2" | "mi" | "miles" | "imperial" => 2,
                            other => {
                                return Err(format!(
                                    "invalid --dist-unit '{other}' (expected km|mi|1|2)"
                                ));
                            }
                        };
                        eem.valid_mask |= EEM_VALID_UNITS;
                    }
                    "--fuel-unit" => {
                        i += 1;
                        let raw_s = tokens
                            .get(i)
                            .ok_or_else(|| "--fuel-unit requires l100km|kml|1|2".to_string())?;
                        eem.fuel_unit_cfg = match *raw_s {
                            "1" | "l100km" | "l/100km" => 1,
                            "2" | "kml" | "km/l" => 2,
                            other => {
                                return Err(format!(
                                    "invalid --fuel-unit '{other}' (expected l100km|kml|1|2)"
                                ));
                            }
                        };
                        eem.valid_mask |= EEM_VALID_UNITS;
                    }
                    "--ctl-start" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--ctl-start")?;
                        if !dcdc_flags_explicit {
                            eem.dcdc_flags = 0;
                            dcdc_flags_explicit = true;
                        }
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_CTL_START;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_CTL_START;
                        }
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--dir-rly" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--dir-rly")?;
                        if !dcdc_flags_explicit {
                            eem.dcdc_flags = 0;
                            dcdc_flags_explicit = true;
                        }
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_DIR_CNNCT_RLY;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_DIR_CNNCT_RLY;
                        }
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--forced-term" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--forced-term")?;
                        if !dcdc_flags_explicit {
                            eem.dcdc_flags = 0;
                            dcdc_flags_explicit = true;
                        }
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_FORCED_TERM;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_FORCED_TERM;
                        }
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--rstrt-swtch" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--rstrt-swtch")?;
                        if !dcdc_flags_explicit {
                            eem.dcdc_flags = 0;
                            dcdc_flags_explicit = true;
                        }
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_RSTRT_SWTCH;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_RSTRT_SWTCH;
                        }
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--capa-dchrg" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--capa-dchrg")?;
                        if !dcdc_flags_explicit {
                            eem.dcdc_flags = 0;
                            dcdc_flags_explicit = true;
                        }
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_CAPA_DCHRG;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_CAPA_DCHRG;
                        }
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--out-u" => {
                        i += 1;
                        eem.dcdc_out_u_rq = tokens
                            .get(i)
                            .ok_or_else(|| "--out-u requires 0..=255".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --out-u".to_string())?;
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--over-u" => {
                        i += 1;
                        eem.dcdc_soc_chrg_over_u_rq = tokens
                            .get(i)
                            .ok_or_else(|| "--over-u requires 0..=255".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --over-u".to_string())?;
                        eem.valid_mask |= EEM_VALID_DCDC;
                    }
                    "--regen-ctl" => {
                        i += 1;
                        let v = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-ctl requires 0..=2".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --regen-ctl".to_string())?;
                        if v > 2 {
                            return Err(format!("--regen-ctl out of range (0..=2): {v}"));
                        }
                        eem.regen_ctl_stat = v;
                        eem.valid_mask |= EEM_VALID_IELOOP_WARN;
                    }
                    "--soc" => {
                        i += 1;
                        let v = tokens
                            .get(i)
                            .ok_or_else(|| "--soc requires 0..=100".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --soc".to_string())?;
                        if v > 100 {
                            return Err(format!("--soc out of range (0..=100): {v}"));
                        }
                        eem.cap_soc_pct_warn = v;
                        eem.valid_mask |= EEM_VALID_IELOOP_WARN;
                    }
                    "--regen-type" => {
                        i += 1;
                        eem.regen_type = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --regen-type".to_string())?;
                        eem.valid_mask |= EEM_VALID_REGEN_EQUIP | EEM_VALID_EQUIP_FLAGS;
                    }
                    "--fuel-type" => {
                        i += 1;
                        eem.fuel_type = tokens
                            .get(i)
                            .ok_or_else(|| "--fuel-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --fuel-type".to_string())?;
                        eem.valid_mask |= EEM_VALID_FUEL_EQUIP | EEM_VALID_EQUIP_FLAGS;
                    }
                    "--regen-w" => {
                        i += 1;
                        eem.regen_power_iel_raw = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-w requires u16".to_string())?
                            .parse::<u16>()
                            .map_err(|_| "invalid --regen-w".to_string())?;
                        eem.valid_mask |= EEM_VALID_IELOOP_TOTALS;
                    }
                    "--load-w" => {
                        i += 1;
                        eem.elec_load_iel_raw = tokens
                            .get(i)
                            .ok_or_else(|| "--load-w requires u16".to_string())?
                            .parse::<u16>()
                            .map_err(|_| "invalid --load-w".to_string())?;
                        eem.valid_mask |= EEM_VALID_IELOOP_TOTALS;
                    }
                    other => {
                        return Err(format!("unknown energy-economy option '{other}'"));
                    }
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::EnergyEconomy(
                    EnergyEconomyEvent::default(),
                )))
            } else if eem.valid_mask == 0 {
                Err("eco requires at least one flag (e.g. --bars, --avg-fuel, --soc, --regen-w, --reset)".to_string())
            } else {
                Ok(SimAction::Inject(SimInject::EnergyEconomy(eem)))
            }
        }
        "powertrain" | "pt" => {
            let mut pt = PowertrainTelemetry::default();
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--rpm" => {
                        i += 1;
                        pt.engine_rpm = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--rpm requires u16".to_string())?
                                .parse::<u16>()
                                .map_err(|_| "invalid --rpm".to_string())?,
                        );
                    }
                    "--speed" => {
                        i += 1;
                        let kph = tokens
                            .get(i)
                            .ok_or_else(|| "--speed requires kph".to_string())?
                            .parse::<f32>()
                            .map_err(|_| "invalid --speed".to_string())?;
                        if !(0.0..=300.0).contains(&kph) {
                            return Err(format!("--speed out of range (0..300 kph): {kph}"));
                        }
                        pt.pcm_speed_kph_x100 = Some((kph * 100.0).round() as u16);
                    }
                    "--pedal" => {
                        i += 1;
                        pt.accel_pedal_raw = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--pedal requires u16".to_string())?
                                .parse::<u16>()
                                .map_err(|_| "invalid --pedal".to_string())?,
                        );
                    }
                    "--coolant" => {
                        i += 1;
                        pt.coolant_temp_c = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--coolant requires i16 deg C".to_string())?
                                .parse::<i16>()
                                .map_err(|_| "invalid --coolant".to_string())?,
                        );
                    }
                    "--baro" => {
                        i += 1;
                        pt.baro_kpa = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--baro requires u16 kPa".to_string())?
                                .parse::<u16>()
                                .map_err(|_| "invalid --baro".to_string())?,
                        );
                    }
                    "--odo" => {
                        i += 1;
                        pt.odometer_km = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--odo requires u32 km".to_string())?
                                .parse::<u32>()
                                .map_err(|_| "invalid --odo".to_string())?,
                        );
                    }
                    "--ambient" => {
                        i += 1;
                        pt.ambient_temp_c = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--ambient requires i16 deg C".to_string())?
                                .parse::<i16>()
                                .map_err(|_| "invalid --ambient".to_string())?,
                        );
                    }
                    "--batt-mv" => {
                        i += 1;
                        pt.can_battery_mv = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--batt-mv requires u16 mV".to_string())?
                                .parse::<u16>()
                                .map_err(|_| "invalid --batt-mv".to_string())?,
                        );
                    }
                    "--fuel" => {
                        i += 1;
                        pt.fuel_level_raw = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--fuel requires u8".to_string())?
                                .parse::<u8>()
                                .map_err(|_| "invalid --fuel".to_string())?,
                        );
                    }
                    "--torque" => {
                        i += 1;
                        pt.steering_torque = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--torque requires i8".to_string())?
                                .parse::<i8>()
                                .map_err(|_| "invalid --torque".to_string())?,
                        );
                    }
                    "--epas" => {
                        i += 1;
                        pt.epas_assist_power = Some(
                            tokens
                                .get(i)
                                .ok_or_else(|| "--epas requires u8".to_string())?
                                .parse::<u8>()
                                .map_err(|_| "invalid --epas".to_string())?,
                        );
                    }
                    other => return Err(format!("unknown powertrain option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::Powertrain(
                    PowertrainTelemetry::default(),
                )))
            } else if pt.is_empty() {
                Err(
                    "powertrain requires at least one flag (e.g. --rpm, --coolant, --odo, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::Powertrain(pt)))
            }
        }
        "maintenance" | "maint" => {
            let mut m = MaintenanceEvent::default();
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--oil-life" => {
                        i += 1;
                        let raw_s = tokens
                            .get(i)
                            .ok_or_else(|| "--oil-life requires 0..=100 or sna".to_string())?;
                        m.oil_deterioration_pct = if raw_s.eq_ignore_ascii_case("sna") {
                            0xFF
                        } else {
                            let v = raw_s
                                .parse::<u8>()
                                .map_err(|_| format!("invalid --oil-life '{raw_s}'"))?;
                            if v > 100 {
                                return Err(format!("--oil-life out of range (0..=100): {v}"));
                            }
                            v
                        };
                        m.valid_mask |= MAINT_VALID_OIL_DTR_PCT;
                    }
                    "--oil-warn" => {
                        i += 1;
                        m.oil_deterioration_warn =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--oil-warn")?);
                        m.valid_mask |= MAINT_VALID_OIL_DTR_WARN;
                    }
                    "--oil-active" => {
                        i += 1;
                        m.oil_deterioration_active =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--oil-active")?);
                        m.valid_mask |= MAINT_VALID_OIL_DTR_ACTIVE;
                    }
                    "--oil-reset-echo" => {
                        i += 1;
                        m.oil_deterioration_reset_echo =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--oil-reset-echo")?);
                        m.valid_mask |= MAINT_VALID_OIL_DTR_RESET_ECHO;
                    }
                    "--oil-level" => {
                        i += 1;
                        m.oil_level_monitor = tokens
                            .get(i)
                            .ok_or_else(|| "--oil-level requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --oil-level".to_string())?;
                        m.valid_mask |= MAINT_VALID_OIL_LEVEL_MONITOR;
                    }
                    "--oil-level-warn" => {
                        i += 1;
                        m.oil_level_sens_warn =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--oil-level-warn")?);
                        m.valid_mask |= MAINT_VALID_OIL_LEVEL_SENS_WARN;
                    }
                    "--wrench" => {
                        i += 1;
                        m.maint_wrench_active =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--wrench")?);
                        m.valid_mask |= MAINT_VALID_MAINT_WRENCH;
                    }
                    "--fuel-type" => {
                        i += 1;
                        m.fuel_type = tokens
                            .get(i)
                            .ok_or_else(|| "--fuel-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --fuel-type".to_string())?;
                        m.valid_mask |= MAINT_VALID_FUEL_TYPE;
                    }
                    "--ols-variant" => {
                        i += 1;
                        m.ols_variant = tokens
                            .get(i)
                            .ok_or_else(|| "--ols-variant requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --ols-variant".to_string())?;
                        m.valid_mask |= MAINT_VALID_OLS_VARIANT;
                    }
                    other => return Err(format!("unknown maintenance option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::Maintenance(
                    MaintenanceEvent::default(),
                )))
            } else if m.valid_mask == 0 {
                Err("maintenance requires at least one flag (e.g. --oil-life, --oil-warn, --wrench, --reset)".to_string())
            } else {
                Ok(SimAction::Inject(SimInject::Maintenance(m)))
            }
        }
        "keyless" => {
            let mut k = KeylessDriverEvent::default();
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--driver" => {
                        i += 1;
                        let raw_s = tokens
                            .get(i)
                            .ok_or_else(|| "--driver requires 0..5|unknown".to_string())?;
                        let v = if raw_s.eq_ignore_ascii_case("unknown")
                            || raw_s.eq_ignore_ascii_case("none")
                        {
                            0u16
                        } else {
                            let n = raw_s
                                .parse::<u16>()
                                .map_err(|_| format!("invalid --driver '{raw_s}'"))?;
                            if n > 5 {
                                return Err(format!("--driver out of range (0..=5): {n}"));
                            }
                            n
                        };
                        k.engine_start_key = v;
                        k.valid_mask |= KEYLESS_VALID_START_KEY;
                    }
                    "--tx-no" => {
                        i += 1;
                        k.transmitter_no = tokens
                            .get(i)
                            .ok_or_else(|| "--tx-no requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --tx-no".to_string())?;
                        k.valid_mask |= KEYLESS_VALID_STATUS;
                    }
                    "--door-lock" => {
                        i += 1;
                        k.door_lock_state = tokens
                            .get(i)
                            .ok_or_else(|| "--door-lock requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --door-lock".to_string())?;
                        k.valid_mask |= KEYLESS_VALID_STATUS;
                    }
                    "--key-green" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--key-green")? {
                            k.key_flags |= KEY_FLAG_GREEN;
                        } else {
                            k.key_flags &= !KEY_FLAG_GREEN;
                        }
                        k.valid_mask |= KEYLESS_VALID_STATUS;
                    }
                    "--key-batt-low" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--key-batt-low")? {
                            k.key_flags |= KEY_FLAG_BATTERY_LOW;
                        } else {
                            k.key_flags &= !KEY_FLAG_BATTERY_LOW;
                        }
                        k.valid_mask |= KEYLESS_VALID_STATUS;
                    }
                    "--key-not-found" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--key-not-found")? {
                            k.key_flags |= KEY_FLAG_NOT_FOUND;
                        } else {
                            k.key_flags &= !KEY_FLAG_NOT_FOUND;
                        }
                        k.valid_mask |= KEYLESS_VALID_STATUS;
                    }
                    other => return Err(format!("unknown keyless option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::KeylessAndDriver(
                    KeylessDriverEvent::default(),
                )))
            } else if k.valid_mask == 0 {
                Err(
                    "keyless requires at least one flag (e.g. --driver, --key-green, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::KeylessAndDriver(k)))
            }
        }
        "body" => {
            let mut b = BodyLightingWipersEvent::default();
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--door-drv" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--door-drv")? {
                            b.doors_ajar_mask |= DOOR_AJAR_DRIVER;
                        } else {
                            b.doors_ajar_mask &= !DOOR_AJAR_DRIVER;
                        }
                        b.valid_mask |= BODY_VALID_DOORS;
                    }
                    "--door-psngr" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--door-psngr")? {
                            b.doors_ajar_mask |= DOOR_AJAR_PASSENGER;
                        } else {
                            b.doors_ajar_mask &= !DOOR_AJAR_PASSENGER;
                        }
                        b.valid_mask |= BODY_VALID_DOORS;
                    }
                    "--door-rl" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--door-rl")? {
                            b.doors_ajar_mask |= DOOR_AJAR_REAR_LEFT;
                        } else {
                            b.doors_ajar_mask &= !DOOR_AJAR_REAR_LEFT;
                        }
                        b.valid_mask |= BODY_VALID_DOORS;
                    }
                    "--door-rr" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--door-rr")? {
                            b.doors_ajar_mask |= DOOR_AJAR_REAR_RIGHT;
                        } else {
                            b.doors_ajar_mask &= !DOOR_AJAR_REAR_RIGHT;
                        }
                        b.valid_mask |= BODY_VALID_DOORS;
                    }
                    "--turn-left" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--turn-left")? {
                            b.turn_hazard_mask |= TURN_HAZARD_LEFT;
                        } else {
                            b.turn_hazard_mask &= !TURN_HAZARD_LEFT;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--turn-right" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--turn-right")? {
                            b.turn_hazard_mask |= TURN_HAZARD_RIGHT;
                        } else {
                            b.turn_hazard_mask &= !TURN_HAZARD_RIGHT;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--hazard" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--hazard")? {
                            b.turn_hazard_mask |= TURN_HAZARD_HAZARD;
                        } else {
                            b.turn_hazard_mask &= !TURN_HAZARD_HAZARD;
                        }
                        b.valid_mask |= BODY_VALID_STOP_HAZARD;
                    }
                    "--high-beam" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--high-beam")? {
                            b.exterior_lamp_mask |= EXT_LAMP_HIGH_BEAM;
                        } else {
                            b.exterior_lamp_mask &= !EXT_LAMP_HIGH_BEAM;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--front-fog" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--front-fog")? {
                            b.exterior_lamp_mask |= EXT_LAMP_FRONT_FOG;
                        } else {
                            b.exterior_lamp_mask &= !EXT_LAMP_FRONT_FOG;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--rear-fog" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--rear-fog")? {
                            b.exterior_lamp_mask |= EXT_LAMP_REAR_FOG;
                        } else {
                            b.exterior_lamp_mask &= !EXT_LAMP_REAR_FOG;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--park-lamps" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--park-lamps")? {
                            b.exterior_lamp_mask |= EXT_LAMP_PARK;
                        } else {
                            b.exterior_lamp_mask &= !EXT_LAMP_PARK;
                        }
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--brake-lamp" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--brake-lamp")? {
                            b.exterior_lamp_mask |= EXT_LAMP_STOP;
                        } else {
                            b.exterior_lamp_mask &= !EXT_LAMP_STOP;
                        }
                        b.valid_mask |= BODY_VALID_STOP_HAZARD;
                    }
                    "--rear-wiper" => {
                        i += 1;
                        b.rear_wiper_active =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--rear-wiper")?);
                        b.valid_mask |= BODY_VALID_FBCM;
                    }
                    "--headlight-mode" => {
                        i += 1;
                        b.headlight_mode = tokens
                            .get(i)
                            .ok_or_else(|| "--headlight-mode requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --headlight-mode".to_string())?;
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--front-wiper" => {
                        i += 1;
                        b.front_wiper_state = tokens
                            .get(i)
                            .ok_or_else(|| "--front-wiper requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --front-wiper".to_string())?;
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--washer-fluid" => {
                        i += 1;
                        b.washer_fluid_level = tokens
                            .get(i)
                            .ok_or_else(|| "--washer-fluid requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --washer-fluid".to_string())?;
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--brake-fluid" => {
                        i += 1;
                        b.brake_fluid_level = tokens
                            .get(i)
                            .ok_or_else(|| "--brake-fluid requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --brake-fluid".to_string())?;
                        b.valid_mask |= BODY_VALID_LIGHTS_WIPERS;
                    }
                    "--oil-press-warn" => {
                        i += 1;
                        b.oil_pressure_warn = tokens
                            .get(i)
                            .ok_or_else(|| "--oil-press-warn requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --oil-press-warn".to_string())?;
                        b.valid_mask |= BODY_VALID_FBCM;
                    }
                    other => return Err(format!("unknown body option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::BodyLightingWipers(
                    BodyLightingWipersEvent::default(),
                )))
            } else if b.valid_mask == 0 {
                Err(
                    "body requires at least one flag (e.g. --door-drv, --high-beam, --hazard, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::BodyLightingWipers(b)))
            }
        }
        "safety" => {
            // Preserve healthy parked Mazda3 GT RCM/BSM baselines (`ocs_status = 1`, `pad_ind = 2`,
            // `bsm_status = 1`, `rcta_status = 1`) unless explicitly overridden or `--reset`.
            let mut s = SafetyAdasEvent {
                ocs_status: 1,
                pad_ind: 2,
                bsm_status: 1,
                rcta_status: 1,
                ..SafetyAdasEvent::default()
            };
            let mut reset = false;
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--belt-drv" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--belt-drv")? {
                            s.occupant_flags |= OCCUPANT_BUCKLE_DRIVER;
                        } else {
                            s.occupant_flags &= !OCCUPANT_BUCKLE_DRIVER;
                        }
                        s.valid_mask |= SAFETY_VALID_RCM;
                    }
                    "--belt-psngr" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--belt-psngr")? {
                            s.occupant_flags |= OCCUPANT_BUCKLE_PASSENGER;
                        } else {
                            s.occupant_flags &= !OCCUPANT_BUCKLE_PASSENGER;
                        }
                        s.valid_mask |= SAFETY_VALID_RCM;
                    }
                    "--airbag-warn" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--airbag-warn")? {
                            s.occupant_flags |= OCCUPANT_AIRBAG_WARN;
                        } else {
                            s.occupant_flags &= !OCCUPANT_AIRBAG_WARN;
                        }
                        s.valid_mask |= SAFETY_VALID_RCM;
                    }
                    "--bsm-off" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--bsm-off")? {
                            s.bsm_rcta_flags |= BSM_RCTA_BSM_OFF;
                        } else {
                            s.bsm_rcta_flags &= !BSM_RCTA_BSM_OFF;
                        }
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--rcta-off" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--rcta-off")? {
                            s.bsm_rcta_flags |= BSM_RCTA_OFF;
                        } else {
                            s.bsm_rcta_flags &= !BSM_RCTA_OFF;
                        }
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--tpms-buzz" => {
                        i += 1;
                        s.tpms_buzzer =
                            u8::from(parse_on_off(tokens.get(i).copied(), "--tpms-buzz")?);
                        s.valid_mask |= SAFETY_VALID_TPMS;
                    }
                    "--bsm-left" => {
                        i += 1;
                        s.bsm_warn_left = tokens
                            .get(i)
                            .ok_or_else(|| "--bsm-left requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --bsm-left".to_string())?;
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--bsm-right" => {
                        i += 1;
                        s.bsm_warn_right = tokens
                            .get(i)
                            .ok_or_else(|| "--bsm-right requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --bsm-right".to_string())?;
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--bsm-status" => {
                        i += 1;
                        s.bsm_status = tokens
                            .get(i)
                            .ok_or_else(|| "--bsm-status requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --bsm-status".to_string())?;
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--rcta-status" => {
                        i += 1;
                        s.rcta_status = tokens
                            .get(i)
                            .ok_or_else(|| "--rcta-status requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --rcta-status".to_string())?;
                        s.valid_mask |= SAFETY_VALID_BSM;
                    }
                    "--tpms-lamp" => {
                        i += 1;
                        s.tpms_lamp = tokens
                            .get(i)
                            .ok_or_else(|| "--tpms-lamp requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --tpms-lamp".to_string())?;
                        s.valid_mask |= SAFETY_VALID_TPMS;
                    }
                    "--tpms-disp" => {
                        i += 1;
                        s.tpms_display = tokens
                            .get(i)
                            .ok_or_else(|| "--tpms-disp requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --tpms-disp".to_string())?;
                        s.valid_mask |= SAFETY_VALID_TPMS;
                    }
                    other => return Err(format!("unknown safety option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::SafetyAndAdas(
                    SafetyAdasEvent::default(),
                )))
            } else if s.valid_mask == 0 {
                Err(
                    "safety requires at least one flag (e.g. --belt-drv, --bsm-left, --tpms-lamp, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::SafetyAndAdas(s)))
            }
        }
        "vehicle-clock" | "vehicle_clock" => {
            if tokens.len() < 2 {
                return Err(
                    "usage: vehicle-clock [--grt-ds N] [--ig-timer N] [--power-mode N] [--mono-ms N] [--reset]"
                        .to_string(),
                );
            }
            let mut vc = VehicleClockEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--grt-ds" => {
                        i += 1;
                        let raw = tokens
                            .get(i)
                            .ok_or_else(|| "--grt-ds requires u32".to_string())?
                            .parse::<u32>()
                            .map_err(|_| "invalid --grt-ds".to_string())?;
                        if raw == VEHICLE_CLOCK_GRT_SNA {
                            return Err("--grt-ds must be < 0xFFFFFFFF (SNA sentinel)".to_string());
                        }
                        vc.global_real_time_ds = raw;
                        vc.flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
                    }
                    "--ig-timer" => {
                        i += 1;
                        let raw = tokens
                            .get(i)
                            .ok_or_else(|| "--ig-timer requires u16".to_string())?
                            .parse::<u16>()
                            .map_err(|_| "invalid --ig-timer".to_string())?;
                        if raw == VEHICLE_CLOCK_IG_TIMER_SNA {
                            return Err("--ig-timer must be < 0xFFFF (SNA sentinel)".to_string());
                        }
                        vc.ig_on_timer_s = raw;
                        vc.flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
                    }
                    "--power-mode" => {
                        i += 1;
                        let raw = tokens
                            .get(i)
                            .ok_or_else(|| "--power-mode requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --power-mode".to_string())?;
                        if raw == VEHICLE_CLOCK_POWER_MODE_SNA {
                            return Err("--power-mode must be < 0xFF (SNA sentinel)".to_string());
                        }
                        vc.power_mode_raw = raw;
                        vc.flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
                    }
                    "--mono-ms" => {
                        i += 1;
                        vc.observed_mono_ms = tokens
                            .get(i)
                            .ok_or_else(|| "--mono-ms requires u64".to_string())?
                            .parse::<u64>()
                            .map_err(|_| "invalid --mono-ms".to_string())?;
                    }
                    other => return Err(format!("unknown vehicle-clock option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::VehicleClock(
                    VehicleClockEvent::default(),
                )))
            } else if vc.is_empty() {
                Err(
                    "vehicle-clock requires at least one flag (e.g. --grt-ds, --ig-timer, --power-mode, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::VehicleClock(vc)))
            }
        }
        "capabilities" | "caps" => {
            let mut c = VehicleCapabilitiesEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--bose" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--bose")? {
                            c.feature_flags |= VEH_CAP_FEAT_BOSE;
                            c.amp_type = 2;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_BOSE;
                            c.amp_type = 0;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF10;
                    }
                    "--ieloop" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--ieloop")? {
                            c.feature_flags |= VEH_CAP_FEAT_IELOOP;
                            c.regen_type = 2;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_IELOOP;
                            c.regen_type = 0;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF10;
                    }
                    "--bisg" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--bisg")? {
                            c.feature_flags |= VEH_CAP_FEAT_BISG;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_BISG;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF10;
                    }
                    "--bsm" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--bsm")? {
                            c.feature_flags |= VEH_CAP_FEAT_BSM;
                            c.bsm_type = 2;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_BSM;
                            c.bsm_type = 0;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF07;
                    }
                    "--psm" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--psm")? {
                            c.feature_flags |= VEH_CAP_FEAT_PSM;
                            c.psm_type = 1;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_PSM;
                            c.psm_type = 0;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF04;
                    }
                    "--mrcc" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--mrcc")? {
                            c.feature_flags |= VEH_CAP_FEAT_MRCC_PCS;
                            c.pcs_mrcc_type = 7;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_MRCC_PCS;
                            c.pcs_mrcc_type = 0;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF05;
                    }
                    "--fsc-lka" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--fsc-lka")? {
                            c.feature_flags |= VEH_CAP_FEAT_FSC_LKA;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_FSC_LKA;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF06;
                    }
                    "--hud-active" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--hud-active")? {
                            c.feature_flags |= VEH_CAP_FEAT_HUD_ACTIVE;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_HUD_ACTIVE;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_HEC_0134;
                    }
                    "--hud-type" => {
                        i += 1;
                        c.hud_type = tokens
                            .get(i)
                            .ok_or_else(|| "--hud-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --hud-type".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_HEC_0134;
                    }
                    "--auto-light-off" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--auto-light-off")? {
                            c.feature_flags |= VEH_CAP_FEAT_AUTO_LIGHT_OFF;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_AUTO_LIGHT_OFF;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_WIPER_0101;
                    }
                    "--carplay-oem" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--carplay-oem")? {
                            c.feature_flags |= VEH_CAP_FEAT_CARPLAY_OEM;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_CARPLAY_OEM;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF11_P1;
                    }
                    "--top-view" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--top-view")? {
                            c.feature_flags |= VEH_CAP_FEAT_TOP_VIEW;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_TOP_VIEW;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF11_P1;
                    }
                    "--rear-wide" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--rear-wide")? {
                            c.feature_flags |= VEH_CAP_FEAT_REAR_WIDE_VIEW;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_REAR_WIDE_VIEW;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF11_P1;
                    }
                    "--driver-id-ui" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--driver-id-ui")? {
                            c.feature_flags |= VEH_CAP_FEAT_DRIVER_ID_UI;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_DRIVER_ID_UI;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF11_P1;
                    }
                    "--aa-oem" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--aa-oem")? {
                            c.feature_flags |= VEH_CAP_FEAT_AA_OEM;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_AA_OEM;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF11_P2;
                    }
                    "--lhd" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--lhd")? {
                            c.feature_flags |= VEH_CAP_FEAT_LHD;
                        } else {
                            c.feature_flags &= !VEH_CAP_FEAT_LHD;
                        }
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--brand" => {
                        i += 1;
                        c.brand = tokens
                            .get(i)
                            .ok_or_else(|| "--brand requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --brand".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--vehicle-type" => {
                        i += 1;
                        c.vehicle_type = tokens
                            .get(i)
                            .ok_or_else(|| "--vehicle-type requires u16".to_string())?
                            .parse::<u16>()
                            .map_err(|_| "invalid --vehicle-type".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--body-style" => {
                        i += 1;
                        c.body_style = tokens
                            .get(i)
                            .ok_or_else(|| "--body-style requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --body-style".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--fuel-cap" => {
                        i += 1;
                        c.fuel_capability = tokens
                            .get(i)
                            .ok_or_else(|| "--fuel-cap requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --fuel-cap".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--gearbox" => {
                        i += 1;
                        c.gearbox_type = tokens
                            .get(i)
                            .ok_or_else(|| "--gearbox requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --gearbox".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C103;
                    }
                    "--tire-mm" => {
                        i += 1;
                        let mm = tokens
                            .get(i)
                            .ok_or_else(|| "--tire-mm requires u16 (1..=65534)".to_string())?
                            .parse::<u16>()
                            .map_err(|_| "invalid --tire-mm".to_string())?;
                        if mm == 0 || mm == u16::MAX {
                            return Err("--tire-mm must be in 1..=65534 (0/65535 SNA)".to_string());
                        }
                        c.tire_circumference_mm = mm;
                        c.observed_blocks_mask |= VEH_CAP_BLK_C104;
                    }
                    "--dest" => {
                        i += 1;
                        c.destination_region = tokens
                            .get(i)
                            .ok_or_else(|| "--dest requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --dest".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF01;
                    }
                    "--drive" => {
                        i += 1;
                        c.drive_type = tokens
                            .get(i)
                            .ok_or_else(|| "--drive requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --drive".to_string())?;
                        c.observed_blocks_mask |= VEH_CAP_BLK_BF01;
                    }
                    other => return Err(format!("unknown capabilities option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::VehicleCapabilities(
                    VehicleCapabilitiesEvent::default(),
                )))
            } else if c.is_empty() {
                Err(
                    "capabilities requires at least one flag (e.g. --bose, --bsm, --tire-mm, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::VehicleCapabilities(c)))
            }
        }
        "parking" | "sonar" => {
            let mut p = ParkingSensorsEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--active" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--active")? {
                            p.status_flags |= PARKING_STATUS_ACTIVE;
                        } else {
                            p.status_flags &= !PARKING_STATUS_ACTIVE;
                        }
                        p.valid_mask |= PARKING_VALID_SONAR_0114;
                    }
                    "--error" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--error")? {
                            p.status_flags |= PARKING_STATUS_ERROR;
                        } else {
                            p.status_flags &= !PARKING_STATUS_ERROR;
                        }
                        p.valid_mask |= PARKING_VALID_SONAR_0114;
                    }
                    "--disp-req" => {
                        i += 1;
                        if parse_on_off(tokens.get(i).copied(), "--disp-req")? {
                            p.status_flags |= PARKING_STATUS_DISP_REQ;
                        } else {
                            p.status_flags &= !PARKING_STATUS_DISP_REQ;
                        }
                        p.valid_mask |= PARKING_VALID_SONAR_0114;
                    }
                    "--sys-var" => {
                        i += 1;
                        p.sys_variation = tokens
                            .get(i)
                            .ok_or_else(|| "--sys-var requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --sys-var".to_string())?;
                        p.valid_mask |= PARKING_VALID_SONAR_0114;
                    }
                    "--zones" => {
                        i += 1;
                        let raw = tokens.get(i).ok_or_else(|| {
                            "--zones requires FL,FC,FR,RL,RC,RR (0..=7)".to_string()
                        })?;
                        let parts: Vec<&str> = raw.split(',').collect();
                        if parts.len() != 6 {
                            return Err(format!(
                                "--zones requires 6 comma-separated values FL,FC,FR,RL,RC,RR (got {})",
                                parts.len()
                            ));
                        }
                        for (idx, part) in parts.iter().enumerate() {
                            let v = part
                                .trim()
                                .parse::<u8>()
                                .map_err(|_| format!("invalid --zones element '{part}'"))?;
                            if v > 7 {
                                return Err(format!("--zones level out of range (0..=7): {v}"));
                            }
                            p.zones[idx] = v;
                        }
                        p.valid_mask |= PARKING_VALID_SONAR_0114;
                    }
                    "--cam-view" => {
                        i += 1;
                        p.camera_view_status = tokens
                            .get(i)
                            .ok_or_else(|| "--cam-view requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --cam-view".to_string())?;
                        p.valid_mask |= PARKING_VALID_VIEW_0102;
                    }
                    "--view-sys" => {
                        i += 1;
                        p.view_system_status = tokens
                            .get(i)
                            .ok_or_else(|| "--view-sys requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --view-sys".to_string())?;
                        p.valid_mask |= PARKING_VALID_VIEW_0102;
                    }
                    other => return Err(format!("unknown parking option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::ParkingSensors(
                    ParkingSensorsEvent::default(),
                )))
            } else if p.is_empty() {
                Err(
                    "parking requires at least one flag (e.g. --active, --zones, --cam-view, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::ParkingSensors(p)))
            }
        }
        "dynamics" | "imu" => {
            let mut d = VehicleDynamicsEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--yaw" => {
                        i += 1;
                        let deg_s = tokens
                            .get(i)
                            .ok_or_else(|| "--yaw requires deg/s (-77.0..=77.0)".to_string())?
                            .parse::<f64>()
                            .map_err(|_| "invalid --yaw".to_string())?;
                        if !deg_s.is_finite() || !(-77.0..=77.0).contains(&deg_s) {
                            return Err(format!(
                                "--yaw out of range (-77.0..=77.0 deg/s): {deg_s}"
                            ));
                        }
                        let yaw_x10 = (deg_s * 10.0).round() as i16;
                        let cnt: u8 = 5;
                        let sum_raw = ((deg_s * 26.5 + 2047.0) * f64::from(cnt))
                            .round()
                            .clamp(0.0, 20_465.0) as u16;
                        d.yaw_sample_count = cnt;
                        d.yaw_rate_sum_raw = sum_raw;
                        d.yaw_rate_deg_s_x10 = yaw_x10;
                        d.valid_mask |= DYNAMICS_VALID_YAW;
                    }
                    "--long-accel" => {
                        i += 1;
                        let m_s2 = tokens
                            .get(i)
                            .ok_or_else(|| {
                                "--long-accel requires m/s^2 (-40.0..=41.91)".to_string()
                            })?
                            .parse::<f64>()
                            .map_err(|_| "invalid --long-accel".to_string())?;
                        if !m_s2.is_finite() || !(-40.0..=41.91).contains(&m_s2) {
                            return Err(format!(
                                "--long-accel out of range (-40.0..=41.91 m/s^2): {m_s2}"
                            ));
                        }
                        let cm_s2 = (m_s2 * 100.0).round() as i16;
                        d.long_accel_qf = 3;
                        d.long_accel_raw = (i32::from(cm_s2) + 4000) as u16;
                        d.long_accel_cm_s2 = cm_s2;
                        d.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
                    }
                    "--lat-accel" => {
                        i += 1;
                        let m_s2 = tokens
                            .get(i)
                            .ok_or_else(|| {
                                "--lat-accel requires m/s^2 (-40.0..=41.91)".to_string()
                            })?
                            .parse::<f64>()
                            .map_err(|_| "invalid --lat-accel".to_string())?;
                        if !m_s2.is_finite() || !(-40.0..=41.91).contains(&m_s2) {
                            return Err(format!(
                                "--lat-accel out of range (-40.0..=41.91 m/s^2): {m_s2}"
                            ));
                        }
                        let cm_s2 = (m_s2 * 100.0).round() as i16;
                        d.lat_accel_qf = 3;
                        d.lat_accel_raw = (i32::from(cm_s2) + 4000) as u16;
                        d.lat_accel_cm_s2 = cm_s2;
                        d.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
                    }
                    "--brake-kpa" => {
                        i += 1;
                        let kpa = tokens
                            .get(i)
                            .ok_or_else(|| "--brake-kpa requires kPa (-5000..=19969)".to_string())?
                            .parse::<i16>()
                            .map_err(|_| "invalid --brake-kpa".to_string())?;
                        if !(-5_000..=19_969).contains(&kpa) {
                            return Err(format!(
                                "--brake-kpa out of range (-5000..=19969 kPa): {kpa}"
                            ));
                        }
                        let raw = (((i64::from(kpa) + 5_000) * 1_000 + 16_384) / 32_768)
                            .clamp(0, 762) as u16;
                        d.brake_pressure_qf = 3;
                        d.brake_pressure_raw = raw;
                        d.brake_pressure_kpa = kpa;
                        d.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
                    }
                    other => return Err(format!("unknown dynamics option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::VehicleDynamics(
                    VehicleDynamicsEvent::default(),
                )))
            } else if !d.has_any_valid_sensor() {
                Err(
                    "dynamics requires at least one flag (e.g. --yaw, --long-accel, --lat-accel, --brake-kpa, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::VehicleDynamics(d)))
            }
        }
        "hud-status" | "hud_status" | "hud" => {
            let mut h = HudStatusEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                match tokens[i] {
                    "--reset" => reset = true,
                    "--equipped" => {
                        i += 1;
                        let v = parse_on_off(tokens.get(i).copied(), "--equipped")?;
                        h.equipped = u8::from(v);
                        h.valid_mask |= HUD_VALID_EQUIPPED;
                    }
                    "--active" => {
                        i += 1;
                        let v = parse_on_off(tokens.get(i).copied(), "--active")?;
                        h.active = u8::from(v);
                        h.valid_mask |= HUD_VALID_ACTIVE;
                    }
                    "--type" => {
                        i += 1;
                        let raw = *tokens.get(i).ok_or_else(|| {
                            "--type requires none|mono|color|j78|0..3".to_string()
                        })?;
                        h.hud_type = match raw.to_ascii_lowercase().as_str() {
                            "none" | "0" => HUD_TYPE_NONE,
                            "mono" | "mono-combiner" | "1" => HUD_TYPE_MONO_COMBINER,
                            "color" | "color-combiner" | "2" => HUD_TYPE_COLOR_COMBINER,
                            "j78" | "windshield" | "3" => HUD_TYPE_J78_WINDSHIELD,
                            other => {
                                return Err(format!(
                                    "invalid --type '{other}' (expected none|mono|color|j78|0..3)"
                                ));
                            }
                        };
                        h.valid_mask |= HUD_VALID_TYPE;
                    }
                    "--owner" => {
                        i += 1;
                        let raw = *tokens.get(i).ok_or_else(|| {
                            "--owner requires none|native|carplay|guest|0..2".to_string()
                        })?;
                        h.owner = match raw.to_ascii_lowercase().as_str() {
                            "none" | "off" | "255" => HUD_OWNER_NONE,
                            "native" | "native-maps" | "0" => HudGuidanceSource::NativeMaps as u8,
                            "carplay" | "1" => HudGuidanceSource::Carplay as u8,
                            "guest" | "2" => HudGuidanceSource::Guest as u8,
                            other => {
                                return Err(format!(
                                    "invalid --owner '{other}' (expected none|native|carplay|guest|0..2)"
                                ));
                            }
                        };
                        h.valid_mask |= HUD_VALID_OWNER;
                    }
                    "--tsr-mode" => {
                        i += 1;
                        let v: u8 = tokens
                            .get(i)
                            .ok_or_else(|| "--tsr-mode requires 0..254".to_string())?
                            .parse()
                            .map_err(|_| "invalid --tsr-mode".to_string())?;
                        if v == 0xff {
                            return Err("--tsr-mode 255 is SNA; expected 0..=254".to_string());
                        }
                        h.tsr_mode = v;
                        h.valid_mask |= HUD_VALID_TSR;
                    }
                    "--tsr-status" => {
                        i += 1;
                        let v: u8 = tokens
                            .get(i)
                            .ok_or_else(|| "--tsr-status requires 0..254".to_string())?
                            .parse()
                            .map_err(|_| "invalid --tsr-status".to_string())?;
                        if v == 0xff {
                            return Err("--tsr-status 255 is SNA; expected 0..=254".to_string());
                        }
                        h.tsr_status = v;
                        h.valid_mask |= HUD_VALID_TSR;
                    }
                    other => return Err(format!("unknown hud-status option '{other}'")),
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::HudStatus(
                    HudStatusEvent::default(),
                )))
            } else if h.is_empty() {
                Err(
                    "hud-status requires at least one flag (e.g. --equipped, --active, --type, --owner, --tsr-mode, --tsr-status, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::HudStatus(h)))
            }
        }
        "warnings" | "warn" => {
            const ALL_WARN_SRCS: u32 =
                WARN_SRC_0157 | WARN_SRC_0106 | WARN_SRC_0143 | WARN_SRC_0102 | WARN_SRC_0158;
            let mut w = VehicleWarningsEvent::default();
            let mut reset = false;
            let mut i = 1usize;
            while i < tokens.len() {
                let flag = tokens[i];
                match flag {
                    "--reset" => reset = true,
                    "--clear" => {
                        w.valid_mask |= ALL_WARN_SRCS;
                        w.warning_bits_lo = 0;
                        w.coolant_warn_raw = 0;
                        w.tpms_state_raw = 0;
                        w.epb_disp_raw = 0;
                    }
                    "--coolant-raw" => {
                        i += 1;
                        let v: u8 = tokens
                            .get(i)
                            .ok_or_else(|| "--coolant-raw requires 0..254".to_string())?
                            .parse()
                            .map_err(|_| "invalid --coolant-raw".to_string())?;
                        if v == 0xff {
                            return Err("--coolant-raw 255 is SNA; expected 0..=254".to_string());
                        }
                        w.valid_mask |= WARN_SRC_0143;
                        w.coolant_warn_raw = v;
                        if v == 1 || v == 2 {
                            w.warning_bits_lo |= WARN_COOLANT_TEMP_HIGH;
                        } else {
                            w.warning_bits_lo &= !WARN_COOLANT_TEMP_HIGH;
                        }
                    }
                    "--tpms-raw" => {
                        i += 1;
                        let v: u8 = tokens
                            .get(i)
                            .ok_or_else(|| "--tpms-raw requires 0..254".to_string())?
                            .parse()
                            .map_err(|_| "invalid --tpms-raw".to_string())?;
                        if v == 0xff {
                            return Err("--tpms-raw 255 is SNA; expected 0..=254".to_string());
                        }
                        w.valid_mask |= WARN_SRC_0143;
                        w.tpms_state_raw = v;
                        if (1..=5).contains(&v) {
                            w.warning_bits_lo |= WARN_TPMS;
                        } else {
                            w.warning_bits_lo &= !WARN_TPMS;
                        }
                    }
                    "--epb-raw" => {
                        i += 1;
                        let v: u8 = tokens
                            .get(i)
                            .ok_or_else(|| "--epb-raw requires 0..254".to_string())?
                            .parse()
                            .map_err(|_| "invalid --epb-raw".to_string())?;
                        if v == 0xff {
                            return Err("--epb-raw 255 is SNA; expected 0..=254".to_string());
                        }
                        w.valid_mask |= WARN_SRC_0102;
                        w.epb_disp_raw = v;
                        if v == 1 {
                            w.warning_bits_lo |= WARN_EPB_MALFUNCTION;
                        } else {
                            w.warning_bits_lo &= !WARN_EPB_MALFUNCTION;
                        }
                    }
                    _ => {
                        let Some((src, bit)) = (match flag {
                            "--mil" => Some((WARN_SRC_0157, WARN_MIL)),
                            "--glowplug" => Some((WARN_SRC_0157, WARN_GLOWPLUG)),
                            "--battery" => Some((WARN_SRC_0157, WARN_BATTERY_CHARGING)),
                            "--fuel-cap" => Some((WARN_SRC_0157, WARN_FUEL_CAP_OFF)),
                            "--oil-pressure" => Some((WARN_SRC_0157, WARN_OIL_PRESSURE)),
                            "--fuel-filter" => Some((WARN_SRC_0157, WARN_FUEL_FILTER)),
                            "--oil-dtr" => Some((WARN_SRC_0157, WARN_OIL_DETERIORATE)),
                            "--dpf" => Some((WARN_SRC_0157, WARN_DPF)),
                            "--sediment" => Some((WARN_SRC_0157, WARN_SEDIMENT)),
                            "--oil-level" => Some((WARN_SRC_0157, WARN_OIL_LEVEL)),
                            "--etc" => Some((WARN_SRC_0157, WARN_ETC)),
                            "--after-run-cool" => Some((WARN_SRC_0157, WARN_AFTER_RUN_COOL)),
                            "--global-config" => Some((WARN_SRC_0106, WARN_GLOBAL_CONFIG)),
                            "--oil-psol" => Some((WARN_SRC_0106, WARN_OIL_PSOL)),
                            "--brake-sw" => Some((WARN_SRC_0106, WARN_BRAKE_SW_FAIL)),
                            "--bms" => Some((WARN_SRC_0106, WARN_BMS)),
                            "--regen-brk" => Some((WARN_SRC_0106, WARN_REGEN_BRK_FAIL)),
                            "--coolant-high" => Some((WARN_SRC_0143, WARN_COOLANT_TEMP_HIGH)),
                            "--freeze" => Some((WARN_SRC_0143, WARN_FREEZE_ICE)),
                            "--low-fuel" => Some((WARN_SRC_0143, WARN_LOW_FUEL)),
                            "--tpms" => Some((WARN_SRC_0143, WARN_TPMS)),
                            "--awd" => Some((WARN_SRC_0143, WARN_AWD_4X4)),
                            "--epb-red" => Some((WARN_SRC_0102, WARN_EPB_RED)),
                            "--epb-fault" => Some((WARN_SRC_0102, WARN_EPB_MALFUNCTION)),
                            "--bonnet" => Some((WARN_SRC_0102, WARN_ACTIVE_BONNET)),
                            "--evp" => Some((WARN_SRC_0102, WARN_EVP_MALFUNCTION)),
                            "--runflat" => Some((WARN_SRC_0102, WARN_RUNFLAT)),
                            "--oil-level-pt" => Some((WARN_SRC_0158, WARN_OIL_LEVEL_PT)),
                            "--over-rev" => Some((WARN_SRC_0158, WARN_OVER_REV)),
                            _ => None,
                        }) else {
                            return Err(format!("unknown warnings option '{flag}'"));
                        };
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), flag)?;
                        w.valid_mask |= src;
                        if on {
                            w.warning_bits_lo |= bit;
                            if bit == WARN_COOLANT_TEMP_HIGH
                                && !(1..=2).contains(&w.coolant_warn_raw)
                            {
                                w.coolant_warn_raw = 1;
                            } else if bit == WARN_TPMS && !(1..=5).contains(&w.tpms_state_raw) {
                                w.tpms_state_raw = 1;
                            } else if bit == WARN_EPB_MALFUNCTION && w.epb_disp_raw != 1 {
                                w.epb_disp_raw = 1;
                            }
                        } else {
                            w.warning_bits_lo &= !bit;
                            if bit == WARN_COOLANT_TEMP_HIGH
                                && (w.coolant_warn_raw == 1 || w.coolant_warn_raw == 2)
                            {
                                w.coolant_warn_raw = 0;
                            } else if bit == WARN_TPMS && (1..=5).contains(&w.tpms_state_raw) {
                                w.tpms_state_raw = 0;
                            } else if bit == WARN_EPB_MALFUNCTION && w.epb_disp_raw == 1 {
                                w.epb_disp_raw = 0;
                            }
                        }
                    }
                }
                i += 1;
            }
            if reset {
                Ok(SimAction::Inject(SimInject::VehicleWarnings(
                    VehicleWarningsEvent::default(),
                )))
            } else if w.is_empty() {
                Err(
                    "warnings requires at least one flag (e.g. --mil on, --coolant-raw 3, --clear, --reset)"
                        .to_string(),
                )
            } else {
                Ok(SimAction::Inject(SimInject::VehicleWarnings(w)))
            }
        }
        "bt-ssp" | "bt_ssp" => {
            let Some(&first) = tokens.get(1) else {
                return Err("usage: bt-ssp <clear | <address> <passkey> [name...]>".to_string());
            };
            if matches!(first, "clear" | "off" | "cancel") {
                return Ok(SimAction::Inject(SimInject::BtSsp {
                    address: String::new(),
                    name: String::new(),
                    passkey: 0,
                    clear: true,
                }));
            }
            let raw_passkey = tokens
                .get(2)
                .ok_or_else(|| "usage: bt-ssp <address> <passkey> [name...]".to_string())?;
            let passkey = raw_passkey
                .parse::<u32>()
                .map_err(|_| format!("invalid bt-ssp passkey '{raw_passkey}'"))?;
            let name = if tokens.len() > 3 {
                tokens[3..].join(" ")
            } else {
                "Simulated Phone".to_string()
            };
            Ok(SimAction::Inject(SimInject::BtSsp {
                address: first.to_string(),
                name,
                passkey,
                clear: false,
            }))
        }
        "bt-device" | "bt_device" => {
            let Some(&first) = tokens.get(1) else {
                return Err(
                    "usage: bt-device <clear | <address> <name...> [connected|connecting|paired]>"
                        .to_string(),
                );
            };
            if matches!(first, "clear" | "none") {
                return Ok(SimAction::Inject(SimInject::BtDevices(Vec::new())));
            }
            if tokens.len() < 3 {
                return Err(
                    "usage: bt-device <address> <name...> [connected|connecting|paired]"
                        .to_string(),
                );
            }
            let parse_bt_state = |s: &str| -> Option<(bool, bool)> {
                match s {
                    "connected" | "on" => Some((true, false)),
                    "connecting" => Some((false, true)),
                    "paired" | "disconnected" | "off" => Some((false, false)),
                    _ => None,
                }
            };
            let mut name_parts: Vec<&str> = Vec::new();
            let mut explicit_state: Option<(bool, bool)> = None;
            let mut i = 2;
            while i < tokens.len() {
                if tokens[i] == "--state" {
                    i += 1;
                    let raw = tokens.get(i).copied().ok_or_else(|| {
                        "--state requires connected|connecting|paired".to_string()
                    })?;
                    explicit_state = Some(parse_bt_state(raw).ok_or_else(|| {
                        format!(
                            "invalid bt-device state '{raw}' (expected connected|connecting|paired)"
                        )
                    })?);
                } else {
                    name_parts.push(tokens[i]);
                }
                i += 1;
            }
            let (connected, connecting) = if let Some(st) = explicit_state {
                st
            } else if name_parts.len() >= 2 {
                if let Some(st) = parse_bt_state(name_parts[name_parts.len() - 1]) {
                    name_parts.pop();
                    st
                } else {
                    (false, false)
                }
            } else {
                (false, false)
            };
            let name = name_parts.join(" ");
            if name.is_empty() {
                return Err(
                    "usage: bt-device <address> <name...> [connected|connecting|paired]"
                        .to_string(),
                );
            }
            Ok(SimAction::Inject(SimInject::BtDevices(vec![
                BluetoothDevice {
                    address: first.to_string(),
                    name,
                    connected,
                    connecting,
                },
            ])))
        }
        "screenshot" => {
            let raw = tokens
                .get(1)
                .ok_or_else(|| "usage: screenshot <FILE.png>".to_string())?;
            Ok(SimAction::Screenshot(PathBuf::from(raw)))
        }
        "sleep" => {
            let raw = tokens
                .get(1)
                .ok_or_else(|| "usage: sleep <ms>".to_string())?;
            let ms: u64 = raw
                .parse()
                .map_err(|_| format!("invalid sleep ms '{raw}'"))?;
            Ok(SimAction::SleepMs(ms))
        }
        "wait-ready" | "wait_ready" => {
            let timeout_ms = match tokens.get(1) {
                Some(raw) => {
                    let ms: u64 = raw
                        .parse()
                        .map_err(|_| format!("invalid wait-ready timeout_ms '{raw}'"))?;
                    if ms == 0 {
                        return Err("wait-ready timeout_ms must be >= 1".to_string());
                    }
                    ms
                }
                None => DEFAULT_WAIT_READY_TIMEOUT_MS,
            };
            Ok(SimAction::WaitReady { timeout_ms })
        }
        other => {
            let names: Vec<&str> = SCRIPT_COMMANDS.iter().map(|c| c.command).collect();
            Err(format!(
                "unknown inject command '{other}' (try: {})",
                names.join(", ")
            ))
        }
    }
}

/// Tokenize one scenario script line with shell-style `"..."` / `'...'` quoting and `#` comments.
fn tokenize_script_line(raw_line: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw_line.chars().peekable();

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\') {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push(ch);
                    }
                } else {
                    cur.push(ch);
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '#' => break,
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            '"' | '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            other => {
                cur.push(other);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote".to_string());
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

/// Parse a multi-line scenario script (ignoring blank lines and `#` comments).
pub fn parse_script(text: &str) -> Result<Vec<SimAction>, String> {
    let mut actions = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let owned_tokens =
            tokenize_script_line(raw_line).map_err(|e| format!("script line {}: {e}", idx + 1))?;
        if owned_tokens.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = owned_tokens.iter().map(String::as_str).collect();
        let action = parse_command(&tokens).map_err(|e| format!("script line {}: {e}", idx + 1))?;
        actions.push(action);
    }
    Ok(actions)
}

/// Wait until the Guest announces readiness (`MzdFlags::GUEST_READY` in `state.shm` or
/// regular non-symlink `<run_dir>/healthy` written by Layer 1 upon `CmdGuestReady`), or abort
/// promptly if `abort` is signaled (e.g. Guest process exited before becoming ready).
pub fn wait_for_guest_ready_until(
    run_dir: &Path,
    timeout_ms: u64,
    abort: Option<&AtomicBool>,
) -> Result<(), String> {
    let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
    let healthy_path = endpoint_path(run_dir, HEALTHY_FILE);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut reader: Option<StateShmReader> = None;

    loop {
        if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
            return Err("aborted waiting for Guest CmdGuestReady (guest exited early)".to_string());
        }
        if reader.is_none() {
            reader = StateShmReader::open(&shm_path).ok();
        }
        let shm_ready = reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .is_some_and(|s| s.is_guest_ready());
        let file_ready = fs::symlink_metadata(&healthy_path)
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false);
        if shm_ready || file_ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for Guest CmdGuestReady / healthy after {timeout_ms} ms (run_dir={})",
                run_dir.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until the Guest announces readiness (`MzdFlags::GUEST_READY` in `state.shm` or
/// regular non-symlink `<run_dir>/healthy` written by Layer 1 upon `CmdGuestReady`).
pub fn wait_for_guest_ready(run_dir: &Path, timeout_ms: u64) -> Result<(), String> {
    wait_for_guest_ready_until(run_dir, timeout_ms, None)
}

/// Send a single `SimAction` to a running virtual CMU (`run_dir/hal.sock`).
pub fn send_action(run_dir: &Path, action: &SimAction, timeout_ms: i32) -> Result<(), String> {
    match action {
        SimAction::SleepMs(ms) => {
            thread::sleep(Duration::from_millis(*ms));
            return Ok(());
        }
        SimAction::Screenshot(out_path) => {
            let _ = capture_screenshot(run_dir, None, out_path)?;
            return Ok(());
        }
        SimAction::WaitReady { timeout_ms: wms } => {
            wait_for_guest_ready(run_dir, *wms)?;
            return Ok(());
        }
        _ => {}
    }
    let _ = run_actions(run_dir, std::slice::from_ref(action), timeout_ms)?;
    Ok(())
}

/// Execution summary returned by [`run_actions_cancelable_summary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptRunSummary {
    /// Elapsed milliseconds from scenario start until the first `wait-ready` action observed Guest
    /// readiness (`CmdGuestReady` / `<run_dir>/healthy`), or `None` if no `wait-ready` ran.
    pub ready_ms: Option<u64>,
    /// Total number of scenario actions executed.
    pub script_steps: usize,
    /// Number of in-script `screenshot` actions captured.
    pub screenshots: usize,
}

/// Format the canonical machine-parseable `MZD_VM_OK` completion line emitted on `stdout` by
/// headless `mzd-vm run --script ... --exit-after-script` when exiting `0`.
pub fn format_vm_ok_line(ready_ms: Option<u64>, script_steps: usize, screenshots: usize) -> String {
    match ready_ms {
        Some(ms) => format!(
            "MZD_VM_OK: ready_ms={ms} script_steps={script_steps} screenshots={screenshots}"
        ),
        None => {
            format!(
                "MZD_VM_OK: ready_ms=none script_steps={script_steps} screenshots={screenshots}"
            )
        }
    }
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection.
pub fn run_actions(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
) -> Result<usize, String> {
    run_actions_cancelable(run_dir, actions, timeout_ms, None)
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection,
/// aborting promptly between steps / during `wait-ready` / `sleep` if `abort` is signaled.
pub fn run_actions_cancelable(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
    abort: Option<&AtomicBool>,
) -> Result<usize, String> {
    Ok(run_actions_cancelable_summary(run_dir, actions, timeout_ms, abort, None)?.script_steps)
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection,
/// returning structured readiness latency, executed step count, and in-script screenshot count.
pub fn run_actions_cancelable_summary(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
    abort: Option<&AtomicBool>,
    started_at: Option<Instant>,
) -> Result<ScriptRunSummary, String> {
    let mut summary = ScriptRunSummary::default();
    if actions.is_empty() {
        return Ok(summary);
    }
    let started = started_at.unwrap_or_else(Instant::now);
    let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut client: Option<HalClient> = None;
    let timeout = Duration::from_millis(timeout_ms.max(100) as u64);
    let mut req_id = 1000u32;

    for action in actions {
        if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
            return Ok(summary);
        }
        match action {
            SimAction::SleepMs(ms) => {
                let end = Instant::now() + Duration::from_millis(*ms);
                while Instant::now() < end {
                    if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
                        return Ok(summary);
                    }
                    let rem = end.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
            }
            SimAction::Screenshot(out_path) => {
                let _ = capture_screenshot(run_dir, None, out_path)?;
                summary.screenshots += 1;
            }
            SimAction::WaitReady { timeout_ms: wms } => {
                wait_for_guest_ready_until(run_dir, *wms, abort)?;
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                summary.ready_ms.get_or_insert(elapsed_ms);
            }
            _ => {
                if client.is_none() {
                    let c = HalClient::connect(&hal_path)
                        .map_err(|e| format!("connect {}: {e}", hal_path.display()))?;
                    c.set_nonblocking(true)
                        .map_err(|e| format!("set_nonblocking {}: {e}", hal_path.display()))?;
                    client = Some(c);
                }
                let cli = client.as_mut().expect("hal client initialized");
                for cmd in action.to_commands() {
                    cli.send_cmd(req_id, true, cmd)
                        .map_err(|e| format!("send CmdSimInject: {e}"))?;
                    let ack = recv_ack_with_timeout(cli, req_id, timeout)?;
                    if ack.status != AckStatus::Ok {
                        return Err(format!(
                            "CmdSimInject rejected by virtual CMU ({:?}: {})",
                            ack.status, ack.detail
                        ));
                    }
                    req_id = req_id.wrapping_add(1);
                }
            }
        }
        summary.script_steps += 1;
    }
    Ok(summary)
}

fn recv_ack_with_timeout(
    client: &mut HalClient,
    req_id: u32,
    timeout: Duration,
) -> Result<HalAck, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(HalFrame::Ack { id, ack })) if id == req_id => return Ok(ack),
            Ok(Some(_)) => continue,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for Ack id={req_id}"));
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(format!("recv Ack frame: {e}")),
        }
    }
}

fn parse_on_off(raw: Option<&str>, name: &str) -> Result<bool, String> {
    match raw {
        Some("on" | "1" | "true") => Ok(true),
        Some("off" | "0" | "false") => Ok(false),
        Some(other) => Err(format!("invalid {name} value '{other}' (expected on|off)")),
        None => Err(format!("usage: {name} <on|off>")),
    }
}

/// Parse canonical `PROTOCOL_V1` [`CarKey`] names (`0=Nav, 1=Home, 2=Music, 3=Back, 4=Favorites,
/// 5=CommanderPush, 6..=9=Up/Down/Left/Right, 10..=17=SWC`).
pub fn parse_car_key(raw: &str) -> Result<CarKey, String> {
    match raw {
        "nav" => Ok(CarKey::Nav),
        "home" => Ok(CarKey::Home),
        "music" | "audio" => Ok(CarKey::Music),
        "back" => Ok(CarKey::Back),
        "fav" | "favorites" | "star" => Ok(CarKey::Favorites),
        "select" | "enter" | "push" | "commander-push" => Ok(CarKey::CommanderPush),
        "up" | "commander-up" => Ok(CarKey::CommanderUp),
        "down" | "commander-down" => Ok(CarKey::CommanderDown),
        "left" | "commander-left" => Ok(CarKey::CommanderLeft),
        "right" | "commander-right" => Ok(CarKey::CommanderRight),
        "swc-vol-up" | "vol-up" => Ok(CarKey::SwcVolUp),
        "swc-vol-down" | "vol-down" => Ok(CarKey::SwcVolDown),
        "swc-mute" | "vol-mute" | "mute" => Ok(CarKey::SwcMute),
        "swc-next" | "track-next" => Ok(CarKey::SwcTrackNext),
        "swc-prev" | "track-prev" => Ok(CarKey::SwcTrackPrev),
        "swc-voice" | "voice" => Ok(CarKey::SwcVoice),
        "swc-answer" | "call-answer" => Ok(CarKey::SwcCallAnswer),
        "swc-hangup" | "call-hangup" => Ok(CarKey::SwcCallHangup),
        other => other
            .parse::<u8>()
            .ok()
            .and_then(|v| CarKey::try_from(v).ok())
            .ok_or_else(|| format!("unknown CarKey '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usb_bundle_insert_and_remove_commands() {
        let act = parse_command(&[
            "usb-bundle",
            "insert",
            "GreenlightOS",
            "--version",
            "0.5.0",
            "--dir",
            "/run/mzd/usb-bundle/sda1",
            "--sha256",
            "deadbeef",
            "--no-install",
        ])
        .expect("parse usb-bundle insert");
        match act {
            SimAction::Inject(SimInject::UsbBundle(info)) => {
                assert!(info.present);
                assert!(!info.can_install);
                assert_eq!(info.name, "GreenlightOS");
                assert_eq!(info.version, "0.5.0");
                assert_eq!(info.bundle_dir, "/run/mzd/usb-bundle/sda1");
                assert_eq!(info.sha256, "deadbeef");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let rem = parse_command(&["usb_bundle", "remove"]).expect("parse usb_bundle remove");
        assert_eq!(
            rem,
            SimAction::Inject(SimInject::UsbBundle(UsbBundleInfo::absent()))
        );
    }

    #[test]
    fn parse_energy_economy_inject_command() {
        let act = parse_command(&[
            "energy-economy",
            "--ctl-start",
            "1",
            "--dir-rly",
            "1",
            "--out-u",
            "170",
            "--over-u",
            "17",
            "--regen-ctl",
            "2",
            "--soc",
            "84",
            "--regen-type",
            "2",
            "--fuel-type",
            "1",
            "--regen-w",
            "950",
        ])
        .expect("parse energy-economy");
        match act {
            SimAction::Inject(SimInject::EnergyEconomy(eem)) => {
                assert_eq!(eem.dcdc_ctl_start(), Some(true));
                assert_eq!(eem.dcdc_direct_connect_relay(), Some(true));
                assert_eq!(eem.dcdc_out_u_rq, 170);
                assert!(eem.dcdc_charging_12v_recovery());
                assert_eq!(eem.regen_ctl_stat, 2);
                assert_eq!(eem.cap_soc_pct_warn, 84);
                assert_eq!(eem.ieloop_equipped(), Some(true));
                assert_eq!(eem.istop_equipped(), Some(false));
                assert_eq!(eem.regen_power_iel_raw, 950);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn parse_powertrain_maintenance_bt_and_sparse_eco_commands() {
        // Sparse eco only sets requested validity bits (never clobbers unrelated fields on merge).
        let eco = parse_command(&[
            "eco",
            "--bars",
            "5",
            "--avg-fuel",
            "812",
            "--dist-unit",
            "km",
            "--fuel-unit",
            "kml",
            "--load-w",
            "380",
        ])
        .expect("parse sparse eco");
        match eco {
            SimAction::Inject(SimInject::EnergyEconomy(e)) => {
                assert_eq!(
                    e.valid_mask,
                    EEM_VALID_IELOOP_BARS
                        | EEM_VALID_CLUSTER_AVG
                        | EEM_VALID_UNITS
                        | EEM_VALID_IELOOP_TOTALS
                );
                assert_eq!(e.cap_charge_bar_lvl, 5);
                assert_eq!(e.cluster_avg_fuel_raw, 812);
                assert_eq!(e.dist_unit_cfg, 1);
                assert_eq!(e.fuel_unit_cfg, 2);
                assert_eq!(e.elec_load_iel_raw, 380);
                assert_eq!(e.regen_power_iel_raw, 0xFFFF);
                assert_eq!(e.cap_soc_pct_warn, 0xFF);
            }
            other => panic!("unexpected eco action: {other:?}"),
        }

        let pt = parse_command(&[
            "powertrain",
            "--rpm",
            "2450",
            "--speed",
            "88.5",
            "--coolant",
            "89",
            "--odo",
            "123456",
            "--ambient",
            "21",
        ])
        .expect("parse powertrain");
        match pt {
            SimAction::Inject(SimInject::Powertrain(p)) => {
                assert_eq!(p.engine_rpm, Some(2450));
                assert_eq!(p.pcm_speed_kph_x100, Some(8850));
                assert_eq!(p.coolant_temp_c, Some(89));
                assert_eq!(p.odometer_km, Some(123_456));
                assert_eq!(p.ambient_temp_c, Some(21));
                assert_eq!(p.fuel_level_raw, None);
            }
            other => panic!("unexpected powertrain action: {other:?}"),
        }

        let maint = parse_command(&[
            "maintenance",
            "--oil-life",
            "30",
            "--oil-warn",
            "on",
            "--wrench",
            "on",
        ])
        .expect("parse maintenance");
        match maint {
            SimAction::Inject(SimInject::Maintenance(m)) => {
                assert_eq!(m.oil_life_pct(), Some(30));
                assert!(m.is_oil_warning_active());
                assert!(m.is_wrench_active());
            }
            other => panic!("unexpected maintenance action: {other:?}"),
        }

        let ssp = parse_command(&["bt-ssp", "AA:BB:CC:DD:EE:FF", "654321", "Demo", "Phone"])
            .expect("parse bt-ssp");
        assert_eq!(
            ssp,
            SimAction::Inject(SimInject::BtSsp {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Demo Phone".to_string(),
                passkey: 654_321,
                clear: false,
            })
        );
        let ssp_clr = parse_command(&["bt-ssp", "clear"]).expect("parse bt-ssp clear");
        assert_eq!(
            ssp_clr,
            SimAction::Inject(SimInject::BtSsp {
                address: String::new(),
                name: String::new(),
                passkey: 0,
                clear: true,
            })
        );

        let dev = parse_command(&["bt-device", "AA:BB:CC:DD:EE:FF", "Pixel", "connected"])
            .expect("parse bt-device");
        assert_eq!(
            dev,
            SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Pixel".to_string(),
                connected: true,
                connecting: false,
            }]))
        );
        // Multi-word unquoted bt-device name + trailing state AND default paired state.
        let dev_multi = parse_command(&[
            "bt-device",
            "AA:BB:CC:DD:EE:FF",
            "Alex",
            "iPhone",
            "17",
            "connected",
        ])
        .expect("parse multi-word bt-device");
        assert_eq!(
            dev_multi,
            SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Alex iPhone 17".to_string(),
                connected: true,
                connecting: false,
            }]))
        );
        let dev_multi_default =
            parse_command(&["bt-device", "AA:BB:CC:DD:EE:FF", "Alex", "iPhone", "17"])
                .expect("parse multi-word bt-device default paired");
        assert_eq!(
            dev_multi_default,
            SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Alex iPhone 17".to_string(),
                connected: false,
                connecting: false,
            }]))
        );
        let dev_flag = parse_command(&[
            "bt-device",
            "AA:BB:CC:DD:EE:FF",
            "Alex",
            "iPhone",
            "--state",
            "connecting",
        ])
        .expect("parse bt-device --state");
        assert_eq!(
            dev_flag,
            SimAction::Inject(SimInject::BtDevices(vec![BluetoothDevice {
                address: "AA:BB:CC:DD:EE:FF".to_string(),
                name: "Alex iPhone".to_string(),
                connected: false,
                connecting: true,
            }]))
        );
        assert!(
            parse_command(&[
                "bt-device",
                "AA:BB:CC:DD:EE:FF",
                "Phone",
                "--state",
                "bogus"
            ])
            .is_err()
        );
        // Script quote-aware tokenization handles quoted multi-word names & inline comments cleanly.
        let scripted = parse_script(
            "bt-device AA:BB:CC:DD:EE:FF \"Alex iPhone 17\" connecting # trailing comment\n",
        )
        .expect("parse quoted bt-device script");
        assert_eq!(
            scripted,
            vec![SimAction::Inject(SimInject::BtDevices(vec![
                BluetoothDevice {
                    address: "AA:BB:CC:DD:EE:FF".to_string(),
                    name: "Alex iPhone 17".to_string(),
                    connected: false,
                    connecting: true,
                }
            ]))]
        );
        assert!(parse_script("bt-device AA:BB:CC:DD:EE:FF \"unclosed\n").is_err());

        // Every CarKey explicitly listed in SCRIPT_COMMANDS's `button` summary must parse cleanly.
        let btn_doc = SCRIPT_COMMANDS
            .iter()
            .find(|d| d.command == "button")
            .expect("button entry in SCRIPT_COMMANDS");
        let keys_blob = btn_doc
            .summary
            .split('(')
            .nth(1)
            .and_then(|s| s.strip_suffix(')'))
            .expect("parenthesized key list in button summary");
        assert!(
            !keys_blob.contains('*'),
            "button summary must list explicit keys, not wildcards: {keys_blob}"
        );
        for key_name in keys_blob.split('|') {
            parse_car_key(key_name)
                .unwrap_or_else(|e| panic!("documented button key `{key_name}` failed: {e}"));
        }

        assert_eq!(
            parse_command(&["bt-device", "clear"]).expect("parse bt-device clear"),
            SimAction::Inject(SimInject::BtDevices(Vec::new()))
        );

        // Verify sparse eco voltage-only command leaves dcdc_flags as 0xFF sentinel,
        // while explicit --ctl-start off clears it to 0.
        match parse_command(&["eco", "--over-u", "17"]).expect("parse eco --over-u") {
            SimAction::Inject(SimInject::EnergyEconomy(e)) => {
                assert_eq!(e.dcdc_flags, 0xFF);
                assert_eq!(e.dcdc_soc_chrg_over_u_rq, 17);
            }
            other => panic!("unexpected eco action: {other:?}"),
        }
        match parse_command(&["eco", "--ctl-start", "off"]).expect("parse eco --ctl-start off") {
            SimAction::Inject(SimInject::EnergyEconomy(e)) => {
                assert_eq!(e.dcdc_flags, 0);
            }
            other => panic!("unexpected eco action: {other:?}"),
        }
        assert!(parse_command(&["eco", "--regen-ctl", "3"]).is_err());
        assert!(parse_command(&["eco", "--regen-ctl", "255"]).is_err());
        assert!(parse_command(&["eco", "--soc", "101"]).is_err());
        assert!(parse_command(&["eco", "--soc", "255"]).is_err());

        // Verify keyless, body, and safety DSL commands & validation.
        match parse_command(&[
            "keyless",
            "--driver",
            "2",
            "--tx-no",
            "1",
            "--door-lock",
            "3",
            "--key-green",
            "on",
            "--key-batt-low",
            "on",
            "--key-not-found",
            "off",
        ])
        .expect("parse keyless")
        {
            SimAction::Inject(SimInject::KeylessAndDriver(k)) => {
                assert_eq!(k.driver_id(), Some(2));
                assert_eq!(k.transmitter_no, 1);
                assert_eq!(k.door_lock_state, 3);
                assert!(k.is_key_green());
                assert!(k.is_key_battery_low());
                assert!(!k.is_key_not_found());
            }
            other => panic!("unexpected keyless action: {other:?}"),
        }
        assert!(parse_command(&["keyless", "--driver", "6"]).is_err());
        match parse_command(&["keyless", "--driver", "unknown"]).expect("parse keyless unknown") {
            SimAction::Inject(SimInject::KeylessAndDriver(k)) => {
                assert_eq!(k.valid_mask, KEYLESS_VALID_START_KEY);
                assert_eq!(k.engine_start_key, 0);
                assert_eq!(k.driver_id(), None);
            }
            other => panic!("unexpected keyless unknown action: {other:?}"),
        }
        assert_eq!(
            parse_command(&["keyless", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::KeylessAndDriver(KeylessDriverEvent::default()))
        );

        match parse_command(&[
            "body",
            "--door-drv",
            "on",
            "--door-rr",
            "on",
            "--turn-left",
            "on",
            "--hazard",
            "on",
            "--high-beam",
            "on",
            "--front-fog",
            "on",
            "--rear-fog",
            "on",
            "--park-lamps",
            "on",
            "--brake-lamp",
            "on",
            "--rear-wiper",
            "on",
            "--headlight-mode",
            "3",
            "--front-wiper",
            "2",
            "--washer-fluid",
            "1",
            "--brake-fluid",
            "2",
            "--oil-press-warn",
            "1",
        ])
        .expect("parse body")
        {
            SimAction::Inject(SimInject::BodyLightingWipers(b)) => {
                assert!(b.driver_door_ajar());
                assert!(!b.passenger_door_ajar());
                assert!(b.rear_right_door_ajar());
                assert!(b.is_high_beam());
                assert!(b.is_hazard_active());
                assert!(b.is_brake_lamp_on());
                assert!(b.is_front_wiper_active());
                assert_eq!(b.headlight_mode, 3);
                assert_eq!(b.front_wiper_state, 2);
                assert_eq!(b.washer_fluid_level, 1);
                assert_eq!(b.brake_fluid_level, 2);
                assert_eq!(b.rear_wiper_active, 1);
                assert_eq!(b.oil_pressure_warn, 1);
            }
            other => panic!("unexpected body action: {other:?}"),
        }
        assert_eq!(
            parse_command(&["body", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::BodyLightingWipers(
                BodyLightingWipersEvent::default()
            ))
        );

        match parse_command(&[
            "safety",
            "--belt-drv",
            "on",
            "--belt-psngr",
            "off",
            "--airbag-warn",
            "on",
            "--bsm-left",
            "1",
            "--bsm-right",
            "0",
            "--bsm-status",
            "2",
            "--rcta-status",
            "1",
            "--bsm-off",
            "off",
            "--rcta-off",
            "on",
            "--tpms-lamp",
            "2",
            "--tpms-disp",
            "1",
            "--tpms-buzz",
            "on",
        ])
        .expect("parse safety")
        {
            SimAction::Inject(SimInject::SafetyAndAdas(s)) => {
                assert_eq!(s.driver_seatbelt_buckled(), Some(true));
                assert_eq!(s.passenger_seatbelt_buckled(), Some(false));
                assert!(s.is_airbag_warning());
                assert!(s.is_bsm_left_alert());
                assert!(!s.is_bsm_right_alert());
                assert_eq!(s.bsm_status, 2);
                assert_eq!(s.rcta_status, 1);
                assert_ne!(s.bsm_rcta_flags & BSM_RCTA_OFF, 0);
                assert!(s.is_tpms_warning());
                assert_eq!(s.tpms_lamp, 2);
                assert_eq!(s.tpms_display, 1);
                assert_eq!(s.tpms_buzzer, 1);
            }
            other => panic!("unexpected safety action: {other:?}"),
        }
        assert_eq!(
            parse_command(&["safety", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::SafetyAndAdas(SafetyAdasEvent::default()))
        );
        // Sparse safety commands preserve healthy RCM/BSM status baselines by default.
        match parse_command(&["safety", "--belt-drv", "on"]).expect("parse sparse safety belt") {
            SimAction::Inject(SimInject::SafetyAndAdas(s)) => {
                assert_eq!(s.driver_seatbelt_buckled(), Some(true));
                assert_eq!(s.ocs_status, 1);
                assert_eq!(s.pad_ind, 2);
            }
            other => panic!("unexpected sparse safety belt action: {other:?}"),
        }
        match parse_command(&["safety", "--bsm-left", "1"]).expect("parse sparse safety bsm") {
            SimAction::Inject(SimInject::SafetyAndAdas(s)) => {
                assert!(s.is_bsm_left_alert());
                assert_eq!(s.bsm_status, 1);
                assert_eq!(s.rcta_status, 1);
            }
            other => panic!("unexpected sparse safety bsm action: {other:?}"),
        }

        // Verify vehicle-clock command parsing, SNA rejection, and --reset.
        match parse_command(&[
            "vehicle-clock",
            "--grt-ds",
            "3227565115",
            "--ig-timer",
            "120",
            "--power-mode",
            "7",
            "--mono-ms",
            "5000",
        ])
        .expect("parse vehicle-clock")
        {
            SimAction::Inject(SimInject::VehicleClock(vc)) => {
                assert_eq!(vc.global_real_time_ds(), Some(3_227_565_115));
                assert_eq!(vc.ig_on_timer_s(), Some(120));
                assert_eq!(vc.power_mode_raw(), Some(7));
                assert_eq!(vc.observed_mono_ms, 5_000);
            }
            other => panic!("unexpected vehicle-clock action: {other:?}"),
        }
        assert_eq!(
            parse_command(&["vehicle-clock", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::VehicleClock(VehicleClockEvent::default()))
        );
        assert!(parse_command(&["vehicle-clock", "--grt-ds", "4294967295"]).is_err());
        assert!(parse_command(&["vehicle-clock", "--ig-timer", "65535"]).is_err());
        assert!(parse_command(&["vehicle-clock", "--power-mode", "255"]).is_err());
        assert!(parse_command(&["vehicle-clock", "--mono-ms", "1000"]).is_err());

        // Verify capabilities, parking, and dynamics DSL commands & validation.
        match parse_command(&[
            "capabilities",
            "--bose",
            "on",
            "--bsm",
            "on",
            "--ieloop",
            "on",
            "--hud-active",
            "on",
            "--hud-type",
            "1",
            "--lhd",
            "on",
            "--tire-mm",
            "1981",
            "--dest",
            "2",
            "--drive",
            "1",
        ])
        .expect("parse capabilities")
        {
            SimAction::Inject(SimInject::VehicleCapabilities(c)) => {
                assert_eq!(c.has_bose_amp(), Some(true));
                assert_eq!(c.has_bsm(), Some(true));
                assert_eq!(c.has_ieloop(), Some(true));
                assert_eq!(c.has_hud_active(), Some(true));
                assert_eq!(c.hud_type, 1);
                assert_eq!(c.is_lhd(), Some(true));
                assert_eq!(c.tire_circumference_mm(), Some(1981));
                assert_eq!(c.destination_region, 2);
                assert_eq!(c.drive_type, 1);
            }
            other => panic!("unexpected capabilities action: {other:?}"),
        }
        assert!(parse_command(&["capabilities", "--tire-mm", "0"]).is_err());
        assert!(parse_command(&["capabilities", "--tire-mm", "65535"]).is_err());
        assert_eq!(
            parse_command(&["capabilities", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::VehicleCapabilities(
                VehicleCapabilitiesEvent::default()
            ))
        );

        match parse_command(&[
            "parking",
            "--active",
            "on",
            "--disp-req",
            "on",
            "--sys-var",
            "2",
            "--zones",
            "1,2,3,4,5,6",
            "--cam-view",
            "5",
            "--view-sys",
            "4",
        ])
        .expect("parse parking")
        {
            SimAction::Inject(SimInject::ParkingSensors(p)) => {
                assert!(p.is_active());
                assert!(p.is_display_requested());
                assert_eq!(p.sys_variation, 2);
                assert_eq!(p.zones, [1, 2, 3, 4, 5, 6]);
                assert_eq!(p.camera_view_status, 5);
                assert_eq!(p.view_system_status, 4);
            }
            other => panic!("unexpected parking action: {other:?}"),
        }
        assert!(parse_command(&["parking", "--zones", "1,2,3"]).is_err());
        assert!(parse_command(&["parking", "--zones", "1,2,3,4,5,8"]).is_err());
        assert_eq!(
            parse_command(&["parking", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::ParkingSensors(ParkingSensorsEvent::default()))
        );

        match parse_command(&[
            "dynamics",
            "--yaw",
            "-0.6",
            "--long-accel",
            "-0.45",
            "--lat-accel",
            "1.25",
            "--brake-kpa",
            "1500",
        ])
        .expect("parse dynamics")
        {
            SimAction::Inject(SimInject::VehicleDynamics(d)) => {
                assert_eq!(d.yaw_rate_deg_s_x10(), Some(-6));
                assert_eq!(d.long_accel_cm_s2(), Some(-45));
                assert_eq!(d.lat_accel_cm_s2(), Some(125));
                assert_eq!(d.brake_pressure_kpa(), Some(1500));
                assert_eq!(d.long_accel_qf, 3);
                assert_eq!(d.lat_accel_qf, 3);
                assert_eq!(d.brake_pressure_qf, 3);
            }
            other => panic!("unexpected dynamics action: {other:?}"),
        }
        assert!(parse_command(&["dynamics", "--yaw", "99.0"]).is_err());
        assert!(parse_command(&["dynamics", "--long-accel", "50.0"]).is_err());
        assert!(parse_command(&["dynamics", "--brake-kpa", "25000"]).is_err());
        assert_eq!(
            parse_command(&["dynamics", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::VehicleDynamics(VehicleDynamicsEvent::default()))
        );

        // Verify hud-status and warnings DSL commands & validation.
        match parse_command(&[
            "hud-status",
            "--equipped",
            "on",
            "--active",
            "on",
            "--type",
            "color",
            "--owner",
            "carplay",
            "--tsr-mode",
            "2",
            "--tsr-status",
            "1",
        ])
        .expect("parse hud-status")
        {
            SimAction::Inject(SimInject::HudStatus(h)) => {
                assert_eq!(h.is_equipped(), Some(true));
                assert_eq!(h.is_active(), Some(true));
                assert_eq!(h.hud_type(), Some(HUD_TYPE_COLOR_COMBINER));
                assert_eq!(h.guidance_owner(), Some(HudGuidanceSource::Carplay));
                assert_eq!(h.tsr(), Some((2, 1)));
            }
            other => panic!("unexpected hud-status action: {other:?}"),
        }
        assert!(parse_command(&["hud-status", "--type", "invalid"]).is_err());
        assert!(parse_command(&["hud-status", "--owner", "invalid"]).is_err());
        assert!(parse_command(&["hud-status", "--tsr-mode", "255"]).is_err());
        assert_eq!(
            parse_command(&["hud-status", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::HudStatus(HudStatusEvent::default()))
        );

        match parse_command(&[
            "warnings",
            "--mil",
            "on",
            "--bms",
            "on",
            "--coolant-raw",
            "3",
            "--epb-fault",
            "on",
            "--over-rev",
            "on",
        ])
        .expect("parse warnings")
        {
            SimAction::Inject(SimInject::VehicleWarnings(w)) => {
                assert!(w.has_warning(WARN_MIL | WARN_BMS | WARN_EPB_MALFUNCTION | WARN_OVER_REV));
                assert!(w.is_coolant_cold());
                assert!(!w.is_coolant_overheat());
                assert_eq!(w.epb_disp_raw, 1);
            }
            other => panic!("unexpected warnings action: {other:?}"),
        }
        match parse_command(&["warnings", "--clear"]).expect("parse warnings --clear") {
            SimAction::Inject(SimInject::VehicleWarnings(w)) => {
                assert!(!w.is_empty());
                assert!(!w.any_warning_active());
            }
            other => panic!("unexpected warnings --clear action: {other:?}"),
        }
        assert!(parse_command(&["warnings", "--coolant-raw", "255"]).is_err());
        // Flag-order normalization: --coolant-high/--tpms/--epb-fault on overrides out-of-range raw scalars
        match parse_command(&[
            "warnings",
            "--coolant-raw",
            "3",
            "--coolant-high",
            "on",
            "--tpms-raw",
            "9",
            "--tpms",
            "on",
            "--epb-raw",
            "2",
            "--epb-fault",
            "on",
        ])
        .expect("parse warnings flag-order override")
        {
            SimAction::Inject(SimInject::VehicleWarnings(w)) => {
                assert_eq!(w.coolant_warn_raw, 1);
                assert!(w.is_coolant_overheat());
                assert!(!w.is_coolant_cold());
                assert_eq!(w.tpms_state_raw, 1);
                assert!(w.has_warning(WARN_TPMS));
                assert_eq!(w.epb_disp_raw, 1);
                assert!(w.has_warning(WARN_EPB_MALFUNCTION));
            }
            other => panic!("unexpected warnings override action: {other:?}"),
        }
        // Valid flash value (coolant_warn_raw=2) is preserved when --coolant-high on follows it.
        match parse_command(&["warnings", "--coolant-raw", "2", "--coolant-high", "on"])
            .expect("parse warnings valid flash")
        {
            SimAction::Inject(SimInject::VehicleWarnings(w)) => {
                assert_eq!(w.coolant_warn_raw, 2);
                assert!(w.is_coolant_overheat());
                assert!(!w.is_coolant_cold());
            }
            other => panic!("unexpected warnings flash action: {other:?}"),
        }
        assert_eq!(
            parse_command(&["warnings", "--reset"]).unwrap(),
            SimAction::Inject(SimInject::VehicleWarnings(VehicleWarningsEvent::default()))
        );

        // Verify every command in SCRIPT_COMMANDS is recognized by parse_command (not unknown).
        for doc in SCRIPT_COMMANDS {
            let err_or_ok = parse_command(&[doc.command]);
            if let Err(msg) = err_or_ok {
                assert!(
                    !msg.starts_with("unknown inject command"),
                    "SCRIPT_COMMANDS entry `{}` not handled by parse_command: {msg}",
                    doc.command
                );
            }
        }
    }
}
