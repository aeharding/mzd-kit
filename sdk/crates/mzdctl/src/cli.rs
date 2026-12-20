// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency command-line parser for `mzdctl`.

use mzd_protocol::{
    is_valid_gnss_nmea_sentence, AudioEqParam, AudioStream, CameraSignalState, CarKey,
    GnssFixObservation, GnssFixQuality, HalCommand, IgnitionState, InputPhase, MzdInputEvent,
    NightModePolicy, RadioBand, ReverseSource, RotaryId, SimInject, TimeObservation, TimeSource,
    UsbBundleInfo, UsbUpdateMode, VehicleGear, VideoStandard, INPUT_FLAG_SIM,
    MAX_GNSS_NMEA_SENTENCES, MAX_PLAUSIBLE_BATTERY_MV,
};
use std::path::PathBuf;

pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;

/// Parsed top-level CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCli {
    pub run_dir: Option<PathBuf>,
    pub timeout_ms: u64,
    pub json: bool,
    pub action: Action,
}

/// Top-level `mzdctl` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Help,
    Version,
    Status,
    Diag,
    Watch {
        hal: bool,
        input: bool,
        count: Option<usize>,
    },
    /// One or more binary HAL commands executed sequentially with ACK verification.
    Commands(Vec<HalCommand>),
}

/// Parse error with concise actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn err(msg: impl Into<String>) -> ParseError {
    ParseError(msg.into())
}

pub fn usage_text() -> &'static str {
    "\
mzdctl — zero-bloat CLI for mzd-kit (/run/mzd/*)

USAGE:
  mzdctl [GLOBAL OPTS] <COMMAND> [ARGS...]

GLOBAL OPTIONS:
  -r, --run-dir <DIR>       Override $MZD_RUN_DIR (default: /run/mzd)
  -t, --timeout-ms <MS>     ACK wait timeout in ms (default: 3000)
      --json                Emit machine-readable JSON (CLI-side only)
  -h, --help                Show this help text
  -V, --version             Show version

COMMANDS:
  status [--json]                     Read 64 B state.shm snapshot (< 50 ns)
  diag [--json]                       Dump mzdd 64 KiB in-memory flight recorder
  watch [--json] [--hal-only|--input-only] [--count N]
                                      Stream hal.sock and input.sock events
  vol <0..100> [--stream media|nav|voice|call|chime]
                                      Set volume (alias: set-volume)
  mute <on|off>                       Set music mute (alias: set-mute)
  brightness <0..100>                 Set backlight % (alias: set-brightness)
  night-trim <-5..=5>                 Set Stock 74.00.324A night trim step
  backlight-scale <0..100> [ramp_ms]  Transient LVDS PWM scale & ramp (0..=3000 ms;
                                      resets to 100% if zero Guests are connected)
  theme <day|night|auto>              Set night mode (alias: set-night-mode)
  eq <param> <val>                    Set EQ (bass|treble|fade|balance|
                                      speed_volume|centerpoint|audiopilot)
  tune <fm|am> <khz>                  Tune radio frequency (kHz)
  seek <up|down>                      Seek radio station
  bt <pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>
                                      Control Bluetooth pairing/devices
  coex <wifi|bt>                      Set WL1285Q radio coex priority
  reboot-stock                        Request safe reboot to Stock OS
  enter-boot-menu                     Request safe entry into standalone mzd-boot menu
  uninstall                           Request interlock-guarded uninstall to Stock OS
  usb-update [install|try]            Request USB OS install (default) or try-live
  inject <target> [args...]           Simulator injection (0x0F00, mzd-vm / simulator only):
    inject reverse <on|off> [--source gpio|vip|sim]
    inject acc <on|off> [off|acc|run|start]
    inject speed <kph> [--gear park|reverse|neutral|drive|low] [--steer <deg>] [--brake on|off]
    inject battery <mv>
    inject bose <on|off>
    inject dial <commander|volume> <delta>
    inject key <name> [down|up|tap]
    inject touch <down|move|up|cancel> <x> <y> [--slot 0..3]
    inject wake
    inject night <on|off> [dimmer_level]
    inject camera <unknown|no-signal|locked> [ntsc|pal] [on|off]
    inject time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [--offset-min N] [--dst-min N] [--uncertainty-ms N]
    inject gnss <invalid|gps|dgps|dr> [--lat DEG --lon DEG] [--sats N] [--alt-m M] [--speed-kph K] [--hdg DEG] [--hdop H] [--utc-ms MS] [--nmea SENTENCE]
    inject usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install]|remove>
"
}

