// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking BlueZ 5 D-Bus worker & systemic OS Bluetooth adapter name resolution for `mzdd`.
//!
//! Adapter name resolution priority (NEVER `"Mazda mzd-kit"`):
//! 1. CLI `--bt-name <STR>` or env `MZD_BT_NAME`
//! 2. `/etc/mzd/bt-name` (trimmed single line, regular non-symlink)
//! 3. Derived from installed Guest OS name (`MZD_INSTALLED_OS_NAME` -> `/etc/mzd/os-name` ->
//!    `/etc/mzd/guest.toml` `[guest] name`): strips trailing semver & trailing `" OS"`, keeps
//!    existing `"Mazda "` prefix verbatim or formats `"Mazda <BaseName>"` (so Greenlight OS ->
//!    `"Mazda Greenlight"`, Hello CMU -> `"Mazda Hello CMU"`, and any 3rd-party OS ->
//!    `"Mazda <Name>"`).
//! 4. Fallback: `"Mazda Connect"`.

use mzdd_core::engine::DEFAULT_BT_ADAPTER_NAME;
use std::path::Path;

pub const BT_NAME_FILE: &str = "/etc/mzd/bt-name";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const RUNTIME_BT_NAME_FILE: &str = "/run/mzd-init/bt-name";
pub const OS_NAME_FILE: &str = "/etc/mzd/os-name";
pub const GUEST_TOML_FILE: &str = "/etc/mzd/guest.toml";
const MAX_BT_ADAPTER_NAME_BYTES: usize = 64;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
static EXPORT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

fn read_regular_file(path: &Path) -> Option<String> {
    if !is_regular_non_symlink(path) {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn sanitize_single_line(raw: &str) -> Option<String> {
    let first = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut out = String::with_capacity(first.len().min(MAX_BT_ADAPTER_NAME_BYTES));
    let mut prev_space = false;
    for ch in first.chars() {
        if ch.is_control() {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_utf8(trimmed, MAX_BT_ADAPTER_NAME_BYTES).to_string())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end()
}

/// Extract `[guest]` -> `name = "..."` from `/etc/mzd/guest.toml` without `serde` or `toml`.
pub fn parse_guest_toml_name(raw: &str) -> Option<String> {
    let mut in_guest = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            let header = trimmed.split('#').next().unwrap_or("").trim();
            in_guest = header == "[guest]";
            continue;
        }
        if !in_guest {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let val = val.trim();
        let extracted = if let Some(rest) = val.strip_prefix('"') {
            let mut s = String::new();
            let mut escaped = false;
            for ch in rest.chars() {
                if escaped {
                    s.push(ch);
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                } else {
                    s.push(ch);
                }
            }
            s
        } else if let Some(rest) = val.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("").to_string()
        } else {
            val.split('#').next().unwrap_or("").trim().to_string()
        };
        if let Some(clean) = sanitize_single_line(&extracted) {
            return Some(clean);
        }
    }
    None
}

fn is_semver_token(tok: &str) -> bool {
    let core = tok
        .strip_prefix('v')
        .or_else(|| tok.strip_prefix('V'))
        .unwrap_or(tok);
    let mut parts = core.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor_rest) = parts.next() else {
        return false;
    };
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let minor_digits: String = minor_rest
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    !minor_digits.is_empty()
}

/// Derive a clean Bluetooth adapter name from an installed OS name:
/// - Strips trailing semver token(s) (`"Greenlight 2.0.0"` -> `"Greenlight"`).
/// - Strips a trailing `" OS"` suffix when preceded by a non-empty base name
///   (`"Greenlight OS"` -> `"Greenlight"`, while `"Hello CMU"` stays `"Hello CMU"`).
/// - Preserves an existing `"Mazda "` prefix verbatim; otherwise prefixes `"Mazda "`.
pub fn derive_bt_name_from_os_name(raw: &str) -> Option<String> {
    let clean = sanitize_single_line(raw)?;
    let mut tokens: Vec<&str> = clean.split_whitespace().collect();
    while tokens.len() > 1 && is_semver_token(tokens[tokens.len() - 1]) {
        tokens.pop();
    }
    if tokens.len() > 1 && tokens[tokens.len() - 1].eq_ignore_ascii_case("os") {
        tokens.pop();
    }
    let base = tokens.join(" ");
    let base = base.trim();
    if base.is_empty() || base.eq_ignore_ascii_case("mazda") {
        return None;
    }
    let full = if base.len() >= 6 && base[..6].eq_ignore_ascii_case("mazda ") {
        format!("Mazda {}", base[6..].trim())
    } else {
        format!("Mazda {base}")
    };
    Some(truncate_utf8(&full, MAX_BT_ADAPTER_NAME_BYTES).to_string())
}

