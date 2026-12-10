// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-vm` — 1-command virtual Mazda Connect Gen-1 CMU runner.
//!
//! Launches a guest binary natively (with built-in `PROTOCOL_V1` simulator or external
//! `--mzdd-sim`) or inside a Cortex-A9 cgroup Docker container (`--memory=1024m --cpus=2`),
//! exporting the exact `MZD_RUN_DIR` / `MZD_GUEST_ID` / `MZD_GUEST_DIR` / `MZD_DRM_DEVICE`
//! environment contract that guests receive on real car hardware.
pub mod docker;
#[cfg(feature = "gui")]
pub mod gui;
pub mod inject;
pub mod png;
pub mod render;
pub mod sim_server;

use docker::{
    DockerRunSpec, build_docker_args, gui_container_name, run_docker, stop_docker_container,
    validate_guest_id,
};
use inject::{parse_command, parse_script, run_actions, run_actions_cancelable, send_action};
use mzd_protocol::{
    DISPLAY_SHM_FILE, DisplayShmHost, ENV_SIM_DISPLAY_SHM, MzdFlags, MzdStateShm, StateShmReader,
    endpoint_path,
};
use render::capture_screenshot;
use sim_server::SimServerHandle;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub run_dir: PathBuf,
    pub data_dir: PathBuf,
    pub guest_id: String,
    pub mzdd_sim_bin: Option<PathBuf>,
    pub script: Option<String>,
    pub exit_after_script: bool,
    pub interactive: bool,
    pub gui: bool,
    pub screenshot_on_end: Option<PathBuf>,
    pub guest_cmd: Vec<String>,
    pub docker: Option<DockerRunSpec>,
    pub dry_run: bool,
}

/// RAII child reaper: guarantees every spawned child is killed and reaped with `.wait()`.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn wait_exit(&mut self) -> Result<i32, String> {
        let Some(mut child) = self.child.take() else {
            return Ok(0);
        };
        let status = child
            .wait()
            .map_err(|e| format!("failed waiting on child process: {e}"))?;
        Ok(status.code().unwrap_or(1))
    }

    fn try_exit_code(&mut self) -> Option<i32> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                Some(status.code().unwrap_or(1))
            }
            _ => None,
        }
    }
}

/// Mode selection helper for `--gui`: never spawn native `<GUEST_CMD>` when `--docker` is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiLaunchPlan {
    /// Standalone simulator GUI (no guest process).
    Standalone,
    /// Native host guest process (`docker == None && !guest_cmd.is_empty()`).
    NativeGuest(Vec<String>),
    /// Containerized Cortex-A9 Docker guest (`docker == Some(_)`), with deterministic `--name`.
    DockerContainer {
        container_name: String,
        docker_args: Vec<String>,
    },
}

