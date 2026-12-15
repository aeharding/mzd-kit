// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-carrier` CLI — Generic Zero-Brick OS-Agnostic SD-Card Chainloader (schema v1).
//!
//! Subcommands:
//!   verify   - Validate `cmu-boot.toml` and stream-verify SHA-256 of all payloads
//!   dry-run  - Run full preflight (manifest + interlocks + state + SHA-256) with zero writes
//!   boot     - Execute the chainload contract (interlocks -> verify -> decrement+fsync -> quiesce -> kexec)
//!   settle    - Reset anti-bootloop attempt counter once the booted OS is healthy
//!   skip-once - Arm one-shot skip_next_boot=true to reboot once into stock Mazda (#29)
//!   pack         - Pack a verified FAT32 `CMUBOOT` tree + `cmu-boot.toml` from build artifacts
//!   vault-pack   - Pack `<8 KiB` `GLV1` Wi-Fi/BlueZ/HomeKit/TZ RAM-handoff cache
//!   vault-unpack - Unpack + optional zero-scrub `GLV1` RAM vault from `0x37ff2000`
//!   bt-addr      - Native AF_BLUETOOTH MGMT BD_ADDR + radio config (replaces btmgmt)
//!   kexec-stock  - Pure-Rust Linux 7 -> Stock 3.0.35 kexec software undo (#46)

use mzd_carrier::bt_mgmt::{
    BdAddr, ControllerProbe, ControllerSettingsUpdate, DEFAULT_BT_TIMEOUT_MS, MAX_BT_TIMEOUT_MS,
    MGMT_SETTING_CONNECTABLE, MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED,
    apply_controller_settings, ensure_public_address, open_native_mgmt, wait_for_controller,
};
use mzd_carrier::flash_helper::{
    DEFAULT_OPTION_A2_BIN_PATH, DEFAULT_UPDATE_CMDLINE, FlashHelperAction, FlashHelperBuildInputs,
    MAX_OPTION_A2_BIN_BYTES, MAX_STAGE2_OVERLAY_BYTES, MAX_UPDATE_INITRAMFS_BYTES,
    MAX_UPDATE_KERNEL_BYTES, Stage2OverlayAction, Stage2OverlayBuildInputs,
    build_flash_helper_initrd, build_stage2_overlay_initrd, patch_cmdline_for_flash_helper,
    patch_cmdline_for_stage2_menu,
};
use mzd_carrier::kexec_stock::{
    DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE, MAX_STOCK_CMDLINE_BYTES,
    MAX_STOCK_INITRD_BYTES, MAX_STOCK_ZIMAGE_SOLO, StockKexecInputs, execute_stock_kexec,
    execute_stock_pid1_via_module, extract_stock_from_toob_image, native_kexec_transport,
    plan_stock_kexec, read_regular_bounded,
};
use mzd_carrier::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, EscapeHatch, KexecMode, SafetyPolicy,
};
use mzd_carrier::pack::{PackOptions, discover_artifacts_optional, pack_boot_dir};
use mzd_carrier::platform::{
    PlatformConfig, native_platform, read_vault_handoff_mem, trigger_imx6q_wdog1_warm_reset,
};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::stager::{
    GLKX_FLAG_IBC_COLD_GPIO, GLKX_FLAG_IBC_EMU, IbcEmuMode, MAX_STAGED_JUMP_MODULE_BYTES,
    module_supports_glk2_cached, module_supports_stock_pid1, prepare_stock_pid1_stage_payload,
};
use mzd_carrier::vault::{
    PHYS_VAULT, VaultBundle, VaultHandoffError, VaultPackSources, VaultPackWriteOutcome,
    VaultUnpackPaths, collect_vault_bundle, unpack_bundle_to_roots, write_vault_cache_guarded,
    zeroize_bytes,
};
use mzd_carrier::vip_keepalive::VipHeartbeatGuard;
use mzd_carrier::{
    BootOutcome, DryRunOutcome, dry_run, execute_boot, load_state, request_skip_once, settle_boot,
    verify_all_streaming,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("mzd-carrier {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let code = match args[0].as_str() {
        "verify" => cmd_verify(&args[1..]),
        "dry-run" => cmd_dry_run(&args[1..]),
        "boot" => cmd_boot(&args[1..]),
        "settle" => cmd_settle(&args[1..]),
        "skip-once" => cmd_skip_once(&args[1..]),
        "pack" => cmd_pack(&args[1..]),
        "vault-pack" => cmd_vault_pack(&args[1..]),
        "vault-unpack" => cmd_vault_unpack(&args[1..]),
        "bt-addr" => cmd_bt_addr(&args[1..]),
        "kexec-stock" => cmd_kexec_stock(&args[1..]),
        "wdog-reset" => cmd_wdog_reset(&args[1..]),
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
mzd-carrier {} — Zero-Brick OS-Agnostic SD-Card Chainloader (schema v1)

USAGE:
  mzd-carrier verify   [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier dry-run  [--boot-dir <DIR>] [--manifest <PATH>] [PLATFORM OPTIONS]
  mzd-carrier boot     [--boot-dir <DIR>] [--manifest <PATH>] [PLATFORM OPTIONS] [--module-params <STR>]
  mzd-carrier settle    [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier skip-once [--boot-dir <DIR>] [--manifest <PATH>]
  mzd-carrier pack      --out-dir <DIR> [--artifact-dir <DIR>] [PAYLOAD & POLICY OPTIONS]
  mzd-carrier vault-pack   --out <FILE> [--data-dir <DIR>] [--wifi-psk <FILE>] [--bluez-dir <DIR>] [--carplay-dir <DIR>] [--allow-empty]
  mzd-carrier vault-unpack [--phys 0x37ff2000] [--dev <PATH>] [--scrub] [--run-dir <DIR>] [--bluez-dir <DIR>] [--carplay-dir <DIR>]
  mzd-carrier bt-addr      [--index 0] [--timeout-ms 3000] [--info | [--set] <XX:XX:XX:XX:XX:XX>] [--power on|off] [--connectable on|off] [--fast-conn on|off]
  mzd-carrier kexec-stock  (--ffx00-image <FILE> | --zimage <FILE> [--initrd <FILE>]) [--cmdline <STR> | --cmdline-file <FILE>] [--zimage-sha256 <HEX>] [--initrd-sha256 <HEX>] [--mach-type 0x0efd] [--revision 0x63000] [--mem-size-mib 1024] [--via-kexec-module <oc_kexec_jump.ko>] [--flash-helper-action <uninstall|update> [--restore-erased-fill] [--scrub-boot1] [--os-name <STR>] [--kernel <FILE> --expected-kernel-sha256 <HEX> [--initramfs <FILE> --expected-initramfs-sha256 <HEX>]] [--option-a2-bin <FILE>] [--expected-stock-sha256 <HEX>] [--stock-cmdline <STR>]] [--dry-run | --load-only]
  mzd-carrier wdog-reset   (--confirm-wdog1-warm-reset | --dry-run) [--dev-mem <PATH>]

PLATFORM OPTIONS (dry-run / boot):
  --reverse-gpio <PATH>     Override sysfs Reverse GPIO path (default: /sys/class/gpio/Reverse/value)
  --reverse-active-high     Treat GPIO '1' as Reverse engaged (default: active-low, '0' = Reverse)
  --reverse-active-low      Treat GPIO '0' as Reverse engaged (Mazda Gen-1 default)
  --escape-flag <PATH>      Additional flag file path that triggers `hold-back` escape hatch
  --quiesce-mount <PATH>    Mountpoint to remount RO before kexec (default: /tmp/mnt/data_persist)
  --vault-file <PATH>       Optional pre-packed <8 KiB GLV1 vault cache (default: <boot-dir>/mzd-vault.bin)
  --vault-dir <DIR>         Optional persist directory to pack into <8 KiB GLV1 RAM vault before kexec
  --ibc-emu                 Gate 2A RAM emulation: emulate IBC 1.68.21 @ 0x10008000 + ATAGS + SCTLR
  --ibc-cold-gpio           Gate 2A: with --ibc-emu, also reset Stock-vs-IBC diff GPIOs before jump
  --extra-cmdline <STR>     Append extra bootargs token(s) to staged DTB /chosen/bootargs in RAM
  --no-bootloop-track       Skip cmu-boot.state anti-bootloop checks/writes (interactive user clicks only)

PACK OPTIONS:
  --out-dir <DIR>                 Destination FAT32 CMUBOOT directory (required)
  --artifact-dir <DIR>            Auto-discover oc_kexec*.ko, zImage*, *.dtb, initramfs*.cpio{{,.gz,.xz,.lz4,.zst}}
  --kexec-mode <auto|staged>      Kexec handoff mode (default: staged GLK2 cached)
  --kexec-module <PATH>           Explicit path to oc_kexec*.ko
  --kernel <PATH>                 Explicit path to zImage*
  --dtb <PATH>                    Explicit path to *.dtb
  --initramfs <PATH>              Explicit path to initramfs*.cpio{{,.gz,.xz,.lz4,.zst}}
  --no-initramfs                  Omit standalone initramfs on CMUBOOT (staged mode only; initramfs embedded in zImage)
  --name <STR>                    Human-readable OS name (default: \"mzd-kit Linux\")
  --board <STR>                   Target board ID (default: \"mazda-gen1-imx6q\")
  --cmdline <STR>                 Optional kernel cmdline override
  --max-unsettled-boots <1..64>   Anti-bootloop budget (default: 2)
  --defer-on-reverse <true|false> Defer kexec when Reverse GPIO asserted (default: true)
  --escape-hatch <hold-back|none> Early-boot escape hatch policy (default: hold-back)
  --boot-subdir <DIR>             Subdirectory under --out-dir for payloads (default: boot)
  --in-place                      Hash payloads already located inside --out-dir without copying

FALLTHROUGH EXIT CODES (boot / dry-run):
  0   Success (or WOULD_CHAINLOAD for dry-run)
  1   CLI usage or general error
  10  Manifest missing or schema/path validation failed
  11  Payload missing, symlink rejected, or SHA-256 mismatch
  12  Anti-bootloop attempts exhausted or corrupt state file
  13  Deferred: Reverse gear GPIO asserted or unreadable (FMVSS 111)
  14  Skipped: Escape hatch (`hold-back`) or one-shot `skip-once` asserted
  15  Pre-kexec state persist, storage quiesce, or SYS_init_module failed",
        env!("CARGO_PKG_VERSION")
    );
}

struct CommonBootArgs {
    boot_dir: PathBuf,
    manifest_path: PathBuf,
    platform_cfg: PlatformConfig,
    module_params: String,
}

fn parse_common_boot_args(
    args: &[String],
    allow_platform: bool,
    allow_params: bool,
) -> Result<CommonBootArgs, String> {
    let mut boot_dir: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut platform_cfg = PlatformConfig::default();
    let mut module_params = String::new();

    if let Ok(p) = std::env::var("MZD_CARRIER_REVERSE_GPIO_PATH")
        .or_else(|_| std::env::var("GREENLIGHT_BOOT_REVERSE_GPIO_PATH"))
        && !p.is_empty()
    {
        platform_cfg.reverse_gpio_paths = vec![PathBuf::from(p)];
        platform_cfg.explicit_reverse_gpio = true;
        platform_cfg.reverse_gpio_export_num = None;
    }
    if std::env::var("MZD_CARRIER_REVERSE_ACTIVE_HIGH").as_deref() == Ok("1")
        || std::env::var("GREENLIGHT_BOOT_REVERSE_ACTIVE_HIGH").as_deref() == Ok("1")
    {
        platform_cfg.reverse_active_low = false;
        platform_cfg.explicit_reverse_polarity = true;
    }

    let mut ibc_emu = false;
    let mut ibc_cold_gpio = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" => {
                boot_dir = Some(PathBuf::from(next_val(args, &mut i, "--boot-dir")?));
            }
            "--manifest" => {
                manifest_path = Some(PathBuf::from(next_val(args, &mut i, "--manifest")?));
            }
            "--reverse-gpio" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--reverse-gpio")?);
                platform_cfg.reverse_gpio_paths = vec![p];
                platform_cfg.explicit_reverse_gpio = true;
                platform_cfg.reverse_gpio_export_num = None;
            }
            "--reverse-active-high" if allow_platform => {
                platform_cfg.reverse_active_low = false;
                platform_cfg.explicit_reverse_polarity = true;
            }
            "--reverse-active-low" if allow_platform => {
                platform_cfg.reverse_active_low = true;
                platform_cfg.explicit_reverse_polarity = true;
            }
            "--escape-flag" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--escape-flag")?);
                platform_cfg.escape_flag_paths.insert(0, p);
            }
            "--quiesce-mount" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--quiesce-mount")?);
                platform_cfg.quiesce_mount_path = p;
            }
            "--vault-file" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--vault-file")?);
                platform_cfg.vault_file = Some(p);
            }
            "--vault-dir" if allow_platform => {
                let p = PathBuf::from(next_val(args, &mut i, "--vault-dir")?);
                platform_cfg.vault_dir = Some(p);
            }
            "--ibc-emu" if allow_platform => {
                ibc_emu = true;
            }
            "--ibc-cold-gpio" if allow_platform => {
                ibc_cold_gpio = true;
            }
            "--extra-cmdline" if allow_platform => {
                let extra = next_val(args, &mut i, "--extra-cmdline")?;
                if extra.is_empty()
                    || extra.len() > 256
                    || extra.bytes().any(|b| !(0x20..=0x7e).contains(&b))
                {
                    return Err(
                        "`--extra-cmdline` must be 1..=256 printable ASCII bytes".to_string()
                    );
                }
                platform_cfg.extra_cmdline = Some(extra);
            }
            "--no-bootloop-track" if allow_platform => {
                platform_cfg.skip_bootloop_tracking = true;
            }
            "--module-params" if allow_params => {
                module_params = next_val(args, &mut i, "--module-params")?;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
        i += 1;
    }

    if ibc_cold_gpio && !ibc_emu {
        return Err("`--ibc-cold-gpio` requires `--ibc-emu`".to_string());
    }
    platform_cfg.ibc_emu_mode = match (ibc_emu, ibc_cold_gpio) {
        (false, false) => IbcEmuMode::Disabled,
        (true, false) => IbcEmuMode::Standard,
        (true, true) => IbcEmuMode::ColdGpio,
        (false, true) => unreachable!(),
    };

    let (boot_dir, manifest_path) = resolve_boot_and_manifest(boot_dir, manifest_path);
    if allow_platform {
        platform_cfg.boot_mount_path = Some(boot_dir.clone());
    }
    Ok(CommonBootArgs {
        boot_dir,
        manifest_path,
        platform_cfg,
        module_params,
    })
}