pub fn parse_args(args: &[String]) -> Result<ParsedCli, ParseError> {
    let mut run_dir: Option<PathBuf> = None;
    let mut timeout_ms: u64 = DEFAULT_TIMEOUT_MS;
    let mut json = false;
    let mut rest: Vec<&str> = Vec::with_capacity(args.len());

    // First pass: extract global flags wherever they appear, preserving negative numbers as args.
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                return Ok(ParsedCli {
                    run_dir,
                    timeout_ms,
                    json,
                    action: Action::Help,
                });
            }
            "-V" | "--version" => {
                return Ok(ParsedCli {
                    run_dir,
                    timeout_ms,
                    json,
                    action: Action::Version,
                });
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-r" | "--run-dir" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --run-dir"))?;
                if val.is_empty() {
                    return Err(err("--run-dir cannot be empty"));
                }
                run_dir = Some(PathBuf::from(val));
                i += 2;
            }
            "-t" | "--timeout-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --timeout-ms"))?;
                let ms: u64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --timeout-ms: {val}")))?;
                if ms == 0 || ms > 60_000 {
                    return Err(err("--timeout-ms must be in 1..=60000"));
                }
                timeout_ms = ms;
                i += 2;
            }
            _ => {
                rest.push(a);
                i += 1;
            }
        }
    }

    if rest.is_empty() {
        return Err(err("missing command (run `mzdctl --help`)"));
    }

    let cmd = rest[0];
    let sub = &rest[1..];
    let action = match cmd {
        "help" => Action::Help,
        "status" => {
            if !sub.is_empty() {
                return Err(err(format!("unexpected argument for status: {}", sub[0])));
            }
            Action::Status
        }
        "diag" => {
            if !sub.is_empty() {
                return Err(err(format!("unexpected argument for diag: {}", sub[0])));
            }
            Action::Diag
        }
        "watch" => parse_watch(sub)?,
        "vol" | "set-volume" => Action::Commands(vec![parse_vol(sub)?]),
        "mute" | "set-mute" => Action::Commands(vec![parse_mute(sub)?]),
        "brightness" | "set-brightness" => Action::Commands(vec![parse_brightness(sub)?]),
        "night-trim" | "set-night-trim" => Action::Commands(vec![parse_night_trim(sub)?]),
        "backlight-scale" | "set-backlight-scale" => {
            Action::Commands(vec![parse_backlight_scale(sub)?])
        }
        "theme" | "set-night-mode" => Action::Commands(vec![parse_theme(sub)?]),
        "eq" | "set-eq" => Action::Commands(vec![parse_eq(sub)?]),
        "tune" | "tune-radio" => Action::Commands(vec![parse_tune(sub)?]),
        "seek" | "seek-radio" => Action::Commands(vec![parse_seek(sub)?]),
        "bt" => Action::Commands(vec![parse_bt(sub)?]),
        "coex" | "radio-coex" => Action::Commands(vec![parse_coex(sub)?]),
        "reboot-stock" => {
            if !sub.is_empty() {
                return Err(err(format!(
                    "unexpected argument for reboot-stock: {}",
                    sub[0]
                )));
            }
            Action::Commands(vec![HalCommand::RebootStock])
        }
        "enter-boot-menu" => {
            if !sub.is_empty() {
                return Err(err(format!(
                    "unexpected argument for enter-boot-menu: {}",
                    sub[0]
                )));
            }
            Action::Commands(vec![HalCommand::EnterBootMenu])
        }
        "uninstall" => {
            if !sub.is_empty() {
                return Err(err(format!(
                    "unexpected argument for uninstall: {}",
                    sub[0]
                )));
            }
            Action::Commands(vec![HalCommand::Uninstall])
        }
        "usb-update" => Action::Commands(vec![parse_usb_update(sub)?]),
        "inject" => Action::Commands(parse_inject(sub)?),
        other => return Err(err(format!("unknown command '{other}' (see --help)"))),
    };

    Ok(ParsedCli {
        run_dir,
        timeout_ms,
        json,
        action,
    })
}

fn parse_watch(args: &[&str]) -> Result<Action, ParseError> {
    let mut hal = true;
    let mut input = true;
    let mut hal_only = false;
    let mut input_only = false;
    let mut count: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--hal-only" => {
                hal_only = true;
                i += 1;
            }
            "--input-only" => {
                input_only = true;
                i += 1;
            }
            "--count" | "-n" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --count"))?;
                let n: usize = val
                    .parse()
                    .map_err(|_| err(format!("invalid --count: {val}")))?;
                if n == 0 {
                    return Err(err("--count must be >= 1"));
                }
                count = Some(n);
                i += 2;
            }
            other => return Err(err(format!("unknown watch option: {other}"))),
        }
    }
    if hal_only && input_only {
        return Err(err("--hal-only and --input-only are mutually exclusive"));
    }
    if hal_only {
        input = false;
    } else if input_only {
        hal = false;
    }
    Ok(Action::Watch { hal, input, count })
}

fn parse_vol(args: &[&str]) -> Result<HalCommand, ParseError> {
    let mut level: Option<u8> = None;
    let mut stream: Option<AudioStream> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--stream" | "-s" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --stream"))?;
                stream = Some(parse_audio_stream(val)?);
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown vol option: {other}")));
            }
            val => {
                if level.is_some() {
                    return Err(err(format!("unexpected extra argument for vol: {val}")));
                }
                let n: u8 = val
                    .parse()
                    .map_err(|_| err(format!("invalid volume '{val}' (expected 0..=100)")))?;
                if n > 100 {
                    return Err(err(format!("volume {n} out of range (0..=100)")));
                }
                level = Some(n);
                i += 1;
            }
        }
    }
    let level = level.ok_or_else(|| err("usage: mzdctl vol <0..100> [--stream media|nav|call]"))?;
    Ok(HalCommand::SetVolume { level, stream })
}

fn parse_mute(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl mute <on|off>"));
    }
    Ok(HalCommand::SetMute {
        muted: parse_bool(args[0], "mute")?,
    })
}