/// Deterministic, testable systemic Bluetooth adapter name resolver.
pub fn resolve_bt_adapter_name_from_sources(
    cli_override: Option<&str>,
    env_bt_name: Option<&str>,
    bt_name_file: &Path,
    env_os_name: Option<&str>,
    os_name_file: &Path,
    guest_toml_file: &Path,
) -> String {
    if let Some(name) = cli_override.and_then(sanitize_single_line) {
        return name;
    }
    if let Some(name) = env_bt_name.and_then(sanitize_single_line) {
        return name;
    }
    if let Some(raw) = read_regular_file(bt_name_file) {
        if let Some(name) = sanitize_single_line(&raw) {
            return name;
        }
    }
    let os_candidate = env_os_name
        .and_then(sanitize_single_line)
        .or_else(|| read_regular_file(os_name_file).and_then(|raw| sanitize_single_line(&raw)))
        .or_else(|| read_regular_file(guest_toml_file).and_then(|raw| parse_guest_toml_name(&raw)));
    if let Some(derived) = os_candidate
        .as_deref()
        .and_then(derive_bt_name_from_os_name)
    {
        return derived;
    }
    DEFAULT_BT_ADAPTER_NAME.to_string()
}

/// Resolve the Bluetooth adapter name using standard `mzdd` priority order.
pub fn resolve_bt_adapter_name(cli_override: Option<&str>) -> String {
    let env_bt = std::env::var("MZD_BT_NAME").ok();
    let env_os = std::env::var("MZD_INSTALLED_OS_NAME").ok();
    resolve_bt_adapter_name_from_sources(
        cli_override,
        env_bt.as_deref(),
        Path::new(BT_NAME_FILE),
        env_os.as_deref(),
        Path::new(OS_NAME_FILE),
        Path::new(GUEST_TOML_FILE),
    )
}

