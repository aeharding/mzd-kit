// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests proving 1:1 canonical `mzd-protocol` (`PROTOCOL_V1`) parity between
//! `mzd-vm`, `mzd-check`, and `mzdctl` (exact `CarKey` / `InputPhase` wire codes, Cortex-A9
//! Docker cgroups, singular `/var/lib/mzd/guest/<id>`, and guest environment contract).

use mzd_check::runtime::{LiveCheckOptions, run_live_checks};
use mzd_protocol::{
    CarKey, INPUT_SOCK_FILE, InputClient, InputKind, InputPhase, MzdFlags, MzdInputEvent,
    STATE_SHM_FILE, StateShmReader, endpoint_path,
};
use mzd_vm::docker::{DockerRunSpec, build_docker_args};
use mzd_vm::inject::{parse_script, run_actions};
use mzd_vm::sim_server::SimServerHandle;
use mzd_vm::{VmConfig, read_state_summary, run_vm};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mzd-vm-test-{}-{}-{n}", std::process::id(), label));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir temp");
    dir
}

fn recv_input_timeout(cli: &mut InputClient, timeout_ms: u64) -> MzdInputEvent {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if let Some(ev) = cli.try_recv().expect("try_recv input") {
            return ev;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out waiting for input event on input.sock");
}

#[test]
fn mzd_check_live_conformance_passes_against_mzd_vm() {
    let run_dir = temp_dir("live-check");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");

    fs::write(run_dir.join("healthy"), b"ready\n").expect("write healthy");

    let max_shm_ns = if cfg!(debug_assertions) {
        2500.0
    } else {
        250.0
    };
    let opts = LiveCheckOptions {
        run_dir: run_dir.clone(),
        max_shm_ns,
        require_healthy: true,
        test_sim_interlocks: true,
        timeout_ms: 2000,
    };
    let report = run_live_checks(&opts);
    assert!(
        report.is_ok(),
        "mzd-check live failed against mzd-vm: {:?}\npassed: {:?}",
        report.failures,
        report.passed
    );
    assert!(report.healthy_present);
    assert!(
        report.input_rtt_us.is_some(),
        "expected measured input.sock round-trip latency"
    );
    assert!(
        report.shm_ns_per_read <= max_shm_ns,
        "unexpectedly slow shm read: {:.1} ns",
        report.shm_ns_per_read
    );

    let summary = read_state_summary(&run_dir).expect("summary");
    assert!(summary.contains("HEALTHY=yes"), "summary={summary}");
    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn mzdctl_cli_interoperates_1_to_1_with_mzd_vm_wire_protocol() {
    let run_dir = temp_dir("mzdctl-interop");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");
    let rd = run_dir.to_string_lossy().to_string();

    let run_ctl = |extra: &[&str]| -> (u8, String, String) {
        let mut args = vec!["--run-dir".to_string(), rd.clone()];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = mzdctl::run_from_args(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    };

    // 1. status over state.shm
    let (c, out, err) = run_ctl(&["status"]);
    assert_eq!(c, 0, "mzdctl status failed: {err}");
    assert!(out.contains("volume"), "status={out}");

    // 2. vol 35
    let (c, _, err) = run_ctl(&["vol", "35"]);
    assert_eq!(c, 0, "mzdctl vol 35 failed: {err}");

    // 3. theme night MUST set NIGHT_MODE, theme day (NightModePolicy::Day=1) MUST clear it!
    let (c, _, err) = run_ctl(&["theme", "night"]);
    assert_eq!(c, 0, "mzdctl theme night failed: {err}");
    let shm = StateShmReader::open(&endpoint_path(&run_dir, STATE_SHM_FILE)).unwrap();
    assert!(shm.read().has_flag(MzdFlags::NIGHT_MODE));
    assert_eq!(shm.read().volume, 35);

    let (c, _, err) = run_ctl(&["theme", "day"]);
    assert_eq!(c, 0, "mzdctl theme day failed: {err}");
    assert!(
        !shm.read().has_flag(MzdFlags::NIGHT_MODE),
        "NightModePolicy::Day (1) must NOT set NIGHT_MODE!"
    );

    // 4. eq audiopilot (AudioEqParam::Audiopilot = 6) MUST succeed outside Reverse
    let (c, _, err) = run_ctl(&["eq", "audiopilot", "1"]);
    assert_eq!(c, 0, "mzdctl eq audiopilot 1 failed: {err}");

    // 5. inject reverse on -> eq MUST fail closed with InhibitedByReverse
    let (c, _, err) = run_ctl(&["inject", "reverse", "on"]);
    assert_eq!(c, 0, "mzdctl inject reverse on failed: {err}");
    assert!(shm.read().has_flag(MzdFlags::REVERSE_ACTIVE));
    let (c, _, err) = run_ctl(&["eq", "bass", "2"]);
    assert_ne!(c, 0, "eq bass during Reverse must be inhibited");
    assert!(
        err.to_lowercase().contains("reverse"),
        "expected reverse inhibition detail, got: {err}"
    );

    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn inject_script_updates_shm_and_forwards_canonical_input_wire_codes() {
    let run_dir = temp_dir("inject-script");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");

    let shm = StateShmReader::open(&endpoint_path(&run_dir, STATE_SHM_FILE)).expect("open shm");
    let mut inp =
        InputClient::connect(&endpoint_path(&run_dir, INPUT_SOCK_FILE)).expect("connect input");

    let script = "\
        # Full virtual drive scenario\n\
        bose off\n\
        battery 13450\n\
        vehicle 45.5 -12.5 drive brake_off\n\
        night on 30\n\
        camera locked ntsc\n\
        reverse on vip\n\
        dial commander 3\n\
        button home tap\n\
        button back down\n\
        touch down 400 240 0\n\
        touch up 400 240 0\n\
        touch cancel 400 240 0\n\
        acc off off\n";

    let actions = parse_script(script).expect("parse script");
    let count = run_actions(&run_dir, &actions, 2000).expect("run actions");
    assert_eq!(count, 13);

    // Verify exact canonical PROTOCOL_V1 wire codes (CarKey & InputPhase)!
    let ev1 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev1.kind, InputKind::Rotary as u8);
    assert_eq!(ev1.code, 0);
    assert_eq!(ev1.x, 3);

    let ev2 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev2.kind, InputKind::Button as u8);
    assert_eq!(ev2.code, CarKey::Home as u8); // 1 (canonical!)
    assert_eq!(ev2.phase, InputPhase::Down as u8); // 1

    let ev3 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev3.kind, InputKind::Button as u8);
    assert_eq!(ev3.code, CarKey::Home as u8); // 1
    assert_eq!(ev3.phase, InputPhase::Up as u8); // 0 (canonical!)

    let ev4 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev4.kind, InputKind::Button as u8);
    assert_eq!(ev4.code, CarKey::Back as u8); // 3 (canonical!)
    assert_eq!(ev4.phase, InputPhase::Down as u8); // 1

    let ev5 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev5.kind, InputKind::Touch as u8);
    assert_eq!(ev5.phase, InputPhase::Down as u8); // 1
    assert_eq!(ev5.x, 400);
    assert_eq!(ev5.y, 240);

    let ev6 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev6.kind, InputKind::Touch as u8);
    assert_eq!(ev6.phase, InputPhase::Up as u8); // 0 (canonical!)

    let ev7 = recv_input_timeout(&mut inp, 2000);
    assert_eq!(ev7.kind, InputKind::Touch as u8);
    assert_eq!(ev7.phase, InputPhase::Cancel as u8); // 3 (canonical!)

    // Verify final atomic state.shm snapshot reflects every mutation
    let snap = shm.read();
    assert_eq!(snap.max_volume, 100);
    assert_eq!(snap.battery_mv, 13_450);
    assert_eq!(snap.speed_kph_x10, 455);
    assert_eq!(snap.steering_deg_x10, -125);
    assert_eq!(snap.backlight_pct, 30);
    assert_eq!(snap.camera_sig_state, 2);
    assert_ne!(snap.flags & MzdFlags::NIGHT_MODE, 0);
    assert_ne!(snap.flags & MzdFlags::CAMERA_LOCKED, 0);
    assert_ne!(snap.flags & MzdFlags::REVERSE_ACTIVE, 0);
    assert_ne!(snap.flags & MzdFlags::REVERSE_VIP, 0);
    assert_eq!(snap.flags & MzdFlags::BOSE_AMP, 0);
    assert_eq!(snap.flags & MzdFlags::ACC_ON, 0);
    assert_ne!(snap.flags & MzdFlags::QUIESCING, 0);

    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn docker_args_enforce_cortex_a9_cgroups_and_guest_contract() {
    let mut spec = DockerRunSpec::new(
        "debian:trixie-slim".to_string(),
        PathBuf::from("/tmp/mzd-run"),
        PathBuf::from("/tmp/mzd-data"),
        "hello-cmu".to_string(),
    );
    spec.platform = Some("linux/arm/v7".to_string());
    spec.guest_cmd = vec!["/work/hello-cmu".to_string()];

    let args = build_docker_args(&spec).expect("build docker args");
    assert!(args.contains(&"--memory=1024m".to_string()));
    assert!(args.contains(&"--memory-swap=1024m".to_string()));
    assert!(args.contains(&"--cpus=2".to_string()));
    assert!(args.contains(&"--pids-limit=256".to_string()));
    assert!(args.contains(&"--security-opt=no-new-privileges".to_string()));
    assert!(args.contains(&"MZD_RUN_DIR=/run/mzd".to_string()));
    assert!(args.contains(&"MZD_GUEST_ID=hello-cmu".to_string()));
    assert!(args.contains(&"MZD_GUEST_DIR=/var/lib/mzd/guest/hello-cmu".to_string()));
    assert!(args.contains(&"MZD_DRM_DEVICE=virtual:800x480@60".to_string()));
    assert!(args.contains(&"linux/arm/v7".to_string()));
}

