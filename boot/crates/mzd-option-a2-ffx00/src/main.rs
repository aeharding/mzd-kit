// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI for isolated opt-in Option A2 / Split-TOOB `/dev/ffx00` tool (Gate 2A/2B, #46/#53).

use option_a2_ffx00::mzf1::{
    FactorySector0Source, Mzf1AnchorOutcome, resolve_factory_sector0_with_fallback,
};
use option_a2_ffx00::pid1_helper::{
    DEFAULT_ACTION_ENV_PATH, execute_flash_helper_action, load_action_env, should_auto_run_pid1,
};
use option_a2_ffx00::preflight::{
    Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_bootloader_allowlist,
    verify_clean_canvas,
};
use option_a2_ffx00::sha256::Digest;
use option_a2_ffx00::{
    DEFAULT_LINUX7_CMDLINE, FFX00_TOTAL_BYTES, InstallOptions, RevertOptions, SplitInstallOptions,
    WriteSafetyAuth, extract_stock_toob_image, inspect_target, install_option_a2,
    install_split_toob, revert_to_factory, revert_to_factory_from_bytes, verify_option_a2,
    verify_split_toob, write_atomic_regular_backup,
};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv0 = std::env::args().next();
    if should_auto_run_pid1(argv0.as_deref()) {
        #[cfg(target_os = "linux")]
        option_a2_ffx00::pid1_helper::run_as_pid1();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let code = match args[0].as_str() {
        "inspect" => cmd_inspect(&args[1..]),
        "preflight" => cmd_preflight(&args[1..]),
        "backup-stock" => cmd_backup_stock(&args[1..]),
        "install" => cmd_install(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "revert" => cmd_revert(&args[1..]),
        "flash-helper-exec" => cmd_flash_helper_exec(&args[1..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            1
        }
    };
    ExitCode::from(code as u8)
}

fn print_usage() {
    println!(
        "\
option-a2-ffx00 — Isolated Opt-In Option A2 / Split-TOOB /dev/ffx00 Tool (#46/#53)

USAGE:
  option-a2-ffx00 inspect   --target <PATH>
  option-a2-ffx00 preflight --target <PATH> [--boot1 <PATH>] [--allow-upgrade]
                            [--mtd0 <PATH> --mtd1 <PATH> --mtd2 <PATH>
                             --allow-mtd0-sha256 <HEX> --allow-mtd2-sha256 <HEX>]
  option-a2-ffx00 backup-stock --target <PATH> --factory-sector0 <FILE> --out <FILE>
  option-a2-ffx00 install   --target <PATH> --zimage-dtb <FILE> --factory-sector0 <FILE>
                            [--initramfs <FILE> [--boot1 <PATH>] [--expected-initramfs-sha256 <HEX>] [--backup-stock-out <FILE>]]
                            [--cmdline <STR>] [--expected-stock-sha256 <HEX>] [--expected-zimage-sha256 <HEX>]
                            [--allow-upgrade] [--stage-a-only] [--dry-run]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 verify    --target <PATH> --zimage-dtb <FILE> [--initramfs <FILE>] [--factory-sector0 <FILE>]
                            [--expected-stock-sha256 <HEX>]
  option-a2-ffx00 revert    --target <PATH> [--factory-sector0 <FILE>] [--boot1 <PATH>] [--stock-toob-fallback <FILE>]
                            [--expected-stock-sha256 <HEX>] [--restore-erased-fill] [--scrub-boot1] [--dry-run]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 flash-helper-exec --target <PATH> [--action-env <FILE>]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]"
    );
}

fn next_val(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn cmd_inspect(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--target" => match next_val(args, &mut i, "--target") {
                Ok(v) => target = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("INSPECT_FAIL: {e}");
                    return 1;
                }
            },
            other => {
                eprintln!("INSPECT_FAIL: unknown argument `{other}`");
                return 1;
            }
        }
        i += 1;
    }
    let Some(target) = target else {
        eprintln!("INSPECT_FAIL: `--target <PATH>` is required");
        return 1;
    };

    match inspect_target(&target) {
        Ok(rep) => {
            println!(
                "INSPECT_OK: bytes={} sectors={} block_dev={} sector0_sha256={} stock_1_7788_sha256={} tail_erased_fe={} ibc_sim_ok={}",
                rep.size_bytes,
                rep.total_sectors,
                usize::from(rep.is_block_device),
                rep.sector0_sha256,
                rep.stock_protected_sha256,
                usize::from(rep.tail_is_erased_fe),
                usize::from(rep.ibc_sim_all_ok),
            );
            if let Some(tbl) = rep.toob {
                for (idx, e) in tbl.entries.iter().enumerate() {
                    println!(
                        "  entry[{idx}]: type={} payload_bytes={} start_sector={} num_sectors={} end_excl={}",
                        e.kind,
                        e.payload_bytes,
                        e.start_sector,
                        e.num_sectors,
                        e.start_sector + e.num_sectors
                    );
                }
            } else if let Some(err) = rep.toob_error {
                println!("  toob_status: INVALID ({err})");
            }
            0
        }
        Err(e) => {
            eprintln!("INSPECT_FAIL: {e}");
            2
        }
    }
}