/// Atomically export the canonical resolved Bluetooth adapter name (`tmp -> fsync -> chmod 0644 ->
/// rename -> dir fsync`, rejecting symlinked parent or target via `O_NOFOLLOW`) so optional
/// sidecars (e.g. `cprxd.sh`) consume `mzdd`'s single source of truth instead of re-parsing
/// `/etc/mzd/guest.toml`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn export_bt_adapter_name_atomic(path: &Path, adapter_name: &str) -> std::io::Result<()> {
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let clean = sanitize_single_line(adapter_name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty BT adapter name"))?;
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "BT alias path has no parent")
    })?;

    match std::fs::symlink_metadata(parent) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing symlinked or non-directory parent {}",
                        parent.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(parent)?;
        }
        Err(e) => return Err(e),
    }

    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing symlinked or non-regular target {}",
                    path.display()
                ),
            ));
        }
    }

    let seq = EXPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(".bt-name.tmp.{}.{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
        f.write_all(format!("{clean}\n").as_bytes())?;
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(dir_f) = std::fs::File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub mod linux {
    use crate::bluez_dbus::{
        is_valid_bt_mac, mac_from_device_path, BluezDbusClient, BluezDbusEvent, DbusError,
        DbusTransport, UnixDbusTransport, DBUS_SYSTEM_SOCKET_PATHS,
    };
    use mzdd_core::engine::{BtBackendUpdate, BtHwCommand};
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    const BT_UNAVAILABLE_FAULT: &str = "Bluetooth D-Bus service unavailable";
    const BT_ADAPTER_UNAVAILABLE_FAULT: &str = "Bluetooth adapter (hci0) unavailable";
    const BT_ADAPTER_NOT_READY_FAULT: &str = "Bluetooth adapter not ready";
    const PAIRING_BOOTSTRAP_WAIT_MAX: Duration = Duration::from_millis(2_500);
    const BLUEZ_PERSIST_DIR: &str = "/var/lib/bluetooth";

    /// Non-blocking handle for sending [`BtHwCommand`]s to the background BlueZ 5 D-Bus worker.
    #[derive(Clone)]
    pub struct BtWorkerHandle {
        tx: SyncSender<BtHwCommand>,
    }

    impl BtWorkerHandle {
        pub fn submit(&self, cmd: BtHwCommand) {
            if let Err(e) = self.tx.try_send(cmd) {
                eprintln!("mzdd: bluez worker command enqueue failed: {e}");
            }
        }
    }

    /// Spawn the background `"mzd-bt"` thread driving BlueZ 5 directly over D-Bus 1.0.
    /// When `sync_on_pair_change` is true (non-Live-USB boots), flushes `/var/lib/bluetooth` via
    /// `syncfs(2)` immediately on pairing/trust/remove mutations so brand-new iPhone `[LinkKey]`
    /// files survive instant hard reset (`Back+Nav+Mute`) without waiting for ext4's commit timer.
    pub fn spawn_bt_worker<F>(
        adapter_name: String,
        sync_on_pair_change: bool,
        stop: Arc<AtomicBool>,
        on_update: F,
    ) -> io::Result<(BtWorkerHandle, JoinHandle<()>)>
    where
        F: Fn(BtBackendUpdate) + Send + 'static,
    {
        let (tx, rx) = mpsc::sync_channel::<BtHwCommand>(64);
        let worker = DbusWorker::new(adapter_name, sync_on_pair_change, rx, stop, on_update);
        let handle = thread::Builder::new()
            .name("mzd-bt".into())
            .spawn(move || worker.run())?;
        Ok((BtWorkerHandle { tx }, handle))
    }

    fn dbus_socket_present() -> bool {
        DBUS_SYSTEM_SOCKET_PATHS
            .iter()
            .any(|p| Path::new(p).exists())
    }

    fn dbus_daemon_installed() -> bool {
        ["/usr/bin/dbus-daemon", "/bin/dbus-daemon"]
            .iter()
            .any(|p| Path::new(p).exists())
    }

    struct DbusWorker<F: Fn(BtBackendUpdate), T: DbusTransport = UnixDbusTransport> {
        adapter_name: String,
        sync_on_pair_change: bool,
        apply_mgmt_cod: bool,
        cmd_rx: Receiver<BtHwCommand>,
        stop: Arc<AtomicBool>,
        on_update: F,
        client: Option<BluezDbusClient<T>>,
        bootstrapped: bool,
        next_connect_at: Instant,
        next_bootstrap_at: Instant,
        backoff_ms: u64,
        desired_discoverable: bool,
        desired_pairable: bool,
        desired_timeout_s: u16,
        pairing_start_requested_at: Option<Instant>,
        pending_connect_addr: Option<String>,
        last_unavail_notice_at: Option<Instant>,
        last_bootstrap_warn_at: Option<Instant>,
    }

    impl<F: Fn(BtBackendUpdate), T: DbusTransport> DbusWorker<F, T> {
        fn new(
            adapter_name: String,
            sync_on_pair_change: bool,
            cmd_rx: Receiver<BtHwCommand>,
            stop: Arc<AtomicBool>,
            on_update: F,
        ) -> Self {
            let now = Instant::now();
            Self {
                adapter_name,
                sync_on_pair_change,
                apply_mgmt_cod: true,
                cmd_rx,
                stop,
                on_update,
                client: None,
                bootstrapped: false,
                next_connect_at: now,
                next_bootstrap_at: now,
                backoff_ms: 250,
                desired_discoverable: false,
                desired_pairable: false,
                desired_timeout_s: 120,
                pairing_start_requested_at: None,
                pending_connect_addr: None,
                last_unavail_notice_at: None,
                last_bootstrap_warn_at: None,
            }
        }

        fn sync_bluez_persist_now(&self, reason: &str) {
            if !self.sync_on_pair_change {
                return;
            }
            let dir = Path::new(BLUEZ_PERSIST_DIR);
            if !dir.exists() {
                return;
            }
            if let Err(e) = crate::path_a::syncfs_dir(dir) {
                eprintln!(
                    "mzdd: bluez persist syncfs failed ({reason}, {}): {e}",
                    dir.display()
                );
            }
        }

        fn emit(&self, update: BtBackendUpdate) {
            (self.on_update)(update);
        }

        fn bump_connect_backoff(&mut self, now: Instant) {
            self.next_connect_at = now + Duration::from_millis(self.backoff_ms);
            self.backoff_ms = (self.backoff_ms * 2).min(2_000);
        }

        fn mark_not_bootstrapped(&mut self) {
            let was_bootstrapped = self.bootstrapped;
            self.bootstrapped = false;
            if was_bootstrapped {
                self.emit(BtBackendUpdate::Ready(false));
            }
        }

        fn on_err(&mut self, ctx: &str, err: DbusError) {
            if err.is_transport_fatal() {
                eprintln!("mzdd: bluez dbus disconnected ({ctx}): {err}");
                self.client = None;
                self.mark_not_bootstrapped();
                self.bump_connect_backoff(Instant::now());
            } else {
                eprintln!("mzdd: bluez dbus warn ({ctx}): {err}");
            }
        }

        fn call_client<R>(
            &mut self,
            ctx: &str,
            f: impl FnOnce(&mut BluezDbusClient<T>) -> Result<R, DbusError>,
        ) {
            if !self.bootstrapped {
                return;
            }
            let res = match self.client.as_mut() {
                Some(c) => f(c),
                None => return,
            };
            if let Err(e) = res {
                self.on_err(ctx, e);
            }
        }

        fn clear_pending_connect(&mut self, addr: &str) {
            if self
                .pending_connect_addr
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(addr))
            {
                self.pending_connect_addr = None;
            }
        }

        fn forward_events(&mut self, events: Vec<BluezDbusEvent>) {
            for ev in events {
                match ev {
                    BluezDbusEvent::AdapterAliasChanged(alias) => {
                        self.emit(BtBackendUpdate::AdapterName(alias));
                    }
                    BluezDbusEvent::AdapterStateChanged {
                        discoverable,
                        pairable,
                    } => {
                        if discoverable && pairable {
                            self.pairing_start_requested_at = None;
                            self.desired_discoverable = true;
                            self.desired_pairable = true;
                        } else if self.pairing_start_requested_at.is_none() {
                            // Preserve pending StartPairing intent if a stale pre-bootstrap
                            // `(false, false)` signal arrives before bootstrap completes.
                            self.desired_discoverable = discoverable;
                            self.desired_pairable = pairable;
                        }
                        self.emit(BtBackendUpdate::AdapterState {
                            discoverable,
                            pairable,
                        });
                    }
                    BluezDbusEvent::PairedDevicesChanged(devices) => {
                        if self.bootstrapped {
                            self.sync_bluez_persist_now("paired_devices_changed");
                        }
                        self.emit(BtBackendUpdate::Devices(devices));
                    }
                    BluezDbusEvent::DeviceConnectedChanged { address, connected } => {
                        self.emit(BtBackendUpdate::DeviceConnected { address, connected });
                    }
                    BluezDbusEvent::DeviceConnectFailed { address, .. } => {
                        self.emit(BtBackendUpdate::DeviceConnected {
                            address,
                            connected: false,
                        });
                    }
                    BluezDbusEvent::DiscoverableFailed(reason) => {
                        self.pairing_start_requested_at = None;
                        self.desired_discoverable = false;
                        self.desired_pairable = false;
                        self.emit(BtBackendUpdate::Fault(Some(reason)));
                        self.emit(BtBackendUpdate::AdapterState {
                            discoverable: false,
                            pairable: false,
                        });
                    }
                    BluezDbusEvent::AgentAuthorized { device_path, .. } => {
                        // Only flush & emit DeviceAuthorized for ALREADY-paired/bonded devices
                        // (same-phone JustWorksRepairing). Brand-new pairings call
                        // `RequestConfirmation` mid-SSP BEFORE the user taps "Pair" on iPhone and
                        // authoritatively complete via `Bonded=true` -> `PairedDevicesChanged`.
                        let already_paired = self
                            .client
                            .as_ref()
                            .is_some_and(|c| c.is_device_paired_or_bonded(&device_path));
                        if already_paired {
                            if self.bootstrapped {
                                self.sync_bluez_persist_now("agent_authorized");
                            }
                            if let Some(address) = mac_from_device_path(&device_path) {
                                let name = self
                                    .client
                                    .as_ref()
                                    .and_then(|c| c.device_name_for_path(&device_path))
                                    .unwrap_or("Bluetooth Device")
                                    .to_string();
                                self.emit(BtBackendUpdate::DeviceAuthorized { address, name });
                            }
                        }
                    }
                    BluezDbusEvent::AgentCancelled => {
                        self.emit(BtBackendUpdate::SspCancelled);
                    }
                    BluezDbusEvent::BluezOwnerChanged { online } => {
                        eprintln!("mzdd: bluez owner changed online={online}");
                        self.mark_not_bootstrapped();
                        if online {
                            self.next_bootstrap_at = Instant::now();
                        }
                    }
                    BluezDbusEvent::AdapterRemoved => {
                        eprintln!("mzdd: bluez adapter removed; marking bt_ready=false");
                        self.mark_not_bootstrapped();
                        self.next_bootstrap_at = Instant::now() + Duration::from_millis(250);
                    }
                }
            }
        }

        fn try_bootstrap_connected(&mut self, now: Instant) {
            if !self.bootstrapped && now >= self.next_bootstrap_at {
                let alias = self.adapter_name.clone();
                let res = match self.client.as_mut() {
                    Some(c) => {
                        c.set_initial_pairing_intent(
                            self.desired_discoverable,
                            self.desired_timeout_s,
                        );
                        c.bootstrap_bluez(&alias)
                    }
                    None => return,
                };
                match res {
                    Ok(true) => {
                        self.bootstrapped = true;
                        self.last_bootstrap_warn_at = None;
                        self.emit(BtBackendUpdate::Fault(None));
                        let (adapter_path, paired_len) = self
                            .client
                            .as_ref()
                            .map(|c| {
                                (
                                    c.adapter().map(|a| a.path.clone()).unwrap_or_default(),
                                    c.paired_devices().len(),
                                )
                            })
                            .unwrap_or_default();
                        eprintln!(
                            "mzdd: bluez ready adapter={adapter_path} alias=\"{}\" paired={paired_len}",
                            self.adapter_name
                        );
                        // Linux `net/bluetooth/mgmt.c` drops the service-class byte of `Class = 0x200408`
                        // unless a registered UUID carries `svc_hint = 0x20`. Re-register BlueZ's
                        // own PnP UUID (`0x1200`) with `svc_hint = 0x20` right after adapter bootstrap
                        // so iOS BT Settings discovers `Class: 0x00200408` immediately (0 fake audio UUIDs!).
                        if self.apply_mgmt_cod {
                            let hci_index =
                                mzd_hal_mazda_gen1::linux_hw::hci_index_from_adapter_path(
                                    &adapter_path,
                                );
                            match mzd_hal_mazda_gen1::linux_hw::ensure_bt_audio_service_class(
                                hci_index,
                            ) {
                                Ok(cod) => eprintln!(
                                    "mzdd: bluez MGMT Audio service class applied hci{hci_index} cod=0x{cod:06x}"
                                ),
                                Err(err) => eprintln!(
                                    "mzdd: bluez MGMT Audio service class WARN hci{hci_index}: {err}"
                                ),
                            }
                        }
                        if self.desired_discoverable {
                            let timeout_s = self.desired_timeout_s;
                            self.call_client("bootstrap_start_pairing", |c| {
                                c.set_discoverable(true, timeout_s)
                            });
                        } else if self.desired_pairable {
                            self.call_client("bootstrap_pairable", |c| c.set_pairable(true));
                        }
                        // Drain `bootstrap_bluez()`'s initial `AdapterAliasChanged`,
                        // `PairedDevicesChanged`, and `AdapterStateChanged` snapshot STRICTLY
                        // BEFORE emitting `BtBackendUpdate::Ready(true)` so guests NEVER observe
                        // `bt_ready=true` with a stale empty `devices=[]` list!
                        self.poll_bus();
                        if self.bootstrapped {
                            self.emit(BtBackendUpdate::Ready(true));
                        }
                        if let Some(addr) = self.pending_connect_addr.take() {
                            self.handle_connect_cmd(addr);
                        }
                    }
                    Ok(false) => {
                        let retry_ms = if self.pairing_start_requested_at.is_some() {
                            150
                        } else {
                            250
                        };
                        self.next_bootstrap_at = now + Duration::from_millis(retry_ms);
                    }
                    Err(e) if e.is_transport_fatal() => self.on_err("bootstrap", e),
                    Err(e) => {
                        let expected_boot_wait = matches!(
                            &e,
                            DbusError::Remote { name, .. }
                                if name == "org.freedesktop.DBus.Error.ServiceUnknown"
                                    || name == "org.freedesktop.DBus.Error.NameHasNoOwner"
                                    || name == "org.bluez.Error.Busy"
                                    || name == "org.bluez.Error.InProgress"
                                    || name.starts_with("org.freedesktop.DBus.Error.Spawn.")
                        );
                        if !expected_boot_wait
                            && self
                                .last_bootstrap_warn_at
                                .map_or(true, |ts| ts.elapsed() >= Duration::from_secs(2))
                        {
                            self.last_bootstrap_warn_at = Some(now);
                            eprintln!("mzdd: bluez bootstrap warn: {e}");
                        }
                        let retry_ms = if self.pairing_start_requested_at.is_some() {
                            150
                        } else {
                            250
                        };
                        self.next_bootstrap_at = now + Duration::from_millis(retry_ms);
                    }
                }
            }
        }

        fn poll_bus(&mut self) {
            let (res, has_adapter) = match self.client.as_mut() {
                Some(c) => (c.poll(), c.adapter().is_some()),
                None => return,
            };
            match res {
                Ok(evs) => {
                    self.forward_events(evs);
                    if !self.bootstrapped && has_adapter {
                        self.next_bootstrap_at = Instant::now();
                    }
                }
                Err(e) => self.on_err("poll", e),
            }
        }

        fn check_pending_pairing_timeout(&mut self, now: Instant) {
            let Some(t0) = self.pairing_start_requested_at else {
                return;
            };
            if self.bootstrapped || now.saturating_duration_since(t0) < PAIRING_BOOTSTRAP_WAIT_MAX {
                return;
            }
            self.pairing_start_requested_at = None;
            self.desired_discoverable = false;
            self.desired_pairable = false;
            let reason = if self.client.is_none() {
                BT_UNAVAILABLE_FAULT
            } else if self.client.as_ref().and_then(|c| c.adapter()).is_none() {
                BT_ADAPTER_UNAVAILABLE_FAULT
            } else {
                BT_ADAPTER_NOT_READY_FAULT
            };
            eprintln!(
                "mzdd: bluez start pairing failed after {}ms: {reason}",
                now.saturating_duration_since(t0).as_millis()
            );
            self.emit(BtBackendUpdate::Fault(Some(reason.to_string())));
        }

        fn handle_connect_cmd(&mut self, address: String) {
            if self.bootstrapped && self.client.is_some() {
                self.call_client("connect", |c| c.connect_device(&address));
                self.poll_bus();
            } else {
                self.pending_connect_addr = Some(address);
            }
        }

        fn handle_cmd(&mut self, cmd: BtHwCommand) {
            match cmd {
                BtHwCommand::StartPairing { timeout_s } => {
                    // Drain any pre-command D-Bus signals before applying Discoverable=true so
                    // stale Discoverable=false properties cannot race with the new pairing window.
                    self.poll_bus();
                    self.desired_discoverable = true;
                    self.desired_pairable = true;
                    self.desired_timeout_s = timeout_s;
                    self.pairing_start_requested_at = Some(Instant::now());
                    if self.client.is_none() && !dbus_socket_present() && !dbus_daemon_installed() {
                        let should_emit = self
                            .last_unavail_notice_at
                            .map_or(true, |ts| ts.elapsed() >= Duration::from_secs(2));
                        if should_emit {
                            self.last_unavail_notice_at = Some(Instant::now());
                            eprintln!("mzdd: bluez unavailable (no system_bus_socket/dbus-daemon)");
                        }
                        self.pairing_start_requested_at = None;
                        self.desired_discoverable = false;
                        self.desired_pairable = false;
                        self.emit(BtBackendUpdate::Fault(Some(
                            BT_UNAVAILABLE_FAULT.to_string(),
                        )));
                        self.emit(BtBackendUpdate::AdapterState {
                            discoverable: false,
                            pairable: false,
                        });
                        return;
                    }
                    eprintln!("mzdd: bluez start pairing timeout_s={timeout_s}");
                    if self.bootstrapped && self.client.is_some() {
                        self.call_client("start_pairing", |c| c.set_discoverable(true, timeout_s));
                        self.poll_bus();
                    } else {
                        let now = Instant::now();
                        self.next_connect_at = now;
                        self.next_bootstrap_at = now;
                    }
                }
                BtHwCommand::CancelPairing => {
                    eprintln!("mzdd: bluez cancel pairing");
                    self.pairing_start_requested_at = None;
                    self.desired_discoverable = false;
                    self.desired_pairable = false;
                    self.call_client("cancel_pairing", |c| c.set_discoverable(false, 0));
                    self.poll_bus();
                }
                BtHwCommand::RespondSsp { address, accepted } => {
                    if accepted && is_valid_bt_mac(&address) {
                        self.call_client("respond_ssp", |c| c.set_device_trusted(&address, true));
                        if self.bootstrapped {
                            self.sync_bluez_persist_now("respond_ssp_trusted");
                        }
                    }
                }
                BtHwCommand::Connect { address } => {
                    if !is_valid_bt_mac(&address) {
                        return;
                    }
                    self.handle_connect_cmd(address);
                }
                BtHwCommand::Disconnect { address } => {
                    self.clear_pending_connect(&address);
                    if is_valid_bt_mac(&address) {
                        self.call_client("disconnect", |c| c.disconnect_device(&address));
                    }
                }
                BtHwCommand::Forget { address } => {
                    self.clear_pending_connect(&address);
                    if is_valid_bt_mac(&address) {
                        self.call_client("forget", |c| c.forget_device(&address));
                        if self.bootstrapped {
                            self.sync_bluez_persist_now("forget_device");
                        }
                    }
                }
                BtHwCommand::ClearAll => {
                    eprintln!("mzdd: bluez clear all paired devices");
                    self.pairing_start_requested_at = None;
                    self.desired_discoverable = false;
                    self.desired_pairable = false;
                    self.pending_connect_addr = None;
                    if self.bootstrapped {
                        self.call_client("clear_all_discoverable", |c| {
                            c.set_discoverable(false, 0)
                        });
                        self.call_client("clear_all_pairable", |c| c.set_pairable(false));
                        self.call_client("clear_all_remove", |c| c.remove_all_devices());
                        self.sync_bluez_persist_now("clear_all_devices");
                    }
                    self.emit(BtBackendUpdate::Devices(Vec::new()));
                    self.emit(BtBackendUpdate::Fault(None));
                }
            }
        }
    }

    impl<F: Fn(BtBackendUpdate)> DbusWorker<F, UnixDbusTransport> {
        fn connect_and_bootstrap(&mut self, now: Instant) {
            if self.client.is_none() && now >= self.next_connect_at {
                if dbus_socket_present() {
                    match BluezDbusClient::connect_system_bus() {
                        Ok(c) => {
                            eprintln!("mzdd: bluez dbus connected unique={}", c.unique_name());
                            self.client = Some(c);
                            self.bootstrapped = false;
                            self.backoff_ms = 250;
                            self.next_bootstrap_at = now;
                        }
                        Err(e) => {
                            eprintln!("mzdd: bluez dbus connect warn: {e}");
                            self.bump_connect_backoff(now);
                        }
                    }
                } else {
                    self.bump_connect_backoff(now);
                }
            }
            self.try_bootstrap_connected(now);
        }

        fn run(mut self) {
            while !self.stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                self.connect_and_bootstrap(now);
                self.poll_bus();
                self.check_pending_pairing_timeout(Instant::now());
                let wait = if self.client.is_some() || self.pairing_start_requested_at.is_some() {
                    Duration::from_millis(25)
                } else {
                    Duration::from_millis(200)
                };
                match self.cmd_rx.recv_timeout(wait) {
                    Ok(cmd) => {
                        self.handle_cmd(cmd);
                        // Drain any immediately queued commands before returning to poll().
                        while let Ok(more) = self.cmd_rx.try_recv() {
                            self.handle_cmd(more);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;

        #[test]
        fn worker_emits_ready_false_on_owner_lost_adapter_removed_and_fatal_disconnect() {
            let (_tx, rx) = mpsc::sync_channel::<BtHwCommand>(8);
            let stop = Arc::new(AtomicBool::new(false));
            let updates: Arc<Mutex<Vec<BtBackendUpdate>>> = Arc::new(Mutex::new(Vec::new()));
            let updates_cb = Arc::clone(&updates);
            let mut worker: DbusWorker<_, UnixDbusTransport> =
                DbusWorker::new("Mazda Greenlight".to_string(), false, rx, stop, move |u| {
                    updates_cb.lock().unwrap().push(u)
                });
            worker.apply_mgmt_cod = false;

            // Pre-bootstrap owner/adapter transitions must NOT spam redundant `Ready(false)`.
            worker.forward_events(vec![BluezDbusEvent::BluezOwnerChanged { online: false }]);
            worker.forward_events(vec![BluezDbusEvent::AdapterRemoved]);
            assert!(updates.lock().unwrap().is_empty());

            // Once bootstrapped, `BluezOwnerChanged { online: false }` MUST clear `bootstrapped`
            // and emit `Ready(false)`.
            worker.bootstrapped = true;
            worker.forward_events(vec![BluezDbusEvent::BluezOwnerChanged { online: false }]);
            assert!(!worker.bootstrapped);
            assert_eq!(
                *updates.lock().unwrap(),
                vec![BtBackendUpdate::Ready(false)]
            );
            updates.lock().unwrap().clear();

            // `AdapterRemoved` while bootstrapped MUST emit `Ready(false)`.
            worker.bootstrapped = true;
            worker.forward_events(vec![BluezDbusEvent::AdapterRemoved]);
            assert!(!worker.bootstrapped);
            assert_eq!(
                *updates.lock().unwrap(),
                vec![BtBackendUpdate::Ready(false)]
            );
            updates.lock().unwrap().clear();

            // Fatal transport error while bootstrapped MUST emit `Ready(false)`.
            worker.bootstrapped = true;
            worker.on_err("poll", DbusError::Disconnected);
            assert!(!worker.bootstrapped);
            assert_eq!(
                *updates.lock().unwrap(),
                vec![BtBackendUpdate::Ready(false)]
            );
        }

        #[test]
        fn worker_bootstrap_delivers_paired_devices_strictly_before_ready_true() {
            let (_tx, rx) = mpsc::sync_channel::<BtHwCommand>(8);
            let stop = Arc::new(AtomicBool::new(false));
            let updates: Arc<Mutex<Vec<BtBackendUpdate>>> = Arc::new(Mutex::new(Vec::new()));
            let updates_cb = Arc::clone(&updates);
            let mut worker =
                DbusWorker::new("Mazda Greenlight".to_string(), false, rx, stop, move |u| {
                    updates_cb.lock().unwrap().push(u)
                });
            worker.apply_mgmt_cod = false;
            worker.client = Some(crate::bluez_dbus::tests::mock_client_for_worker_test(
                &[("02:00:00:00:00:77", "Driver iPhone")],
                true,
            ));

            // While `org.bluez` has no owner (`bluetoothd` not up yet), bootstrap returns Ok(false)
            // and MUST NOT emit `Ready(true)`.
            let t0 = Instant::now();
            worker.try_bootstrap_connected(t0);
            assert!(!worker.bootstrapped);
            assert!(updates.lock().unwrap().is_empty());

            // Once `bluetoothd` claims `org.bluez`, bootstrap MUST emit `Devices([Driver iPhone])`
            // strictly BEFORE `Ready(true)` so `MzdCoreEngine` NEVER emits `bt_ready=true, devices=[]`!
            worker.client.as_mut().unwrap().transport_mut().bluez_absent = false;
            worker.next_bootstrap_at = t0;
            worker.try_bootstrap_connected(t0);
            assert!(worker.bootstrapped);

            let seq = updates.lock().unwrap().clone();
            let dev_idx = seq
                .iter()
                .position(|u| {
                    matches!(
                        u,
                        BtBackendUpdate::Devices(devs)
                            if devs.len() == 1 && devs[0].address == "02:00:00:00:00:77"
                    )
                })
                .expect("expected paired Devices snapshot during bootstrap");
            let ready_idx = seq
                .iter()
                .position(|u| matches!(u, BtBackendUpdate::Ready(true)))
                .expect("expected Ready(true) after bootstrap");
            assert!(
                dev_idx < ready_idx,
                "Devices must be emitted strictly before Ready(true): seq={seq:?}"
            );

            // Feed exact worker sequence into hardware-mode `MzdCoreEngine` and verify ZERO
            // intermediate `HalEvent::Bluetooth { bt_ready: true, devices: [] }` events!
            let mut eng = mzdd_core::engine::MzdCoreEngine::new(
                mzdd_core::engine::EngineConfig {
                    bt_adapter_name: "Mazda Greenlight".to_string(),
                    ..Default::default()
                },
                Arc::new(mzdd_core::reverse::DualSourceReverse::new()),
            );
            let mut saw_ready_with_phone = false;
            for (idx, upd) in seq.into_iter().enumerate() {
                let out = eng.on_bt_backend_update(upd, 1_000 + idx as u64);
                for ev in out.hal_events {
                    if let mzd_protocol::HalEvent::Bluetooth {
                        bt_ready, devices, ..
                    } = ev
                    {
                        if bt_ready {
                            assert_eq!(
                                devices.len(),
                                1,
                                "NEVER emit bt_ready=true with empty devices while phone is paired!"
                            );
                            saw_ready_with_phone = true;
                        }
                    }
                }
            }
            assert!(saw_ready_with_phone);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("mzd-bt-name-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn guest_toml_parser_extracts_guest_name_and_ignores_other_sections() {
        let toml = r#"
# comment
[other]
name = "Wrong Section"

[guest]
id = "greenlight"
name = "Greenlight OS" # inline comment
version = "2.0.0"

[runtime]
name = "Also Wrong"
"#;
        assert_eq!(
            parse_guest_toml_name(toml).as_deref(),
            Some("Greenlight OS")
        );
        assert_eq!(
            parse_guest_toml_name("[guest]\nname = 'Hello CMU'\n").as_deref(),
            Some("Hello CMU")
        );
        assert_eq!(parse_guest_toml_name("[runtime]\nmzdd = true\n"), None);
    }

    #[test]
    fn derive_bt_name_handles_greenlight_hello_cmu_semver_and_existing_mazda_prefix() {
        assert_eq!(
            derive_bt_name_from_os_name("Greenlight OS").as_deref(),
            Some("Mazda Greenlight")
        );
        assert_eq!(
            derive_bt_name_from_os_name("Greenlight OS 2.0.0").as_deref(),
            Some("Mazda Greenlight")
        );
        assert_eq!(
            derive_bt_name_from_os_name("Greenlight 2.0.0").as_deref(),
            Some("Mazda Greenlight")
        );
        assert_eq!(
            derive_bt_name_from_os_name("Hello CMU").as_deref(),
            Some("Mazda Hello CMU")
        );
        assert_eq!(
            derive_bt_name_from_os_name("Hello CMU v0.1.0-rc1").as_deref(),
            Some("Mazda Hello CMU")
        );
        assert_eq!(
            derive_bt_name_from_os_name("Mazda OpenDash 1.2.3").as_deref(),
            Some("Mazda OpenDash")
        );
        assert_eq!(derive_bt_name_from_os_name("Mazda"), None);
    }

    #[test]
    fn bt_adapter_name_resolution_priority_symlink_rejection_and_fallback() {
        let dir = unique_tmp_dir("prio");
        let bt_file = dir.join("bt-name");
        let os_file = dir.join("os-name");
        let guest_toml = dir.join("guest.toml");
        let missing = dir.join("missing");

        // Fallback when nothing is present: "Mazda Connect" (NEVER "Mazda mzd-kit").
        assert_eq!(
            resolve_bt_adapter_name_from_sources(None, None, &missing, None, &missing, &missing),
            "Mazda Connect"
        );

        // 3c. /etc/mzd/guest.toml `[guest] name` -> "Mazda Greenlight"
        fs::write(
            &guest_toml,
            "[guest]\nid = \"greenlight\"\nname = \"Greenlight OS\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_bt_adapter_name_from_sources(None, None, &missing, None, &missing, &guest_toml),
            "Mazda Greenlight"
        );

        // 3b. /etc/mzd/os-name overrides guest.toml
        fs::write(&os_file, "Hello CMU 0.1.0\n").unwrap();
        assert_eq!(
            resolve_bt_adapter_name_from_sources(None, None, &missing, None, &os_file, &guest_toml),
            "Mazda Hello CMU"
        );

        // 2. /etc/mzd/bt-name overrides OS name (when regular non-symlink)
        fs::write(&bt_file, "My Custom Roadster\n").unwrap();
        assert_eq!(
            resolve_bt_adapter_name_from_sources(None, None, &bt_file, None, &os_file, &guest_toml),
            "My Custom Roadster"
        );

        // Symlink at /etc/mzd/bt-name MUST be rejected and fall through to OS name!
        #[cfg(unix)]
        {
            let link_bt = dir.join("bt-name-link");
            std::os::unix::fs::symlink(&bt_file, &link_bt).unwrap();
            assert_eq!(
                resolve_bt_adapter_name_from_sources(
                    None,
                    None,
                    &link_bt,
                    None,
                    &os_file,
                    &guest_toml
                ),
                "Mazda Hello CMU"
            );
        }

        // 1b. MZD_BT_NAME overrides /etc/mzd/bt-name
        assert_eq!(
            resolve_bt_adapter_name_from_sources(
                None,
                Some("Env Mazda"),
                &bt_file,
                None,
                &os_file,
                &guest_toml
            ),
            "Env Mazda"
        );

        // 1a. CLI --bt-name overrides everything
        assert_eq!(
            resolve_bt_adapter_name_from_sources(
                Some("CLI Mazda"),
                Some("Env Mazda"),
                &bt_file,
                None,
                &os_file,
                &guest_toml
            ),
            "CLI Mazda"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_bt_adapter_name_writes_atomically_0644_and_rejects_symlinks() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("mzd-bt-export-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let target = dir.join("bt-name");
        export_bt_adapter_name_atomic(&target, "  Mazda   Greenlight\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "Mazda Greenlight\n");
        let mode = fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // Clean overwrite of an existing regular file
        export_bt_adapter_name_atomic(&target, "Mazda Hello CMU").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "Mazda Hello CMU\n");

        // Reject symlinked target fail-closed
        let decoy = dir.join("decoy");
        fs::write(&decoy, "do-not-touch\n").unwrap();
        let link_target = dir.join("bt-name-link");
        std::os::unix::fs::symlink(&decoy, &link_target).unwrap();
        assert!(export_bt_adapter_name_atomic(&link_target, "Mazda Bad").is_err());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "do-not-touch\n");

        // Reject symlinked parent directory fail-closed
        let real_sub = dir.join("real-sub");
        fs::create_dir_all(&real_sub).unwrap();
        let link_dir = dir.join("link-sub");
        std::os::unix::fs::symlink(&real_sub, &link_dir).unwrap();
        assert!(export_bt_adapter_name_atomic(&link_dir.join("bt-name"), "Mazda Bad").is_err());

        // Reject blank name
        assert!(export_bt_adapter_name_atomic(&target, "   \r\n").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
