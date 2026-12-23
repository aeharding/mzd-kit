// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-vm` — 1-command virtual Mazda Connect Gen-1 CMU runner.
//!
//! Launches a guest binary natively (with built-in `PROTOCOL_V1` simulator or external
//! `--mzdd-sim`) or inside a Cortex-A9 cgroup Docker container (`--memory=1024m --cpus=2`),
//! exporting the exact `MZD_RUN_DIR` / `MZD_GUEST_ID` / `MZD_GUEST_DIR` / `MZD_DRM_DEVICE`
//! environment contract that guests receive on real car hardware.

pub mod cam_shm;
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
use inject::{
    format_vm_ok_line, parse_command, parse_script, run_actions, run_actions_cancelable_summary,
    send_action,
};
use mzd_protocol::{
    AckStatus, DISPLAY_SHM_FILE, DisplayShmHost, ENV_SIM_DISPLAY_SHM, HAL_SOCK_FILE, HEALTHY_FILE,
    HalClient, HalCommand, HalEvent, HalFrame, MzdFlags, MzdStateShm, SimInject, StateShmReader,
    endpoint_path,
};
use render::{FrameSource, capture_screenshot};
use sim_server::{SimServerHandle, SimServerOptions};
use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
#[cfg(feature = "gui")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    /// Initial amplifier profile (`true` = Bose, `false` = Standard; CLI `--bose <on|off>`).
    pub bose_amp: bool,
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

/// Live lifecycle state of the Guest process managed by `mzd-vm --gui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestProcessState {
    /// Standalone `--gui` session (no Guest command or container configured).
    Standalone,
    /// Managed Guest process or container is currently running.
    Running { generation: u32 },
    /// Managed Guest process or container exited (`code = 0` on clean ACC shutdown).
    Exited { code: i32, generation: u32 },
}

impl GuestProcessState {
    #[inline]
    pub const fn exit_code(self) -> Option<i32> {
        match self {
            Self::Exited { code, .. } => Some(code),
            _ => None,
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Standalone => "standalone (no managed guest)".to_string(),
            Self::Running { generation } => format!("running (generation {generation})"),
            Self::Exited { code, generation } => {
                format!("exited (code={code}, generation {generation})")
            }
        }
    }
}

/// Owns and supervises the spawned native or Docker Guest for `--gui` sessions so the UI can
/// detect exits immediately (never displaying stale frozen Guest pixels), clear `display.shm`,
/// and cleanly restart the OS on `Restart OS` or `ACC Off -> On`.
pub struct GuestController {
    plan: GuiLaunchPlan,
    run_dir: PathBuf,
    data_dir: PathBuf,
    guest_id: String,
    display_shm_path: PathBuf,
    child: Option<ChildGuard>,
    docker_container_name: Option<String>,
    generation: u32,
    last_exit_code: Option<i32>,
}

impl GuestController {
    pub fn start(
        plan: GuiLaunchPlan,
        run_dir: PathBuf,
        data_dir: PathBuf,
        guest_id: String,
        display_shm_path: PathBuf,
    ) -> Result<Self, String> {
        let mut ctrl = Self {
            plan,
            run_dir,
            data_dir,
            guest_id,
            display_shm_path,
            child: None,
            docker_container_name: None,
            generation: 0,
            last_exit_code: None,
        };
        if ctrl.is_managed() {
            ctrl.spawn_inner()?;
        }
        Ok(ctrl)
    }

    #[inline]
    pub fn is_managed(&self) -> bool {
        !matches!(self.plan, GuiLaunchPlan::Standalone)
    }

