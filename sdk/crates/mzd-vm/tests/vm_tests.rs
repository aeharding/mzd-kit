// SPDX-License-Identifier: GPL-3.0-or-later
//! Integration tests proving 1:1 canonical `mzd-protocol` (`PROTOCOL_V1`) parity between
//! `mzd-vm`, `mzd-check`, and `mzdctl` (exact `CarKey` / `InputPhase` wire codes, Cortex-A9
//! Docker cgroups, singular `/var/lib/mzd/guest/<id>`, and guest environment contract).

use mzd_check::runtime::{LiveCheckOptions, run_live_checks};
use mzd_protocol::{
    CarKey, DISPLAY_SHM_FILE, DISPLAY_SHM_HEIGHT, DISPLAY_SHM_PIXEL_COUNT, DISPLAY_SHM_WIDTH,
    DisplayShmGuest, DisplayShmHost, INPUT_SOCK_FILE, InputClient, InputKind, InputPhase, MzdFlags,
    MzdInputEvent, STATE_SHM_FILE, StateShmReader, endpoint_path,
};
use mzd_vm::docker::{DockerRunSpec, build_docker_args, validate_container_name};
use mzd_vm::inject::{parse_script, run_actions};
use mzd_vm::render::{FrameSource, capture_screenshot};
use mzd_vm::sim_server::SimServerHandle;
use mzd_vm::{GuiLaunchPlan, VmConfig, plan_gui_launch, read_state_summary, run_vm};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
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
    assert_eq!(snap.backlight_pct, 50); // Night brightness setting (dimmer_level is CAN cluster step)
    assert_eq!(snap.camera_sig_state, 2);
    assert_ne!(snap.flags & MzdFlags::NIGHT_MODE, 0);
    assert_ne!(snap.flags & MzdFlags::CAMERA_LOCKED, 0);
    assert_ne!(snap.flags & MzdFlags::REVERSE_ACTIVE, 0);
    assert_ne!(snap.flags & MzdFlags::REVERSE_VIP, 0);
    assert_eq!(snap.flags & MzdFlags::BOSE_AMP, 0);
    assert_eq!(snap.flags & MzdFlags::ACC_ON, 0);
    // Reverse holds power (FMVSS 111): ACC off while in Reverse keeps quiescing = 0!
    assert_eq!(snap.flags & MzdFlags::QUIESCING, 0);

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
    assert!(args.contains(&"--cap-drop=SYS_TIME".to_string()));
    assert!(!args.contains(&"--cap-add=SYS_TIME".to_string()));
    assert!(args.contains(&"MZD_RUN_DIR=/run/mzd".to_string()));
    assert!(args.contains(&"MZD_GUEST_ID=hello-cmu".to_string()));
    assert!(args.contains(&"MZD_GUEST_DIR=/var/lib/mzd/guest/hello-cmu".to_string()));
    assert!(args.contains(&"MZD_DRM_DEVICE=virtual:800x480@60".to_string()));
    assert!(args.contains(&"MZD_SIM_DISPLAY_SHM=/run/mzd/display.shm".to_string()));
    assert!(args.contains(&"linux/arm/v7".to_string()));

    // Explicit opt-in (`allow_sys_time = true`) grants CAP_SYS_TIME inside Docker.
    spec.allow_sys_time = true;
    let optin_args = build_docker_args(&spec).expect("build docker args optin");
    assert!(optin_args.contains(&"--cap-add=SYS_TIME".to_string()));
    assert!(!optin_args.contains(&"--cap-drop=SYS_TIME".to_string()));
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
        exit_after_script: false,
        interactive: false,
        gui: false,
        screenshot_on_end: None,
        guest_cmd: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "test -f \"$MZD_RUN_DIR/state.shm\" && test -f \"$MZD_SIM_DISPLAY_SHM\" && test -S \"$MZD_RUN_DIR/hal.sock\" && test -S \"$MZD_RUN_DIR/input.sock\" && test -d \"$MZD_GUEST_DIR\" && test \"$MZD_GUEST_ID\" = \"hello-cmu\" && test \"$MZD_DRM_DEVICE\" = \"virtual:800x480@60\" && printf ok > \"$MZD_GUEST_DIR/wrote.txt\"".to_string(),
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

