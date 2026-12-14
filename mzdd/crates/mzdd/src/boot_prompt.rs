// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted `/bin/mzd-boot usb-prompt --stdin-keys --no-hw-io` process controller for `mzdd`.
//!
//! Safety invariants:
//! - `mzd-boot usb-prompt` touches ONLY DRM dumb-buffer and `stdin` (`--no-hw-io`), so `mzdd`
//!   retains exclusive ownership of VIP SPI, `DO_WDI`, `GPIO43`, and LVDS UART1.
//! - `preempt_now()` sends `q\n` + closes `stdin` (EOF), polls up to `15 ms`, and escalates to
//!   `SIGKILL` + `wait()` so Reverse / motion / unplug / ACC-off ALWAYS reclaims DRM in `<= 15 ms`.
//! - Every spawned child is explicitly reaped on completion, preemption, and `Drop` (Gate `[17/20]`).

use mzd_protocol::{UsbBundleInfo, ENV_DRM_DEVICE};
use mzdd_core::engine::BootPromptOutcome;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_MZD_BOOT_BIN: &str = "/bin/mzd-boot";
/// Maximum cooperative exit budget before `SIGKILL` during Reverse / motion / unplug preemption.
pub const PREEMPT_DEADLINE_MS: u64 = 15;

pub const EXIT_DISMISS: i32 = 0;
pub const EXIT_TRY_LIVE: i32 = 10;
pub const EXIT_INSTALL_FAST_BOOT: i32 = 11;
pub const EXIT_PREEMPTED: i32 = 12;

/// Build exact CLI arguments for `/bin/mzd-boot usb-prompt` matching the frozen Phase 2 contract.
pub fn build_usb_prompt_args(
    bundle: &UsbBundleInfo,
    allow_install: bool,
    drm_device: Option<&Path>,
    installed_name: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "usb-prompt".to_owned(),
        "--stdin-keys".to_owned(),
        "--no-hw-io".to_owned(),
        "--bundle-dir".to_owned(),
        bundle.bundle_dir.clone(),
    ];
    if !bundle.name.is_empty() {
        args.push("--os-name".to_owned());
        args.push(bundle.name.clone());
    }
    if !bundle.version.is_empty() {
        args.push("--os-version".to_owned());
        args.push(bundle.version.clone());
    }
    if let Some(installed) = installed_name.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--installed-name".to_owned());
        args.push(installed.to_owned());
    }
    if let Some(dev) = drm_device {
        args.push("--drm-device".to_owned());
        args.push(dev.to_string_lossy().into_owned());
    }
    if allow_install && bundle.can_install {
        args.push("--allow-install".to_owned());
    } else {
        args.push("--no-install".to_owned());
    }
    args
}

/// Detect the currently installed OS display name (`MZD_INSTALLED_OS_NAME` -> `/etc/mzd/os-name`
/// -> `/etc/mzd/guest.toml` `[guest] name` -> `/etc/os-release` `PRETTY_NAME`) so
/// `mzd-boot usb-prompt` and `mzd-carrier` can show `"Overwrites <InstalledName>."` /
/// `"Uninstalling <InstalledName>..."`.
pub fn detect_installed_os_name() -> Option<String> {
    if let Ok(v) = std::env::var("MZD_INSTALLED_OS_NAME") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    detect_installed_os_name_from_paths(
        Path::new("/etc/mzd/os-name"),
        Path::new("/etc/mzd/guest.toml"),
        Path::new("/etc/os-release"),
    )
}

