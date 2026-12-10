// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-vm` CLI — 1-command virtual Mazda Connect Gen-1 CMU runner & event injector.
#![forbid(unsafe_code)]

use mzd_vm::docker::DockerRunSpec;
use mzd_vm::inject::{parse_command, parse_script, run_actions, send_action};
use mzd_vm::render::capture_screenshot;
use mzd_vm::{VmConfig, read_state_summary, run_vm};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() {
    eprintln!(
        "mzd-vm — Virtual Mazda Connect Gen-1 CMU runner (PROTOCOL_V1)\n\n\
         USAGE:\n\
         \x20 mzd-vm run [OPTIONS] [-- <GUEST_CMD> [ARGS...]]\n\
         \x20 mzd-vm inject [--run-dir <DIR>] [--script <FILE> | <CMD> [ARGS...]]\n\
         \x20 mzd-vm screenshot [--run-dir <DIR>] --out <FILE.png>\n\
         \x20 mzd-vm status [--run-dir <DIR>]\n\n\
         RUN OPTIONS:\n\
         \x20 --run-dir <DIR>             Runtime IPC dir (default: $MZD_RUN_DIR or temp dir)\n\
         \x20 --data-dir <DIR>            Persistent guest dir (default: <run-dir>/guest-data)\n\
         \x20 --guest-id <ID>             Guest ID (default: demo-guest)\n\
         \x20 --mzdd-sim <BIN>            Use external mzdd-sim binary instead of built-in simulator\n\
         \x20 --script <FILE>             Scenario file with inject commands (wait-ready, reverse, dial, ...)\n\
         \x20 --exit-after-script         Stop Guest & exit cleanly once --script completes (captures --screenshot-on-end before teardown)\n\
         \x20 --interactive               Read live inject commands from stdin\n\
         \x20 --gui                       Open native 800x480 graphical CMU simulator (Cocoa / Wayland / Win32)\n\
         \x20 --screenshot-on-end <PNG>   Save 800x480 PNG before exit (pre-teardown with --exit-after-script; use in-script `screenshot` for mid-run frames)\n\
         \x20 --docker                    Run guest in Cortex-A9 Docker cgroup container (--memory=1024m --cpus=2)\n\
         \x20 --allow-sys-time            Grant CAP_SYS_TIME inside --docker (mirrors [permissions] system_time = true)\n\
         \x20 --image <IMAGE>             Docker image (required with --docker)\n\
         \x20 --platform <PLAT>           Optional Docker platform (e.g. linux/arm/v7)\n\
         \x20 --work-dir <DIR>            Optional host dir mounted read-only at /work in Docker\n\
         \x20 --dry-run                   Print Docker invocation without executing\n\n\
         INJECT / SCRIPT COMMANDS:\n\
         \x20 wait-ready [timeout_ms]             Wait for Guest CmdGuestReady / healthy (default 10000 ms)\n\
         \x20 reverse <on|off> [gpio|vip|both]    acc <on|off> [off|acc|on|start]\n\
         \x20 door-wake                           battery <millivolts>\n\
         \x20 vehicle <kph> <steer> <gear> [brake] night <on|off> [dimmer_0_100]\n\
         \x20 dial <commander|volume> <delta>     button <key> [down|up|tap]\n\
         \x20 touch <down|move|up> <x> <y> [slot] bose <on|off>\n\
         \x20 camera <unknown|no-signal|locked>   tuner <fm|am> <freq_khz> [station]\n\
         \x20 time <gnss|rtc|vehicle-bus|sim> <utc_ms|invalid> [off_min] [dst_min] [unc_ms]\n\
         \x20 screenshot <FILE.png>               sleep <ms>"
    );
}

