// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-ergonomic virtual CMU event injection (`0x0F00` `CmdSimInject` binary C-ABI).
//!
//! Uses canonical `mzd-protocol` types (`CarKey`, `InputPhase`, `RotaryId`, `SimInject`,
//! `HalClient`) so every injected frame matches `sdk/include/mzd.h` and `mzdd-sim` bit-for-bit.
#![forbid(unsafe_code)]

use crate::render::capture_screenshot;
use mzd_protocol::{
    AckStatus, CameraSignalState, CarKey, DCDC_FLAG_CAPA_DCHRG, DCDC_FLAG_CTL_START,
    DCDC_FLAG_DIR_CNNCT_RLY, DCDC_FLAG_FORCED_TERM, DCDC_FLAG_RSTRT_SWTCH, EEM_VALID_DCDC,
    EEM_VALID_EQUIP_FLAGS, EEM_VALID_FUEL_EQUIP, EEM_VALID_IELOOP_TOTALS, EEM_VALID_IELOOP_WARN,
    EEM_VALID_REGEN_EQUIP, EnergyEconomyEvent, HAL_SOCK_FILE, HEALTHY_FILE, HalAck, HalClient,
    HalCommand, HalFrame, IgnitionState, InputPhase, MzdInputEvent, RadioBand, ReverseSource,
    RotaryId, STATE_SHM_FILE, SimInject, StateShmReader, TimeObservation, TimeSource,
    UsbBundleInfo, VehicleGear, VideoStandard, endpoint_path,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Default timeout (`10 s`) for script `wait-ready` when no explicit `timeout_ms` is given.
pub const DEFAULT_WAIT_READY_TIMEOUT_MS: u64 = 10_000;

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
                valid_mask: EEM_VALID_DCDC
                    | EEM_VALID_REGEN_EQUIP
                    | EEM_VALID_FUEL_EQUIP
                    | EEM_VALID_EQUIP_FLAGS
                    | EEM_VALID_IELOOP_WARN,
                regen_type: 2,
                fuel_type: 1,
                dcdc_flags: DCDC_FLAG_CTL_START,
                dcdc_out_u_rq: 160,
                dcdc_soc_chrg_over_u_rq: 31,
                regen_ctl_stat: 1,
                cap_soc_pct_warn: 72,
                ..EnergyEconomyEvent::default()
            };
            let mut i = 1;
            while i < tokens.len() {
                match tokens[i] {
                    "--ctl-start" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--ctl-start")?;
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_CTL_START;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_CTL_START;
                        }
                    }
                    "--dir-rly" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--dir-rly")?;
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_DIR_CNNCT_RLY;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_DIR_CNNCT_RLY;
                        }
                    }
                    "--forced-term" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--forced-term")?;
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_FORCED_TERM;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_FORCED_TERM;
                        }
                    }
                    "--rstrt-swtch" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--rstrt-swtch")?;
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_RSTRT_SWTCH;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_RSTRT_SWTCH;
                        }
                    }
                    "--capa-dchrg" => {
                        i += 1;
                        let on = parse_on_off(tokens.get(i).copied(), "--capa-dchrg")?;
                        if on {
                            eem.dcdc_flags |= DCDC_FLAG_CAPA_DCHRG;
                        } else {
                            eem.dcdc_flags &= !DCDC_FLAG_CAPA_DCHRG;
                        }
                    }
                    "--out-u" => {
                        i += 1;
                        eem.dcdc_out_u_rq = tokens
                            .get(i)
                            .ok_or_else(|| "--out-u requires 0..=255".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --out-u".to_string())?;
                    }
                    "--over-u" => {
                        i += 1;
                        eem.dcdc_soc_chrg_over_u_rq = tokens
                            .get(i)
                            .ok_or_else(|| "--over-u requires 0..=255".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --over-u".to_string())?;
                    }
                    "--regen-ctl" => {
                        i += 1;
                        eem.regen_ctl_stat = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-ctl requires 0..=2".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --regen-ctl".to_string())?;
                    }
                    "--soc" => {
                        i += 1;
                        eem.cap_soc_pct_warn = tokens
                            .get(i)
                            .ok_or_else(|| "--soc requires 0..=100".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --soc".to_string())?;
                    }
                    "--regen-type" => {
                        i += 1;
                        eem.regen_type = tokens
                            .get(i)
                            .ok_or_else(|| "--regen-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --regen-type".to_string())?;
                    }
                    "--fuel-type" => {
                        i += 1;
                        eem.fuel_type = tokens
                            .get(i)
                            .ok_or_else(|| "--fuel-type requires u8".to_string())?
                            .parse::<u8>()
                            .map_err(|_| "invalid --fuel-type".to_string())?;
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
            Ok(SimAction::Inject(SimInject::EnergyEconomy(eem)))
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
        other => Err(format!(
            "unknown inject command '{other}' (try: wait-ready, reverse, acc, door-wake, battery, vehicle, night, dial, button, touch, bose, camera, tuner, time, usb-bundle, screenshot, sleep)"
        )),
    }
}

/// Parse a multi-line scenario script (ignoring blank lines and `#` comments).
pub fn parse_script(text: &str) -> Result<Vec<SimAction>, String> {
    let mut actions = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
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
    if actions.is_empty() {
        return Ok(0);
    }
    let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut client: Option<HalClient> = None;
    let timeout = Duration::from_millis(timeout_ms.max(100) as u64);
    let mut req_id = 1000u32;
    let mut executed = 0usize;

    for action in actions {
        if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
            return Ok(executed);
        }
        match action {
            SimAction::SleepMs(ms) => {
                let end = Instant::now() + Duration::from_millis(*ms);
                while Instant::now() < end {
                    if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
                        return Ok(executed);
                    }
                    let rem = end.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
            }
            SimAction::Screenshot(out_path) => {
                let _ = capture_screenshot(run_dir, None, out_path)?;
            }
            SimAction::WaitReady { timeout_ms: wms } => {
                wait_for_guest_ready_until(run_dir, *wms, abort)?;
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
        executed += 1;
    }
    Ok(executed)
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
}