fn detect_installed_os_name_from_paths(
    mzd_name_path: &Path,
    guest_toml_path: &Path,
    os_release_path: &Path,
) -> Option<String> {
    if let Ok(raw) = std::fs::read_to_string(mzd_name_path) {
        if let Some(line) = raw.lines().map(str::trim).find(|l| !l.is_empty()) {
            return Some(line.to_owned());
        }
    }
    if std::fs::symlink_metadata(guest_toml_path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
    {
        if let Ok(raw) = std::fs::read_to_string(guest_toml_path) {
            if let Some(name) = crate::bt_worker::parse_guest_toml_name(&raw) {
                return Some(name);
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(os_release_path) {
        for line in raw.lines() {
            if let Some(rest) = line.trim().strip_prefix("PRETTY_NAME=") {
                let cleaned = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    return Some(cleaned.to_owned());
                }
            }
        }
    }
    None
}

/// Map `mzd-boot usb-prompt` exit status to [`BootPromptOutcome`].
pub fn outcome_from_exit_code(code: Option<i32>) -> BootPromptOutcome {
    match code {
        Some(EXIT_DISMISS) => BootPromptOutcome::Dismissed,
        Some(EXIT_TRY_LIVE) => BootPromptOutcome::TryLive,
        Some(EXIT_INSTALL_FAST_BOOT) => BootPromptOutcome::InstallFastBoot,
        Some(EXIT_PREEMPTED) => BootPromptOutcome::Preempted,
        _ => BootPromptOutcome::Error,
    }
}

struct ActivePrompt {
    child: Child,
    stdin: Option<ChildStdin>,
    bundle_dir: String,
}

/// Manages at most one hosted `mzd-boot usb-prompt` child process.
pub struct BootPromptHost {
    mzd_boot_bin: PathBuf,
    drm_device: Option<PathBuf>,
    installed_name: Option<String>,
    active: Option<ActivePrompt>,
}

impl Default for BootPromptHost {
    fn default() -> Self {
        Self::new(
            PathBuf::from(DEFAULT_MZD_BOOT_BIN),
            std::env::var_os(ENV_DRM_DEVICE)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            detect_installed_os_name(),
        )
    }
}

impl BootPromptHost {
    pub fn new(
        mzd_boot_bin: PathBuf,
        drm_device: Option<PathBuf>,
        installed_name: Option<String>,
    ) -> Self {
        Self {
            mzd_boot_bin,
            drm_device,
            installed_name,
            active: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    /// Spawn `/bin/mzd-boot usb-prompt --stdin-keys --no-hw-io --bundle-dir <DIR> ...`.
    pub fn start(&mut self, bundle: &UsbBundleInfo, allow_install: bool) -> Result<(), String> {
        if let Some(ref cur) = self.active {
            if cur.bundle_dir == bundle.bundle_dir {
                return Ok(());
            }
        }
        self.preempt_now();

        if bundle.bundle_dir.is_empty() {
            return Err("empty bundle_dir".to_owned());
        }
        if !self.mzd_boot_bin.is_file() {
            return Err(format!("missing {}", self.mzd_boot_bin.display()));
        }

        let args = build_usb_prompt_args(
            bundle,
            allow_install,
            self.drm_device.as_deref(),
            self.installed_name.as_deref(),
        );
        let mut child = Command::new(&self.mzd_boot_bin)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", self.mzd_boot_bin.display()))?;
        let stdin = child.stdin.take();
        self.active = Some(ActivePrompt {
            child,
            stdin,
            bundle_dir: bundle.bundle_dir.clone(),
        });
        Ok(())
    }

    /// Forward 1-byte ASCII Commander tokens (`+`/`-`/`u`/`d`/`l`/`r`/`p`/`o`/`b`) to prompt `stdin`.
    pub fn send_keys(&mut self, tokens: &[u8]) {
        if tokens.is_empty() {
            return;
        }
        if let Some(ref mut cur) = self.active {
            if let Some(ref mut stdin) = cur.stdin {
                if stdin.write_all(tokens).is_err() || stdin.flush().is_err() {
                    cur.stdin = None;
                }
            }
        }
    }

    /// Non-blocking exit check; reaps the child immediately when finished.
    pub fn poll_exit(&mut self) -> Option<BootPromptOutcome> {
        let status = match self.active.as_mut()?.child.try_wait() {
            Ok(Some(st)) => st,
            Ok(None) => return None,
            Err(_) => {
                self.preempt_now();
                return Some(BootPromptOutcome::Error);
            }
        };
        let _ = self.active.take();
        Some(outcome_from_exit_code(status.code()))
    }

    /// Preempt the hosted prompt immediately (`q\n` + EOF -> poll up to `15 ms` -> `SIGKILL` + `wait`).
    /// Returns `true` if a running prompt was terminated.
    pub fn preempt_now(&mut self) -> bool {
        let Some(mut cur) = self.active.take() else {
            return false;
        };
        if let Some(mut stdin) = cur.stdin.take() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
            drop(stdin);
        }
        let started = Instant::now();
        loop {
            match cur.child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => {
                    if started.elapsed() >= Duration::from_millis(PREEMPT_DEADLINE_MS) {
                        let _ = cur.child.kill();
                        let _ = cur.child.wait();
                        return true;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => {
                    let _ = cur.child.kill();
                    let _ = cur.child.wait();
                    return true;
                }
            }
        }
    }
}

impl Drop for BootPromptHost {
    fn drop(&mut self) {
        let _ = self.preempt_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_bundle() -> UsbBundleInfo {
        UsbBundleInfo {
            present: true,
            can_install: true,
            has_initramfs: true,
            schema: 1,
            kernel_bytes: 1024,
            initramfs_bytes: 2048,
            total_bytes: 3072,
            name: "Greenlight".to_owned(),
            version: "0.5.0".to_owned(),
            board: "mazda-gen1-imx6q".to_owned(),
            sha256: "a".repeat(64),
            bundle_dir: "/tmp/bundle".to_owned(),
        }
    }

    fn write_mock_script(name: &str, body: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mzdd-boot-prompt-{name}-{}-{ns}.sh",
            std::process::id()
        ));
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn cli_args_match_frozen_contract_and_exit_codes_map_cleanly() {
        let b = sample_bundle();
        let args = build_usb_prompt_args(
            &b,
            true,
            Some(Path::new("/dev/dri/card1")),
            Some("Greenlight 0.4.0"),
        );
        assert_eq!(
            args,
            vec![
                "usb-prompt",
                "--stdin-keys",
                "--no-hw-io",
                "--bundle-dir",
                "/tmp/bundle",
                "--os-name",
                "Greenlight",
                "--os-version",
                "0.5.0",
                "--installed-name",
                "Greenlight 0.4.0",
                "--drm-device",
                "/dev/dri/card1",
                "--allow-install",
            ]
        );
        let no_inst = build_usb_prompt_args(&b, false, None, None);
        assert_eq!(no_inst.last().map(String::as_str), Some("--no-install"));
        assert!(!no_inst.iter().any(|a| a == "--installed-name"));

        // Unnamed bundle omits --os-name so mzd-boot uses its built-in "USB OS" fallback.
        let mut unnamed = b.clone();
        unnamed.name.clear();
        let unnamed_args = build_usb_prompt_args(&unnamed, true, None, None);
        assert!(!unnamed_args.iter().any(|a| a == "--os-name"));

        assert_eq!(
            outcome_from_exit_code(Some(0)),
            BootPromptOutcome::Dismissed
        );
        assert_eq!(outcome_from_exit_code(Some(10)), BootPromptOutcome::TryLive);
        assert_eq!(
            outcome_from_exit_code(Some(11)),
            BootPromptOutcome::InstallFastBoot
        );
        assert_eq!(
            outcome_from_exit_code(Some(12)),
            BootPromptOutcome::Preempted
        );
        assert_eq!(outcome_from_exit_code(Some(1)), BootPromptOutcome::Error);
        assert_eq!(outcome_from_exit_code(None), BootPromptOutcome::Error);
    }

    #[test]
    fn host_forwards_ascii_keys_and_preempts_unresponsive_child_promptly() {
        // 1. Mock script reads stdin keys byte-by-byte (POSIX sh + dd) until 'p' and exits 10 (TryLive).
        let script_try = write_mock_script(
            "try",
            "while true; do\n\
               ch=$(dd bs=1 count=1 2>/dev/null)\n\
               [ -z \"$ch\" ] && exit 12\n\
               [ \"$ch\" = \"p\" ] && exit 10\n\
             done",
        );
        let mut host = BootPromptHost::new(script_try.clone(), None, None);
        host.start(&sample_bundle(), true).unwrap();
        assert!(host.is_running());
        host.send_keys(b"+p");
        let deadline = Instant::now() + Duration::from_secs(2);
        let outcome = loop {
            if let Some(o) = host.poll_exit() {
                break o;
            }
            assert!(Instant::now() < deadline, "mock try script timed out");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(outcome, BootPromptOutcome::TryLive);
        assert!(!host.is_running());
        let _ = fs::remove_file(&script_try);

        // 2. Cooperative preemption via 'q' / EOF completes cleanly.
        let script_q = write_mock_script(
            "preempt",
            "while true; do\n\
               ch=$(dd bs=1 count=1 2>/dev/null)\n\
               [ -z \"$ch\" ] && exit 12\n\
               [ \"$ch\" = \"q\" ] && exit 12\n\
             done",
        );
        let mut host2 = BootPromptHost::new(script_q.clone(), None, None);
        host2.start(&sample_bundle(), true).unwrap();
        assert!(host2.preempt_now());
        assert!(!host2.is_running());
        let _ = fs::remove_file(&script_q);

        // 3. Unresponsive child (ignores stdin/SIGTERM) is force-killed & reaped promptly!
        let script_hang = write_mock_script("hang", "trap '' TERM\nsleep 30");
        let mut host3 = BootPromptHost::new(script_hang.clone(), None, None);
        host3.start(&sample_bundle(), false).unwrap();
        let t0 = Instant::now();
        assert!(host3.preempt_now());
        assert!(!host3.is_running());
        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "preempt_now took unexpectedly long: {:?}",
            t0.elapsed()
        );
        let _ = fs::remove_file(&script_hang);
    }
}