fn resolve_boot_and_manifest(
    boot_dir: Option<PathBuf>,
    manifest_path: Option<PathBuf>,
) -> (PathBuf, PathBuf) {
    match (boot_dir, manifest_path) {
        (Some(d), Some(m)) => (d, m),
        (Some(d), None) => {
            let m = d.join(DEFAULT_MANIFEST_FILENAME);
            (d, m)
        }
        (None, Some(m)) => {
            let d = m
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            (d, m)
        }
        (None, None) => {
            let d = PathBuf::from(".");
            let m = d.join(DEFAULT_MANIFEST_FILENAME);
            (d, m)
        }
    }
}

fn next_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn cmd_verify(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("VERIFY_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    let report = match verify_all_streaming(&parsed.boot_dir, &manifest) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("VERIFY_FAIL [INTEGRITY_FAILED]: {e}");
            return 11;
        }
    };

    println!(
        "VERIFY_OK: name={:?} board={:?} schema={} kexec_mode={} total_bytes={}",
        manifest.name, manifest.board, manifest.schema, manifest.kexec_mode, report.total_bytes
    );
    for p in &report.payloads {
        println!(
            "  [{:12}] {} ({} bytes) sha256={}",
            p.kind.as_key(),
            p.rel_path,
            p.size_bytes,
            p.sha256
        );
    }
    println!(
        "  safety: max_unsettled_boots={} defer_on_reverse={} escape_hatch={}",
        manifest.safety.max_unsettled_boots,
        manifest.safety.defer_on_reverse,
        manifest.safety.escape_hatch
    );
    match load_state(&parsed.boot_dir) {
        Ok(Some(st)) => println!(
            "  state: status={} remaining={}/{} boot_count={} skip_next_boot={}",
            st.status, st.remaining_attempts, st.max_attempts, st.boot_count, st.skip_next_boot
        ),
        Ok(None) => println!("  state: fresh (no cmu-boot.state yet)"),
        Err(e) => println!("  state: WARNING ({e})"),
    }
    0
}

fn cmd_dry_run(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, true, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let mut platform = native_platform(parsed.platform_cfg);
    match dry_run(&parsed.boot_dir, &parsed.manifest_path, platform.as_mut()) {
        DryRunOutcome::WouldChainload {
            manifest,
            report,
            existing_state,
            planned_state,
            reset_for_new_manifest,
        } => {
            println!(
                "DRY_RUN: WOULD_CHAINLOAD name={:?} board={:?} kexec_mode={} total_bytes={}",
                manifest.name, manifest.board, manifest.kexec_mode, report.total_bytes
            );
            for p in &report.payloads {
                println!(
                    "  verified {:12} {} ({} bytes) sha256={}",
                    p.kind.as_key(),
                    p.rel_path,
                    p.size_bytes,
                    p.sha256
                );
            }
            println!(
                "  attempt_plan: next_status={} next_remaining={}/{} next_boot_count={} reset_for_new_manifest={} had_prior_state={}",
                planned_state.status,
                planned_state.remaining_attempts,
                planned_state.max_attempts,
                planned_state.boot_count,
                reset_for_new_manifest,
                existing_state.is_some()
            );
            0
        }
        DryRunOutcome::WouldFallthrough { reason, .. } => {
            eprintln!(
                "DRY_RUN: WOULD_FALLTHROUGH_TO_STOCK [{}]: {reason}",
                reason.code_label()
            );
            reason.exit_code()
        }
    }
}

