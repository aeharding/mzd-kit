// SPDX-License-Identifier: GPL-3.0-or-later
//! `greenlight-persist` CLI — Removable SD/USB Persistent State & Key Vault Tool.
//!
//! Subcommands:
//!   status           Show detected storage mode (Removable vs InMemory), settings & vaults (zero writes)
//!   restore          Restore BlueZ & CarPlay/HomeKit key vaults into volatile runtime dirs (zero SD writes)
//!   sync             Atomically sync changed BlueZ & CarPlay/HomeKit vaults to removable storage
//!   quiesce          Flush dirty vaults + syncfs + MS_REMOUNT|MS_RDONLY for 0.41 s ACC-OFF cut
//!   wifi-psk         Ensure/persist a per-car CSPRNG CarPlay Wi-Fi WPA2-PSK passphrase (`0600`)
//!   settings show    Print current validated UserSettings JSON (zero writes)
//!   settings reset   Reset UserSettings to clean defaults and persist atomically

use mzd_persist::{
    AccessMode, Boot1Policy, Boot1Store, DEFAULT_ACC_OFF_QUIESCE_BUDGET, DEFAULT_BLUEZ_RUNTIME_DIR,
    DEFAULT_CARPLAY_RUNTIME_DIR, DEFAULT_GUEST_RUNTIME_ROOT, DEFAULT_LIVE_USB_MOUNT,
    DEFAULT_MESA_BUILD_ID, DEFAULT_MESA_SHADER_CACHE_DIR, DEFAULT_USB_FAT32_LOCK_FILE,
    DEFAULT_USB_LOCK_TIMEOUT, DiscoveryConfig, LiveUsbBurstRequest, LiveUsbError, LiveUsbPolicy,
    LiveUsbStore, PersistConfig, PersistManager, StorageMode, StoragePolicy, UsbFat32Lock,
    VaultBinding, VaultRestoreOutcome, VaultSyncOutcome, atomic_write_file,
    generate_wpa2_passphrase, native_storage_platform, validate_wpa2_passphrase, zeroize_string,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("mzd-persist {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let code = match args[0].as_str() {
        "status" => cmd_status(&args[1..]),
        "restore" => cmd_restore(&args[1..]),
        "sync" => cmd_sync(&args[1..]),
        "quiesce" => cmd_quiesce(&args[1..]),
        "wifi-psk" => cmd_wifi_psk(&args[1..]),
        "settings" => cmd_settings(&args[1..]),
        "usb-lock" => cmd_usb_lock(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`\n");
            print_usage();
            1
        }
    };
    ExitCode::from(code as u8)
}

fn print_usage() {
    println!(
        "\
mzd-persist {} — Crash-Safe Removable SD/USB, Boot1 & Guest Persistence (Zero SPI-NOR Writes)

USAGE:
  mzd-persist status   [OPTIONS]
  mzd-persist restore  [OPTIONS]
  mzd-persist sync     [OPTIONS]
  mzd-persist quiesce  [OPTIONS] [--budget-ms <MS>]
  mzd-persist wifi-psk [OPTIONS] [--out <FILE>]
  mzd-persist settings show|reset [OPTIONS]
  mzd-persist usb-lock [--lock-file <FILE>] [--timeout-ms <MS>] -- <CMD> [ARGS...]

OPTIONS:
  --data-dir <DIR>       Explicit data directory (validated removable unless --explicit-dir)
  --explicit-dir         Allow non-removable/desktop directory (for dev/sim/tests)
  --bluez-dir <DIR>      Live BlueZ runtime dir (default: {DEFAULT_BLUEZ_RUNTIME_DIR})
  --carplay-dir <DIR>    Live CarPlay/HomeKit key dir (default: {DEFAULT_CARPLAY_RUNTIME_DIR})
  --guest-id <ID>        Persist/restore guest app state at <guest-root>/<ID>/ (repeatable)
  --guest-root <DIR>     Guest state root dir (default: {DEFAULT_GUEST_RUNTIME_ROOT})
  --budget-ms <MS>       ACC-OFF quiesce flush budget in ms (default: 250; power cut at 410 ms)
  --out <FILE>           (wifi-psk) Atomically write 0600 passphrase file instead of stdout
  --boot1 <DEV>          Raw /dev/mmcblk0boot1 A/B store (strict HardwareBoot1Only guard)
  --boot1-image <FILE>   Explicit boot1 image file (tests/offline inspection only)
  --live-usb <DEV>       On-demand FAT32 Live-USB block device (e.g. /dev/sda1; strict USB guard)
  --live-usb-dir <DIR>   Explicit mock Live-USB root directory (tests/offline inspection only)
  --live-usb-mount <DIR> Transient Live-USB mountpoint (default: {DEFAULT_LIVE_USB_MOUNT})
  --usb-lock-file <FILE> Shared FAT32 flock file (default: {DEFAULT_USB_FAT32_LOCK_FILE})
  --shader-dir <DIR>     Mesa shader cache dir (default: {DEFAULT_MESA_SHADER_CACHE_DIR})
  --wifi-psk-out <FILE>  (restore) Write restored 0600 Wi-Fi PSK to FILE
  --timezone-out <FILE>  (restore) Write restored POSIX timezone to FILE
  --last-bt-mac-out <F>  (live-usb restore) Write restored last-paired BT MAC to FILE
  --build-id <STR>       Mesa build ID for GLM1 cache validation (default: {DEFAULT_MESA_BUILD_ID})

ENVIRONMENT:
  MZD_DATA_DIR           Default for --data-dir if set (fallback: GREENLIGHT_DATA_DIR)",
        env!("CARGO_PKG_VERSION")
    );
}

struct CommonOpts {
    cfg: PersistConfig,
    budget: Duration,
    out_file: Option<PathBuf>,
    boot1_target: Option<(PathBuf, Boot1Policy)>,
    live_usb_target: Option<(PathBuf, LiveUsbPolicy)>,
    live_usb_mount: PathBuf,
    usb_lock_file: PathBuf,
    shader_dir: Option<PathBuf>,
    wifi_psk_out: Option<PathBuf>,
    timezone_out: Option<PathBuf>,
    last_bt_mac_out: Option<PathBuf>,
    mesa_build_id: String,
    bluez_dir: PathBuf,
    carplay_dir: PathBuf,
    guest_vaults: Vec<VaultBinding>,
}

fn parse_common(
    args: &[String],
    allow_budget: bool,
    allow_out: bool,
    access_mode: AccessMode,
) -> Result<CommonOpts, String> {
    let mut data_dir = std::env::var("MZD_DATA_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("GREENLIGHT_DATA_DIR")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .map(PathBuf::from);
    let mut explicit_dir = false;
    let mut bluez_dir = PathBuf::from(DEFAULT_BLUEZ_RUNTIME_DIR);
    let mut carplay_dir = PathBuf::from(DEFAULT_CARPLAY_RUNTIME_DIR);
    let mut guest_root = PathBuf::from(DEFAULT_GUEST_RUNTIME_ROOT);
    let mut guest_ids: Vec<String> = Vec::new();
    let mut budget = DEFAULT_ACC_OFF_QUIESCE_BUDGET;
    let mut out_file = None;
    let mut boot1_target: Option<(PathBuf, Boot1Policy)> = None;
    let mut live_usb_target: Option<(PathBuf, LiveUsbPolicy)> = None;
    let mut live_usb_mount = PathBuf::from(DEFAULT_LIVE_USB_MOUNT);
    let mut usb_lock_file = PathBuf::from(DEFAULT_USB_FAT32_LOCK_FILE);
    let mut shader_dir: Option<PathBuf> = None;
    let mut wifi_psk_out: Option<PathBuf> = None;
    let mut timezone_out: Option<PathBuf> = None;
    let mut last_bt_mac_out: Option<PathBuf> = None;
    let mut mesa_build_id = DEFAULT_MESA_BUILD_ID.to_string();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--data-dir" => data_dir = Some(PathBuf::from(next_val(args, &mut i, "--data-dir")?)),
            "--explicit-dir" => explicit_dir = true,
            "--bluez-dir" => bluez_dir = PathBuf::from(next_val(args, &mut i, "--bluez-dir")?),
            "--carplay-dir" => {
                carplay_dir = PathBuf::from(next_val(args, &mut i, "--carplay-dir")?)
            }
            "--guest-id" => {
                guest_ids.push(next_val(args, &mut i, "--guest-id")?);
            }
            "--guest-root" => {
                guest_root = PathBuf::from(next_val(args, &mut i, "--guest-root")?);
            }
            "--boot1" => {
                let dev = PathBuf::from(next_val(args, &mut i, "--boot1")?);
                boot1_target = Some((dev, Boot1Policy::HardwareBoot1Only));
            }
            "--boot1-image" => {
                let img = PathBuf::from(next_val(args, &mut i, "--boot1-image")?);
                boot1_target = Some((img, Boot1Policy::ExplicitImageFile));
            }
            "--live-usb" => {
                let dev = PathBuf::from(next_val(args, &mut i, "--live-usb")?);
                live_usb_target = Some((dev, LiveUsbPolicy::HardwareLiveUsbOnly));
            }
            "--live-usb-dir" => {
                let dir = PathBuf::from(next_val(args, &mut i, "--live-usb-dir")?);
                live_usb_target = Some((dir, LiveUsbPolicy::ExplicitRootDir));
            }
            "--live-usb-mount" => {
                live_usb_mount = PathBuf::from(next_val(args, &mut i, "--live-usb-mount")?);
            }
            "--usb-lock-file" => {
                usb_lock_file = PathBuf::from(next_val(args, &mut i, "--usb-lock-file")?);
            }
            "--shader-dir" => {
                shader_dir = Some(PathBuf::from(next_val(args, &mut i, "--shader-dir")?));
            }
            "--wifi-psk-out" => {
                wifi_psk_out = Some(PathBuf::from(next_val(args, &mut i, "--wifi-psk-out")?));
            }
            "--timezone-out" => {
                timezone_out = Some(PathBuf::from(next_val(args, &mut i, "--timezone-out")?));
            }
            "--last-bt-mac-out" => {
                last_bt_mac_out = Some(PathBuf::from(next_val(args, &mut i, "--last-bt-mac-out")?));
            }
            "--build-id" => {
                mesa_build_id = next_val(args, &mut i, "--build-id")?;
            }
            "--budget-ms" if allow_budget => {
                let raw = next_val(args, &mut i, "--budget-ms")?;
                let ms: u64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --budget-ms `{raw}`"))?;
                budget = Duration::from_millis(ms);
            }
            "--out" if allow_out => {
                out_file = Some(PathBuf::from(next_val(args, &mut i, "--out")?));
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    let policy = if explicit_dir {
        StoragePolicy::ExplicitDirectory
    } else {
        StoragePolicy::RemovableOnly
    };

    let mut guest_vaults = Vec::with_capacity(guest_ids.len());
    for gid in &guest_ids {
        let binding = VaultBinding::guest(gid, &guest_root)
            .map_err(|e| format!("invalid --guest-id `{gid}`: {e}"))?;
        guest_vaults.push(binding);
    }
    let mut vaults = vec![
        VaultBinding::bluez(bluez_dir.clone()),
        VaultBinding::carplay_homekit(carplay_dir.clone()),
    ];
    vaults.extend(guest_vaults.iter().cloned());

    let cfg = PersistConfig {
        discovery: DiscoveryConfig {
            policy,
            access_mode,
            explicit_dir: data_dir,
            ..DiscoveryConfig::default()
        },
        vaults,
    };

    Ok(CommonOpts {
        cfg,
        budget,
        out_file,
        boot1_target,
        live_usb_target,
        live_usb_mount,
        usb_lock_file,
        shader_dir,
        wifi_psk_out,
        timezone_out,
        last_bt_mac_out,
        mesa_build_id,
        bluez_dir,
        carplay_dir,
        guest_vaults,
    })
}

fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn cmd_status(args: &[String]) -> i32 {
    let opts = match parse_common(args, false, false, AccessMode::ReadOnly) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Some((path, policy)) = opts.boot1_target {
        let store = match Boot1Store::open(path, policy) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("BOOT1_STATUS_FAIL: {e}");
                return 1;
            }
        };
        let ctrl = match store.load_control() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("BOOT1_STATUS_FAIL: {e}");
                return 1;
            }
        };
        let vault = match store.load_vault() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("BOOT1_STATUS_FAIL: {e}");
                return 1;
            }
        };
        println!("STORAGE_MODE: InternalPersistent (mmcblk0boot1)");
        println!("  device:          {}", store.path().display());
        println!("  device_bytes:    {}", store.device_bytes());
        println!("  shader_capacity: {}", store.shader_capacity());
        println!(
            "  control:         initialized={} slot={:?} seq={} flags=0x{:08x}",
            ctrl.initialized, ctrl.active_slot, ctrl.block.seq, ctrl.block.flags
        );
        println!(
            "  vault:           slot={:?} seq={} recovered={} wifi_psk={} controllers={}",
            vault.active_slot,
            vault.seq,
            vault.recovered_from_fallback,
            vault.bundle.wifi_psk.is_some(),
            vault.bundle.pairings.controllers.len()
        );
        return 0;
    }
    if let Some((target, policy)) = opts.live_usb_target {
        let store =
            match LiveUsbStore::open(target, opts.live_usb_mount, opts.usb_lock_file, policy) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("LIVE_USB_STATUS_FAIL: {e}");
                    return 1;
                }
            };
        let mut platform = native_storage_platform();
        match store.load_state_ro(platform.as_mut()) {
            Ok(st) => {
                println!("STORAGE_MODE: LiveUsbPersistent (on-demand FAT32)");
                println!("  target:         {}", store.target().display());
                println!("  mount_point:    {}", store.mount_point().display());
                println!("  vault_cache:    {}", st.has_vault_cache);
                println!("  wifi_psk:       {}", st.wifi_psk.is_some());
                println!(
                    "SETTINGS: gen={} status={:?} presets={}",
                    st.settings_gen,
                    st.settings_status,
                    st.settings.tuner.presets.len()
                );
                println!(
                    "CARPLAY_PAIRINGS: gen={} status={:?} controllers={}",
                    st.pairings_gen,
                    st.pairings_status,
                    st.pairings.controllers.len()
                );
                return 0;
            }
            Err(e) => {
                eprintln!("LIVE_USB_STATUS_FAIL: {e}");
                return 1;
            }
        }
    }
    let mgr = PersistManager::open(opts.cfg, native_storage_platform());
    match mgr.storage_mode() {
        StorageMode::Persistent {
            data_dir,
            mount_point,
            backing_device,
            fstype,
            read_only,
            ..
        } => {
            println!("STORAGE_MODE: Persistent");
            println!("  data_dir:       {}", data_dir.display());
            println!(
                "  mount_point:    {}",
                mount_point
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string())
            );
            println!(
                "  backing_device: {}",
                backing_device.as_deref().unwrap_or("<unknown>")
            );
            println!(
                "  fstype:         {}",
                fstype.as_deref().unwrap_or("<unknown>")
            );
            println!("  read_only:      {read_only}");
        }
        StorageMode::InMemory { reason } => {
            println!("STORAGE_MODE: InMemory ({reason})");
        }
    }
    println!(
        "SETTINGS: gen={} status={:?} presets={} night_auto_off={:?} home_mode={:?}",
        mgr.settings_generation(),
        mgr.settings_load_status(),
        mgr.settings().tuner.presets.len(),
        mgr.settings().display.auto_screen_off,
        mgr.settings().commander.home_button_mode
    );
    println!(
        "CARPLAY_PAIRINGS: gen={} status={:?} controllers={}",
        mgr.pairings_generation(),
        mgr.pairings_load_status(),
        mgr.carplay_pairings().controllers.len()
    );
    0
}

fn cmd_restore(args: &[String]) -> i32 {
    let opts = match parse_common(args, false, false, AccessMode::ReadOnly) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Some((path, policy)) = opts.boot1_target {
        let store = match Boot1Store::open(path, policy) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("BOOT1_RESTORE_FAIL: {e}");
                return 1;
            }
        };
        let shader_dir = opts
            .shader_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_MESA_SHADER_CACHE_DIR));
        match store.restore_runtime(
            Some(&opts.bluez_dir),
            Some(&opts.carplay_dir),
            opts.wifi_psk_out.as_deref(),
            opts.timezone_out.as_deref(),
            Some(&shader_dir),
            &opts.mesa_build_id,
        ) {
            Ok(rep) => {
                println!(
                    "BOOT1_RESTORE_OK: bytes={} slot={:?} seq={} recovered={} flags=0x{:08x} bluez={} carplay={} wifi_psk={} tz={} shaders={:?}",
                    rep.device_bytes,
                    rep.vault_slot,
                    rep.vault_seq,
                    rep.vault_recovered_from_fallback,
                    rep.control_flags,
                    rep.bluez_files_restored,
                    rep.carplay_files_restored,
                    rep.wifi_psk_restored,
                    rep.timezone_restored.as_deref().unwrap_or("none"),
                    rep.shader_cache
                );
                return 0;
            }
            Err(e) => {
                eprintln!("BOOT1_RESTORE_FAIL: {e}");
                return 1;
            }
        }
    }
    if let Some((target, policy)) = opts.live_usb_target {
        let store =
            match LiveUsbStore::open(target, opts.live_usb_mount, opts.usb_lock_file, policy) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("LIVE_USB_RESTORE_FAIL: {e}");
                    return 1;
                }
            };
        let mut platform = native_storage_platform();
        let mut vaults = vec![
            VaultBinding::bluez(opts.bluez_dir),
            VaultBinding::carplay_homekit(opts.carplay_dir),
        ];
        vaults.extend(opts.guest_vaults);
        let shader_dir = opts
            .shader_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_MESA_SHADER_CACHE_DIR));
        match store.restore_runtime_ro(
            platform.as_mut(),
            &vaults,
            opts.wifi_psk_out.as_deref(),
            opts.timezone_out.as_deref(),
            opts.last_bt_mac_out.as_deref(),
            Some((&shader_dir, &opts.mesa_build_id)),
        ) {
            Ok(rep) => {
                for o in &rep.vault_outcomes {
                    match o {
                        VaultRestoreOutcome::Restored {
                            vault,
                            file_count,
                            raw_bytes,
                            recovered_from_backup,
                        } => println!(
                            "RESTORE_OK [{vault}]: files={file_count} bytes={raw_bytes} recovered_from_backup={recovered_from_backup}"
                        ),
                        VaultRestoreOutcome::NoPersistedVault { vault } => {
                            println!("RESTORE_SKIP [{vault}]: no persisted vault yet")
                        }
                    }
                }
                println!(
                    "LIVE_USB_RESTORE_OK: target={} wifi_psk={} tz={} last_bt_mac={} vault_fallback={} shaders={:?}",
                    store.target().display(),
                    rep.wifi_psk_restored,
                    rep.timezone_restored.as_deref().unwrap_or("none"),
                    rep.last_bt_mac_restored.as_deref().unwrap_or("none"),
                    rep.used_vault_cache_fallback,
                    rep.shader_cache
                );
                return 0;
            }
            Err(e) => {
                eprintln!("LIVE_USB_RESTORE_FAIL: {e}");
                return 1;
            }
        }
    }
    let mgr = PersistManager::open(opts.cfg, native_storage_platform());
    match mgr.restore_all_vaults() {
        Ok(outcomes) => {
            for o in outcomes {
                match o {
                    VaultRestoreOutcome::Restored {
                        vault,
                        file_count,
                        raw_bytes,
                        recovered_from_backup,
                    } => println!(
                        "RESTORE_OK [{vault}]: files={file_count} bytes={raw_bytes} recovered_from_backup={recovered_from_backup}"
                    ),
                    VaultRestoreOutcome::NoPersistedVault { vault } => {
                        println!("RESTORE_SKIP [{vault}]: no persisted vault yet")
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("RESTORE_FAIL: {e}");
            1
        }
    }
}

fn cmd_sync(args: &[String]) -> i32 {
    let opts = match parse_common(args, false, false, AccessMode::ReadWrite) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Some((path, policy)) = opts.boot1_target {
        let store = match Boot1Store::open(path, policy) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("BOOT1_SYNC_FAIL: {e}");
                return 1;
            }
        };
        let (slot, seq) =
            match store.sync_runtime_vaults(Some(&opts.bluez_dir), Some(&opts.carplay_dir), None) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("BOOT1_SYNC_FAIL: {e}");
                    return 1;
                }
            };
        let shader_out = if let Some(ref sdir) = opts.shader_dir {
            match store.save_shader_cache(sdir, &opts.mesa_build_id) {
                Ok(v) => Some(v),
                Err(e) => {
                    eprintln!("BOOT1_SHADER_SYNC_WARN: {e}");
                    None
                }
            }
        } else {
            None
        };
        println!("BOOT1_SYNC_OK: slot={slot:?} seq={seq} shaders={shader_out:?}");
        return 0;
    }
    if let Some((target, policy)) = opts.live_usb_target {
        let store =
            match LiveUsbStore::open(target, opts.live_usb_mount, opts.usb_lock_file, policy) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("LIVE_USB_SYNC_FAIL: {e}");
                    return 1;
                }
            };
        let mut platform = native_storage_platform();
        let mut vaults_to_sync = vec![
            VaultBinding::bluez(opts.bluez_dir),
            VaultBinding::carplay_homekit(opts.carplay_dir),
        ];
        vaults_to_sync.extend(opts.guest_vaults);
        let req = LiveUsbBurstRequest {
            vaults_to_sync,
            shader_cache: opts.shader_dir.map(|d| (d, opts.mesa_build_id)),
            ..LiveUsbBurstRequest::default()
        };
        match store.commit_burst_rw(platform.as_mut(), &req) {
            Ok(out) => {
                println!(
                    "LIVE_USB_SYNC_OK: vaults={} vault_cache={:?} shaders={:?}",
                    out.synced_vaults.len(),
                    out.vault_cache,
                    out.shader_cache
                );
                return 0;
            }
            Err(e) => {
                eprintln!("LIVE_USB_SYNC_FAIL: {e}");
                return 1;
            }
        }
    }
    let mgr = PersistManager::open(opts.cfg, native_storage_platform());
    if !mgr.storage_mode().is_persistent() {
        println!("SYNC_SKIP: storage is InMemory (no removable partition mounted)");
        return 0;
    }
    match mgr.sync_all_vaults() {
        Ok(outcomes) => {
            for o in outcomes {
                match o {
                    VaultSyncOutcome::Synced {
                        vault,
                        file_count,
                        raw_bytes,
                        generation,
                    } => println!(
                        "SYNC_OK [{vault}]: files={file_count} bytes={raw_bytes} gen={generation}"
                    ),
                    VaultSyncOutcome::Unchanged { vault, file_count } => {
                        println!("SYNC_UNCHANGED [{vault}]: files={file_count}")
                    }
                    VaultSyncOutcome::RuntimeEmpty { vault } => {
                        println!("SYNC_EMPTY [{vault}]: runtime directory empty")
                    }
                    VaultSyncOutcome::Cleared { vault, generation } => {
                        println!("SYNC_CLEARED [{vault}]: gen={generation}")
                    }
                }
            }
            0
        }
        Err(e) => {
            eprintln!("SYNC_FAIL: {e}");
            1
        }
    }
}

fn cmd_quiesce(args: &[String]) -> i32 {
    // P0-4: Start ACC-OFF timer immediately at entry, skip write-probe & JSON load!
    let started = Instant::now();
    let opts = match parse_common(args, true, false, AccessMode::QuiesceFast) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let rep = PersistManager::quiesce_mounted_only(
        opts.cfg,
        native_storage_platform(),
        started,
        opts.budget,
    );
    println!(
        "QUIESCE_DONE: elapsed_ms={} within_410ms={} persistent={} synced_fs={} remounted_ro={} synced_vaults={}",
        rep.elapsed.as_millis(),
        rep.within_power_cut_window,
        rep.storage_was_persistent,
        rep.filesystem_synced,
        rep.remounted_read_only,
        rep.synced_vaults.len()
    );
    for w in &rep.warnings {
        eprintln!("QUIESCE_WARN: {w}");
    }
    if rep.storage_was_persistent
        && !rep.filesystem_synced
        && !(rep.remounted_read_only && rep.warnings.is_empty())
    {
        1
    } else {
        0
    }
}

fn write_or_print_wifi_psk(mut psk: String, out_file: Option<PathBuf>, ok_meta: &str) -> i32 {
    if let Some(out_path) = out_file {
        let Some(fname) = out_path.file_name().and_then(|s| s.to_str()) else {
            zeroize_string(&mut psk);
            eprintln!("WIFI_PSK_FAIL: invalid --out path {}", out_path.display());
            return 1;
        };
        let parent = out_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        if let Err(e) = std::fs::create_dir_all(parent) {
            zeroize_string(&mut psk);
            eprintln!("WIFI_PSK_FAIL: mkdir {} failed: {e}", parent.display());
            return 1;
        }
        let res = atomic_write_file(parent, fname, psk.as_bytes(), 0o600);
        zeroize_string(&mut psk);
        if let Err(e) = res {
            eprintln!("WIFI_PSK_FAIL: write {} failed: {e}", out_path.display());
            return 1;
        }
        println!("WIFI_PSK_OK: {ok_meta} out={}", out_path.display());
    } else {
        println!("{psk}");
        zeroize_string(&mut psk);
    }
    0
}

fn cmd_wifi_psk(args: &[String]) -> i32 {
    let opts = match parse_common(args, false, true, AccessMode::ReadWrite) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    if let Some((path, policy)) = opts.boot1_target {
        let store = match Boot1Store::open(path, policy) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("WIFI_PSK_FAIL: {e}");
                return 1;
            }
        };
        let mut loaded = match store.load_vault() {
            Ok(v) => v,
            Err(e) => {
                eprintln!("WIFI_PSK_FAIL: {e}");
                return 1;
            }
        };
        let (psk, persisted) = if let Some(existing) = loaded
            .bundle
            .wifi_psk
            .take()
            .filter(|p| validate_wpa2_passphrase(p).is_ok())
        {
            (existing, true)
        } else {
            let fresh = match generate_wpa2_passphrase() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("WIFI_PSK_FAIL: csprng failed: {e}");
                    return 1;
                }
            };
            loaded.bundle.wifi_psk = Some(fresh.clone());
            let saved = store.save_vault(&loaded.bundle, loaded.flags).is_ok();
            (fresh, saved)
        };
        return write_or_print_wifi_psk(
            psk,
            opts.out_file,
            &format!("persistent={persisted} backend=boot1"),
        );
    }
    if let Some((target, policy)) = opts.live_usb_target {
        let store =
            match LiveUsbStore::open(target, opts.live_usb_mount, opts.usb_lock_file, policy) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("WIFI_PSK_FAIL: {e}");
                    return 1;
                }
            };
        let mut platform = native_storage_platform();
        let (psk, generated) = match store.ensure_wifi_psk(platform.as_mut()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("WIFI_PSK_FAIL: {e}");
                return 1;
            }
        };
        return write_or_print_wifi_psk(
            psk,
            opts.out_file,
            &format!("persistent=true backend=live-usb generated={generated}"),
        );
    }
    let mut mgr = PersistManager::open(opts.cfg.clone(), native_storage_platform());
    // If RW discovery fell back to InMemory (e.g. write-protected removable media mounted RO),
    // check RO storage for an already-persisted per-car passphrase before generating ephemeral.
    if !mgr.storage_mode().is_persistent() {
        let mut ro_cfg = opts.cfg;
        ro_cfg.discovery.access_mode = AccessMode::ReadOnly;
        let ro_mgr = PersistManager::open(ro_cfg, native_storage_platform());
        if ro_mgr.storage_mode().is_persistent() {
            mgr = ro_mgr;
        }
    }
    let (psk, outcome) = match mgr.ensure_carplay_wifi_passphrase() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("WIFI_PSK_FAIL: {e}");
            return 1;
        }
    };
    write_or_print_wifi_psk(
        psk,
        opts.out_file,
        &format!(
            "persistent={} outcome={outcome:?}",
            mgr.storage_mode().is_persistent()
        ),
    )
}

fn cmd_settings(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("error: `settings` requires subcommand `show` or `reset`");
        return 1;
    };
    let access_mode = match action {
        "show" => AccessMode::ReadOnly,
        "reset" => AccessMode::ReadWrite,
        other => {
            eprintln!("error: unknown settings action `{other}` (use `show` or `reset`)");
            return 1;
        }
    };
    let opts = match parse_common(&args[1..], false, false, access_mode) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let mut mgr = PersistManager::open(opts.cfg, native_storage_platform());
    match action {
        "show" => match serde_json::to_string_pretty(mgr.settings()) {
            Ok(json) => {
                println!("{json}");
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        "reset" => match mgr.reset_settings() {
            Ok(out) => {
                println!("SETTINGS_RESET_OK: {out:?}");
                0
            }
            Err(e) => {
                eprintln!("SETTINGS_RESET_FAIL: {e}");
                1
            }
        },
        _ => unreachable!(),
    }
}

fn cmd_usb_lock(args: &[String]) -> i32 {
    let mut lock_file = PathBuf::from(DEFAULT_USB_FAT32_LOCK_FILE);
    let mut timeout = DEFAULT_USB_LOCK_TIMEOUT;
    let mut i = 0;
    let mut cmd_start: Option<usize> = None;

    while i < args.len() {
        match args[i].as_str() {
            "--lock-file" => match next_val(args, &mut i, "--lock-file") {
                Ok(v) => lock_file = PathBuf::from(v),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--timeout-ms" => match next_val(args, &mut i, "--timeout-ms") {
                Ok(raw) => match raw.parse::<u64>() {
                    Ok(ms) => timeout = Duration::from_millis(ms),
                    Err(_) => {
                        eprintln!("error: invalid --timeout-ms `{raw}`");
                        return 2;
                    }
                },
                Err(e) => {
                    eprintln!("error: {e}");
                    return 2;
                }
            },
            "--" => {
                cmd_start = Some(i + 1);
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown argument `{other}`");
                return 2;
            }
            _ => {
                cmd_start = Some(i);
                break;
            }
        }
        i += 1;
    }

    let Some(start) = cmd_start.filter(|&idx| idx < args.len()) else {
        eprintln!("error: usb-lock requires a command after `--`");
        return 2;
    };

    let _guard = match UsbFat32Lock::acquire(&lock_file, timeout) {
        Ok(g) => g,
        Err(LiveUsbError::LockTimeout { .. }) => {
            eprintln!(
                "USB_LOCK_TIMEOUT: busy ({}, {} ms)",
                lock_file.display(),
                timeout.as_millis()
            );
            return 75;
        }
        Err(e) => {
            eprintln!("USB_LOCK_FAIL: {e}");
            return 1;
        }
    };

    match std::process::Command::new(&args[start])
        .args(&args[start + 1..])
        .status()
    {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("USB_LOCK_EXEC_FAIL ({}): {e}", args[start]);
            127
        }
    }
}