    fn spawn_inner(&mut self) -> Result<(), String> {
        match &self.plan {
            GuiLaunchPlan::Standalone => Ok(()),
            GuiLaunchPlan::NativeGuest(cmd_argv) => {
                let mut cmd = Command::new(&cmd_argv[0]);
                cmd.args(&cmd_argv[1..])
                    .env("MZD_RUN_DIR", &self.run_dir)
                    .env("MZD_GUEST_ID", &self.guest_id)
                    .env("MZD_GUEST_DIR", &self.data_dir)
                    .env("MZD_DRM_DEVICE", "virtual:800x480@60")
                    .env(ENV_SIM_DISPLAY_SHM, &self.display_shm_path);
                let child = cmd
                    .spawn()
                    .map_err(|e| format!("failed to launch guest '{}': {e}", cmd_argv[0]))?;
                self.child = Some(ChildGuard::new(child));
                self.docker_container_name = None;
                self.generation = self.generation.saturating_add(1);
                self.last_exit_code = None;
                Ok(())
            }
            GuiLaunchPlan::DockerContainer {
                container_name,
                docker_args,
            } => {
                let child = Command::new("docker")
                    .args(docker_args)
                    .spawn()
                    .map_err(|e| format!("failed to launch docker: {e}"))?;
                self.child = Some(ChildGuard::new(child));
                self.docker_container_name = Some(container_name.clone());
                self.generation = self.generation.saturating_add(1);
                self.last_exit_code = None;
                Ok(())
            }
        }
    }

    /// Non-blocking lifecycle check; clears stale `display.shm` pixels upon Guest exit.
    pub fn poll_state(&mut self) -> GuestProcessState {
        if !self.is_managed() {
            return GuestProcessState::Standalone;
        }
        if let Some(ref mut guard) = self.child {
            if let Some(code) = guard.try_exit_code() {
                self.child = None;
                self.docker_container_name = None;
                self.last_exit_code = Some(code);
                // Clear stale Guest pixels in place so neither GUI nor external screenshot tools
                // see a frozen zombie frame after the Guest process exits.
                let _ = DisplayShmHost::create(&self.display_shm_path);
                return GuestProcessState::Exited {
                    code,
                    generation: self.generation,
                };
            }
            return GuestProcessState::Running {
                generation: self.generation,
            };
        }
        GuestProcessState::Exited {
            code: self.last_exit_code.unwrap_or(0),
            generation: self.generation,
        }
    }

    /// Stop any running Guest cleanly, clear stale SHM/healthy state, and spawn a fresh instance.
    pub fn restart(&mut self) -> Result<GuestProcessState, String> {
        if !self.is_managed() {
            return Err("no managed guest configured to restart".to_string());
        }
        self.stop_active_child();
        if let GuiLaunchPlan::DockerContainer {
            ref container_name, ..
        } = self.plan
        {
            stop_docker_container(container_name);
        }
        let _ = fs::remove_file(endpoint_path(&self.run_dir, HEALTHY_FILE));
        let _ = DisplayShmHost::create(&self.display_shm_path);
        self.spawn_inner()?;
        Ok(GuestProcessState::Running {
            generation: self.generation,
        })
    }

    fn stop_active_child(&mut self) -> Option<i32> {
        let mut exited = None;
        if let Some(mut guard) = self.child.take() {
            if let Some(rc) = guard.try_exit_code() {
                exited = Some(rc);
            } else if let Some(ref cname) = self.docker_container_name {
                stop_docker_container(cname);
            }
            drop(guard);
        }
        self.docker_container_name = None;
        exited
    }

    /// Stop & reap any running child/container and return the Guest's observed exit code (or `0`).
    pub fn shutdown(&mut self) -> i32 {
        if let Some(rc) = self.stop_active_child() {
            self.last_exit_code = Some(rc);
        }
        self.last_exit_code.unwrap_or(0)
    }
}