/// Parse standard 8-bit RGB stored-DEFLATE PNG emitted by `mzd-vm` and return `(w, h, unique_colors)`.
fn inspect_png_header_and_colors(bytes: &[u8]) -> (u32, u32, usize, [u8; 3]) {
    assert!(bytes.len() > 64, "PNG too small: {}", bytes.len());
    assert_eq!(
        &bytes[0..8],
        &[137, 80, 78, 71, 13, 10, 26, 10],
        "missing PNG signature"
    );
    assert_eq!(&bytes[12..16], b"IHDR", "first chunk must be IHDR");
    let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    assert_eq!(bytes[24], 8, "bit depth must be 8");
    assert_eq!(bytes[25], 2, "color type must be RGB (2)");

    // Decompress stored-DEFLATE IDAT payload to count unique pixel colors and inspect top-left RGB.
    let mut off = 8usize;
    let mut idat = Vec::new();
    while off + 12 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[off..off + 4].try_into().unwrap()) as usize;
        let kind = &bytes[off + 4..off + 8];
        let data = &bytes[off + 8..off + 8 + len];
        if kind == b"IDAT" {
            idat.extend_from_slice(data);
        }
        off += 12 + len;
    }
    assert!(idat.len() > 6, "empty IDAT");
    let mut zoff = 2usize;
    let mut raw = Vec::new();
    loop {
        let bfinal = (idat[zoff] & 1) != 0;
        let blen = u16::from_le_bytes([idat[zoff + 1], idat[zoff + 2]]) as usize;
        zoff += 5;
        raw.extend_from_slice(&idat[zoff..zoff + blen]);
        zoff += blen;
        if bfinal {
            break;
        }
    }
    let row_stride = 1 + (w as usize) * 3;
    assert_eq!(raw.len(), row_stride * (h as usize));
    let mut unique = std::collections::HashSet::new();
    let top_left = [raw[1], raw[2], raw[3]];
    for row in raw.chunks_exact(row_stride) {
        for &[r, g, b] in row[1..].as_chunks::<3>().0 {
            unique.insert((r, g, b));
            if unique.len() >= 16 {
                break;
            }
        }
        if unique.len() >= 16 {
            break;
        }
    }
    (w, h, unique.len(), top_left)
}

