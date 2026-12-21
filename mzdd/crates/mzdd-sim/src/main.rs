// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdd-sim` — 1:1 Wire-Identical Simulator for `mzd-vm` and macOS/Linux Host Development.
//!
//! Runs the exact same [`MzdCoreEngine`] and [`MzdRuntimeServer`] as real in-car `mzdd`, serving:
//! - `$MZD_RUN_DIR/state.shm` (64-byte `MZDS` seqlock)
//! - `$MZD_RUN_DIR/input.sock` (16-byte binary input stream)
//! - `$MZD_RUN_DIR/hal.sock` (binary C-ABI + TLV HAL control & event socket)
//!
//! Unlike real `mzdd`, `mzdd-sim` honors `0x0F00 CmdSimInject` (`SimInject`) and optional
//! deterministic driving scripts (`--script commute|reverse-test`).

use mzd_protocol::{
    runtime_dir, CameraSignalState, CapabilitySupport, GuestStorageBacking, HalCommand,
    IgnitionState, RadioBand, ReverseSource, SimInject, VehicleGear, VehicleRegion, VideoStandard,
    ENV_GUEST_DIR,
};
use mzdd_core::engine::{EngineConfig, MzdCoreEngine};
use mzdd_core::power::{PowerConfig, PREWAKE_DEFAULT_HOLD_MS};
use mzdd_core::reverse::DualSourceReverse;
use mzdd_core::server::MzdRuntimeServer;
use mzdd_core::tuner::OemBusTxPolicy;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

static SHUTDOWN_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    SHUTDOWN_FLAG.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrivingScript {
    Idle,
    Commute,
    ReverseTest,
}

struct SimArgs {
    run_dir: PathBuf,
    guest_dir: PathBuf,
    bose_amp: bool,
    prewake: bool,
    hud_verified: bool,
    script: DrivingScript,
}

fn parse_args() -> SimArgs {
    let mut run_dir = runtime_dir();
    let mut guest_dir = std::env::var_os(ENV_GUEST_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| run_dir.join("guest"));
    let mut bose_amp = true;
    let mut prewake = false;
    let mut hud_verified = false;
    let mut script = DrivingScript::Idle;

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--run-dir" => {
                if let Some(v) = it.next() {
                    run_dir = PathBuf::from(v);
                }
            }
            "--data-dir" | "--guest-dir" => {
                if let Some(v) = it.next() {
                    guest_dir = PathBuf::from(v);
                }
            }
            "--bose" => bose_amp = true,
            "--standard" => bose_amp = false,
            "--prewake" => prewake = true,
            "--with-hud" => hud_verified = true,
            "--script" => {
                if let Some(v) = it.next() {
                    script = match v.as_str() {
                        "commute" => DrivingScript::Commute,
                        "reverse-test" => DrivingScript::ReverseTest,
                        _ => DrivingScript::Idle,
                    };
                }
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: mzdd-sim [--run-dir DIR] [--data-dir DIR] [--bose|--standard] [--prewake] [--with-hud] [--script idle|commute|reverse-test]"
                );
                std::process::exit(0);
            }
            _ => {}
        }
    }

    SimArgs {
        run_dir,
        guest_dir,
        bose_amp,
        prewake,
        hud_verified,
        script,
    }
}