fn parse_brightness(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl brightness <0..100>"));
    }
    let percent: u8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid brightness '{}' (expected 0..=100)",
            args[0]
        ))
    })?;
    if percent > 100 {
        return Err(err(format!("brightness {percent} out of range (0..=100)")));
    }
    Ok(HalCommand::SetBrightness { percent })
}

fn parse_night_trim(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl night-trim <-5..=5>"));
    }
    let step: i8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid night-trim step '{}' (expected -5..=5)",
            args[0]
        ))
    })?;
    if !(-5..=5).contains(&step) {
        return Err(err(format!("night-trim step {step} out of range (-5..=5)")));
    }
    Ok(HalCommand::SetNightTrimStep { step })
}

fn parse_backlight_scale(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl backlight-scale <0..100> [ramp_ms]"));
    }
    let scale_pct: u8 = args[0].parse().map_err(|_| {
        err(format!(
            "invalid backlight-scale '{}' (expected 0..=100)",
            args[0]
        ))
    })?;
    if scale_pct > 100 {
        return Err(err(format!(
            "backlight-scale {scale_pct} out of range (0..=100)"
        )));
    }
    let ramp_ms: u16 = if args.len() == 2 {
        let parsed: u16 = args[1].parse().map_err(|_| {
            err(format!(
                "invalid ramp_ms '{}' (expected 0..={})",
                args[1],
                mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS
            ))
        })?;
        if parsed > mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS {
            return Err(err(format!(
                "ramp_ms {parsed} out of range (0..={})",
                mzd_protocol::BACKLIGHT_SCALE_MAX_RAMP_MS
            )));
        }
        parsed
    } else {
        0
    };
    Ok(HalCommand::SetBacklightScale { scale_pct, ramp_ms })
}

fn parse_coex(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl coex <wifi|bt>"));
    }
    let wifi_priority = match args[0].to_ascii_lowercase().as_str() {
        "wifi" | "0" => true,
        "bt" | "coex" | "1" => false,
        other => {
            return Err(err(format!(
                "invalid coex mode '{other}' (expected wifi|bt)"
            )));
        }
    };
    Ok(HalCommand::SetRadioCoex { wifi_priority })
}

fn parse_theme(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl theme <day|night|auto>"));
    }
    let mode = match args[0].to_ascii_lowercase().as_str() {
        "auto" => NightModePolicy::Auto,
        "day" => NightModePolicy::Day,
        "night" => NightModePolicy::Night,
        other => {
            return Err(err(format!(
                "invalid theme '{other}' (expected day|night|auto)"
            )));
        }
    };
    Ok(HalCommand::SetNightMode { mode })
}

fn parse_eq(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl eq <param> <val>"));
    }
    let (param, min, max) = match args[0].to_ascii_lowercase().as_str() {
        "bass" => (AudioEqParam::Bass, -6i8, 6i8),
        "treble" => (AudioEqParam::Treble, -6, 6),
        "fade" => (AudioEqParam::Fade, -8, 8),
        "balance" | "bal" => (AudioEqParam::Balance, -8, 8),
        "speed_volume" | "speed-volume" | "alc" => (AudioEqParam::SpeedVolume, 0, 7),
        "centerpoint" => (AudioEqParam::Centerpoint, 0, 1),
        "audiopilot" => (AudioEqParam::Audiopilot, 0, 1),
        other => {
            return Err(err(format!(
                "unknown eq param '{other}' (expected bass|treble|fade|balance|speed_volume|centerpoint|audiopilot)"
            )));
        }
    };
    let value: i8 = args[1].parse().map_err(|_| {
        err(format!(
            "invalid eq value '{}' (expected integer {min}..={max})",
            args[1]
        ))
    })?;
    if value < min || value > max {
        return Err(err(format!(
            "eq {} value {value} out of range ({min}..={max})",
            args[0]
        )));
    }
    Ok(HalCommand::SetEq { param, value })
}

fn parse_tune(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl tune <fm|am> <khz>"));
    }
    let band = match args[0].to_ascii_lowercase().as_str() {
        "fm" => RadioBand::Fm,
        "am" => RadioBand::Am,
        other => {
            return Err(err(format!(
                "invalid radio band '{other}' (expected fm|am)"
            )))
        }
    };
    let freq_khz: u32 = args[1]
        .parse()
        .map_err(|_| err(format!("invalid frequency '{}' (expected kHz)", args[1])))?;
    if freq_khz == 0 {
        return Err(err("frequency must be > 0 kHz"));
    }
    Ok(HalCommand::TuneRadio { band, freq_khz })
}

fn parse_seek(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl seek <up|down>"));
    }
    let up = match args[0].to_ascii_lowercase().as_str() {
        "up" => true,
        "down" => false,
        other => {
            return Err(err(format!(
                "invalid seek direction '{other}' (expected up|down)"
            )));
        }
    };
    Ok(HalCommand::SeekRadio { up })
}

fn parse_bt(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl bt <pair|cancel|clear|connect <addr>|disconnect <addr>|forget <addr>>",
        ));
    }
    match args[0].to_ascii_lowercase().as_str() {
        "pair" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt pair"));
            }
            Ok(HalCommand::BtStartPairing)
        }
        "cancel" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt cancel"));
            }
            Ok(HalCommand::BtCancelPairing)
        }
        "clear" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl bt clear"));
            }
            Ok(HalCommand::BtClearAll)
        }
        "connect" => Ok(HalCommand::BtConnect {
            address: require_bt_addr(args, "connect")?,
        }),
        "disconnect" => Ok(HalCommand::BtDisconnect {
            address: require_bt_addr(args, "disconnect")?,
        }),
        "forget" => Ok(HalCommand::BtForget {
            address: require_bt_addr(args, "forget")?,
        }),
        other => Err(err(format!(
            "unknown bt subcommand '{other}' (expected pair|cancel|clear|connect|disconnect|forget)"
        ))),
    }
}