impl Drop for GuestController {
    fn drop(&mut self) {
        let _ = self.shutdown();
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
        if !cfg.bose_amp {
            send_action(
                &cfg.run_dir,
                &inject::SimAction::Inject(SimInject::AmpProfile { bose_amp: false }),
                2000,
            )?;
        }
        SimBackend::External(guard)
    } else {
        let handle = SimServerHandle::start_with_options(
            &cfg.run_dir,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            SimServerOptions {
                bose_amp: cfg.bose_amp,
            },
        )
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

    let capture_end_shot = |host: &DisplayShmHost| -> Result<usize, String> {
        if let Some(ref shot_path) = cfg.screenshot_on_end {
            let src = capture_screenshot(&cfg.run_dir, Some(host), shot_path)?;
            eprintln!(
                "mzd-vm: wrote 800x480 PNG -> {} (source={})",
                shot_path.display(),
                src.label()
            );
            return Ok(1);
        }
        Ok(0)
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
            let launch_plan = plan_gui_launch(cfg)?;
            let guest_ctrl = Arc::new(Mutex::new(GuestController::start(
                launch_plan,
                cfg.run_dir.clone(),
                cfg.data_dir.clone(),
                cfg.guest_id.clone(),
                display_shm_path.clone(),
            )?));

            let script_thread = script_actions.map(|actions| {
                let rd = cfg.run_dir.clone();
                thread::spawn(move || run_actions(&rd, &actions, 2000))
            });

            let gui_res = gui::run_gui(gui::GuiOptions {
                run_dir: &cfg.run_dir,
                display_host: &display_host,
                guest_id: &cfg.guest_id,
                guest_controller: Some(Arc::clone(&guest_ctrl)),
            });

            // Capture screenshot before tearing down guest/container/display.shm.
            let shot_res = capture_end_shot(&display_host);

            // Reap native guest or stop & reap Docker container cleanly on GUI exit.
            let exit_code = guest_ctrl
                .lock()
                .map(|mut ctrl| ctrl.shutdown())
                .unwrap_or(0);

            if let Some(handle) = script_thread {
                let _ = handle.join();
            }

            gui_res?;
            let _ = shot_res?;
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
            let started = Instant::now();
            let child = Command::new("docker")
                .args(&docker_args)
                .spawn()
                .map_err(|e| format!("failed to launch docker: {e}"))?;
            let mut guard = ChildGuard::new(child);

            let rd = cfg.run_dir.clone();
            let expected_steps = actions.len();
            let abort = Arc::new(AtomicBool::new(false));
            let abort_bg = Arc::clone(&abort);
            let script_thread = thread::spawn(move || {
                run_actions_cancelable_summary(&rd, &actions, 2000, Some(&abort_bg), Some(started))
            });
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
            // Re-check child exit status after script completion (and again before teardown)
            // so a Guest crash occurring during the 10 ms poll sleep window is never discarded.
            if early_exit.is_none() {
                early_exit = guard.try_exit_code();
            }
            // Capture --screenshot-on-end strictly BEFORE tearing down the container!
            let shot_res = capture_end_shot(&display_host);
            if early_exit.is_none() {
                early_exit = guard.try_exit_code();
            }
            if early_exit.is_none() {
                stop_docker_container(&cname);
            }
            drop(guard);
            let end_shots = shot_res?;
            let (exit_code, ok_line) =
                finalize_exit_after_script(early_exit, script_res, expected_steps, end_shots)?;
            if let Some(line) = ok_line {
                println!("{line}");
            }
            return Ok(exit_code);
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
        let _ = capture_end_shot(&display_host)?;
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

        let started = Instant::now();
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch guest '{}': {e}", cfg.guest_cmd[0]))?;
        let mut guard = ChildGuard::new(child);

        if cfg.exit_after_script
            && let Some(actions) = script_actions
        {
            let rd = cfg.run_dir.clone();
            let expected_steps = actions.len();
            let abort = Arc::new(AtomicBool::new(false));
            let abort_bg = Arc::clone(&abort);
            let script_thread = thread::spawn(move || {
                run_actions_cancelable_summary(&rd, &actions, 2000, Some(&abort_bg), Some(started))
            });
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
            // Re-check child exit status after script completion (and again before teardown)
            // so a Guest crash occurring during the 10 ms poll sleep window is never discarded.
            if early_exit.is_none() {
                early_exit = guard.try_exit_code();
            }
            // Capture --screenshot-on-end strictly BEFORE terminating the live Guest!
            let shot_res = capture_end_shot(&display_host);
            if early_exit.is_none() {
                early_exit = guard.try_exit_code();
            }
            drop(guard);
            let end_shots = shot_res?;
            let (exit_code, ok_line) =
                finalize_exit_after_script(early_exit, script_res, expected_steps, end_shots)?;
            if let Some(line) = ok_line {
                println!("{line}");
            }
            return Ok(exit_code);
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
        let _ = capture_end_shot(&display_host)?;
        return Ok(exit_code);
    }

    // Headless simulator mode (script and/or interactive REPL)
    let mut headless_summary = None;
    if let Some(actions) = script_actions {
        let summary = run_actions_cancelable_summary(&cfg.run_dir, &actions, 2000, None, None)?;
        eprintln!(
            "mzd-vm: executed {} scenario action(s) on {}",
            summary.script_steps,
            cfg.run_dir.display()
        );
        headless_summary = Some(summary);
    }
    if cfg.interactive {
        run_repl(&cfg.run_dir)?;
    }
    let end_shots = capture_end_shot(&display_host)?;
    if cfg.exit_after_script
        && !cfg.interactive
        && let Some(summary) = headless_summary
    {
        println!(
            "{}",
            format_vm_ok_line(
                summary.ready_ms,
                summary.script_steps,
                summary.screenshots + end_shots,
            )
        );
    }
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

/// Snapshot of runtime & GUI metadata included in `mzd-vm-diag-*.log` dumps.
pub struct DiagnosticLogContext<'a> {
    pub run_dir: &'a Path,
    pub guest_id: &'a str,
    pub guest_state: GuestProcessState,
    pub healthy: bool,
    pub frame_source: FrameSource,
    pub display_seq: u32,
    pub measured_fps: u32,
    pub snap: &'a MzdStateShm,
    pub ui_events: &'a [String],
}

/// Fetch the chronological HAL flight recorder over `<run_dir>/hal.sock` (`DumpFlightRecorder`).
pub fn fetch_flight_recorder(
    run_dir: &Path,
    timeout: Duration,
) -> Result<(u32, u32, String), String> {
    let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut cli = HalClient::connect(&hal_path)
        .map_err(|e| format!("connect {}: {e}", hal_path.display()))?;
    cli.set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;
    let cmd_id: u32 = 9_001;
    cli.send_cmd(cmd_id, true, HalCommand::DumpFlightRecorder)
        .map_err(|e| format!("send DumpFlightRecorder: {e:?}"))?;

    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut total_entries = 0u32;
    let mut dropped_entries = 0u32;
    let mut got_chunk = false;

    while Instant::now() < deadline {
        match cli.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::FlightRecorder {
                total_entries: te,
                dropped_entries: de,
                text: chunk,
                ..
            }))) => {
                total_entries = te;
                dropped_entries = de;
                text.push_str(&chunk);
                got_chunk = true;
            }
            Ok(Some(HalFrame::Ack { id, ack })) if id == cmd_id => {
                if got_chunk || ack.status == AckStatus::Ok {
                    return Ok((total_entries, dropped_entries, text));
                }
                return Err(format!(
                    "DumpFlightRecorder rejected: {:?} ({})",
                    ack.status, ack.detail
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(format!("hal.sock recv failed: {e:?}")),
        }
    }
    if got_chunk {
        Ok((total_entries, dropped_entries, text))
    } else {
        Err("timed out waiting for HAL flight recorder".to_string())
    }
}

fn utc_timestamp_parts(unix_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = (unix_secs % 86_400) as u32;
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm (Gregorian UTC calendar, zero external crates).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day, hour, min, sec)
}