fn cmd_boot(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, true, true) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let mut platform = native_platform(parsed.platform_cfg);
    match execute_boot(
        &parsed.boot_dir,
        &parsed.manifest_path,
        &parsed.module_params,
        platform.as_mut(),
    ) {
        BootOutcome::Chainloaded {
            manifest,
            persisted_state,
            staged_summary,
            ..
        } => {
            if let Some(st) = staged_summary {
                println!(
                    "BOOT_HANDOFF_COMPLETE: name={:?} kexec_mode={} staged_phys=0x{:08x} staged_bytes={} fnv1a=0x{:08x} cached_v2={} inplace={} ibc_emu={} ibc_cold_gpio={} remaining={}/{} boot_count={}",
                    manifest.name,
                    manifest.kexec_mode,
                    st.phys_addr,
                    st.payload_bytes,
                    st.fnv1a,
                    usize::from(st.cached_v2),
                    usize::from(st.in_place_boot),
                    usize::from((st.flags & GLKX_FLAG_IBC_EMU) != 0),
                    usize::from((st.flags & GLKX_FLAG_IBC_COLD_GPIO) != 0),
                    persisted_state.remaining_attempts,
                    persisted_state.max_attempts,
                    persisted_state.boot_count
                );
            } else {
                println!(
                    "BOOT_HANDOFF_COMPLETE: name={:?} kexec_mode={} remaining={}/{} boot_count={}",
                    manifest.name,
                    manifest.kexec_mode,
                    persisted_state.remaining_attempts,
                    persisted_state.max_attempts,
                    persisted_state.boot_count
                );
            }
            0
        }
        BootOutcome::FallthroughToStock { reason } => {
            eprintln!("FALLTHROUGH_TO_STOCK [{}]: {reason}", reason.code_label());
            reason.exit_code()
        }
    }
}

fn cmd_settle(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("SETTLE_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    match settle_boot(&parsed.boot_dir, &manifest) {
        Ok(st) => {
            println!(
                "SETTLE_OK: status={} remaining={}/{} boot_count={}",
                st.status, st.remaining_attempts, st.max_attempts, st.boot_count
            );
            0
        }
        Err(e) => {
            eprintln!("SETTLE_FAIL: {e}");
            15
        }
    }
}

fn cmd_skip_once(args: &[String]) -> i32 {
    let parsed = match parse_common_boot_args(args, false, false) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };

    let manifest = match BootManifest::from_file(&parsed.manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("SKIP_ONCE_FAIL [MANIFEST_INVALID]: {e}");
            return 10;
        }
    };

    match request_skip_once(&parsed.boot_dir, &manifest) {
        Ok(st) => {
            println!(
                "SKIP_ONCE_OK: skip_next_boot={} status={} remaining={}/{} boot_count={}",
                st.skip_next_boot, st.status, st.remaining_attempts, st.max_attempts, st.boot_count
            );
            0
        }
        Err(e) => {
            eprintln!("SKIP_ONCE_FAIL: {e}");
            15
        }
    }
}

fn cmd_pack(args: &[String]) -> i32 {
    let mut out_dir: Option<PathBuf> = None;
    let mut artifact_dir: Option<PathBuf> = None;
    let mut kexec_src: Option<PathBuf> = None;
    let mut kernel_src: Option<PathBuf> = None;
    let mut dtb_src: Option<PathBuf> = None;
    let mut initramfs_src: Option<PathBuf> = None;
    let mut omit_initramfs = false;
    let mut name = "mzd-kit Linux".to_string();
    let mut board = "mazda-gen1-imx6q".to_string();
    let mut cmdline: Option<String> = None;
    let mut kexec_mode: Option<KexecMode> = None;
    let mut safety = SafetyPolicy::default();
    let mut boot_subdir = "boot".to_string();
    let mut in_place = false;

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), String> = (|| {
            match args[i].as_str() {
                "--out-dir" => out_dir = Some(PathBuf::from(next_val(args, &mut i, "--out-dir")?)),
                "--artifact-dir" => {
                    artifact_dir = Some(PathBuf::from(next_val(args, &mut i, "--artifact-dir")?));
                }
                "--kexec-module" => {
                    kexec_src = Some(PathBuf::from(next_val(args, &mut i, "--kexec-module")?));
                }
                "--kernel" => kernel_src = Some(PathBuf::from(next_val(args, &mut i, "--kernel")?)),
                "--dtb" => dtb_src = Some(PathBuf::from(next_val(args, &mut i, "--dtb")?)),
                "--initramfs" => {
                    initramfs_src = Some(PathBuf::from(next_val(args, &mut i, "--initramfs")?));
                }
                "--no-initramfs" => omit_initramfs = true,
                "--name" => name = next_val(args, &mut i, "--name")?,
                "--board" => board = next_val(args, &mut i, "--board")?,
                "--cmdline" => cmdline = Some(next_val(args, &mut i, "--cmdline")?),
                "--kexec-mode" => {
                    let raw = next_val(args, &mut i, "--kexec-mode")?;
                    kexec_mode = match raw.as_str() {
                        "auto" => None,
                        other => Some(KexecMode::parse(other).map_err(|e| e.to_string())?),
                    };
                }
                "--max-unsettled-boots" => {
                    let raw = next_val(args, &mut i, "--max-unsettled-boots")?;
                    let v: u32 = raw
                        .parse()
                        .map_err(|_| format!("invalid --max-unsettled-boots `{raw}`"))?;
                    safety.max_unsettled_boots = v;
                }
                "--defer-on-reverse" => {
                    let raw = next_val(args, &mut i, "--defer-on-reverse")?;
                    safety.defer_on_reverse = match raw.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => {
                            return Err(format!(
                                "invalid --defer-on-reverse `{raw}` (use true/false)"
                            ));
                        }
                    };
                }
                "--escape-hatch" => {
                    let raw = next_val(args, &mut i, "--escape-hatch")?;
                    safety.escape_hatch = EscapeHatch::parse(&raw).map_err(|e| e.to_string())?;
                }
                "--boot-subdir" => boot_subdir = next_val(args, &mut i, "--boot-subdir")?,
                "--in-place" => in_place = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("error: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(out_dir) = out_dir else {
        eprintln!("error: `pack` requires `--out-dir <DIR>`");
        return 1;
    };
    if omit_initramfs && initramfs_src.is_some() {
        eprintln!("error: `--no-initramfs` and `--initramfs` are mutually exclusive");
        return 1;
    }

    let search_dir = artifact_dir.or_else(|| {
        if in_place {
            Some(out_dir.clone())
        } else {
            None
        }
    });
    let (kexec_module_src, kernel_src, dtb_src, initramfs_src) = if let Some(dir) = search_dir {
        match discover_artifacts_optional(
            &dir,
            kexec_src,
            kernel_src,
            dtb_src,
            initramfs_src,
            omit_initramfs,
            true,
        ) {
            Ok(d) => (
                d.kexec_module,
                d.kernel,
                d.dtb,
                d.initramfs.unwrap_or_default(),
            ),
            Err(e) => {
                eprintln!("PACK_FAIL: {e}");
                return 1;
            }
        }
    } else {
        match (kexec_src, kernel_src, dtb_src, initramfs_src) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            (Some(a), Some(b), Some(c), None) => (a, b, c, PathBuf::new()),
            _ => {
                eprintln!(
                    "error: `pack` requires either `--artifact-dir <DIR>` or --kexec-module/--kernel/--dtb (with optional --initramfs)"
                );
                return 1;
            }
        }
    };

    let opts = PackOptions {
        out_dir,
        name,
        board,
        cmdline,
        kexec_mode,
        safety,
        kexec_module_src,
        kernel_src,
        dtb_src,
        initramfs_src,
        boot_subdir,
        in_place,
    };

    match pack_boot_dir(&opts) {
        Ok(res) => {
            println!(
                "PACK_OK: manifest={} kexec_mode={} total_bytes={} state={}",
                res.manifest_path.display(),
                res.manifest.kexec_mode,
                res.report.total_bytes,
                res.state.status
            );
            for p in &res.report.payloads {
                println!(
                    "  [{:12}] {} ({} bytes) sha256={}",
                    p.kind.as_key(),
                    p.rel_path,
                    p.size_bytes,
                    p.sha256
                );
            }
            0
        }
        Err(e) => {
            eprintln!("PACK_FAIL: {e}");
            1
        }
    }
}