fn require_bt_addr(args: &[&str], sub: &str) -> Result<String, ParseError> {
    if args.len() != 2 || args[1].is_empty() {
        return Err(err(format!("usage: mzdctl bt {sub} <AA:BB:CC:DD:EE:FF>")));
    }
    let addr = args[1];
    let bytes = addr.as_bytes();
    let valid = bytes.len() == 17
        && bytes.iter().enumerate().all(|(idx, b)| {
            if idx % 3 == 2 {
                *b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    if !valid {
        return Err(err(format!(
            "invalid Bluetooth address '{addr}' (expected AA:BB:CC:DD:EE:FF)"
        )));
    }
    Ok(addr.to_ascii_uppercase())
}

fn parse_usb_update(args: &[&str]) -> Result<HalCommand, ParseError> {
    if args.is_empty() {
        return Ok(HalCommand::UsbUpdate {
            mode: UsbUpdateMode::Install,
        });
    }
    if args.len() != 1 {
        return Err(err("usage: mzdctl usb-update [install|try]"));
    }
    let mode = match args[0].to_ascii_lowercase().as_str() {
        "install" => UsbUpdateMode::Install,
        "try" | "live" | "try-live" => UsbUpdateMode::Try,
        other => {
            return Err(err(format!(
                "invalid usb-update mode '{other}' (expected install|try)"
            )));
        }
    };
    Ok(HalCommand::UsbUpdate { mode })
}

fn parse_inject(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject <reverse|acc|speed|battery|bose|dial|key|touch|wake|night|camera|time|gnss|usb-bundle> ...",
        ));
    }
    let sub = &args[1..];
    match args[0].to_ascii_lowercase().as_str() {
        "reverse" => parse_inject_reverse(sub),
        "acc" => parse_inject_acc(sub),
        "speed" => parse_inject_speed(sub),
        "battery" => parse_inject_battery(sub),
        "bose" => parse_inject_bose(sub),
        "dial" => parse_inject_dial(sub),
        "key" => parse_inject_key(sub),
        "touch" => parse_inject_touch(sub),
        "wake" => {
            if !sub.is_empty() {
                return Err(err("usage: mzdctl inject wake"));
            }
            Ok(vec![HalCommand::SimInject(SimInject::DoorUnlockWake)])
        }
        "night" => parse_inject_night(sub),
        "camera" => parse_inject_camera(sub),
        "time" => parse_inject_time(sub),
        "gnss" | "gps" => parse_inject_gnss(sub),
        "usb-bundle" | "usb_bundle" => parse_inject_usb_bundle(sub),
        other => Err(err(format!("unknown inject target '{other}'"))),
    }
}

fn parse_inject_reverse(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut engaged: Option<bool> = None;
    let mut source = ReverseSource::Sim;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--source" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --source"))?;
                source = match val.to_ascii_lowercase().as_str() {
                    "gpio" => ReverseSource::Gpio,
                    "vip" => ReverseSource::Vip,
                    "sim" => ReverseSource::Sim,
                    other => {
                        return Err(err(format!(
                            "invalid reverse source '{other}' (expected gpio|vip|sim)"
                        )));
                    }
                };
                i += 2;
            }
            val => {
                if engaged.is_some() {
                    return Err(err(format!(
                        "unexpected argument for inject reverse: {val}"
                    )));
                }
                engaged = Some(parse_bool(val, "reverse")?);
                i += 1;
            }
        }
    }
    let engaged = engaged
        .ok_or_else(|| err("usage: mzdctl inject reverse <on|off> [--source gpio|vip|sim]"))?;
    Ok(vec![HalCommand::SimInject(SimInject::Reverse {
        engaged,
        source,
    })])
}

fn parse_inject_acc(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject acc <on|off> [off|acc|run|start]"));
    }
    let on = parse_bool(args[0], "acc")?;
    let ignition = if let Some(ign) = args.get(1) {
        match ign.to_ascii_lowercase().as_str() {
            "off" => IgnitionState::Off,
            "acc" => IgnitionState::Acc,
            "run" => IgnitionState::Run,
            "start" => IgnitionState::Start,
            other => {
                return Err(err(format!(
                    "invalid ignition state '{other}' (expected off|acc|run|start)"
                )));
            }
        }
    } else if on {
        IgnitionState::Run
    } else {
        IgnitionState::Off
    };
    Ok(vec![HalCommand::SimInject(SimInject::Acc { on, ignition })])
}