/// Resolve the exact guest launch plan for `--gui` mode (ensuring `--gui --docker -- <CMD>`
/// strictly runs `<CMD>` inside Docker and never spawns it unconfined on the host).
pub fn plan_gui_launch(cfg: &VmConfig) -> Result<GuiLaunchPlan, String> {
    if let Some(ref dspec) = cfg.docker {
        let mut gui_spec = dspec.clone();
        let container_name = gui_spec
            .container_name
            .clone()
            .unwrap_or_else(|| gui_container_name(&cfg.guest_id));
        gui_spec.container_name = Some(container_name.clone());
        let docker_args = build_docker_args(&gui_spec)?;
        Ok(GuiLaunchPlan::DockerContainer {
            container_name,
            docker_args,
        })
    } else if !cfg.guest_cmd.is_empty() {
        Ok(GuiLaunchPlan::NativeGuest(cfg.guest_cmd.clone()))
    } else {
        Ok(GuiLaunchPlan::Standalone)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

enum SimBackend {
    Builtin(#[allow(dead_code)] SimServerHandle),
    External(#[allow(dead_code)] ChildGuard),
}

fn wait_for_run_dir_ready(run_dir: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let shm = run_dir.join("state.shm");
    let hal = run_dir.join("hal.sock");
    let inp = run_dir.join("input.sock");
    while Instant::now() < deadline {
        if shm.exists() && hal.exists() && inp.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(format!(
        "timed out waiting for state.shm / hal.sock / input.sock in {}",
        run_dir.display()
    ))
}

/// Run a virtual CMU session (built-in simulator or external `mzdd-sim`) + optional guest/script/REPL.
pub fn run_vm(cfg: &VmConfig) -> Result<i32, String> {
    validate_guest_id(&cfg.guest_id)?;

    if cfg.dry_run
        && let Some(ref dspec) = cfg.docker
    {
        return run_docker(dspec, true);
    }

    fs::create_dir_all(&cfg.run_dir)
        .map_err(|e| format!("create run_dir {}: {e}", cfg.run_dir.display()))?;
    let _ = fs::set_permissions(&cfg.run_dir, fs::Permissions::from_mode(0o750));
    fs::create_dir_all(&cfg.data_dir)
        .map_err(|e| format!("create data_dir {}: {e}", cfg.data_dir.display()))?;
    let _ = fs::set_permissions(&cfg.data_dir, fs::Permissions::from_mode(0o750));

    let _backend = if let Some(ref sim_bin) = cfg.mzdd_sim_bin {
        let child = Command::new(sim_bin)
            .env("MZD_RUN_DIR", &cfg.run_dir)
            .spawn()
            .map_err(|e| format!("failed to launch mzdd-sim ({}): {e}", sim_bin.display()))?;
        let guard = ChildGuard::new(child);
        wait_for_run_dir_ready(&cfg.run_dir, Duration::from_secs(3))?;
        SimBackend::External(guard)
    } else {
        let handle = SimServerHandle::start(&cfg.run_dir)
            .map_err(|e| format!("failed to start built-in virtual CMU server: {e}"))?;
        SimBackend::Builtin(handle)
    };

    // Parse scenario script up front so syntax errors fail fast before starting guest.
    let script_actions = match cfg.script {
        Some(ref text) => Some(parse_script(text)?),
        None => None,
    };

    // Simulator-only language-agnostic 800x480 framebuffer contract ($MZD_SIM_DISPLAY_SHM).
    // Created exclusively by `mzd-vm`, NEVER by `mzdd` on real car hardware.
    let display_shm_path = endpoint_path(&cfg.run_dir, DISPLAY_SHM_FILE);
    let display_host = DisplayShmHost::create(&display_shm_path)
        .map_err(|e| format!("create {}: {e}", display_shm_path.display()))?;

    let capture_end_shot = |host: &DisplayShmHost| -> Result<(), String> {
        if let Some(ref shot_path) = cfg.screenshot_on_end {
            let src = capture_screenshot(&cfg.run_dir, Some(host), shot_path)?;
            eprintln!(
                "mzd-vm: wrote 800x480 PNG -> {} (source={})",
                shot_path.display(),
                src.label()
            );
        }
        Ok(())
    };

    // Native cross-platform zero-X11 GUI mode (event loop runs on main thread as required by Cocoa/Wayland).
    if cfg.gui {
        #[cfg(not(feature = "gui"))]
        {
            return Err(
                "mzd-vm was compiled without the 'gui' feature (rebuild without --no-default-features)"
                    .to_string(),
            );
        }
        #[cfg(feature = "gui")]
        {
            let (mut guest_guard, mut docker_guard, docker_container_name) =
                match plan_gui_launch(cfg)? {
                    GuiLaunchPlan::Standalone => (None, None, None),
                    GuiLaunchPlan::NativeGuest(cmd_argv) => {
                        let mut cmd = Command::new(&cmd_argv[0]);
                        cmd.args(&cmd_argv[1..])
                            .env("MZD_RUN_DIR", &cfg.run_dir)
                            .env("MZD_GUEST_ID", &cfg.guest_id)
                            .env("MZD_GUEST_DIR", &cfg.data_dir)
                            .env("MZD_DRM_DEVICE", "virtual:800x480@60")
                            .env(ENV_SIM_DISPLAY_SHM, &display_shm_path);
                        let child = cmd.spawn().map_err(|e| {
                            format!("failed to launch guest '{}': {e}", cmd_argv[0])
                        })?;
                        (Some(ChildGuard::new(child)), None, None)
                    }
                    GuiLaunchPlan::DockerContainer {
                        container_name,
                        docker_args,
                    } => {
                        let child = Command::new("docker")
                            .args(&docker_args)
                            .spawn()
                            .map_err(|e| format!("failed to launch docker: {e}"))?;
                        (None, Some(ChildGuard::new(child)), Some(container_name))
                    }
                };

            let script_thread = script_actions.map(|actions| {
                let rd = cfg.run_dir.clone();
                thread::spawn(move || run_actions(&rd, &actions, 2000))
            });

            let gui_res = gui::run_gui(gui::GuiOptions {
                run_dir: &cfg.run_dir,
                display_host: &display_host,
                guest_id: &cfg.guest_id,
            });

            // Capture screenshot before tearing down guest/container/display.shm.
            let shot_res = capture_end_shot(&display_host);

            // Reap native guest cleanly on GUI exit.
            let mut exit_code = 0;
            if let Some(mut gg) = guest_guard.take() {
                if let Some(rc) = gg.try_exit_code() {
                    exit_code = rc;
                }
                drop(gg);
            }

            // Stop & reap containerized guest cleanly on GUI exit so closing the window never hangs.
            if let Some(mut dg) = docker_guard.take() {
                if let Some(rc) = dg.try_exit_code() {
                    exit_code = rc;
                } else if let Some(ref cname) = docker_container_name {
                    stop_docker_container(cname);
                }
                drop(dg);
            }

            if let Some(handle) = script_thread {
                let _ = handle.join();
            }

            gui_res?;
            shot_res?;
            return Ok(exit_code);
        }
    }

    // Docker mode (headless)
    if let Some(ref dspec) = cfg.docker {
        if cfg.exit_after_script
            && let Some(actions) = script_actions
        {
            let mut spec = dspec.clone();
            let cname = spec
                .container_name
                .clone()
                .unwrap_or_else(|| gui_container_name(&cfg.guest_id));
            spec.container_name = Some(cname.clone());
            let docker_args = build_docker_args(&spec)?;
            let child = Command::new("docker")
                .args(&docker_args)
                .spawn()
                .map_err(|e| format!("failed to launch docker: {e}"))?;
            let mut guard = ChildGuard::new(child);

            let rd = cfg.run_dir.clone();
            let abort = Arc::new(AtomicBool::new(false));
            let abort_bg = Arc::clone(&abort);
            let script_thread =
                thread::spawn(move || run_actions_cancelable(&rd, &actions, 2000, Some(&abort_bg)));
            let mut early_exit: Option<i32> = None;
            while !script_thread.is_finished() {
                if let Some(rc) = guard.try_exit_code() {
                    abort.store(true, Ordering::Release);
                    early_exit = Some(rc);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let script_res = script_thread
                .join()
                .map_err(|_| "script injector thread panicked".to_string())?;
            // Capture --screenshot-on-end strictly BEFORE tearing down the container!
            let shot_res = capture_end_shot(&display_host);
            if early_exit.is_none() {
                stop_docker_container(&cname);
            }
            drop(guard);
            if early_exit.is_none() {
                script_res?;
            }
            shot_res?;
            return Ok(early_exit.unwrap_or(0));
        }

        let script_thread = script_actions.map(|actions| {
            let rd = cfg.run_dir.clone();
            thread::spawn(move || run_actions(&rd, &actions, 2000))
        });
        let rc = run_docker(dspec, false)?;
        if let Some(handle) = script_thread {
            let res = handle
                .join()
                .map_err(|_| "script injector thread panicked".to_string())?;
            res?;
        }
        capture_end_shot(&display_host)?;
        return Ok(rc);
    }

    // Native guest command mode (headless)
    if !cfg.guest_cmd.is_empty() {
        let mut cmd = Command::new(&cfg.guest_cmd[0]);
        cmd.args(&cfg.guest_cmd[1..])
            .env("MZD_RUN_DIR", &cfg.run_dir)
            .env("MZD_GUEST_ID", &cfg.guest_id)
            .env("MZD_GUEST_DIR", &cfg.data_dir)
            .env("MZD_DRM_DEVICE", "virtual:800x480@60")
            .env(ENV_SIM_DISPLAY_SHM, &display_shm_path);

        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch guest '{}': {e}", cfg.guest_cmd[0]))?;
        let mut guard = ChildGuard::new(child);

        if cfg.exit_after_script
            && let Some(actions) = script_actions
        {
            let rd = cfg.run_dir.clone();
            let abort = Arc::new(AtomicBool::new(false));
            let abort_bg = Arc::clone(&abort);
            let script_thread =
                thread::spawn(move || run_actions_cancelable(&rd, &actions, 2000, Some(&abort_bg)));
            let mut early_exit: Option<i32> = None;
            while !script_thread.is_finished() {
                if let Some(rc) = guard.try_exit_code() {
                    abort.store(true, Ordering::Release);
                    early_exit = Some(rc);
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let script_res = script_thread
                .join()
                .map_err(|_| "script injector thread panicked".to_string())?;
            // Capture --screenshot-on-end strictly BEFORE terminating the live Guest!
            let shot_res = capture_end_shot(&display_host);
            drop(guard);
            if early_exit.is_none() {
                script_res?;
            }
            shot_res?;
            return Ok(early_exit.unwrap_or(0));
        }

        let script_thread = script_actions.map(|actions| {
            let rd = cfg.run_dir.clone();
            thread::spawn(move || run_actions(&rd, &actions, 2000))
        });

        let exit_code = if cfg.interactive {
            run_repl(&cfg.run_dir)?;
            guard.wait_exit()?
        } else {
            guard.wait_exit()?
        };

        if let Some(handle) = script_thread {
            let res = handle
                .join()
                .map_err(|_| "script injector thread panicked".to_string())?;
            res?;
        }
        capture_end_shot(&display_host)?;
        return Ok(exit_code);
    }

    // Headless simulator mode (script and/or interactive REPL)
    if let Some(actions) = script_actions {
        let n = run_actions(&cfg.run_dir, &actions, 2000)?;
        eprintln!(
            "mzd-vm: executed {n} scenario action(s) on {}",
            cfg.run_dir.display()
        );
    }
    if cfg.interactive {
        run_repl(&cfg.run_dir)?;
    }
    capture_end_shot(&display_host)?;
    Ok(0)
}

/// Interactive virtual CMU event-injection REPL (`reverse on`, `dial commander 1`, `status`, `quit`).
pub fn run_repl(run_dir: &Path) -> Result<(), String> {
    eprintln!(
        "mzd-vm virtual CMU ready at {} (type 'status', 'reverse on', 'dial commander 1', 'quit')",
        run_dir.display()
    );
    let stdin = io::stdin();
    let mut stderr = io::stderr();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read failed: {e}"))?;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "q" | "quit" | "exit") {
            break;
        }
        if trimmed == "status" {
            match read_state_summary(run_dir) {
                Ok(s) => {
                    let _ = writeln!(stderr, "{s}");
                }
                Err(e) => {
                    let _ = writeln!(stderr, "error: {e}");
                }
            }
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match parse_command(&tokens) {
            Ok(action) => match send_action(run_dir, &action, 2000) {
                Ok(()) => {
                    if let Ok(s) = read_state_summary(run_dir) {
                        let _ = writeln!(stderr, "ok | {s}");
                    }
                }
                Err(e) => {
                    let _ = writeln!(stderr, "inject error: {e}");
                }
            },
            Err(e) => {
                let _ = writeln!(stderr, "parse error: {e}");
            }
        }
    }
    Ok(())
}

/// Read `run_dir/state.shm` and format a concise single-line summary.
pub fn read_state_summary(run_dir: &Path) -> Result<String, String> {
    let shm_path = run_dir.join("state.shm");
    let reader =
        StateShmReader::open(&shm_path).map_err(|e| format!("open {}: {e}", shm_path.display()))?;
    let snap = reader.read();
    let healthy = fs::symlink_metadata(run_dir.join("healthy"))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false);
    Ok(format_state_summary(&snap, healthy))
}

pub fn format_state_summary(s: &MzdStateShm, healthy: bool) -> String {
    let gear = match s.gear {
        1 => "P",
        2 => "R",
        3 => "N",
        4 => "D",
        5 => "L",
        _ => "?",
    };
    let on = |mask: u32| if (s.flags & mask) != 0 { "ON" } else { "OFF" };
    format!(
        "seq={} ACC={} REV={} GEAR={} SPD={:.1}kph BAT={:.2}V VOL={}/{} BL={}% NIGHT={} BOSE={} CAM={} PHASE={} HEALTHY={}",
        s.seq,
        on(MzdFlags::ACC_ON),
        on(MzdFlags::REVERSE_ACTIVE),
        gear,
        f64::from(s.speed_kph_x10) / 10.0,
        f64::from(s.battery_mv) / 1000.0,
        s.volume,
        s.max_volume,
        s.backlight_pct,
        on(MzdFlags::NIGHT_MODE),
        on(MzdFlags::BOSE_AMP),
        s.camera_sig_state,
        s.boot_phase,
        if healthy { "yes" } else { "no" },
    )
}