fn parse_u64_hex_or_dec(raw: &str) -> Result<u64, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|_| format!("invalid hex value `{raw}`"))
    } else {
        raw.parse::<u64>()
            .map_err(|_| format!("invalid integer value `{raw}`"))
    }
}

fn cmd_vault_pack(args: &[String]) -> i32 {
    let mut out_path: Option<PathBuf> = None;
    let mut sources = VaultPackSources::default();
    let mut allow_empty = false;
    let mut i = 0;
    while i < args.len() {
        let res: Result<(), String> = (|| {
            match args[i].as_str() {
                "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
                "--data-dir" => {
                    sources.data_dir = Some(PathBuf::from(next_val(args, &mut i, "--data-dir")?));
                }
                "--wifi-psk" => {
                    sources.wifi_psk_file =
                        Some(PathBuf::from(next_val(args, &mut i, "--wifi-psk")?));
                }
                "--bluez-dir" => {
                    sources.bluez_dir = Some(PathBuf::from(next_val(args, &mut i, "--bluez-dir")?));
                }
                "--carplay-dir" => {
                    sources.carplay_dir =
                        Some(PathBuf::from(next_val(args, &mut i, "--carplay-dir")?));
                }
                "--timezone" => {
                    sources.timezone_file =
                        Some(PathBuf::from(next_val(args, &mut i, "--timezone")?));
                }
                "--last-bt-mac" => {
                    sources.last_bt_mac_file =
                        Some(PathBuf::from(next_val(args, &mut i, "--last-bt-mac")?));
                }
                "--allow-empty" => allow_empty = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("error: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(out_path) = out_path else {
        eprintln!("error: `vault-pack` requires `--out <FILE>`");
        return 1;
    };
    let bundle = match collect_vault_bundle(&sources) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("VAULT_PACK_FAIL: {e}");
            return 1;
        }
    };
    match write_vault_cache_guarded(&out_path, &bundle, allow_empty) {
        Ok(VaultPackWriteOutcome::Written { bytes, entries }) => {
            println!(
                "VAULT_PACK_OK: out={} bytes={bytes} entries={entries}",
                out_path.display()
            );
            0
        }
        Ok(VaultPackWriteOutcome::Unchanged { bytes, entries }) => {
            println!(
                "VAULT_PACK_UNCHANGED: out={} bytes={bytes} entries={entries}",
                out_path.display()
            );
            0
        }
        Err(e @ (VaultHandoffError::RefusedEmpty(_) | VaultHandoffError::RefusedClobber(_))) => {
            eprintln!("VAULT_PACK_REFUSED: {e}");
            2
        }
        Err(e) => {
            eprintln!("VAULT_PACK_FAIL: {e}");
            1
        }
    }
}

fn cmd_vault_unpack(args: &[String]) -> i32 {
    let mut phys_addr = PHYS_VAULT;
    let mut dev_path: Option<PathBuf> = None;
    let mut scrub = false;
    let mut roots = VaultUnpackPaths::default();

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), String> = (|| {
            match args[i].as_str() {
                "--phys" => {
                    let raw = next_val(args, &mut i, "--phys")?;
                    phys_addr = parse_u64_hex_or_dec(&raw)?;
                }
                "--dev" => dev_path = Some(PathBuf::from(next_val(args, &mut i, "--dev")?)),
                "--scrub" => scrub = true,
                "--run-dir" => roots.run_dir = PathBuf::from(next_val(args, &mut i, "--run-dir")?),
                "--bluez-dir" => {
                    roots.bluez_dir = PathBuf::from(next_val(args, &mut i, "--bluez-dir")?);
                }
                "--carplay-dir" => {
                    roots.carplay_dir = PathBuf::from(next_val(args, &mut i, "--carplay-dir")?);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("error: {e}");
            return 1;
        }
        i += 1;
    }

    let mut raw = match read_vault_handoff_mem(dev_path.as_deref(), phys_addr, scrub) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("VAULT_UNPACK_FAIL: {e}");
            return 1;
        }
    };

    let decoded = VaultBundle::decode(&raw);
    zeroize_bytes(&mut raw);

    match decoded {
        Ok(bundle) => match unpack_bundle_to_roots(&bundle, &roots) {
            Ok(summary) => {
                println!(
                    "VAULT_UNPACKED: entries={} wifi_psk={} bluez_files={} carplay_files={} timezone={} last_bt_mac={} scrubbed={}",
                    summary.entries,
                    usize::from(summary.wifi_psk),
                    summary.bluez_files,
                    summary.carplay_files,
                    usize::from(summary.timezone),
                    usize::from(summary.last_bt_mac),
                    usize::from(scrub)
                );
                0
            }
            Err(e) => {
                eprintln!("VAULT_UNPACK_FAIL: {e}");
                1
            }
        },
        Err(
            e @ (VaultHandoffError::EmptySlot
            | VaultHandoffError::InvalidMagic(_)
            | VaultHandoffError::UnsupportedVersion(_)
            | VaultHandoffError::CrcMismatch { .. }
            | VaultHandoffError::Truncated(_)
            | VaultHandoffError::InvalidEntry(_)
            | VaultHandoffError::Overflow { .. }),
        ) => {
            println!("VAULT_EMPTY: reason={e} scrubbed={}", usize::from(scrub));
            0
        }
        Err(e) => {
            eprintln!("VAULT_UNPACK_FAIL: {e}");
            1
        }
    }
}

fn parse_on_off(flag: &str, raw: &str) -> Result<bool, String> {
    match raw {
        "on" | "1" | "true" => Ok(true),
        "off" | "0" | "false" => Ok(false),
        other => Err(format!(
            "invalid value `{other}` for `{flag}` (expected on|off)"
        )),
    }
}

fn cmd_bt_addr(args: &[String]) -> i32 {
    let mut index: u16 = 0;
    let mut timeout_ms: u64 = DEFAULT_BT_TIMEOUT_MS;
    let mut info_only = false;
    let mut target_addr_raw: Option<String> = None;
    let mut settings = ControllerSettingsUpdate::default();

    let mut i = 0;
    while i < args.len() {
        let res: Result<(), String> = (|| {
            match args[i].as_str() {
                "--index" => {
                    let raw = next_val(args, &mut i, "--index")?;
                    index = raw
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --index `{raw}` (expected 0..65534)"))?;
                    if index == u16::MAX {
                        return Err("invalid --index 65535 (reserved for HCI_DEV_NONE)".to_string());
                    }
                }
                "--timeout-ms" => {
                    let raw = next_val(args, &mut i, "--timeout-ms")?;
                    timeout_ms = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --timeout-ms `{raw}`"))?;
                    if timeout_ms == 0 || timeout_ms > MAX_BT_TIMEOUT_MS {
                        return Err(format!(
                            "--timeout-ms must be in 1..={MAX_BT_TIMEOUT_MS} (got {timeout_ms})"
                        ));
                    }
                }
                "--info" => info_only = true,
                "--set" | "--mac" => {
                    if target_addr_raw.is_some() {
                        return Err("multiple BD_ADDR arguments specified".to_string());
                    }
                    let flag = args[i].as_str();
                    target_addr_raw = Some(next_val(args, &mut i, flag)?);
                }
                "--power" => {
                    let raw = next_val(args, &mut i, "--power")?;
                    settings.power = Some(parse_on_off("--power", &raw)?);
                }
                "--connectable" => {
                    let raw = next_val(args, &mut i, "--connectable")?;
                    settings.connectable = Some(parse_on_off("--connectable", &raw)?);
                }
                "--fast-conn" => {
                    let raw = next_val(args, &mut i, "--fast-conn")?;
                    settings.fast_conn = Some(parse_on_off("--fast-conn", &raw)?);
                }
                arg if !arg.starts_with('-') => {
                    if target_addr_raw.is_some() {
                        return Err(format!("unexpected extra positional argument `{arg}`"));
                    }
                    target_addr_raw = Some(arg.to_string());
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("BT_ADDR_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    if info_only && (target_addr_raw.is_some() || !settings.is_empty()) {
        eprintln!("BT_ADDR_FAIL: `--info` cannot be combined with `--set` or radio setting flags");
        return 1;
    }

    let target_addr = match target_addr_raw {
        Some(ref raw) => match BdAddr::parse(raw) {
            Ok(a) => Some(a),
            Err(e) => {
                eprintln!("BT_ADDR_FAIL: {e}");
                return 1;
            }
        },
        None => None,
    };

    let timeout = std::time::Duration::from_millis(timeout_ms);
    let mut transport = match open_native_mgmt() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("BT_ADDR_FAIL: {e}");
            return 1;
        }
    };

    if let Some(addr) = target_addr {
        let outcome = match ensure_public_address(transport.as_mut(), index, addr, timeout) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("BT_ADDR_FAIL: {e}");
                return 1;
            }
        };
        if !settings.is_empty() {
            let final_settings =
                match apply_controller_settings(transport.as_mut(), index, settings, timeout) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("BT_ADDR_FAIL: {e}");
                        return 1;
                    }
                };
            println!(
                "BT_ADDR_OK: index={index} addr={} changed={} powered={} connectable={} fast_conn={}",
                outcome.addr,
                usize::from(outcome.changed),
                usize::from((final_settings & MGMT_SETTING_POWERED) != 0),
                usize::from((final_settings & MGMT_SETTING_CONNECTABLE) != 0),
                usize::from((final_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0),
            );
        } else {
            println!(
                "BT_ADDR_OK: index={index} addr={} changed={}",
                outcome.addr,
                usize::from(outcome.changed)
            );
        }
        return 0;
    }

    if !settings.is_empty() {
        let final_settings =
            match apply_controller_settings(transport.as_mut(), index, settings, timeout) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("BT_ADDR_FAIL: {e}");
                    return 1;
                }
            };
        println!(
            "BT_MGMT_OK: index={index} powered={} connectable={} fast_conn={}",
            usize::from((final_settings & MGMT_SETTING_POWERED) != 0),
            usize::from((final_settings & MGMT_SETTING_CONNECTABLE) != 0),
            usize::from((final_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0),
        );
        return 0;
    }

    match wait_for_controller(transport.as_mut(), index, timeout) {
        Ok(ControllerProbe::Configured(info)) => {
            println!(
                "BT_ADDR_INFO: index={index} state=configured addr={} powered={} connectable={} fast_conn={} missing_opts=0x0",
                info.addr,
                usize::from(info.powered()),
                usize::from(info.connectable()),
                usize::from(info.fast_connectable()),
            );
            0
        }
        Ok(ControllerProbe::Unconfigured {
            missing_options, ..
        }) => {
            println!(
                "BT_ADDR_INFO: index={index} state=unconfigured addr=none powered=0 connectable=0 fast_conn=0 missing_opts=0x{missing_options:x}"
            );
            0
        }
        Ok(ControllerProbe::Absent) => {
            eprintln!("BT_ADDR_FAIL: hci{index} not present");
            1
        }
        Err(e) => {
            eprintln!("BT_ADDR_FAIL: {e}");
            1
        }
    }
}