#[test]
fn run_vm_executes_guest_with_contract_env_and_exits_cleanly() {
    let base = temp_dir("guest-exec");
    let run_dir = base.join("run");
    let data_dir = base.join("data");

    let cfg = VmConfig {
        run_dir: run_dir.clone(),
        data_dir: data_dir.clone(),
        guest_id: "hello-cmu".to_string(),
        mzdd_sim_bin: None,
        script: Some("battery 12900\nbose on\n".to_string()),
        interactive: false,
        guest_cmd: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "test -f \"$MZD_RUN_DIR/state.shm\" && test -S \"$MZD_RUN_DIR/hal.sock\" && test -S \"$MZD_RUN_DIR/input.sock\" && test -d \"$MZD_GUEST_DIR\" && test \"$MZD_GUEST_ID\" = \"hello-cmu\" && test \"$MZD_DRM_DEVICE\" = \"virtual:800x480@60\" && printf ok > \"$MZD_GUEST_DIR/wrote.txt\"".to_string(),
        ],
        docker: None,
        dry_run: false,
    };

    let rc = run_vm(&cfg).expect("run_vm");
    assert_eq!(rc, 0);
    assert_eq!(
        fs::read_to_string(data_dir.join("wrote.txt")).expect("read wrote.txt"),
        "ok"
    );
    let _ = fs::remove_dir_all(&base);
}