fn default_run_dir() -> PathBuf {
    if let Ok(v) = env::var("MZD_RUN_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    env::temp_dir().join(format!("mzd-vm-{}", std::process::id()))
}

fn cmd_run(args: &[String]) -> Result<i32, String> {
    let mut run_dir: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut guest_id = "demo-guest".to_string();
    let mut mzdd_sim_bin: Option<PathBuf> = None;
    let mut script_path: Option<PathBuf> = None;
    let mut exit_after_script = false;
    let mut interactive = false;
    let mut gui = false;
    let mut screenshot_on_end: Option<PathBuf> = None;
    let mut use_docker = false;
    let mut allow_sys_time = false;
    let mut image: Option<String> = None;
    let mut platform: Option<String> = None;
    let mut work_dir: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut guest_cmd: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        if args[i] == "--" {
            guest_cmd = args[i + 1..].to_vec();
            break;
        }
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = Some(PathBuf::from(args.get(i).ok_or("--run-dir requires path")?));
            }
            "--data-dir" => {
                i += 1;
                data_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--data-dir requires path")?,
                ));
            }
            "--guest-id" => {
                i += 1;
                guest_id = args.get(i).ok_or("--guest-id requires value")?.clone();
            }
            "--mzdd-sim" => {
                i += 1;
                mzdd_sim_bin = Some(PathBuf::from(
                    args.get(i).ok_or("--mzdd-sim requires binary path")?,
                ));
            }
            "--script" => {
                i += 1;
                script_path = Some(PathBuf::from(args.get(i).ok_or("--script requires path")?));
            }
            "--exit-after-script" => exit_after_script = true,
            "--interactive" | "-i" => interactive = true,
            "--gui" => gui = true,
            "--screenshot-on-end" => {
                i += 1;
                screenshot_on_end = Some(PathBuf::from(
                    args.get(i).ok_or("--screenshot-on-end requires PNG path")?,
                ));
            }
            "--docker" => use_docker = true,
            "--allow-sys-time" => allow_sys_time = true,
            "--image" => {
                i += 1;
                image = Some(args.get(i).ok_or("--image requires name")?.clone());
            }
            "--platform" => {
                i += 1;
                platform = Some(args.get(i).ok_or("--platform requires value")?.clone());
            }
            "--work-dir" => {
                i += 1;
                work_dir = Some(PathBuf::from(
                    args.get(i).ok_or("--work-dir requires path")?,
                ));
            }
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            other => return Err(format!("unknown run option: {other}")),
        }
        i += 1;
    }

    if exit_after_script && script_path.is_none() {
        return Err("--exit-after-script requires --script <FILE>".to_string());
    }

    let run_dir = run_dir.unwrap_or_else(default_run_dir);
    let data_dir = data_dir.unwrap_or_else(|| run_dir.join("guest-data"));
    let script = match script_path {
        Some(p) => Some(
            fs::read_to_string(&p)
                .map_err(|e| format!("failed to read script {}: {e}", p.display()))?,
        ),
        None => None,
    };

    let docker = if use_docker {
        let img = image.ok_or("--docker requires --image <IMAGE>")?;
        let mut spec = DockerRunSpec::new(img, run_dir.clone(), data_dir.clone(), guest_id.clone());
        spec.platform = platform;
        spec.work_dir = work_dir;
        spec.allow_sys_time = allow_sys_time;
        spec.guest_cmd = guest_cmd.clone();
        Some(spec)
    } else {
        None
    };

    if guest_cmd.is_empty() && script.is_none() && !use_docker && !gui {
        interactive = true;
    }

    let cfg = VmConfig {
        run_dir,
        data_dir,
        guest_id,
        mzdd_sim_bin,
        script,
        exit_after_script,
        interactive,
        gui,
        screenshot_on_end,
        guest_cmd,
        docker,
        dry_run,
    };
    run_vm(&cfg)
}

fn cmd_inject(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut script_path: Option<PathBuf> = None;
    let mut cmd_tokens: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "--script" => {
                i += 1;
                script_path = Some(PathBuf::from(args.get(i).ok_or("--script requires path")?));
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            _ => {
                cmd_tokens = args[i..].to_vec();
                break;
            }
        }
        i += 1;
    }

    if let Some(p) = script_path {
        let text =
            fs::read_to_string(&p).map_err(|e| format!("read script {}: {e}", p.display()))?;
        let actions = parse_script(&text)?;
        let n = run_actions(&run_dir, &actions, 2000)?;
        println!(
            "ok: injected {n} script action(s) into {}",
            run_dir.display()
        );
        return Ok(0);
    }

    if cmd_tokens.is_empty() {
        return Err("missing inject command or --script <FILE>".to_string());
    }
    let refs: Vec<&str> = cmd_tokens.iter().map(String::as_str).collect();
    let action = parse_command(&refs)?;
    send_action(&run_dir, &action, 2000)?;
    if let Ok(summary) = read_state_summary(&run_dir) {
        println!("ok | {summary}");
    } else {
        println!("ok");
    }
    Ok(0)
}

fn cmd_screenshot(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut out_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "--out" | "-o" => {
                i += 1;
                out_path = Some(PathBuf::from(args.get(i).ok_or("--out requires PNG path")?));
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            other => return Err(format!("unknown screenshot option: {other}")),
        }
        i += 1;
    }
    let out = out_path.ok_or("screenshot requires --out <FILE.png>")?;
    let src = capture_screenshot(&run_dir, None, &out)?;
    println!(
        "ok: wrote 800x480 PNG to {} (source={})",
        out.display(),
        src.label()
    );
    Ok(0)
}

fn cmd_status(args: &[String]) -> Result<i32, String> {
    let mut run_dir = env::var("MZD_RUN_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/mzd"));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                i += 1;
                run_dir = PathBuf::from(args.get(i).ok_or("--run-dir requires path")?);
            }
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            other => return Err(format!("unknown status option: {other}")),
        }
        i += 1;
    }
    let summary = read_state_summary(&run_dir)?;
    println!("{summary}");
    Ok(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(sub) = args.first().map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };
    let res = match sub {
        "run" => cmd_run(&args[1..]),
        "inject" => cmd_inject(&args[1..]),
        "screenshot" => cmd_screenshot(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "-h" | "--help" => {
            usage();
            Ok(0)
        }
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match res {
        Ok(code) => ExitCode::from((code & 0xFF) as u8),
        Err(e) => {
            eprintln!("mzd-vm error: {e}");
            ExitCode::from(1)
        }
    }
}