#[test]
fn headless_screenshot_captures_guest_display_shm_and_reverse_failover_test_card() {
    let run_dir = temp_dir("screenshot");
    let _sim = SimServerHandle::start(&run_dir).expect("start virtual CMU");
    let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
    let _host = DisplayShmHost::create(&disp_path).expect("create display.shm");

    // 1. Before Guest presents Frame 0 -> Waiting screen PNG via CLI `mzd-vm screenshot`.
    let wait_png = run_dir.join("wait.png");
    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let out = Command::new(mzd_vm_bin)
        .args([
            "screenshot",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--out",
            wait_png.to_str().unwrap(),
        ])
        .output()
        .expect("invoke mzd-vm screenshot");
    assert!(
        out.status.success(),
        "mzd-vm screenshot failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (w, h, colors, _) = inspect_png_header_and_colors(&fs::read(&wait_png).unwrap());
    assert_eq!((w, h), (DISPLAY_SHM_WIDTH, DISPLAY_SHM_HEIGHT));
    assert!(colors >= 3, "waiting screen must render multi-color UI");

    // 2. Guest presents a distinct XRGB8888 frame -> screenshot reads Guest pixels.
    let mut guest = DisplayShmGuest::open(&disp_path).expect("open display.shm");
    let mut frame = vec![0x0012_3456u32; DISPLAY_SHM_PIXEL_COUNT];
    frame[0] = 0x00AA_BBCC;
    frame[100] = 0x0011_EE22;
    guest.present_xrgb8888(&frame).expect("present");

    let guest_png = run_dir.join("guest.png");
    let src = capture_screenshot(&run_dir, None, &guest_png).expect("capture guest");
    assert_eq!(src, FrameSource::Guest(2));
    let (w, h, colors, top_left) = inspect_png_header_and_colors(&fs::read(&guest_png).unwrap());
    assert_eq!((w, h), (800, 480));
    assert_eq!(top_left, [0xAA, 0xBB, 0xCC]);
    assert!(colors >= 3);

    // 3. Inject Reverse -> L1 DRM_FAILOVER overrides Guest with simulated Reverse camera test card!
    let actions = parse_script("reverse on\n").unwrap();
    run_actions(&run_dir, &actions, 2000).unwrap();
    let rev_png = run_dir.join("reverse.png");
    let src = capture_screenshot(&run_dir, None, &rev_png).expect("capture reverse");
    assert_eq!(src, FrameSource::ReverseFailover);
    let (w, h, colors, rev_top_left) = inspect_png_header_and_colors(&fs::read(&rev_png).unwrap());
    assert_eq!((w, h), (800, 480));
    assert_ne!(
        rev_top_left,
        [0xAA, 0xBB, 0xCC],
        "DRM_FAILOVER test card must override Guest framebuffer"
    );
    assert!(
        colors >= 8,
        "Reverse test card must render color bars + guide lines"
    );

    let _ = fs::remove_dir_all(&run_dir);
}

#[test]
fn mzd_vm_cli_runs_c11_hello_cmu_with_script_and_screenshot_on_end() {
    let base = temp_dir("hello-cmu-c11-vm");
    let run_dir = base.join("run");
    let data_dir = base.join("data");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("../../templates/hello-cmu/c/hello_cmu.c");
    let c_bin = base.join("hello_cmu_c");

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
            include_dir.to_str().unwrap(),
            c_src.to_str().unwrap(),
            "-o",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("compile C11 hello_cmu.c");
    assert!(
        compile.status.success(),
        "C11 compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let day_png = base.join("c11_day.png");
    let rev_png = base.join("c11_rev.png");
    let end_png = base.join("c11_end.png");
    let script_path = base.join("scenario.txt");
    let script = format!(
        "sleep 150\n\
         tuner fm 97500 KEXP\n\
         dial volume 4\n\
         touch down 400 240 0\n\
         sleep 150\n\
         screenshot {}\n\
         reverse on\n\
         sleep 120\n\
         screenshot {}\n\
         reverse off\n\
         night on 30\n\
         sleep 150\n\
         acc off\n",
        day_png.display(),
        rev_png.display()
    );
    fs::write(&script_path, script).unwrap();

    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let run = Command::new(mzd_vm_bin)
        .args([
            "run",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--guest-id",
            "hello-cmu-c",
            "--script",
            script_path.to_str().unwrap(),
            "--screenshot-on-end",
            end_png.to_str().unwrap(),
            "--",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-vm with C11 hello-cmu");
    assert!(
        run.status.success(),
        "mzd-vm run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    let day_bytes = fs::read(&day_png).expect("read day PNG");
    let rev_bytes = fs::read(&rev_png).expect("read reverse PNG");
    let end_bytes = fs::read(&end_png).expect("read end PNG");
    let (dw, dh, d_cols, _) = inspect_png_header_and_colors(&day_bytes);
    let (rw, rh, r_cols, _) = inspect_png_header_and_colors(&rev_bytes);
    let (ew, eh, e_cols, _) = inspect_png_header_and_colors(&end_bytes);
    assert_eq!((dw, dh), (800, 480));
    assert_eq!((rw, rh), (800, 480));
    assert_eq!((ew, eh), (800, 480));
    assert!(d_cols >= 5, "C11 day dashboard must be visually rich");
    assert!(
        r_cols >= 8,
        "Reverse failover test card must be visually rich"
    );
    assert!(
        e_cols >= 5,
        "C11 night end-of-run dashboard must be visually rich"
    );
    assert_ne!(
        day_bytes, rev_bytes,
        "Reverse failover frame must differ from Day dashboard"
    );
    assert_ne!(
        day_bytes, end_bytes,
        "Night end-of-run frame must differ from Day dashboard"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn gui_launch_plan_never_spawns_native_guest_under_docker_and_sets_reapable_name() {
    let long_guest_id = "a".repeat(64);
    let mut dspec = DockerRunSpec::new(
        "debian:trixie-slim".to_string(),
        PathBuf::from("/tmp/mzd-run"),
        PathBuf::from("/tmp/mzd-data"),
        long_guest_id.clone(),
    );
    dspec.guest_cmd = vec!["/work/hello-cmu".to_string()];

    // Regression [P1-1] & [P1-2]: `cmd_run` populates BOTH `docker` and `guest_cmd`;
    // `--gui --docker` MUST route strictly to DockerContainer with a bounded `--name` so
    // host native spawn never runs and GUI exit can deterministically stop/reap the container.
    let cfg_docker = VmConfig {
        run_dir: PathBuf::from("/tmp/mzd-run"),
        data_dir: PathBuf::from("/tmp/mzd-data"),
        guest_id: long_guest_id,
        mzdd_sim_bin: None,
        script: None,
        exit_after_script: false,
        interactive: false,
        gui: true,
        screenshot_on_end: None,
        guest_cmd: vec!["/work/hello-cmu".to_string()],
        docker: Some(dspec),
        dry_run: false,
    };
    match plan_gui_launch(&cfg_docker).expect("plan_gui_launch docker") {
        GuiLaunchPlan::DockerContainer {
            container_name,
            docker_args,
        } => {
            assert!(
                container_name.len() <= 64,
                "container_name must stay <= 64 chars: {container_name}"
            );
            assert!(validate_container_name(&container_name).is_ok());
            let name_idx = docker_args
                .iter()
                .position(|a| a == "--name")
                .expect("--name must be passed for reapable GUI Docker container");
            assert_eq!(docker_args.get(name_idx + 1), Some(&container_name));
            assert!(docker_args.contains(&"MZD_SIM_DISPLAY_SHM=/run/mzd/display.shm".to_string()));
            assert_eq!(
                docker_args.last().map(String::as_str),
                Some("/work/hello-cmu")
            );
        }
        other => panic!("expected DockerContainer plan, got {other:?}"),
    }

    // Native GUI mode (`docker == None && !guest_cmd.is_empty()`).
    let mut cfg_native = cfg_docker.clone();
    cfg_native.docker = None;
    assert_eq!(
        plan_gui_launch(&cfg_native).expect("plan_gui_launch native"),
        GuiLaunchPlan::NativeGuest(vec!["/work/hello-cmu".to_string()])
    );

    // Standalone GUI mode (`docker == None && guest_cmd.is_empty()`).
    let mut cfg_standalone = cfg_native;
    cfg_standalone.guest_cmd.clear();
    assert_eq!(
        plan_gui_launch(&cfg_standalone).expect("plan_gui_launch standalone"),
        GuiLaunchPlan::Standalone
    );

    // Fail-closed invalid container name checks.
    assert!(validate_container_name("").is_err());
    assert!(validate_container_name("-bad").is_err());
    assert!(validate_container_name("bad name").is_err());
}

#[test]
fn script_wait_ready_and_exit_after_script_captures_live_screenshot_before_teardown() {
    let base = temp_dir("exit-after-script");
    let run_dir = base.join("run");
    let data_dir = base.join("data");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("../../include");
    let c_src = manifest_dir.join("../../templates/hello-cmu/c/hello_cmu.c");
    let c_bin = base.join("hello_cmu_c");

    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let compile = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wpedantic",
            "-I",
            include_dir.to_str().unwrap(),
            c_src.to_str().unwrap(),
            "-o",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("compile C11 hello_cmu.c");
    assert!(compile.status.success());

    // Script uses wait-ready (zero blind startup sleep!) and omits `acc off`;
    // `--exit-after-script` MUST capture live Guest pixels into `--screenshot-on-end`
    // BEFORE stopping the Guest and exit 0 cleanly!
    let end_png = base.join("live_end.png");
    let script_path = base.join("scenario.txt");
    fs::write(
        &script_path,
        "wait-ready 5000\ntuner fm 97500 KEXP\ndial volume 4\nsleep 120\n",
    )
    .unwrap();

    let mzd_vm_bin = env!("CARGO_BIN_EXE_mzd-vm");
    let run = Command::new(mzd_vm_bin)
        .args([
            "run",
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--guest-id",
            "hello-cmu-c",
            "--script",
            script_path.to_str().unwrap(),
            "--exit-after-script",
            "--screenshot-on-end",
            end_png.to_str().unwrap(),
            "--",
            c_bin.to_str().unwrap(),
        ])
        .output()
        .expect("run mzd-vm --exit-after-script");
    assert!(
        run.status.success(),
        "mzd-vm --exit-after-script failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    let (w, h, cols, _) = inspect_png_header_and_colors(&fs::read(&end_png).expect("read PNG"));
    assert_eq!((w, h), (800, 480));
    assert!(
        cols >= 5,
        "--screenshot-on-end with --exit-after-script must capture live multi-color Guest frame"
    );

    // Also verify `wait-ready` times out cleanly with actionable error when no Guest becomes ready.
    let timeout_dir = temp_dir("wait-ready-timeout");
    let _sim = SimServerHandle::start(&timeout_dir).unwrap();
    let actions = parse_script("wait-ready 60\n").unwrap();
    let err = run_actions(&timeout_dir, &actions, 500).unwrap_err();
    assert!(
        err.contains("timed out waiting for Guest CmdGuestReady"),
        "unexpected wait-ready error: {err}"
    );

    // Also verify `--exit-after-script` aborts a long `wait-ready` promptly when Guest crashes early.
    let crash_base = temp_dir("crash");
    let t0 = Instant::now();
    let crash_cfg = VmConfig {
        run_dir: crash_base.join("run"),
        data_dir: crash_base.join("data"),
        guest_id: "crash-guest".to_string(),
        mzdd_sim_bin: None,
        script: Some("wait-ready 10000\n".to_string()),
        exit_after_script: true,
        interactive: false,
        gui: false,
        screenshot_on_end: None,
        guest_cmd: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 42".to_string(),
        ],
        docker: None,
        dry_run: false,
    };
    let rc = run_vm(&crash_cfg).expect("run_vm early crash");
    assert_eq!(rc, 42);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "early Guest crash must abort wait-ready promptly (took {:?})",
        t0.elapsed()
    );

    let _ = fs::remove_dir_all(&crash_base);
    let _ = fs::remove_dir_all(&timeout_dir);
    let _ = fs::remove_dir_all(&base);
}