/// Deterministic scripted driving timeline step for `mzd-vm` / bench playback.
fn run_script_step(server: &mut MzdRuntimeServer, script: DrivingScript, step: &mut usize) {
    let now_ms = server.monotonic_ms();
    let inject = match (script, *step) {
        (DrivingScript::Commute, 0) if now_ms >= 500 => Some(SimInject::BatteryMv { mv: 13_850 }),
        (DrivingScript::Commute, 1) if now_ms >= 1_000 => Some(SimInject::Vehicle {
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            gear: VehicleGear::Reverse,
            parking_brake: false,
        }),
        (DrivingScript::Commute, 2) if now_ms >= 1_050 => Some(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
        (DrivingScript::Commute, 3) if now_ms >= 3_500 => Some(SimInject::Reverse {
            engaged: false,
            source: ReverseSource::Gpio,
        }),
        (DrivingScript::Commute, 4) if now_ms >= 4_000 => Some(SimInject::Vehicle {
            speed_kph_x10: 540,
            steering_deg_x10: -35,
            gear: VehicleGear::Drive,
            parking_brake: false,
        }),
        (DrivingScript::Commute, 5) if now_ms >= 6_000 => Some(SimInject::Illumination {
            night_mode: true,
            dimmer_level: 3,
        }),
        (DrivingScript::Commute, 6) if now_ms >= 7_000 => Some(SimInject::Tuner {
            band: RadioBand::Fm,
            freq_khz: 89_900,
            signal: 88,
            stereo: true,
            station: Some("WORT".to_string()),
            radio_text: Some("Evening Jazz".to_string()),
        }),
        (DrivingScript::ReverseTest, 0) if now_ms >= 300 => Some(SimInject::Reverse {
            engaged: true,
            source: ReverseSource::Gpio,
        }),
        (DrivingScript::ReverseTest, 1) if now_ms >= 350 => Some(SimInject::CameraSignal {
            signal: CameraSignalState::Locked,
            standard: VideoStandard::Ntsc,
            power_good: true,
        }),
        (DrivingScript::ReverseTest, 2) if now_ms >= 3_000 => Some(SimInject::Reverse {
            engaged: false,
            source: ReverseSource::Gpio,
        }),
        _ => None,
    };

    if let Some(inj) = inject {
        *step += 1;
        let (_ack, mut out) = server
            .engine
            .handle_command(HalCommand::SimInject(inj), now_ms);
        server.dispatch_outputs(&mut out);
    }
}

fn main() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_term_signal as *const () as libc::sighandler_t,
        );
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let args = parse_args();
    let dual_rev = Arc::new(DualSourceReverse::new());
    let cfg = EngineConfig {
        board_id: "mazda-gen1-sim".to_string(),
        bose_amp: args.bose_amp,
        has_backup_camera: true,
        has_hud: args.hud_verified,
        region: VehicleRegion::NorthAmerica,
        boot1_bytes: 16 * 1024 * 1024,
        allow_sim_inject: true,
        guest_storage_path: args.guest_dir.to_string_lossy().into_owned(),
        guest_storage_backing: GuestStorageBacking::Removable,
        guest_storage_quota_bytes: 256 * 1024 * 1024,
        hw_prefs_path: Some(args.run_dir.join("hw-prefs.cfg")),
        power: PowerConfig {
            prewake_enabled: args.prewake,
            prewake_timeout_ms: PREWAKE_DEFAULT_HOLD_MS,
            init_acc_on: !args.prewake,
        },
        oem_policy: OemBusTxPolicy {
            hud_support: if args.hud_verified {
                CapabilitySupport::Verified
            } else {
                CapabilitySupport::Unsupported
            },
            hud_live_tx: args.hud_verified,
            bcm_live_tx: true,
        },
        stock_backup_verified: true,
        can_reboot_stock: true,
        live_usb: false,
        boot_menu_already_ran: false,
        ..EngineConfig::default()
    };

    let mut engine = MzdCoreEngine::new(cfg, dual_rev);
    engine.set_hal_ready(true);
    let _ = engine.power.on_battery_mv(12_600, 0);
    if !args.prewake {
        let _ = engine.power.on_ignition(IgnitionState::Run, 0);
    }

    let mut server = match MzdRuntimeServer::bind(&args.run_dir, args.guest_dir.clone(), engine) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "mzdd-sim: failed to bind in {}: {e}",
                args.run_dir.display()
            );
            std::process::exit(1);
        }
    };
    server.publish_shm();

    let mut script_step = 0usize;
    let mut wdi_seq = 0u32;
    let mut last_wdi_ms = 0u64;

    while !SHUTDOWN_FLAG.load(Ordering::Relaxed) {
        let now_before = server.monotonic_ms();
        let timeout_ms = if args.script != DrivingScript::Idle {
            server.engine.next_poll_timeout_ms(now_before).min(16)
        } else {
            server.engine.next_poll_timeout_ms(now_before).min(50)
        };
        server.wait_readable(timeout_ms);
        let _ = server.poll_sockets();
        run_script_step(&mut server, args.script, &mut script_step);

        let now_ms = server.monotonic_ms();
        if now_ms.saturating_sub(last_wdi_ms) >= u64::from(mzd_protocol::WDI_PERIOD_MS) {
            last_wdi_ms = now_ms;
            wdi_seq = wdi_seq.wrapping_add(1);
            let _ = server.engine.on_wdi_kick(wdi_seq, now_ms);
            server.publish_shm();
        }
        let mut tick = server.engine.tick(now_ms);
        if let Some(pid) = tick.evict_guest_pid.take() {
            server.drop_clients_by_pid(pid);
        }
        if tick.broadcast_hello
            || !tick.hal_events.is_empty()
            || !tick.input_events.is_empty()
            || tick.drm_failover_changed.is_some()
            || tick.drm_failover_mode.is_some()
            || tick.healthy_file_state.is_some()
            || tick.persist_hw_prefs
            || tick.sync_guest_storage
        {
            server.dispatch_outputs(&mut tick);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{
        AckStatus, AudioEqParam, AudioStream, CarKey, HalClient, HalFrame, InputClient,
        MzdInputEvent, StateShmReader, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
    };
    use std::fs;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn tmp_sim_dir(tag: &str) -> PathBuf {
        let ms = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros()
            % 1_000_000) as u32;
        PathBuf::from(format!("/tmp/mzds-{tag}-{}-{ms}", std::process::id()))
    }

    #[test]
    fn simulator_parity_audio_eq_brightness_escape_hatch_and_claim_drm() {
        let dir = tmp_sim_dir("parity");
        let guest_dir = dir.join("guest");
        let rev = Arc::new(DualSourceReverse::new());
        let cfg = EngineConfig {
            board_id: "mazda-gen1-sim".to_string(),
            bose_amp: true,
            allow_sim_inject: true,
            guest_storage_path: guest_dir.to_string_lossy().into_owned(),
            guest_storage_backing: GuestStorageBacking::Removable,
            guest_storage_quota_bytes: 256 * 1024 * 1024,
            power: PowerConfig::default(),
            oem_policy: OemBusTxPolicy::default(),
            stock_backup_verified: true,
            ..EngineConfig::default()
        };
        let mut engine = MzdCoreEngine::new(cfg, rev);
        engine.set_hal_ready(true);
        let _ = engine.power.on_battery_mv(12_600, 0);

        let mut srv = MzdRuntimeServer::bind(&dir, guest_dir, engine).expect("bind sim");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let h = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                srv.wait_readable(10);
                let _ = srv.poll_sockets();
                let now = srv.monotonic_ms();
                let mut t = srv.engine.tick(now);
                if !t.hal_events.is_empty()
                    || !t.input_events.is_empty()
                    || t.drm_failover_changed.is_some()
                {
                    srv.dispatch_outputs(&mut t);
                }
            }
        });

        let shm = StateShmReader::open(&dir.join(STATE_SHM_FILE)).expect("shm");
        let mut hal = HalClient::connect(&dir.join(HAL_SOCK_FILE)).expect("hal");
        let mut inp = InputClient::connect(&dir.join(INPUT_SOCK_FILE)).expect("input");

        // Drain Hello + 9 initial events
        assert!(matches!(hal.recv().expect("hello"), HalFrame::Hello(_)));
        for _ in 0..9 {
            assert!(matches!(hal.recv().expect("evt"), HalFrame::Event(_)));
        }

        // Helper to send command and wait for matching ack id
        let mut send_expect = |id: u32, cmd: HalCommand, expected: AckStatus| {
            hal.send_cmd(id, true, cmd).expect("send");
            for _ in 0..16 {
                if let HalFrame::Ack { id: got_id, ack } = hal.recv().expect("recv") {
                    if got_id == id {
                        assert_eq!(ack.status, expected);
                        return;
                    }
                }
            }
            panic!("missing ack for id={id}");
        };

        // 1. Brightness normalized 0..=100 -> reflected in <50 ns state.shm
        send_expect(1, HalCommand::SetBrightness { percent: 80 }, AckStatus::Ok);
        assert_eq!(shm.read().backlight_pct, 80);

        // 2. Bose EQ Centerpoint accepted on Bose trim, rejected when switched to Standard trim!
        send_expect(
            2,
            HalCommand::SetEq {
                param: AudioEqParam::Centerpoint,
                value: 1,
            },
            AckStatus::Ok,
        );
        send_expect(
            3,
            HalCommand::SimInject(SimInject::AmpProfile { bose_amp: false }),
            AckStatus::Ok,
        );
        send_expect(
            4,
            HalCommand::SetEq {
                param: AudioEqParam::Centerpoint,
                value: 1,
            },
            AckStatus::Unsupported,
        );

        // 3. Music-only mute + Voice focus unmutes hardware and enables mic
        send_expect(5, HalCommand::SetMute { muted: true }, AckStatus::Ok);
        assert!(shm.read().has_flag(mzd_protocol::MzdFlags::MUTED));
        send_expect(
            6,
            HalCommand::SetAudioFocus {
                stream: AudioStream::Voice,
                active: true,
            },
            AckStatus::Ok,
        );
        assert!(!shm.read().has_flag(mzd_protocol::MzdFlags::MUTED));

        // 4. Hardkey injection delivers 16-byte event on input.sock
        send_expect(
            7,
            HalCommand::SimInject(SimInject::Input(MzdInputEvent::button(
                0,
                CarKey::Home,
                true,
                0,
            ))),
            AckStatus::Ok,
        );
        let mut got_home = false;
        for _ in 0..30 {
            if let Ok(Some(ev)) = inp.try_recv() {
                if ev.code == CarKey::Home as u8 {
                    got_home = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(got_home);

        // 5. Reverse engages -> EQ blocked by FMVSS 111 Reverse interlock; ClaimDrmMaster succeeds
        send_expect(
            8,
            HalCommand::SimInject(SimInject::Reverse {
                engaged: true,
                source: ReverseSource::Gpio,
            }),
            AckStatus::Ok,
        );
        assert!(shm.read().is_reverse());
        send_expect(
            9,
            HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: 1,
            },
            AckStatus::InhibitedByReverse,
        );
        send_expect(10, HalCommand::ClaimDrmMaster, AckStatus::Ok);
        assert!(!shm.read().is_drm_failover());

        stop.store(true, Ordering::Relaxed);
        let _ = h.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