fn parse_inject_speed(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut speed_kph_x10: Option<u16> = None;
    let mut gear: Option<VehicleGear> = None;
    let mut steering_deg_x10: i16 = 0;
    let mut parking_brake: Option<bool> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--gear" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --gear"))?;
                gear = Some(parse_gear(val)?);
                i += 2;
            }
            "--steer" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --steer"))?;
                steering_deg_x10 = parse_scaled_i16(val, "steer")?;
                i += 2;
            }
            "--brake" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --brake"))?;
                parking_brake = Some(parse_bool(val, "brake")?);
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown inject speed option: {other}")));
            }
            val => {
                if speed_kph_x10.is_some() {
                    return Err(err(format!(
                        "unexpected extra argument for inject speed: {val}"
                    )));
                }
                speed_kph_x10 = Some(parse_scaled_u16(val, "speed")?);
                i += 1;
            }
        }
    }

    let speed_kph_x10 = speed_kph_x10.ok_or_else(|| {
        err("usage: mzdctl inject speed <kph> [--gear park|reverse|neutral|drive|low] [--steer <deg>] [--brake on|off]")
    })?;
    let gear = gear.unwrap_or(if speed_kph_x10 > 0 {
        VehicleGear::Drive
    } else {
        VehicleGear::Park
    });
    let parking_brake = parking_brake.unwrap_or(speed_kph_x10 == 0 && gear == VehicleGear::Park);

    Ok(vec![HalCommand::SimInject(SimInject::Vehicle {
        speed_kph_x10,
        steering_deg_x10,
        gear,
        parking_brake,
    })])
}

fn parse_inject_battery(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl inject battery <mv>"));
    }
    let mv: u16 = args[0]
        .parse()
        .map_err(|_| err(format!("invalid battery mV '{}'", args[0])))?;
    if mv > MAX_PLAUSIBLE_BATTERY_MV {
        return Err(err(format!(
            "battery {mv} mV exceeds max plausible ({MAX_PLAUSIBLE_BATTERY_MV} mV)"
        )));
    }
    Ok(vec![HalCommand::SimInject(SimInject::BatteryMv { mv })])
}

fn parse_inject_bose(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 1 {
        return Err(err("usage: mzdctl inject bose <on|off>"));
    }
    Ok(vec![HalCommand::SimInject(SimInject::AmpProfile {
        bose_amp: parse_bool(args[0], "bose")?,
    })])
}

fn parse_inject_dial(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() != 2 {
        return Err(err("usage: mzdctl inject dial <commander|volume> <delta>"));
    }
    let id = match args[0].to_ascii_lowercase().as_str() {
        "commander" | "cmd" => RotaryId::Commander,
        "volume" | "vol" => RotaryId::Volume,
        other => {
            return Err(err(format!(
                "invalid dial '{other}' (expected commander|volume)"
            )));
        }
    };
    let delta: i16 = args[1]
        .parse()
        .map_err(|_| err(format!("invalid dial delta '{}'", args[1])))?;
    let mut ev = MzdInputEvent::rotary(0, id, delta, 0);
    ev.flags |= INPUT_FLAG_SIM;
    Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
}

fn parse_inject_key(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject key <name> [down|up|tap]"));
    }
    let key = parse_car_key(args[0])?;
    let mode = args.get(1).copied().unwrap_or("tap").to_ascii_lowercase();
    match mode.as_str() {
        "down" => {
            let mut ev = MzdInputEvent::button(0, key, true, 0);
            ev.flags |= INPUT_FLAG_SIM;
            Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
        }
        "up" => {
            let mut ev = MzdInputEvent::button(0, key, false, 0);
            ev.flags |= INPUT_FLAG_SIM;
            Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
        }
        "tap" => {
            let mut down = MzdInputEvent::button(0, key, true, 0);
            down.flags |= INPUT_FLAG_SIM;
            let mut up = MzdInputEvent::button(0, key, false, 0);
            up.flags |= INPUT_FLAG_SIM;
            Ok(vec![
                HalCommand::SimInject(SimInject::Input(down)),
                HalCommand::SimInject(SimInject::Input(up)),
            ])
        }
        other => Err(err(format!(
            "invalid key phase '{other}' (expected down|up|tap)"
        ))),
    }
}

fn parse_inject_touch(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    let mut pos: Vec<&str> = Vec::new();
    let mut slot: u8 = 0;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--slot" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --slot"))?;
                slot = parse_touch_slot(val)?;
                i += 2;
            }
            other if other.starts_with("--") => {
                return Err(err(format!("unknown inject touch option: {other}")));
            }
            val => {
                pos.push(val);
                i += 1;
            }
        }
    }
    if pos.len() < 3 || pos.len() > 4 {
        return Err(err(
            "usage: mzdctl inject touch <down|move|up|cancel> <x> <y> [--slot 0..3]",
        ));
    }
    let phase = match pos[0].to_ascii_lowercase().as_str() {
        "down" => InputPhase::Down,
        "move" => InputPhase::Move,
        "up" => InputPhase::Up,
        "cancel" => InputPhase::Cancel,
        other => {
            return Err(err(format!(
                "invalid touch phase '{other}' (expected down|move|up|cancel)"
            )));
        }
    };
    let x: i16 = pos[1]
        .parse()
        .map_err(|_| err(format!("invalid touch x '{}'", pos[1])))?;
    let y: i16 = pos[2]
        .parse()
        .map_err(|_| err(format!("invalid touch y '{}'", pos[2])))?;
    if !(0..=800).contains(&x) || !(0..=480).contains(&y) {
        return Err(err(format!(
            "touch ({x}, {y}) out of range (expected x in 0..=800, y in 0..=480)"
        )));
    }
    if let Some(s) = pos.get(3) {
        slot = parse_touch_slot(s)?;
    }
    let mut ev = MzdInputEvent::touch(0, slot, phase, x, y, 0);
    ev.flags |= INPUT_FLAG_SIM;
    Ok(vec![HalCommand::SimInject(SimInject::Input(ev))])
}