fn decode_state_flags(flags: u32) -> String {
    const NAMES: &[(u32, &str)] = &[
        (MzdFlags::REVERSE_GPIO, "REVERSE_GPIO"),
        (MzdFlags::REVERSE_VIP, "REVERSE_VIP"),
        (MzdFlags::REVERSE_ACTIVE, "REVERSE_ACTIVE"),
        (MzdFlags::ACC_ON, "ACC_ON"),
        (MzdFlags::STEALTH_DARK, "STEALTH_DARK"),
        (MzdFlags::NIGHT_MODE, "NIGHT_MODE"),
        (MzdFlags::SCREEN_OFF, "SCREEN_OFF"),
        (MzdFlags::MUTED, "MUTED"),
        (MzdFlags::BOSE_AMP, "BOSE_AMP"),
        (MzdFlags::DRM_FAILOVER, "DRM_FAILOVER"),
        (MzdFlags::PREWAKE_ACTIVE, "PREWAKE_ACTIVE"),
        (MzdFlags::QUIESCING, "QUIESCING"),
        (MzdFlags::HAL_READY, "HAL_READY"),
        (MzdFlags::PARKING_BRAKE, "PARKING_BRAKE"),
        (MzdFlags::DUCKED, "DUCKED"),
        (MzdFlags::CAMERA_LOCKED, "CAMERA_LOCKED"),
        (MzdFlags::GUEST_READY, "GUEST_READY"),
        (MzdFlags::BT_PAIRING_ACTIVE, "BT_PAIRING_ACTIVE"),
        (MzdFlags::CRASH_RECOVERY, "CRASH_RECOVERY"),
        (MzdFlags::POWER_HOLD_ACTIVE, "POWER_HOLD_ACTIVE"),
        (MzdFlags::BATTERY_FRESH, "BATTERY_FRESH"),
        (MzdFlags::LIVE_USB, "LIVE_USB"),
    ];
    let active: Vec<&str> = NAMES
        .iter()
        .filter_map(|&(mask, name)| ((flags & mask) != 0).then_some(name))
        .collect();
    if active.is_empty() {
        "NONE".to_string()
    } else {
        active.join(" | ")
    }
}