fn cmd_preflight(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut boot1: Option<PathBuf> = None;
    let mut mtd0: Option<PathBuf> = None;
    let mut mtd1: Option<PathBuf> = None;
    let mut mtd2: Option<PathBuf> = None;
    let mut allow_mtd0: Vec<Digest> = Vec::new();
    let mut allow_mtd2: Vec<Digest> = Vec::new();
    let mut allow_upgrade = false;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--mtd0" => mtd0 = Some(PathBuf::from(next_val(args, &mut i, "--mtd0")?)),
                "--mtd1" => mtd1 = Some(PathBuf::from(next_val(args, &mut i, "--mtd1")?)),
                "--mtd2" => mtd2 = Some(PathBuf::from(next_val(args, &mut i, "--mtd2")?)),
                "--allow-mtd0-sha256" => {
                    allow_mtd0.push(Digest::from_hex(&next_val(
                        args,
                        &mut i,
                        "--allow-mtd0-sha256",
                    )?)?);
                }
                "--allow-mtd2-sha256" => {
                    allow_mtd2.push(Digest::from_hex(&next_val(
                        args,
                        &mut i,
                        "--allow-mtd2-sha256",
                    )?)?);
                }
                "--allow-upgrade" => allow_upgrade = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("PREFLIGHT_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("PREFLIGHT_FAIL: `--target <PATH>` is required");
        return 1;
    };

    let mut bl_info = String::from("bootloader_checked=0");
    if mtd0.is_some() || mtd1.is_some() || mtd2.is_some() {
        let (Some(m0), Some(m1), Some(m2)) = (mtd0, mtd1, mtd2) else {
            eprintln!(
                "PREFLIGHT_FAIL: `--mtd0`, `--mtd1`, and `--mtd2` must all be supplied together"
            );
            return 1;
        };
        match verify_bootloader_allowlist(&m0, &m1, &m2, &allow_mtd0, &allow_mtd2) {
            Ok(bl) => {
                bl_info = format!(
                    "bootloader_checked=1 mtd0_sha256={} mtd1_b0=0x{:02x} mtd2_sha256={}",
                    bl.mtd0_sha256, bl.mtd1_first_byte, bl.mtd2_sha256
                );
            }
            Err(e) => {
                eprintln!("PREFLIGHT_FAIL: {e}");
                return 2;
            }
        }
    }

    match verify_clean_canvas(
        &target,
        boot1.as_deref(),
        allow_upgrade,
        DEFAULT_GREENLIGHT_BOOT1_MAGICS,
    ) {
        Ok(cc) => {
            let b1_str = match cc.boot1_state {
                None => "unchecked".to_string(),
                Some(Boot1CanvasState::BlankZero) => "blank_00".to_string(),
                Some(Boot1CanvasState::BlankFf) => "blank_ff".to_string(),
                Some(Boot1CanvasState::ExistingGreenlight(m)) => {
                    format!("greenlight_{}", String::from_utf8_lossy(&m))
                }
            };
            println!(
                "PREFLIGHT_OK: {bl_info} ffx00_tail_erased_fe={} ffx00_existing_a2={} boot1_bytes={} boot1_state={b1_str}",
                usize::from(cc.ffx00_tail_erased_fe),
                usize::from(cc.ffx00_is_existing_option_a2),
                cc.boot1_bytes.unwrap_or(0),
            );
            0
        }
        Err(e) => {
            eprintln!("PREFLIGHT_FAIL: {e}");
            2
        }
    }
}