fn parse_inject_night(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 2 {
        return Err(err("usage: mzdctl inject night <on|off> [dimmer_level]"));
    }
    let night_mode = parse_bool(args[0], "night")?;
    let dimmer_level: u8 = if let Some(v) = args.get(1) {
        v.parse()
            .map_err(|_| err(format!("invalid dimmer level '{v}'")))?
    } else if night_mode {
        5
    } else {
        10
    };
    Ok(vec![HalCommand::SimInject(SimInject::Illumination {
        night_mode,
        dimmer_level,
    })])
}

fn parse_inject_camera(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() || args.len() > 3 {
        return Err(err(
            "usage: mzdctl inject camera <unknown|no-signal|locked> [ntsc|pal] [on|off]",
        ));
    }
    let signal = match args[0].to_ascii_lowercase().as_str() {
        "unknown" => CameraSignalState::Unknown,
        "no-signal" | "no_signal" | "none" => CameraSignalState::NoSignal,
        "locked" | "lock" => CameraSignalState::Locked,
        other => {
            return Err(err(format!(
                "invalid camera signal '{other}' (expected unknown|no-signal|locked)"
            )));
        }
    };
    let standard = if let Some(std_str) = args.get(1) {
        match std_str.to_ascii_lowercase().as_str() {
            "unknown" => VideoStandard::Unknown,
            "ntsc" => VideoStandard::Ntsc,
            "pal" => VideoStandard::Pal,
            other => {
                return Err(err(format!(
                    "invalid video standard '{other}' (expected unknown|ntsc|pal)"
                )));
            }
        }
    } else {
        VideoStandard::Ntsc
    };
    let power_good = if let Some(pg) = args.get(2) {
        parse_bool(pg, "power_good")?
    } else {
        signal == CameraSignalState::Locked
    };
    Ok(vec![HalCommand::SimInject(SimInject::CameraSignal {
        signal,
        standard,
        power_good,
    })])
}

fn parse_inject_time(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.len() < 2 {
        return Err(err(
            "usage: mzdctl inject time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [--offset-min N] [--dst-min N] [--uncertainty-ms N]",
        ));
    }
    let source = match args[0].to_ascii_lowercase().as_str() {
        "gnss" | "gps" => TimeSource::Gnss,
        "rtc" => TimeSource::Rtc,
        "vehicle-bus" | "vehicle_bus" | "bus" => TimeSource::VehicleBus,
        "sim" => TimeSource::Sim,
        "unknown" => TimeSource::Unknown,
        other => {
            return Err(err(format!(
                "invalid time source '{other}' (expected gnss|rtc|vehicle-bus|sim)"
            )));
        }
    };
    let raw_utc = args[1];
    let (valid, utc_ms) =
        if raw_utc.eq_ignore_ascii_case("invalid") || raw_utc.eq_ignore_ascii_case("none") {
            (false, None)
        } else {
            let ms: i64 = raw_utc.parse().map_err(|_| {
                err(format!(
                    "invalid utc_ms '{raw_utc}' (expected i64 or 'invalid')"
                ))
            })?;
            (true, Some(ms))
        };

    let mut utc_offset_min: Option<i16> = None;
    let mut dst_offset_min: Option<i16> = None;
    let mut uncertainty_ms: Option<u32> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i] {
            "--offset-min" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --offset-min"))?;
                let m: i16 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --offset-min '{val}'")))?;
                utc_offset_min = Some(m);
                i += 2;
            }
            "--dst-min" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --dst-min"))?;
                let m: i16 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --dst-min '{val}'")))?;
                dst_offset_min = Some(m);
                i += 2;
            }
            "--uncertainty-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing value for --uncertainty-ms"))?;
                let u: u32 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --uncertainty-ms '{val}'")))?;
                uncertainty_ms = Some(u);
                i += 2;
            }
            other => {
                return Err(err(format!("unknown inject time option: {other}")));
            }
        }
    }

    let obs = if valid {
        TimeObservation {
            source,
            valid: true,
            observed_mono_ms: 0,
            utc_ms,
            utc_offset_min,
            dst_offset_min,
            uncertainty_ms,
        }
    } else {
        TimeObservation::invalid(source, 0)
    };
    Ok(vec![HalCommand::SimInject(SimInject::TimeObservation(obs))])
}