/// Dump current `MzdStateShm` flags/counters, Guest lifecycle status, GUI event ring, and
/// `hal.sock` flight recorder to `<run_dir>/mzd-vm-diag-<YYYYMMDD-HHMMSS>-<seq>.log`.
pub fn dump_diagnostic_log(
    ctx: &DiagnosticLogContext<'_>,
    seq_num: u32,
) -> Result<PathBuf, String> {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (yr, mo, dy, hh, mm, ss) = utc_timestamp_parts(unix_secs);
    let stamp = format!("{yr:04}{mo:02}{dy:02}-{hh:02}{mm:02}{ss:02}");
    let out_path = ctx
        .run_dir
        .join(format!("mzd-vm-diag-{stamp}-{seq_num:02}.log"));

    let flight = fetch_flight_recorder(ctx.run_dir, Duration::from_millis(500));
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "=== mzd-vm Diagnostic Report ===");
    let _ = writeln!(
        out,
        "timestamp_utc : {yr:04}-{mo:02}-{dy:02}T{hh:02}:{mm:02}:{ss:02}Z"
    );
    let _ = writeln!(
        out,
        "platform      : {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let _ = writeln!(out, "guest_id      : {}", ctx.guest_id);
    let _ = writeln!(out, "run_dir       : {}", ctx.run_dir.display());
    let _ = writeln!(out, "guest_process : {}", ctx.guest_state.describe());
    let _ = writeln!(out, "healthy       : {}", ctx.healthy);
    let _ = writeln!(out, "frame_source  : {}", ctx.frame_source.label());
    let _ = writeln!(
        out,
        "display_shm   : seq={} (frame #{}) | measured_fps={}",
        ctx.display_seq,
        ctx.display_seq / 2,
        ctx.measured_fps
    );

    let s = ctx.snap;
    let _ = writeln!(out, "\n=== MzdStateShm Snapshot ===");
    let _ = writeln!(
        out,
        "summary       : {}",
        format_state_summary(s, ctx.healthy)
    );
    let _ = writeln!(
        out,
        "flags         : 0x{:08x} ({})",
        s.flags,
        decode_state_flags(s.flags)
    );
    let _ = writeln!(
        out,
        "counters      : seq={} mono_ms={} boot_phase={} power_phase={} ignition={}",
        s.seq, s.mono_ms, s.boot_phase, s.power_phase, s.ignition
    );
    let _ = writeln!(
        out,
        "vehicle       : gear={} speed={:.1} kph steering={:+.1} deg battery={:.2} V",
        s.gear,
        f64::from(s.speed_kph_x10) / 10.0,
        f64::from(s.steering_deg_x10) / 10.0,
        f64::from(s.battery_mv) / 1000.0
    );
    let _ = writeln!(
        out,
        "media_display : vol={}/{} active_stream={} backlight={}% scrim_alpha={} camera_sig={}",
        s.volume, s.max_volume, s.active_stream, s.backlight_pct, s.scrim_alpha, s.camera_sig_state
    );

    let _ = writeln!(
        out,
        "\n=== GUI Lifecycle & Event Log ({} entries) ===",
        ctx.ui_events.len()
    );
    if ctx.ui_events.is_empty() {
        let _ = writeln!(out, "(none)");
    } else {
        for line in ctx.ui_events {
            let _ = writeln!(out, "{line}");
        }
    }

    let _ = writeln!(out, "\n=== HAL Flight Recorder (hal.sock) ===");
    match flight {
        Ok((total, dropped, text)) => {
            let _ = writeln!(out, "entries={total} dropped={dropped}");
            if text.trim().is_empty() {
                let _ = writeln!(out, "(empty)");
            } else {
                out.push_str(&text);
                if !text.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        Err(err) => {
            let _ = writeln!(out, "(unavailable: {err})");
        }
    }

    fs::write(&out_path, out).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(out_path)
}

/// Fail-closed completion check for headless `--script --exit-after-script` runs.
/// Emits `MZD_VM_OK:` strictly when the Guest exited `0` (or stayed alive until teardown)
/// AND all `expected_steps` completed without error or premature abort.
fn finalize_exit_after_script(
    early_exit: Option<i32>,
    script_res: Result<inject::ScriptRunSummary, String>,
    expected_steps: usize,
    end_shots: usize,
) -> Result<(i32, Option<String>), String> {
    match early_exit {
        None => {
            let summary = script_res?;
            if summary.script_steps < expected_steps {
                return Err(format!(
                    "script aborted after {}/{} step(s)",
                    summary.script_steps, expected_steps
                ));
            }
            Ok((
                0,
                Some(format_vm_ok_line(
                    summary.ready_ms,
                    summary.script_steps,
                    summary.screenshots + end_shots,
                )),
            ))
        }
        Some(0) => {
            let summary = script_res?;
            if summary.script_steps < expected_steps {
                return Err(format!(
                    "guest exited prematurely with status 0 after {}/{} script step(s)",
                    summary.script_steps, expected_steps
                ));
            }
            Ok((
                0,
                Some(format_vm_ok_line(
                    summary.ready_ms,
                    summary.script_steps,
                    summary.screenshots + end_shots,
                )),
            ))
        }
        Some(rc) => Ok((rc, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_protocol::{DISPLAY_SHM_PIXEL_COUNT, DisplayShmGuest};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicU32;
        static NEXT_ID: AtomicU32 = AtomicU32::new(1);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/mzd-vm-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn guest_controller_detects_exit_clears_display_shm_and_restarts() {
        let dir = unique_temp_dir("lifecycle");
        let disp_path = endpoint_path(&dir, DISPLAY_SHM_FILE);
        let disp_host = DisplayShmHost::create(&disp_path).expect("create display.shm");

        // Publish a simulated frame so display.shm starts non-zero (simulating prior Guest output).
        let mut guest_disp = DisplayShmGuest::open(&disp_path).expect("open guest display.shm");
        let frame = vec![0x0012_3456u32; DISPLAY_SHM_PIXEL_COUNT];
        let _ = guest_disp.present_xrgb8888(&frame).expect("present frame");
        assert_eq!(disp_host.current_seq(), 2);

        let plan = GuiLaunchPlan::NativeGuest(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 7".to_string(),
        ]);
        let mut ctrl = GuestController::start(
            plan,
            dir.clone(),
            dir.join("data"),
            "test-guest".to_string(),
            disp_path.clone(),
        )
        .expect("start guest");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut observed = ctrl.poll_state();
        while !matches!(observed, GuestProcessState::Exited { .. }) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
            observed = ctrl.poll_state();
        }
        assert_eq!(
            observed,
            GuestProcessState::Exited {
                code: 7,
                generation: 1
            }
        );
        assert_eq!(
            disp_host.current_seq(),
            0,
            "exiting Guest must clear stale display.shm sequence back to 0"
        );
        let mut probe = vec![0x00FF_FFFFu32; DISPLAY_SHM_PIXEL_COUNT];
        assert!(
            disp_host.read_latest_xrgb(&mut probe).is_none(),
            "stale pixels must not be readable once Guest exits"
        );

        let restarted = ctrl.restart().expect("restart guest");
        assert_eq!(restarted, GuestProcessState::Running { generation: 2 });
        let _ = ctrl.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dump_diagnostic_log_writes_state_and_flight_recorder() {
        let dir = unique_temp_dir("diag");
        let _sim = SimServerHandle::start(&dir).expect("start built-in sim server");
        let snap = render::read_state_or_default(&dir);
        let ui_events = vec!["[     12ms] [gui] booted".to_string()];
        let ctx = DiagnosticLogContext {
            run_dir: &dir,
            guest_id: "hello-cmu",
            guest_state: GuestProcessState::Exited {
                code: 0,
                generation: 1,
            },
            healthy: false,
            frame_source: FrameSource::Stopped,
            display_seq: 0,
            measured_fps: 0,
            snap: &snap,
            ui_events: &ui_events,
        };
        let log_path = dump_diagnostic_log(&ctx, 1).expect("dump diagnostic log");
        let content = fs::read_to_string(&log_path).expect("read diagnostic log");
        assert!(content.contains("mzd-vm Diagnostic Report"));
        assert!(content.contains("guest_process : exited (code=0, generation 1)"));
        assert!(content.contains("ACC_ON"));
        assert!(content.contains("[gui] booted"));
        assert!(
            content.contains("mzd-vm API mock ready"),
            "diagnostic log must include live hal.sock flight recorder entries:\n{content}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_exit_after_script_fails_closed_on_premature_zero_exit() {
        use crate::inject::ScriptRunSummary;

        // 1. Normal full script completion while Guest stays alive -> Ok(0) + MZD_VM_OK.
        let ok = finalize_exit_after_script(
            None,
            Ok(ScriptRunSummary {
                ready_ms: Some(15),
                script_steps: 3,
                screenshots: 1,
            }),
            3,
            1,
        )
        .expect("full script completion should succeed");
        assert_eq!(
            ok,
            (
                0,
                Some("MZD_VM_OK: ready_ms=15 script_steps=3 screenshots=2".to_string())
            )
        );

        // 2. Premature Guest exit 0 mid-script -> Err (never emits MZD_VM_OK or Ok(0)).
        let premature = finalize_exit_after_script(
            Some(0),
            Ok(ScriptRunSummary {
                ready_ms: None,
                script_steps: 0,
                screenshots: 0,
            }),
            3,
            0,
        );
        assert!(
            premature.is_err(),
            "premature exit 0 with 0/3 steps must fail closed: {premature:?}"
        );

        // 3. Premature Guest exit 0 racing with script error (e.g. wait-ready aborted) -> Err.
        let aborted_err = finalize_exit_after_script(
            Some(0),
            Err("aborted while waiting for guest readiness".to_string()),
            1,
            0,
        );
        assert!(
            aborted_err.is_err(),
            "premature exit 0 with script error must propagate Err: {aborted_err:?}"
        );

        // 4. Guest exits 0 strictly after ALL expected script steps completed -> Ok(0) + MZD_VM_OK.
        let clean_shutdown = finalize_exit_after_script(
            Some(0),
            Ok(ScriptRunSummary {
                ready_ms: Some(10),
                script_steps: 2,
                screenshots: 0,
            }),
            2,
            1,
        )
        .expect("complete script followed by clean exit 0 should succeed");
        assert_eq!(
            clean_shutdown,
            (
                0,
                Some("MZD_VM_OK: ready_ms=10 script_steps=2 screenshots=1".to_string())
            )
        );

        // 5. Non-zero Guest exit propagates its exact exit code with zero MZD_VM_OK.
        let nonzero = finalize_exit_after_script(
            Some(42),
            Err("aborted while waiting for guest readiness".to_string()),
            1,
            0,
        )
        .expect("non-zero guest exit returns Ok(42)");
        assert_eq!(nonzero, (42, None));
    }
}