fn parse_u32_hex_or_dec(raw: &str, flag: &str) -> Result<u32, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex value `{raw}` for `{flag}`"))
    } else {
        raw.parse::<u32>()
            .map_err(|_| format!("invalid integer value `{raw}` for `{flag}`"))
    }
}

fn cmd_kexec_stock(args: &[String]) -> i32 {
    let mut ffx00_image: Option<PathBuf> = None;
    let mut zimage_path: Option<PathBuf> = None;
    let mut initrd_path: Option<PathBuf> = None;
    let mut cmdline_arg: Option<String> = None;
    let mut stock_cmdline_arg: Option<String> = None;
    let mut cmdline_file: Option<PathBuf> = None;
    let mut expected_zimage_sha256: Option<Digest> = None;
    let mut expected_initrd_sha256: Option<Digest> = None;
    let mut mach_type: u32 = DEFAULT_STOCK_MACH_TYPE;
    let mut revision: u32 = DEFAULT_STOCK_ATAG_REVISION;
    let mut mem_size_mib: u32 = 1024;
    let mut dry_run_only = false;
    let mut load_only = false;
    let mut via_kexec_module: Option<PathBuf> = None;
    let mut quiesce_mount: Option<PathBuf> = None;
    let mut reverse_gpio: Option<PathBuf> = None;
    let mut reverse_active_low = false; // Linux 7 raw gpio43 is active-HIGH by default
    let mut explicit_reverse_polarity = false;

    // Phase 2B (~4 s clean-room Stock 3.0.35 PID-1 flash-helper options, #53/#54)
    let mut flash_helper_action: Option<String> = None;
    let mut restore_erased_fill = false;
    let mut scrub_boot1 = false;
    let mut scrub_boot1_explicit = false;
    let mut os_id: Option<String> = None;
    let mut os_name: Option<String> = None;
    let mut os_version: Option<String> = None;
    let mut rootfs_rel: Option<String> = None;
    let mut expected_rootfs_sha256: Option<Digest> = None;
    let mut scratch_dev: Option<String> = None;
    let mut update_kernel_path: Option<PathBuf> = None;
    let mut update_initramfs_path: Option<PathBuf> = None;
    let mut expected_update_kernel_sha256: Option<Digest> = None;
    let mut expected_update_initramfs_sha256: Option<Digest> = None;
    let mut expected_stock_sha256: Option<Digest> = None;
    let mut embed_stock_cpio = true;
    let mut option_a2_bin_path = PathBuf::from(DEFAULT_OPTION_A2_BIN_PATH);

    // Direct Pure-Stock-3.0.35 Stage 2 overlay entry (`#37 + #38`)
    let mut stage2_overlay_path: Option<PathBuf> = None;
    let mut expected_stage2_overlay_sha256: Option<Digest> = None;
    let mut stage2_initial_screen: Option<String> = None;
    let mut stage2_action: Option<String> = None;
    let mut stage2_bench_stdin = false;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--ffx00-image" => {
                    ffx00_image = Some(PathBuf::from(next_val(args, &mut i, "--ffx00-image")?));
                }
                "--zimage" => {
                    zimage_path = Some(PathBuf::from(next_val(args, &mut i, "--zimage")?));
                }
                "--initrd" => {
                    initrd_path = Some(PathBuf::from(next_val(args, &mut i, "--initrd")?));
                }
                "--cmdline" => {
                    cmdline_arg = Some(next_val(args, &mut i, "--cmdline")?);
                }
                "--stock-cmdline" => {
                    stock_cmdline_arg = Some(next_val(args, &mut i, "--stock-cmdline")?);
                }
                "--cmdline-file" => {
                    cmdline_file = Some(PathBuf::from(next_val(args, &mut i, "--cmdline-file")?));
                }
                "--zimage-sha256" => {
                    let raw = next_val(args, &mut i, "--zimage-sha256")?;
                    expected_zimage_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --zimage-sha256: {e}"))?,
                    );
                }
                "--initrd-sha256" => {
                    let raw = next_val(args, &mut i, "--initrd-sha256")?;
                    expected_initrd_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --initrd-sha256: {e}"))?,
                    );
                }
                "--flash-helper-action" => {
                    let raw = next_val(args, &mut i, "--flash-helper-action")?;
                    if !matches!(
                        raw.as_str(),
                        "uninstall" | "update" | "path-a-install" | "path-a-uninstall"
                    ) {
                        return Err(format!(
                            "invalid --flash-helper-action `{raw}` (expected uninstall, update, path-a-install, or path-a-uninstall)"
                        ));
                    }
                    flash_helper_action = Some(raw);
                }
                "--restore-erased-fill" => {
                    restore_erased_fill = true;
                }
                "--scrub-boot1" => {
                    scrub_boot1 = true;
                    scrub_boot1_explicit = true;
                }
                "--os-id" => {
                    os_id = Some(next_val(args, &mut i, "--os-id")?);
                }
                "--os-name" => {
                    os_name = Some(next_val(args, &mut i, "--os-name")?);
                }
                "--os-version" => {
                    os_version = Some(next_val(args, &mut i, "--os-version")?);
                }
                "--rootfs-rel" => {
                    rootfs_rel = Some(next_val(args, &mut i, "--rootfs-rel")?);
                }
                "--rootfs-sha256" => {
                    let raw = next_val(args, &mut i, "--rootfs-sha256")?;
                    expected_rootfs_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --rootfs-sha256: {e}"))?,
                    );
                }
                "--scratch-dev" => {
                    scratch_dev = Some(next_val(args, &mut i, "--scratch-dev")?);
                }
                "--kernel" => {
                    update_kernel_path = Some(PathBuf::from(next_val(args, &mut i, "--kernel")?));
                }
                "--initramfs" => {
                    update_initramfs_path =
                        Some(PathBuf::from(next_val(args, &mut i, "--initramfs")?));
                }
                "--expected-kernel-sha256" => {
                    let raw = next_val(args, &mut i, "--expected-kernel-sha256")?;
                    expected_update_kernel_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --expected-kernel-sha256: {e}"))?,
                    );
                }
                "--expected-initramfs-sha256" => {
                    let raw = next_val(args, &mut i, "--expected-initramfs-sha256")?;
                    expected_update_initramfs_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --expected-initramfs-sha256: {e}"))?,
                    );
                }
                "--expected-stock-sha256" => {
                    let raw = next_val(args, &mut i, "--expected-stock-sha256")?;
                    expected_stock_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --expected-stock-sha256: {e}"))?,
                    );
                }
                "--no-embed-stock" => {
                    embed_stock_cpio = false;
                }
                "--option-a2-bin" => {
                    option_a2_bin_path = PathBuf::from(next_val(args, &mut i, "--option-a2-bin")?);
                }
                "--stage2-overlay" => {
                    stage2_overlay_path =
                        Some(PathBuf::from(next_val(args, &mut i, "--stage2-overlay")?));
                }
                "--expected-stage2-overlay-sha256" => {
                    let raw = next_val(args, &mut i, "--expected-stage2-overlay-sha256")?;
                    expected_stage2_overlay_sha256 =
                        Some(Digest::from_hex(&raw).map_err(|e| {
                            format!("invalid --expected-stage2-overlay-sha256: {e}")
                        })?);
                }
                "--initial-screen" => {
                    let raw = next_val(args, &mut i, "--initial-screen")?;
                    if !matches!(
                        raw.as_str(),
                        "menu" | "confirm-install" | "confirm-restore" | "recovery"
                    ) {
                        return Err(format!(
                            "invalid --initial-screen `{raw}` (expected menu, confirm-install, confirm-restore, or recovery)"
                        ));
                    }
                    stage2_initial_screen = Some(raw);
                }
                "--stage2-action" => {
                    let raw = next_val(args, &mut i, "--stage2-action")?;
                    if !matches!(raw.as_str(), "stage2-menu" | "path-a-uninstall") {
                        return Err(format!(
                            "invalid --stage2-action `{raw}` (expected stage2-menu or path-a-uninstall)"
                        ));
                    }
                    stage2_action = Some(raw);
                }
                "--bench-stdin" => {
                    stage2_bench_stdin = true;
                }
                "--mach-type" => {
                    let raw = next_val(args, &mut i, "--mach-type")?;
                    mach_type = parse_u32_hex_or_dec(&raw, "--mach-type")?;
                }
                "--revision" => {
                    let raw = next_val(args, &mut i, "--revision")?;
                    revision = parse_u32_hex_or_dec(&raw, "--revision")?;
                }
                "--mem-size-mib" => {
                    let raw = next_val(args, &mut i, "--mem-size-mib")?;
                    mem_size_mib = parse_u32_hex_or_dec(&raw, "--mem-size-mib")?;
                }
                "--reverse-gpio" => {
                    reverse_gpio = Some(PathBuf::from(next_val(args, &mut i, "--reverse-gpio")?));
                }
                "--reverse-active-high" => {
                    reverse_active_low = false;
                    explicit_reverse_polarity = true;
                }
                "--reverse-active-low" => {
                    reverse_active_low = true;
                    explicit_reverse_polarity = true;
                }
                "--dry-run" => {
                    dry_run_only = true;
                }
                "--load-only" => {
                    load_only = true;
                }
                "--via-kexec-module" => {
                    via_kexec_module =
                        Some(PathBuf::from(next_val(args, &mut i, "--via-kexec-module")?));
                }
                "--quiesce-mount" => {
                    quiesce_mount = Some(PathBuf::from(next_val(args, &mut i, "--quiesce-mount")?));
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    if dry_run_only && load_only {
        eprintln!("KEXEC_STOCK_FAIL: `--dry-run` and `--load-only` are mutually exclusive");
        return 1;
    }
    if via_kexec_module.is_some() && load_only {
        eprintln!(
            "KEXEC_STOCK_FAIL: `--via-kexec-module` cannot be combined with `--load-only` (oc_kexec_jump.ko executes immediately)"
        );
        return 1;
    }
    if stage2_overlay_path.is_some() && flash_helper_action.is_some() {
        eprintln!(
            "KEXEC_STOCK_FAIL: `--stage2-overlay` and `--flash-helper-action` are mutually exclusive"
        );
        return 1;
    }
    if stage2_overlay_path.is_none()
        && (expected_stage2_overlay_sha256.is_some()
            || stage2_initial_screen.is_some()
            || stage2_action.is_some()
            || stage2_bench_stdin)
    {
        eprintln!(
            "KEXEC_STOCK_FAIL: `--expected-stage2-overlay-sha256`, `--initial-screen`, `--stage2-action`, and `--bench-stdin` require `--stage2-overlay <FILE>`"
        );
        return 1;
    }
    if stage2_overlay_path.is_some() {
        if ffx00_image.is_none() {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--stage2-overlay` requires `--ffx00-image <FILE>` (provides factory Sector 0 + Stock initrd)"
            );
            return 1;
        }
        if stock_cmdline_arg.is_some() && cmdline_file.is_some() {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--stock-cmdline` and `--cmdline-file` are mutually exclusive"
            );
            return 1;
        }
        if cmdline_arg.is_some()
            || restore_erased_fill
            || scrub_boot1_explicit
            || os_id.is_some()
            || os_version.is_some()
            || rootfs_rel.is_some()
            || expected_rootfs_sha256.is_some()
            || update_kernel_path.is_some()
            || update_initramfs_path.is_some()
            || expected_update_kernel_sha256.is_some()
            || expected_update_initramfs_sha256.is_some()
            || !embed_stock_cpio
        {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--stage2-overlay` cannot be combined with flash-helper update/install flags"
            );
            return 1;
        }
        if stage2_action.as_deref() == Some("path-a-uninstall") && stage2_initial_screen.is_some() {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--initial-screen` cannot be combined with `--stage2-action path-a-uninstall`"
            );
            return 1;
        }
    } else if flash_helper_action.is_none() {
        if restore_erased_fill
            || scrub_boot1_explicit
            || os_id.is_some()
            || os_name.is_some()
            || os_version.is_some()
            || rootfs_rel.is_some()
            || expected_rootfs_sha256.is_some()
            || scratch_dev.is_some()
            || update_kernel_path.is_some()
            || update_initramfs_path.is_some()
            || expected_update_kernel_sha256.is_some()
            || expected_update_initramfs_sha256.is_some()
            || expected_stock_sha256.is_some()
            || stock_cmdline_arg.is_some()
            || !embed_stock_cpio
        {
            eprintln!(
                "KEXEC_STOCK_FAIL: flash-helper options require `--flash-helper-action <uninstall|update|path-a-install|path-a-uninstall>`"
            );
            return 1;
        }
        if cmdline_arg.is_some() && cmdline_file.is_some() {
            eprintln!("KEXEC_STOCK_FAIL: `--cmdline` and `--cmdline-file` are mutually exclusive");
            return 1;
        }
    } else {
        if ffx00_image.is_none() {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--flash-helper-action` requires `--ffx00-image <FILE>` (provides factory Sector 0 + Stock initrd)"
            );
            return 1;
        }
        if stock_cmdline_arg.is_some() && cmdline_file.is_some() {
            eprintln!(
                "KEXEC_STOCK_FAIL: `--stock-cmdline` and `--cmdline-file` are mutually exclusive"
            );
            return 1;
        }
        match flash_helper_action.as_deref() {
            Some("uninstall") => {
                if update_kernel_path.is_some()
                    || update_initramfs_path.is_some()
                    || expected_update_kernel_sha256.is_some()
                    || expected_update_initramfs_sha256.is_some()
                    || cmdline_arg.is_some()
                {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--flash-helper-action uninstall` does not accept update payload flags"
                    );
                    return 1;
                }
            }
            Some("update") => {
                if restore_erased_fill || scrub_boot1_explicit {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--restore-erased-fill` / `--scrub-boot1` are only valid with `--flash-helper-action uninstall`"
                    );
                    return 1;
                }
                if update_kernel_path.is_none() || expected_update_kernel_sha256.is_none() {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--flash-helper-action update` requires `--kernel <FILE>` and `--expected-kernel-sha256 <HEX>`"
                    );
                    return 1;
                }
                if update_initramfs_path.is_some() != expected_update_initramfs_sha256.is_some() {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--initramfs` and `--expected-initramfs-sha256` must be provided together"
                    );
                    return 1;
                }
            }
            Some("path-a-install") => {
                if restore_erased_fill || scrub_boot1_explicit {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--restore-erased-fill` / `--scrub-boot1` are not valid with `path-a-install`"
                    );
                    return 1;
                }
                if update_kernel_path.is_none()
                    || expected_update_kernel_sha256.is_none()
                    || update_initramfs_path.is_none()
                    || expected_update_initramfs_sha256.is_none()
                    || rootfs_rel.is_none()
                {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--flash-helper-action path-a-install` requires `--kernel`, `--expected-kernel-sha256`, `--initramfs`, `--expected-initramfs-sha256`, and `--rootfs-rel`"
                    );
                    return 1;
                }
            }
            Some("path-a-uninstall") => {
                if update_kernel_path.is_some()
                    || update_initramfs_path.is_some()
                    || expected_update_kernel_sha256.is_some()
                    || expected_update_initramfs_sha256.is_some()
                    || rootfs_rel.is_some()
                    || expected_rootfs_sha256.is_some()
                    || cmdline_arg.is_some()
                {
                    eprintln!(
                        "KEXEC_STOCK_FAIL: `--flash-helper-action path-a-uninstall` does not accept install/update payload flags"
                    );
                    return 1;
                }
            }
            _ => unreachable!(),
        }
    }
    if ffx00_image.is_some() && (zimage_path.is_some() || initrd_path.is_some()) {
        eprintln!(
            "KEXEC_STOCK_FAIL: `--ffx00-image` cannot be combined with `--zimage` or `--initrd`"
        );
        return 1;
    }
    if ffx00_image.is_none() && zimage_path.is_none() {
        eprintln!(
            "KEXEC_STOCK_FAIL: must provide either `--ffx00-image <FILE>` or `--zimage <FILE>`"
        );
        return 1;
    }
    let Some(mem_size_bytes) = mem_size_mib.checked_mul(1024 * 1024) else {
        eprintln!(
            "KEXEC_STOCK_FAIL: `--mem-size-mib {mem_size_mib}` overflows 32-bit address space"
        );
        return 1;
    };

    // Keep the Renesas VIP MCU active-mode ~7 s watchdog alive across TOOB extraction,
    // CPIO overlay packing, and SHA-256 verification during warm-Stock -> Linux 7 -> PID-1
    // handoffs (best-effort; skips if `--dry-run` or another process already owns /dev/spidev1.0).
    let vip_guard = if dry_run_only {
        None
    } else {
        VipHeartbeatGuard::start_best_effort()
    };

    // Optional FMVSS 111 Reverse check before loading/executing kexec.
    if let Some(ref rev_path) = reverse_gpio {
        let cfg = PlatformConfig {
            reverse_gpio_paths: vec![rev_path.clone()],
            explicit_reverse_gpio: true,
            reverse_gpio_export_num: None,
            reverse_active_low,
            explicit_reverse_polarity,
            ..PlatformConfig::default()
        };
        let mut plat = native_platform(cfg);
        match plat.is_reverse_engaged() {
            Ok(true) => {
                eprintln!(
                    "KEXEC_STOCK_DEFERRED [REVERSE_ENGAGED]: FMVSS 111 Reverse GPIO asserted"
                );
                return 13;
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("KEXEC_STOCK_DEFERRED [REVERSE_PROBE_FAILED]: {e}");
                return 13;
            }
        }
    }

    let (zimage, mut initrd, mut cmdline, factory_sector0_opt) =
        if let Some(ref img_path) = ffx00_image {
            match extract_stock_from_toob_image(img_path) {
                Ok(ext) => (
                    ext.zimage,
                    ext.initrd,
                    ext.cmdline,
                    Some(ext.factory_sector0),
                ),
                Err(e) => {
                    eprintln!("KEXEC_STOCK_FAIL: {e}");
                    return 11;
                }
            }
        } else {
            let zpath = zimage_path.as_ref().unwrap();
            let zbytes = match read_regular_bounded(zpath, MAX_STOCK_ZIMAGE_SOLO as u64) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("KEXEC_STOCK_FAIL: {e}");
                    return 11;
                }
            };
            let ibytes = if let Some(ref ipath) = initrd_path {
                match read_regular_bounded(ipath, MAX_STOCK_INITRD_BYTES as u64) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        eprintln!("KEXEC_STOCK_FAIL: {e}");
                        return 11;
                    }
                }
            } else {
                None
            };
            (zbytes, ibytes, String::new(), None)
        };

    if flash_helper_action.is_none() && stage2_overlay_path.is_none() {
        if let Some(c) = cmdline_arg.clone() {
            cmdline = c;
        }
    } else if let Some(c) = stock_cmdline_arg {
        cmdline = c;
    }
    if let Some(ref cpath) = cmdline_file {
        match read_regular_bounded(cpath, (MAX_STOCK_CMDLINE_BYTES + 512) as u64) {
            Ok(raw) => {
                let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                match std::str::from_utf8(&raw[..end]) {
                    Ok(s) => cmdline = s.trim_end_matches(['\r', '\n']).to_string(),
                    Err(e) => {
                        eprintln!("KEXEC_STOCK_FAIL: non-UTF-8 cmdline file: {e}");
                        return 11;
                    }
                }
            }
            Err(e) => {
                eprintln!("KEXEC_STOCK_FAIL: {e}");
                return 11;
            }
        }
    }

    let mut helper_overlay_bytes: Option<usize> = None;
    let mut stage2_overlay_summary: Option<(String, usize, usize)> = None;
    if let Some(ref ov_path) = stage2_overlay_path {
        let Some(ref stock_initrd) = initrd else {
            eprintln!(
                "KEXEC_STOCK_FAIL: Stock TOOB image has no type=1 initrd for Stage 2 overlay"
            );
            return 11;
        };
        if let Some(exp_stock_initrd) = expected_initrd_sha256 {
            let actual = Sha256::hash_bytes(stock_initrd);
            if actual != exp_stock_initrd {
                eprintln!(
                    "KEXEC_STOCK_FAIL: Stock initrd SHA-256 mismatch before Stage 2 overlay: got {actual}, expected {exp_stock_initrd}"
                );
                return 11;
            }
        }
        let ov_bytes = match read_regular_bounded(ov_path, MAX_STAGE2_OVERLAY_BYTES) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "KEXEC_STOCK_FAIL: read --stage2-overlay {}: {e}",
                    ov_path.display()
                );
                return 11;
            }
        };
        if let Some(exp_ov_sha) = expected_stage2_overlay_sha256 {
            let got = Sha256::hash_bytes(&ov_bytes);
            if got != exp_ov_sha {
                eprintln!(
                    "KEXEC_STOCK_FAIL: --stage2-overlay SHA-256 mismatch: got {got}, expected {exp_ov_sha}"
                );
                return 11;
            }
        }
        let action_label = stage2_action
            .as_deref()
            .unwrap_or("stage2-menu")
            .to_string();
        let action = match action_label.as_str() {
            "stage2-menu" => Stage2OverlayAction::Menu {
                initial_screen: stage2_initial_screen
                    .clone()
                    .unwrap_or_else(|| "menu".to_string()),
                bench_stdin: stage2_bench_stdin,
            },
            "path-a-uninstall" => Stage2OverlayAction::PathAUninstall {
                os_name: os_name.clone(),
                scratch_dev: scratch_dev.clone(),
            },
            _ => unreachable!(),
        };
        let s2_res = match build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
            stock_initrd,
            factory_sector0: factory_sector0_opt.as_ref().unwrap(),
            stage2_overlay: &ov_bytes,
            action,
            expected_stock_sha256,
        }) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("KEXEC_STOCK_FAIL: {e}");
                return 11;
            }
        };
        stage2_overlay_summary = Some((
            action_label,
            s2_res.action_overlay_bytes,
            s2_res.stage2_overlay_bytes,
        ));
        expected_initrd_sha256 = Some(s2_res.initrd_sha256);
        initrd = Some(s2_res.initrd);
        cmdline = patch_cmdline_for_stage2_menu(&cmdline, stage2_bench_stdin);
    } else if let Some(ref action_name) = flash_helper_action {
        let Some(ref stock_initrd) = initrd else {
            eprintln!("KEXEC_STOCK_FAIL: Stock TOOB image has no type=1 initrd for flash-helper");
            return 11;
        };
        if let Some(exp_stock_initrd) = expected_initrd_sha256 {
            let actual = Sha256::hash_bytes(stock_initrd);
            if actual != exp_stock_initrd {
                eprintln!(
                    "KEXEC_STOCK_FAIL: Stock initrd SHA-256 mismatch before flash-helper overlay: got {actual}, expected {exp_stock_initrd}"
                );
                return 11;
            }
        }
        let option_a2_bin = match read_regular_bounded(&option_a2_bin_path, MAX_OPTION_A2_BIN_BYTES)
        {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "KEXEC_STOCK_FAIL: read option-a2-ffx00 binary {}: {e}",
                    option_a2_bin_path.display()
                );
                return 11;
            }
        };
        let action = match action_name.as_str() {
            "uninstall" => FlashHelperAction::Uninstall {
                restore_erased_fill,
                scrub_boot1: if scrub_boot1_explicit {
                    scrub_boot1
                } else {
                    restore_erased_fill
                },
                os_name: os_name.clone(),
            },
            "update" => {
                let kpath = update_kernel_path.as_ref().unwrap();
                let kernel = match read_regular_bounded(kpath, MAX_UPDATE_KERNEL_BYTES) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("KEXEC_STOCK_FAIL: read update kernel: {e}");
                        return 11;
                    }
                };
                let initramfs = if let Some(ref ipath) = update_initramfs_path {
                    match read_regular_bounded(ipath, MAX_UPDATE_INITRAMFS_BYTES) {
                        Ok(b) => Some(b),
                        Err(e) => {
                            eprintln!("KEXEC_STOCK_FAIL: read update initramfs: {e}");
                            return 11;
                        }
                    }
                } else {
                    None
                };
                FlashHelperAction::Update {
                    kernel,
                    initramfs,
                    target_cmdline: cmdline_arg
                        .unwrap_or_else(|| DEFAULT_UPDATE_CMDLINE.to_string()),
                    expected_kernel_sha256: expected_update_kernel_sha256.unwrap(),
                    expected_initramfs_sha256: expected_update_initramfs_sha256,
                    embed_stock_cpio,
                    os_name: os_name.clone(),
                }
            }
            "path-a-install" => {
                let kpath = update_kernel_path.as_ref().unwrap();
                let ipath = update_initramfs_path.as_ref().unwrap();
                let kernel = match read_regular_bounded(kpath, MAX_UPDATE_KERNEL_BYTES) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("KEXEC_STOCK_FAIL: read path-a-install kernel: {e}");
                        return 11;
                    }
                };
                let initramfs = match read_regular_bounded(ipath, MAX_UPDATE_INITRAMFS_BYTES) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("KEXEC_STOCK_FAIL: read path-a-install initramfs: {e}");
                        return 11;
                    }
                };
                FlashHelperAction::PathAInstall {
                    kernel,
                    initramfs,
                    target_cmdline: cmdline_arg
                        .unwrap_or_else(|| DEFAULT_UPDATE_CMDLINE.to_string()),
                    expected_kernel_sha256: expected_update_kernel_sha256.unwrap(),
                    expected_initramfs_sha256: expected_update_initramfs_sha256.unwrap(),
                    rootfs_rel: rootfs_rel.unwrap(),
                    expected_rootfs_sha256,
                    os_id: os_id.clone(),
                    os_name: os_name.clone(),
                    os_version: os_version.clone(),
                    scratch_dev: scratch_dev.clone(),
                }
            }
            "path-a-uninstall" => FlashHelperAction::PathAUninstall {
                os_name: os_name.clone(),
                scratch_dev: scratch_dev.clone(),
            },
            _ => unreachable!(),
        };

        let helper_res = match build_flash_helper_initrd(&FlashHelperBuildInputs {
            stock_initrd,
            factory_sector0: factory_sector0_opt.as_ref().unwrap(),
            option_a2_bin: &option_a2_bin,
            action,
            expected_stock_sha256,
        }) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("KEXEC_STOCK_FAIL: {e}");
                return 11;
            }
        };
        helper_overlay_bytes = Some(helper_res.overlay_bytes);
        expected_initrd_sha256 = Some(helper_res.initrd_sha256);
        initrd = Some(helper_res.initrd);
        cmdline = patch_cmdline_for_flash_helper(&cmdline);
    }

    let plan = match plan_stock_kexec(StockKexecInputs {
        zimage,
        initrd,
        cmdline,
        mach_type,
        revision,
        mem_size_bytes,
        expected_zimage_sha256,
        expected_initrd_sha256,
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            return 11;
        }
    };

    let via_module_bytes = if let Some(ref ko_path) = via_kexec_module {
        let bytes = match read_regular_bounded(ko_path, MAX_STAGED_JUMP_MODULE_BYTES) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "KEXEC_STOCK_FAIL: read --via-kexec-module {}: {e}",
                    ko_path.display()
                );
                return 11;
            }
        };
        if !module_supports_glk2_cached(&bytes) || !module_supports_stock_pid1(&bytes) {
            eprintln!(
                "KEXEC_STOCK_FAIL: {} lacks required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers",
                ko_path.display()
            );
            return 11;
        }
        Some(bytes)
    } else {
        None
    };

    if dry_run_only {
        let sp1h_note = if via_module_bytes.is_some() {
            match prepare_stock_pid1_stage_payload(&plan) {
                Ok((sp_plan, sp_prep)) => format!(
                    " via_kexec_module=glkx_stock_pid1 sp1h_payload_bytes={} sp1h_fnv1a=0x{:08x}",
                    sp_plan.payload_aligned_bytes, sp_prep.fnv1a
                ),
                Err(e) => {
                    eprintln!("KEXEC_STOCK_FAIL: prepare SP1H payload: {e}");
                    return 11;
                }
            }
        } else {
            String::new()
        };
        println!(
            "KEXEC_STOCK_DRY_RUN: entry=0x{:08x} mach_type=0x{:04x} atags=0x{:08x} zimage=0x{:08x} segments={} zimage_sha256={}{}{}{}{}",
            plan.entry_phys,
            plan.mach_type,
            plan.atags_phys,
            plan.zimage_phys,
            plan.segments.len(),
            plan.zimage_sha256,
            plan.initrd_sha256
                .map(|d| format!(" initrd_sha256={d}"))
                .unwrap_or_default(),
            flash_helper_action
                .as_deref()
                .map(|a| format!(
                    " flash_helper_action={a} overlay_bytes={}",
                    helper_overlay_bytes.unwrap_or(0)
                ))
                .unwrap_or_default(),
            stage2_overlay_summary
                .as_ref()
                .map(|(act, a_bytes, ov_bytes)| format!(
                    " stage2_action={act} action_overlay_bytes={a_bytes} stage2_overlay_bytes={ov_bytes}"
                ))
                .unwrap_or_default(),
            sp1h_note
        );
        for seg in &plan.segments {
            println!(
                "  segment {:14} phys=0x{:08x} bufsz={} memsz={}",
                seg.name,
                seg.phys_addr,
                seg.data.len(),
                seg.mem_size
            );
        }
        return 0;
    }

    // Strictly stop and join the VIP SPI keepalive thread (flushing a final `0x0030` heartbeat
    // and closing `/dev/spidev1.0`) BEFORE `SYS_kexec_load` / `SYS_init_module` jump.
    if let Some(guard) = vip_guard {
        let stats = guard.stop_and_join();
        println!(
            "KEXEC_STOCK_VIP_KEEPALIVE: transfers={} acks={} valid={} nacks={} hb={} wdi={} cs_change={}",
            stats.transfers,
            stats.rx_acks,
            stats.rx_valid,
            stats.rx_nacks,
            stats.hb_queued,
            stats.wdi_kicks,
            stats.cs_change
        );
    }

    if let Some(ref ko_bytes) = via_module_bytes {
        let ko_path = via_kexec_module
            .as_deref()
            .unwrap_or_else(|| Path::new("oc_kexec_jump.ko"));
        let mut cfg = PlatformConfig::default();
        if let Some(ref qm) = quiesce_mount {
            cfg.quiesce_mount_path = qm.clone();
        }
        let mut plat = native_platform(cfg);
        return match execute_stock_pid1_via_module(&plan, ko_path, ko_bytes, plat.as_mut()) {
            Ok(summary) => {
                println!(
                    "KEXEC_STOCK_OK: mode=glkx_stock_pid1 mach_type=0x{:04x} payload_bytes={} fnv1a=0x{:08x} zimage_sha256={}{}{}",
                    plan.mach_type,
                    summary.payload_aligned_bytes,
                    summary.fnv1a,
                    plan.zimage_sha256,
                    flash_helper_action
                        .as_deref()
                        .map(|a| format!(" flash_helper_action={a}"))
                        .unwrap_or_default(),
                    stage2_overlay_summary
                        .as_ref()
                        .map(|(act, _, _)| format!(" stage2_action={act}"))
                        .unwrap_or_default()
                );
                0
            }
            Err(e) => {
                eprintln!("KEXEC_STOCK_FAIL: {e}");
                15
            }
        };
    }

    let mut transport = native_kexec_transport();
    match execute_stock_kexec(&plan, transport.as_mut(), load_only) {
        Ok(()) => {
            println!(
                "KEXEC_STOCK_OK: entry=0x{:08x} mach_type=0x{:04x} segments={} load_only={} zimage_sha256={}{}",
                plan.entry_phys,
                plan.mach_type,
                plan.segments.len(),
                usize::from(load_only),
                plan.zimage_sha256,
                flash_helper_action
                    .as_deref()
                    .map(|a| format!(" flash_helper_action={a}"))
                    .unwrap_or_default()
            );
            0
        }
        Err(e) => {
            eprintln!("KEXEC_STOCK_FAIL: {e}");
            15
        }
    }
}

fn cmd_wdog_reset(args: &[String]) -> i32 {
    let mut confirm = false;
    let mut dry_run = false;
    let mut dev_mem: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--confirm-wdog1-warm-reset" => confirm = true,
            "--dry-run" => dry_run = true,
            "--dev-mem" => match next_val(args, &mut i, "--dev-mem") {
                Ok(v) => dev_mem = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            },
            other => {
                eprintln!("error: unknown argument `{other}` for wdog-reset");
                return 1;
            }
        }
        i += 1;
    }
    if !confirm && !dry_run {
        eprintln!(
            "WDOG1_WARM_RESET_FAIL: explicit --confirm-wdog1-warm-reset or --dry-run is required"
        );
        return 1;
    }
    match trigger_imx6q_wdog1_warm_reset(dev_mem.as_deref(), dry_run) {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("WDOG1_WARM_RESET_FAIL: {e}");
            15
        }
    }
}