fn parse_inject_gnss(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject gnss <invalid|gps|dgps|dr> [--lat DEG --lon DEG] [--sats N] [--alt-m M] [--speed-kph K] [--hdg DEG] [--hdop H] [--utc-ms MS] [--nmea SENTENCE]",
        ));
    }
    let fix_quality = match args[0].to_ascii_lowercase().as_str() {
        "invalid" | "none" => GnssFixQuality::Invalid,
        "gps" => GnssFixQuality::Gps,
        "dgps" => GnssFixQuality::Dgps,
        "dr" | "dead-reckoning" | "dead_reckoning" => GnssFixQuality::DeadReckoning,
        other => {
            return Err(err(format!(
                "invalid gnss quality '{other}' (expected invalid|gps|dgps|dr)"
            )));
        }
    };
    let mut fix = GnssFixObservation {
        fix_quality,
        ..GnssFixObservation::default()
    };
    let mut i = 1;
    while i < args.len() {
        match args[i] {
            "--lat" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --lat value"))?;
                let deg: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --lat '{val}'")))?;
                if !deg.is_finite() || !(-90.0..=90.0).contains(&deg) {
                    return Err(err(format!("--lat '{val}' out of range -90..=90")));
                }
                fix.lat_e7 = Some((deg * 1e7).round() as i32);
                i += 2;
            }
            "--lon" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --lon value"))?;
                let deg: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --lon '{val}'")))?;
                if !deg.is_finite() || !(-180.0..=180.0).contains(&deg) {
                    return Err(err(format!("--lon '{val}' out of range -180..=180")));
                }
                fix.lon_e7 = Some((deg * 1e7).round() as i32);
                i += 2;
            }
            "--sats" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --sats value"))?;
                fix.satellites = val
                    .parse()
                    .map_err(|_| err(format!("invalid --sats '{val}'")))?;
                i += 2;
            }
            "--alt-m" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing --alt-m value"))?;
                let m: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --alt-m '{val}'")))?;
                if !m.is_finite() {
                    return Err(err(format!("invalid --alt-m '{val}'")));
                }
                fix.alt_mm = Some((m * 1000.0).round() as i32);
                i += 2;
            }
            "--speed-kph" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing --speed-kph value"))?;
                let kph: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --speed-kph '{val}'")))?;
                if !kph.is_finite() || kph < 0.0 {
                    return Err(err(format!("invalid --speed-kph '{val}'")));
                }
                fix.speed_cm_s = Some((kph * (100_000.0 / 3_600.0)).round() as u32);
                i += 2;
            }
            "--hdg" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --hdg value"))?;
                let deg: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --hdg '{val}'")))?;
                if !deg.is_finite() || !(0.0..=360.0).contains(&deg) {
                    return Err(err(format!("--hdg '{val}' out of range 0..=360")));
                }
                fix.heading_mdeg = Some((deg * 1000.0).round() as u32);
                i += 2;
            }
            "--hdop" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --hdop value"))?;
                let h: f64 = val
                    .parse()
                    .map_err(|_| err(format!("invalid --hdop '{val}'")))?;
                if !h.is_finite() || h < 0.0 {
                    return Err(err(format!("invalid --hdop '{val}'")));
                }
                fix.hdop_e2 = Some((h * 100.0).round().min(f64::from(u16::MAX)) as u16);
                i += 2;
            }
            "--utc-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| err("missing --utc-ms value"))?;
                fix.utc_ms = Some(
                    val.parse()
                        .map_err(|_| err(format!("invalid --utc-ms '{val}'")))?,
                );
                i += 2;
            }
            "--nmea" => {
                let val = args.get(i + 1).ok_or_else(|| err("missing --nmea value"))?;
                if fix.nmea_sentences.len() >= MAX_GNSS_NMEA_SENTENCES {
                    return Err(err(format!(
                        "too many --nmea sentences (max {MAX_GNSS_NMEA_SENTENCES})"
                    )));
                }
                if !is_valid_gnss_nmea_sentence(val) {
                    return Err(err(format!(
                        "invalid or bad-checksum NMEA sentence '{val}'"
                    )));
                }
                fix.nmea_sentences.push((*val).to_owned());
                i += 2;
            }
            other => {
                return Err(err(format!("unknown inject gnss option: {other}")));
            }
        }
    }
    if fix.lat_e7.is_some() != fix.lon_e7.is_some() {
        return Err(err("--lat and --lon must be specified together"));
    }
    Ok(vec![HalCommand::SimInject(SimInject::GnssFix(fix))])
}

fn parse_inject_usb_bundle(args: &[&str]) -> Result<Vec<HalCommand>, ParseError> {
    if args.is_empty() {
        return Err(err(
            "usage: mzdctl inject usb-bundle <insert [name] [--dir PATH] [--sha256 HEX] [--no-install]|remove>",
        ));
    }
    match args[0].to_ascii_lowercase().as_str() {
        "remove" | "eject" | "clear" => {
            if args.len() != 1 {
                return Err(err("usage: mzdctl inject usb-bundle remove"));
            }
            Ok(vec![HalCommand::SimInject(SimInject::UsbBundle(
                UsbBundleInfo::absent(),
            ))])
        }
        "insert" | "add" => {
            let mut name = "Simulated OS".to_owned();
            let mut version = String::new();
            let mut name_set = false;
            let mut bundle_dir = "/run/mzd/usb-bundle/sim".to_owned();
            let mut sha256 =
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned();
            let mut can_install = true;
            let mut i = 1;
            while i < args.len() {
                match args[i] {
                    "--version" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --version"))?;
                        version = (*val).to_owned();
                        i += 2;
                    }
                    "--dir" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --dir"))?;
                        bundle_dir = (*val).to_owned();
                        i += 2;
                    }
                    "--sha256" => {
                        let val = args
                            .get(i + 1)
                            .ok_or_else(|| err("missing value for --sha256"))?;
                        sha256 = (*val).to_owned();
                        i += 2;
                    }
                    "--no-install" => {
                        can_install = false;
                        i += 1;
                    }
                    other if other.starts_with("--") => {
                        return Err(err(format!("unknown inject usb-bundle option: {other}")));
                    }
                    val => {
                        if name_set {
                            return Err(err(format!(
                                "unexpected extra argument for inject usb-bundle insert: {val}"
                            )));
                        }
                        name = (*val).to_owned();
                        name_set = true;
                        i += 1;
                    }
                }
            }
            Ok(vec![HalCommand::SimInject(SimInject::UsbBundle(
                UsbBundleInfo {
                    present: true,
                    can_install,
                    has_initramfs: true,
                    schema: 1,
                    kernel_bytes: 4_123_456,
                    initramfs_bytes: 5_123_456,
                    total_bytes: 9_292_590,
                    name,
                    version,
                    board: "mazda-gen1-imx6q".to_owned(),
                    sha256,
                    bundle_dir,
                },
            ))])
        }
        other => Err(err(format!(
            "invalid usb-bundle action '{other}' (expected insert|remove)"
        ))),
    }
}