fn cmd_backup_stock(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--out" => out_path = Some(PathBuf::from(next_val(args, &mut i, "--out")?)),
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("BACKUP_STOCK_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(target), Some(factory_s0), Some(out_path)) = (target, factory_s0, out_path) else {
        eprintln!("BACKUP_STOCK_FAIL: `--target`, `--factory-sector0`, and `--out` are required");
        return 1;
    };

    match extract_stock_toob_image(&target, &factory_s0) {
        Ok((bytes, stock_1_7788_sha)) => {
            let stock_0_7783_sha = match write_atomic_regular_backup(&out_path, &bytes) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("BACKUP_STOCK_FAIL: {e}");
                    return 2;
                }
            };
            println!(
                "BACKUP_STOCK_OK: bytes={} stock_0_7783_sha256={} stock_1_7788_sha256={}",
                bytes.len(),
                stock_0_7783_sha,
                stock_1_7788_sha
            );
            0
        }
        Err(e) => {
            eprintln!("BACKUP_STOCK_FAIL: {e}");
            2
        }
    }
}

fn cmd_install(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut zimage: Option<PathBuf> = None;
    let mut initramfs: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut expected_initramfs_sha256: Option<Digest> = None;
    let mut embed_stock_cpio = true;
    let mut backup_stock_out: Option<PathBuf> = None;
    let mut boot1_path: Option<PathBuf> = None;
    let mut require_clean_canvas = true;
    let mut opts = InstallOptions {
        cmdline: DEFAULT_LINUX7_CMDLINE.to_string(),
        dry_run: false,
        ..InstallOptions::default()
    };

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--zimage-dtb" | "--kernel" => {
                    zimage = Some(PathBuf::from(next_val(args, &mut i, "--zimage-dtb")?))
                }
                "--initramfs" => {
                    initramfs = Some(PathBuf::from(next_val(args, &mut i, "--initramfs")?))
                }
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--cmdline" => opts.cmdline = next_val(args, &mut i, "--cmdline")?,
                "--expected-stock-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stock-sha256")?;
                    opts.expected_stock_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--expected-zimage-sha256" | "--expected-kernel-sha256" => {
                    let h = next_val(args, &mut i, "--expected-zimage-sha256")?;
                    opts.expected_zimage_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--expected-initramfs-sha256" => {
                    let h = next_val(args, &mut i, "--expected-initramfs-sha256")?;
                    expected_initramfs_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--no-embed-stock" => embed_stock_cpio = false,
                "--boot1" => boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--backup-stock-out" => {
                    backup_stock_out =
                        Some(PathBuf::from(next_val(args, &mut i, "--backup-stock-out")?))
                }
                "--skip-clean-canvas" => require_clean_canvas = false,
                "--allow-upgrade" => opts.allow_upgrade_from_option_a2 = true,
                "--stage-a-only" => opts.stage_a_only = true,
                "--dry-run" => opts.dry_run = true,
                "--allow-regular-file" => opts.auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => opts.auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    opts.auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("INSTALL_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(target), Some(zimage), Some(factory_s0)) = (target, zimage, factory_s0) else {
        eprintln!(
            "INSTALL_FAIL: `--target`, `--zimage-dtb`, and `--factory-sector0` are all required"
        );
        return 1;
    };

    if let Some(initramfs_path) = initramfs {
        let split_opts = SplitInstallOptions {
            cmdline: opts.cmdline,
            expected_stock_sha256: opts.expected_stock_sha256,
            expected_kernel_sha256: opts.expected_zimage_sha256,
            expected_initramfs_sha256,
            embed_stock_cpio,
            backup_stock_out,
            boot1_path,
            require_clean_canvas,
            allow_upgrade_from_option_a2: opts.allow_upgrade_from_option_a2,
            stage_a_only: opts.stage_a_only,
            dry_run: opts.dry_run,
            auth: opts.auth,
        };
        return match install_split_toob(&target, &zimage, &initramfs_path, &factory_s0, &split_opts)
        {
            Ok(rep) => {
                let mzf1_tag = match rep.mzf1_outcome {
                    None => "none".to_string(),
                    Some(Mzf1AnchorOutcome::WrittenFresh { boot1_factory_fill }) => {
                        format!("written_fill_0x{boot1_factory_fill:02x}")
                    }
                    Some(Mzf1AnchorOutcome::Preserved {
                        boot1_factory_fill,
                        healed_slot,
                    }) => format!(
                        "preserved_fill_0x{boot1_factory_fill:02x}_healed_{}",
                        usize::from(healed_slot)
                    ),
                    Some(Mzf1AnchorOutcome::DryRun {
                        already_present,
                        boot1_factory_fill,
                    }) => format!(
                        "dryrun_present_{}_fill_0x{boot1_factory_fill:02x}",
                        usize::from(already_present)
                    ),
                };
                println!(
                    "SPLIT_INSTALL_OK: dry_run={} stage_a_only={} sector0_flipped={} stage0_reverted_stock={} kernel_bytes={} kernel_sectors={} initrd_start={} initrd_bytes={} initrd_sectors={} embedded_stock_cpio={} tail_margin_sectors={} mzf1={mzf1_tag} kernel_sha256={} base_initramfs_sha256={} initrd_total_sha256={} stock_1_7788_sha256={} new_sector0_sha256={}",
                    usize::from(rep.dry_run),
                    usize::from(rep.stage_a_only),
                    usize::from(rep.sector0_flipped),
                    usize::from(rep.stage0_reverted_stock),
                    rep.kernel_bytes,
                    rep.kernel_sectors,
                    rep.initrd_start_sector,
                    rep.initrd_bytes,
                    rep.initrd_sectors,
                    usize::from(rep.embedded_stock_cpio),
                    rep.tail_margin_sectors,
                    rep.kernel_sha256,
                    rep.base_initramfs_sha256,
                    rep.initrd_total_sha256,
                    rep.stock_protected_sha256,
                    rep.new_sector0_sha256,
                );
                0
            }
            Err(e) => {
                eprintln!("INSTALL_FAIL: {e}");
                2
            }
        };
    }

    match install_option_a2(&target, &zimage, &factory_s0, &opts) {
        Ok(rep) => {
            println!(
                "INSTALL_OK: dry_run={} stage_a_only={} sector0_flipped={} zimage_bytes={} zimage_sectors={} tail_margin_sectors={} zimage_sha256={} stock_1_7788_sha256={} new_sector0_sha256={}",
                usize::from(rep.dry_run),
                usize::from(rep.stage_a_only),
                usize::from(rep.sector0_flipped),
                rep.zimage_bytes,
                rep.zimage_sectors,
                rep.tail_margin_sectors,
                rep.zimage_sha256,
                rep.stock_protected_sha256,
                rep.new_sector0_sha256,
            );
            0
        }
        Err(e) => {
            eprintln!("INSTALL_FAIL: {e}");
            2
        }
    }
}

