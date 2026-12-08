// SPDX-License-Identifier: GPL-3.0-or-later
//! Cortex-A9 hardware-faithful Docker cgroup runner for `mzd-vm`.
//!
//! Enforces Mazda Connect Gen-1 i.MX6DL hardware envelopes (`--memory=1024m`,
//! `--memory-swap=1024m`, `--cpus=2`, `--pids-limit=256`) and bind-mounts `MZD_RUN_DIR`
//! + `MZD_GUEST_DIR` with zero privilege escalation.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Command;

/// Hardware-faithful Mazda Connect Gen-1 (i.MX6DL Dual Cortex-A9 / 1 GiB RAM) cgroup envelope.
pub const DEFAULT_MEMORY: &str = "1024m";
pub const DEFAULT_CPUS: &str = "2";
pub const DEFAULT_PIDS_LIMIT: &str = "256";

#[derive(Debug, Clone)]
pub struct DockerRunSpec {
    pub image: String,
    pub platform: Option<String>,
    pub run_dir: PathBuf,
    pub data_dir: PathBuf,
    pub work_dir: Option<PathBuf>,
    pub guest_id: String,
    pub memory: String,
    pub cpus: String,
    pub pids_limit: String,
    pub guest_cmd: Vec<String>,
}

impl DockerRunSpec {
    pub fn new(image: String, run_dir: PathBuf, data_dir: PathBuf, guest_id: String) -> Self {
        Self {
            image,
            platform: None,
            run_dir,
            data_dir,
            work_dir: None,
            guest_id,
            memory: DEFAULT_MEMORY.to_string(),
            cpus: DEFAULT_CPUS.to_string(),
            pids_limit: DEFAULT_PIDS_LIMIT.to_string(),
            guest_cmd: Vec::new(),
        }
    }
}

/// Build the exact `docker` argument vector with Cortex-A9 cgroup limits.
pub fn build_docker_args(spec: &DockerRunSpec) -> Result<Vec<String>, String> {
    if spec.image.is_empty()
        || spec
            .image
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("docker image name must be non-empty and whitespace-free".to_string());
    }
    validate_guest_id(&spec.guest_id)?;

    let mut args = vec![
        "run".to_string(),
        "--rm".to_string(),
        "--init".to_string(),
        format!("--memory={}", spec.memory),
        format!("--memory-swap={}", spec.memory),
        format!("--cpus={}", spec.cpus),
        format!("--pids-limit={}", spec.pids_limit),
        "--security-opt=no-new-privileges".to_string(),
    ];

    if let Some(ref plat) = spec.platform {
        args.push("--platform".to_string());
        args.push(plat.clone());
    }

    let guest_container_dir = format!("/var/lib/mzd/guest/{}", spec.guest_id);
    args.push("-v".to_string());
    args.push(format!("{}:/run/mzd", spec.run_dir.display()));
    args.push("-v".to_string());
    args.push(format!("{}:{guest_container_dir}", spec.data_dir.display()));
    if let Some(ref wd) = spec.work_dir {
        args.push("-v".to_string());
        args.push(format!("{}:/work:ro", wd.display()));
        args.push("-w".to_string());
        args.push("/work".to_string());
    }

    args.push("-e".to_string());
    args.push("MZD_RUN_DIR=/run/mzd".to_string());
    args.push("-e".to_string());
    args.push(format!("MZD_GUEST_ID={}", spec.guest_id));
    args.push("-e".to_string());
    args.push(format!("MZD_GUEST_DIR={guest_container_dir}"));
    args.push("-e".to_string());
    args.push("MZD_DRM_DEVICE=virtual:800x480@60".to_string());
    args.push("-e".to_string());
    args.push("MZD_SIM_DISPLAY_SHM=/run/mzd/display.shm".to_string());

    args.push(spec.image.clone());
    args.extend(spec.guest_cmd.iter().cloned());
    Ok(args)
}

/// Execute `docker run` (synchronously reaped via `.status()`) or print argv in `--dry-run` mode.
pub fn run_docker(spec: &DockerRunSpec, dry_run: bool) -> Result<i32, String> {
    let args = build_docker_args(spec)?;
    if dry_run {
        println!("docker {}", args.join(" "));
        return Ok(0);
    }
    let status = Command::new("docker")
        .args(&args)
        .status()
        .map_err(|e| format!("failed to launch docker: {e}"))?;
    Ok(status.code().unwrap_or(1))
}

pub fn validate_guest_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 64 {
        return Err(format!("invalid guest_id '{id}' (must be 1..=64 chars)"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        || !id.as_bytes()[0].is_ascii_alphanumeric()
    {
        return Err(format!(
            "invalid guest_id '{id}' (lowercase [a-z0-9][a-z0-9_-]*)"
        ));
    }
    Ok(())
}