fn parse_touch_slot(s: &str) -> Result<u8, ParseError> {
    let slot: u8 = s
        .parse()
        .map_err(|_| err(format!("invalid touch slot '{s}' (expected 0..=3)")))?;
    if slot > 3 {
        return Err(err(format!("touch slot {slot} out of range (0..=3)")));
    }
    Ok(slot)
}

fn parse_audio_stream(s: &str) -> Result<AudioStream, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "media" => Ok(AudioStream::Media),
        "nav" => Ok(AudioStream::Nav),
        "voice" => Ok(AudioStream::Voice),
        "call" => Ok(AudioStream::Call),
        "chime" => Ok(AudioStream::Chime),
        other => Err(err(format!(
            "invalid stream '{other}' (expected media|nav|voice|call|chime)"
        ))),
    }
}

fn parse_bool(s: &str, name: &str) -> Result<bool, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Ok(true),
        "off" | "false" | "0" | "no" => Ok(false),
        other => Err(err(format!(
            "invalid {name} value '{other}' (expected on|off)"
        ))),
    }
}

fn parse_gear(s: &str) -> Result<VehicleGear, ParseError> {
    match s.to_ascii_lowercase().as_str() {
        "unknown" => Ok(VehicleGear::Unknown),
        "park" | "p" => Ok(VehicleGear::Park),
        "reverse" | "r" => Ok(VehicleGear::Reverse),
        "neutral" | "n" => Ok(VehicleGear::Neutral),
        "drive" | "d" => Ok(VehicleGear::Drive),
        "low" | "l" => Ok(VehicleGear::Low),
        other => Err(err(format!(
            "invalid gear '{other}' (expected unknown|park|reverse|neutral|drive|low)"
        ))),
    }
}

fn parse_car_key(s: &str) -> Result<CarKey, ParseError> {
    let norm = s.to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "nav" => Ok(CarKey::Nav),
        "home" => Ok(CarKey::Home),
        "music" => Ok(CarKey::Music),
        "back" => Ok(CarKey::Back),
        "favorites" | "fav" => Ok(CarKey::Favorites),
        "commander-push" | "push" | "enter" | "select" => Ok(CarKey::CommanderPush),
        "commander-up" | "up" => Ok(CarKey::CommanderUp),
        "commander-down" | "down" => Ok(CarKey::CommanderDown),
        "commander-left" | "left" => Ok(CarKey::CommanderLeft),
        "commander-right" | "right" => Ok(CarKey::CommanderRight),
        "swc-vol-up" | "vol-up" => Ok(CarKey::SwcVolUp),
        "swc-vol-down" | "vol-down" => Ok(CarKey::SwcVolDown),
        "swc-mute" | "mute" => Ok(CarKey::SwcMute),
        "swc-track-next" | "track-next" | "next" => Ok(CarKey::SwcTrackNext),
        "swc-track-prev" | "track-prev" | "prev" => Ok(CarKey::SwcTrackPrev),
        "swc-voice" | "voice" => Ok(CarKey::SwcVoice),
        "swc-call-answer" | "call-answer" | "answer" => Ok(CarKey::SwcCallAnswer),
        "swc-call-hangup" | "call-hangup" | "hangup" => Ok(CarKey::SwcCallHangup),
        other => Err(err(format!("unknown CarKey '{other}'"))),
    }
}

/// Parse non-negative decimal with 0.1 precision into `u16` tenths (e.g. `"54.5"` -> `545`).
fn parse_scaled_u16(s: &str, name: &str) -> Result<u16, ParseError> {
    let val: f64 = s
        .parse()
        .map_err(|_| err(format!("invalid {name} value '{s}'")))?;
    if !val.is_finite() || val < 0.0 || val > 6553.5 {
        return Err(err(format!("{name} '{s}' out of range (0.0..=6553.5)")));
    }
    Ok((val * 10.0).round() as u16)
}

/// Parse signed decimal with 0.1 precision into `i16` tenths (e.g. `"-14.5"` -> `-145`).
fn parse_scaled_i16(s: &str, name: &str) -> Result<i16, ParseError> {
    let val: f64 = s
        .parse()
        .map_err(|_| err(format!("invalid {name} value '{s}'")))?;
    if !val.is_finite() || !(-3276.8..=3276.7).contains(&val) {
        return Err(err(format!("{name} '{s}' out of range (-3276.8..=3276.7)")));
    }
    Ok((val * 10.0).round() as i16)
}