fn cmd_verify(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut zimage: Option<PathBuf> = None;
    let mut initramfs: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut expected_stock: Option<Digest> = None;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--zimage-dtb" | "--kernel" => {
                    zimage = Some(PathBuf::from(next_val(args, &mut i, "--zimage-dtb")?))
                }
                "--initramfs" => {
                    initramfs = Some(PathBuf::from(next_val(args, &mut i, "--initramfs")?))
                }
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--expected-stock-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stock-sha256")?;
                    expected_stock = Some(Digest::from_hex(&h)?);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("VERIFY_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(target), Some(zimage)) = (target, zimage) else {
        eprintln!("VERIFY_FAIL: `--target` and `--zimage-dtb` are required");
        return 1;
    };

    if let Some(initramfs_path) = initramfs {
        return match verify_split_toob(
            &target,
            &zimage,
            &initramfs_path,
            factory_s0.as_deref(),
            expected_stock,
        ) {
            Ok(rep) => {
                println!(
                    "SPLIT_VERIFY_OK: sector0_sha256={} stock_1_7788_sha256={} kernel_sha256={} base_initramfs_sha256={} initrd_total_sha256={} embedded_stock_ok={} kernel_bytes={} initrd_start={} initrd_bytes={} tail_margin_sectors={} cmdline={:?}",
                    rep.sector0_sha256,
                    rep.stock_protected_sha256,
                    rep.kernel_sha256,
                    rep.base_initramfs_sha256,
                    rep.initrd_total_sha256,
                    usize::from(rep.embedded_stock_verified),
                    rep.kernel_bytes,
                    rep.initrd_start_sector,
                    rep.initrd_bytes,
                    rep.tail_margin_sectors,
                    rep.cmdline,
                );
                0
            }
            Err(e) => {
                eprintln!("VERIFY_FAIL: {e}");
                2
            }
        };
    }

    match verify_option_a2(&target, &zimage, expected_stock) {
        Ok(rep) => {
            println!(
                "VERIFY_OK: sector0_sha256={} stock_1_7788_sha256={} zimage_sha256={} zimage_bytes={} start_sector={} sectors={} tail_margin_sectors={} cmdline={:?}",
                rep.sector0_sha256,
                rep.stock_protected_sha256,
                rep.zimage_sha256,
                rep.zimage_bytes,
                rep.zimage_start_sector,
                rep.zimage_sectors,
                rep.tail_margin_sectors,
                rep.cmdline,
            );
            0
        }
        Err(e) => {
            eprintln!("VERIFY_FAIL: {e}");
            2
        }
    }
}

fn cmd_revert(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut factory_s0: Option<PathBuf> = None;
    let mut stock_toob_fallback: Option<PathBuf> = None;
    let mut opts = RevertOptions {
        dry_run: false,
        auth: WriteSafetyAuth::default(),
        ..RevertOptions::default()
    };

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--factory-sector0" => {
                    factory_s0 = Some(PathBuf::from(next_val(args, &mut i, "--factory-sector0")?))
                }
                "--boot1" => {
                    opts.boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?))
                }
                "--stock-toob-fallback" => {
                    stock_toob_fallback = Some(PathBuf::from(next_val(
                        args,
                        &mut i,
                        "--stock-toob-fallback",
                    )?))
                }
                "--expected-stock-sha256" => {
                    let h = next_val(args, &mut i, "--expected-stock-sha256")?;
                    opts.expected_stock_sha256 = Some(Digest::from_hex(&h)?);
                }
                "--restore-erased-fill" => opts.restore_erased_fill = true,
                "--scrub-boot1" => opts.scrub_boot1 = true,
                "--dry-run" => opts.dry_run = true,
                "--allow-regular-file" => opts.auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => opts.auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    opts.auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("REVERT_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("REVERT_FAIL: `--target` is required");
        return 1;
    };

    let (res, s0_src) = if let Some(ref f_s0) = factory_s0 {
        (revert_to_factory(&target, f_s0, &opts), "file")
    } else if opts.boot1_path.is_some() || stock_toob_fallback.is_some() {
        match resolve_factory_sector0_with_fallback(
            opts.boot1_path.as_deref(),
            stock_toob_fallback.as_deref(),
        ) {
            Ok(resolved) => {
                if opts.expected_stock_sha256.is_none() {
                    opts.expected_stock_sha256 = resolved.stock_protected_sha256;
                }
                let src_label = match resolved.source {
                    FactorySector0Source::Boot1Mzf1 { .. } => "boot1_mzf1",
                    FactorySector0Source::StockToobFallback => "stock_toob_fallback",
                };
                (
                    revert_to_factory_from_bytes(&target, &resolved.factory_sector0, &opts),
                    src_label,
                )
            }
            Err(e) => {
                eprintln!("REVERT_FAIL: {e}");
                return 2;
            }
        }
    } else {
        eprintln!(
            "REVERT_FAIL: provide `--factory-sector0 <FILE>` or `--boot1 <PATH>` / `--stock-toob-fallback <FILE>`"
        );
        return 1;
    };

    match res {
        Ok(rep) => {
            let boot1_str = match rep.boot1_scrub {
                Some(ref s) => format!(
                    " boot1_scrubbed=1 boot1_fill=0x{:02x} boot1_sha256={}",
                    s.fill_byte, s.full_boot1_sha256
                ),
                None => String::from(" boot1_scrubbed=0"),
            };
            println!(
                "REVERT_OK: dry_run={} restored_erased_fill={} sector0_source={s0_src} factory_sector0_sha256={} stock_1_7788_sha256={} full_image_sha256={}{boot1_str}",
                usize::from(rep.dry_run),
                usize::from(rep.restored_erased_fill),
                rep.factory_sector0_sha256,
                rep.stock_protected_sha256,
                rep.full_image_sha256,
            );
            0
        }
        Err(e) => {
            eprintln!("REVERT_FAIL: {e}");
            2
        }
    }
}

fn cmd_flash_helper_exec(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut action_env = PathBuf::from(DEFAULT_ACTION_ENV_PATH);
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--action-env" => {
                    action_env = PathBuf::from(next_val(args, &mut i, "--action-env")?)
                }
                "--allow-regular-file" => auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("GL_FLASH_HELPER_FAIL: `--target <PATH>` is required");
        return 1;
    };

    let cfg = match load_action_env(&action_env) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            return 2;
        }
    };
    match execute_flash_helper_action(&cfg, &target, auth) {
        Ok(rep) => {
            println!("GL_FLASH_HELPER_OK: action={} {}", rep.action, rep.detail);
            0
        }
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            2
        }
    }
}
