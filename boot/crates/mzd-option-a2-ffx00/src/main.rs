// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI for isolated opt-in Option A2 / Split-TOOB `/dev/ffx00` tool (Gate 2A/2B, #46/#53).

use mzd_boot_layout::boot_state::SlotBootMode;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, RecoveryStage,
    load_recovery_journal,
};
use mzd_boot_layout::{
    DiskGeometry, FSCK_RELFS_BIN, MKFS_RELFS_BIN, RELFS_BULK_RESTORE_MOUNT_OPTS, ShrinkPolicy,
    build_fsck_relfs_args, build_mkfs_relfs_args, validate_relfs_mount_opts,
};
#[cfg(target_os = "linux")]
use option_a2_ffx00::blkpg;
use option_a2_ffx00::mzf1::{
    FactorySector0Source, Mzf1AnchorOutcome, resolve_factory_sector0_with_fallback,
};
use option_a2_ffx00::path_a::{
    MzdBootPayloadSpec, PathAInstallOptions, PathAOps, PathAProgressPhase, PathAUninstallOptions,
    SlotOsInstallSpec, execute_path_a_ab_swap, execute_path_a_install_or_resume,
    execute_path_a_uninstall_or_resume,
};
use option_a2_ffx00::pid1_helper::{
    DEFAULT_ACTION_ENV_PATH, execute_flash_helper_action, load_action_env, should_auto_run_pid1,
};
use option_a2_ffx00::preflight::{
    Boot1CanvasState, DEFAULT_GREENLIGHT_BOOT1_MAGICS, verify_bootloader_allowlist,
    verify_clean_canvas,
};
use option_a2_ffx00::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind};
use option_a2_ffx00::sha256::Digest;
use option_a2_ffx00::{
    DEFAULT_LINUX7_CMDLINE, FFX00_TOTAL_BYTES, InstallOptions, OptionA2Error, RevertOptions,
    SplitInstallOptions, WriteSafetyAuth, extract_stock_toob_image, inspect_target,
    install_option_a2, install_split_toob, revert_to_factory, revert_to_factory_from_bytes,
    verify_option_a2, verify_split_toob, write_atomic_regular_backup,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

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
        "path-a-install" => cmd_path_a_install(&args[1..]),
        "path-a-swap" => cmd_path_a_swap(&args[1..]),
        "path-a-uninstall" => cmd_path_a_uninstall(&args[1..]),
        "stage2-menu" => cmd_stage2_menu(&args[1..]),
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
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 path-a-install --target <FFX00> --mbr-dev <MMCBLK0> --p1-dev <P1_DEV> --p1-dir <DIR>
                            --p3-dev <P3_DEV> --p3-dir <DIR> --scratch-dir <DIR> (--rootfs-dir <DIR> | --rootfs-tar <FILE> [--rootfs-tar-sha256 <HEX>])
                            --os-name <NAME> [--os-version <VER>] --mzd-boot-kernel <FILE> --mzd-boot-initramfs <FILE>
                            [--cmdline <STR>] [--boot1 <PATH>] [--boot-mode switch_root|kexec [--kexec-kernel <F> --kexec-dtb <F> [--kexec-initramfs <F>]]]
                            [--min-scratch-bytes <N>] [--progress-file <PATH>]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 path-a-swap --p3-dir <DIR> (--rootfs-dir <DIR> | --rootfs-tar <FILE> [--rootfs-tar-sha256 <HEX>]) --os-name <NAME> [--os-version <VER>]
                            [--boot-mode switch_root|kexec [--kexec-kernel <F> --kexec-dtb <F> [--kexec-initramfs <F>]]] [--cmdline <STR>]
                            [--target <FFX00> --mzd-boot-kernel <FILE> --mzd-boot-initramfs <FILE> [--boot1 <PATH>]]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 path-a-uninstall --target <FFX00> --mbr-dev <MMCBLK0> --p1-dev <P1_DEV> --p1-dir <DIR>
                            --p3-dir <DIR> --scratch-dir <DIR> --os-name <NAME> [--boot1 <PATH>]
                            [--stock-toob-fallback <FILE>] [--min-scratch-bytes <N>] [--progress-file <PATH>]
                            [--allow-regular-file | --i-have-human-signoff-and-backup --confirm-device-size {FFX00_TOTAL_BYTES}]
  option-a2-ffx00 stage2-menu [--initial-screen menu|confirm-install|confirm-restore|recovery]
                            [--p3-dir <DIR>] [--data-dir <DIR>] [--target <FFX00>] [--boot1 <PATH>]
                            [--carrier-bin <PATH>] [--kexec-module <PATH>] [--bench-stdin] [--dry-run]"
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

#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
const CLI_O_NOFOLLOW: i32 = 0o100000;
#[cfg(target_os = "linux")]
#[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
const CLI_O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(target_os = "linux"))]
const CLI_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
fn ensure_ext4_kernel_module_loaded() -> Result<(), OptionA2Error> {
    if let Ok(fs_txt) = fs::read_to_string("/proc/filesystems")
        && fs_txt
            .lines()
            .any(|line| line.split_whitespace().last() == Some("ext4"))
    {
        return Ok(());
    }
    // Stock 3.0.35 ships ext4 as loadable modules (`mbcache -> jbd2 -> ext4`); try `modprobe ext4`
    // first, then direct `insmod` in verified dependency order (P0-3).
    if Command::new("modprobe")
        .arg("ext4")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Ok(());
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "3.0.35".to_string());
    let mods = option_a2_ffx00::pid1_helper::resolve_ext4_module_paths(Path::new("/"), &release);
    for m in &mods {
        if m.is_file() {
            let _ = Command::new("insmod").arg(m).output();
        }
    }
    if let Ok(fs_txt) = fs::read_to_string("/proc/filesystems")
        && fs_txt
            .lines()
            .any(|line| line.split_whitespace().last() == Some("ext4"))
    {
        return Ok(());
    }
    Err(OptionA2Error::Io(
        "ext4 filesystem not available in /proc/filesystems and failed to load mbcache/jbd2/ext4 modules".to_string(),
    ))
}

#[cfg(not(target_os = "linux"))]
fn ensure_ext4_kernel_module_loaded() -> Result<(), OptionA2Error> {
    Ok(())
}

fn json_escape_cli(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn clear_dir_contents(dir: &Path) -> Result<(), OptionA2Error> {
    if !dir.exists() {
        fs::create_dir_all(dir)
            .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", dir.display())))?;
        return Ok(());
    }
    for ent in fs::read_dir(dir)
        .map_err(|e| OptionA2Error::Io(format!("read_dir {}: {e}", dir.display())))?
    {
        let ent = ent.map_err(|e| OptionA2Error::Io(format!("dir entry: {e}")))?;
        let p = ent.path();
        let meta = fs::symlink_metadata(&p)
            .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", p.display())))?;
        if meta.file_type().is_dir() {
            fs::remove_dir_all(&p)
                .map_err(|e| OptionA2Error::Io(format!("rm -rf {}: {e}", p.display())))?;
        } else {
            fs::remove_file(&p)
                .map_err(|e| OptionA2Error::Io(format!("rm {}: {e}", p.display())))?;
        }
    }
    Ok(())
}

fn run_checked_cmd(bin: &str, args: &[String], ctx: &str) -> Result<(), OptionA2Error> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| OptionA2Error::Io(format!("{ctx}: exec {bin}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(OptionA2Error::Io(format!(
            "{ctx}: `{bin}` exited {}: {} {}",
            out.status,
            stdout.trim(),
            stderr.trim()
        )));
    }
    Ok(())
}

fn find_mkfs_ext4_bin() -> &'static str {
    for cand in ["/sbin/mkfs.ext4", "/usr/sbin/mkfs.ext4", "/sbin/mke2fs"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "mkfs.ext4"
}

fn normalize_mount_path(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unescape_proc_mount_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let v =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_mount_source_from_mounts(mounts_text: &str, dir: &Path) -> Option<PathBuf> {
    let needle = normalize_mount_path(dir);
    let mut best: Option<(usize, PathBuf)> = None;
    for line in mounts_text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(src_raw), Some(mp_raw)) = (fields.next(), fields.next()) else {
            continue;
        };
        let src = unescape_proc_mount_field(src_raw);
        let mp = normalize_mount_path(Path::new(&unescape_proc_mount_field(mp_raw)));
        let matches = mp == needle
            || (mp == "/" && needle.starts_with('/'))
            || (needle.len() > mp.len()
                && needle.starts_with(&mp)
                && needle.as_bytes()[mp.len()] == b'/');
        if matches
            && best
                .as_ref()
                .is_none_or(|(best_len, _)| mp.len() >= *best_len)
        {
            best = Some((mp.len(), PathBuf::from(src)));
        }
    }
    best.map(|(_, src)| src)
        .filter(|src| src.to_string_lossy().starts_with("/dev/"))
}

fn resolve_mount_source(dir: &Path) -> Option<PathBuf> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    resolve_mount_source_from_mounts(&mounts, &canon)
}

fn is_path_mounted(dir: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let needle = normalize_mount_path(dir);
    mounts.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .map(|mp| normalize_mount_path(Path::new(mp)) == needle)
            .unwrap_or(false)
    })
}

fn uninstall_needs_p3_mount(journal_path: &Path) -> bool {
    if !journal_path.is_file() {
        return true;
    }
    matches!(
        load_recovery_journal(journal_path),
        Ok(j) if j.operation == RecoveryOperation::Uninstall
            && j.stage == RecoveryStage::UninstallBackupP1Started
    )
}

fn mount_ext4_partition(dev: &Path, dir: &Path, ro: bool, ctx: &str) -> Result<(), OptionA2Error> {
    ensure_ext4_kernel_module_loaded()?;
    fs::create_dir_all(dir)
        .map_err(|err| OptionA2Error::Io(format!("mkdir {}: {err}", dir.display())))?;
    let opts = if ro {
        "ro,noatime,nodiratime,nosuid,nodev"
    } else {
        "rw,async,noatime,nodiratime,nosuid,nodev"
    };
    run_checked_cmd(
        "mount",
        &[
            "-t".to_string(),
            "ext4".to_string(),
            "-o".to_string(),
            opts.to_string(),
            dev.to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ],
        ctx,
    )
}

fn ensure_unmounted(dir: &Path, ctx: &str) -> Result<(), OptionA2Error> {
    if !is_path_mounted(dir) {
        return Ok(());
    }
    run_checked_cmd("umount", &[dir.to_string_lossy().into_owned()], ctx)?;
    if is_path_mounted(dir) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "{ctx}: {} remained mounted after umount (refusing destructive format)",
            dir.display()
        )));
    }
    Ok(())
}

struct StockPathAOps {
    scratch_dir: PathBuf,
    mbr_dev: PathBuf,
    p1_dev: PathBuf,
    p1_dir: PathBuf,
    p3_dev: PathBuf,
    p3_dir: PathBuf,
    ffx00_path: PathBuf,
    boot1_path: Option<PathBuf>,
    auth: WriteSafetyAuth,
    progress_file: Option<PathBuf>,
    progress_throttle: option_a2_ffx00::path_a::ProgressEmitThrottle,
}

impl PathAOps for StockPathAOps {
    fn disk_geometry(&self) -> DiskGeometry {
        DiskGeometry::hardware_mmc04g()
    }

    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(CLI_O_NOFOLLOW)
            .open(&self.mbr_dev)
            .map_err(|e| OptionA2Error::Io(format!("open MBR {}: {e}", self.mbr_dev.display())))?;
        let mut buf = [0u8; 512];
        f.read_exact_at(&mut buf, 0)
            .map_err(|e| OptionA2Error::Io(format!("read MBR {}: {e}", self.mbr_dev.display())))?;
        Ok(buf)
    }

    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
        if !self.auth.allow_regular_file {
            let live_ffx_bytes = option_a2_ffx00::probe_ffx00_size_bytes(&self.ffx00_path)?;
            if !self.auth.human_signoff_and_backup
                || self.auth.confirmed_device_size != Some(live_ffx_bytes)
            {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "refusing live MBR write without --i-have-human-signoff-and-backup --confirm-device-size {live_ffx_bytes}"
                )));
            }
            if self.mbr_dev != Path::new("/dev/mmcblk0") {
                return Err(OptionA2Error::ForbiddenTarget(format!(
                    "live Path A MBR target must be /dev/mmcblk0 (got {})",
                    self.mbr_dev.display()
                )));
            }
            // Fail closed if p1 or p3 cannot be cleanly unmounted before mutating MBR!
            ensure_unmounted(&self.p1_dir, "pre-mbr-p1-umount")?;
            ensure_unmounted(&self.p3_dir, "pre-mbr-p3-umount")?;
        }

        let meta = fs::symlink_metadata(&self.mbr_dev)
            .map_err(|e| OptionA2Error::Io(format!("lstat MBR {}: {e}", self.mbr_dev.display())))?;
        if meta.file_type().is_symlink() {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "refusing symlinked MBR target {}",
                self.mbr_dev.display()
            )));
        }
        if !self.auth.allow_regular_file && !meta.file_type().is_block_device() {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "MBR target {} is not a block device (pass --allow-regular-file for offline tests)",
                self.mbr_dev.display()
            )));
        }

        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(CLI_O_NOFOLLOW)
            .open(&self.mbr_dev)
            .map_err(|e| {
                OptionA2Error::Io(format!("open RW MBR {}: {e}", self.mbr_dev.display()))
            })?;
        f.write_all_at(mbr, 0)
            .map_err(|e| OptionA2Error::Io(format!("write MBR {}: {e}", self.mbr_dev.display())))?;
        f.sync_all()
            .map_err(|e| OptionA2Error::Io(format!("fsync MBR {}: {e}", self.mbr_dev.display())))?;
        let mut rb = [0u8; 512];
        f.read_exact_at(&mut rb, 0).map_err(|e| {
            OptionA2Error::Io(format!("readback MBR {}: {e}", self.mbr_dev.display()))
        })?;
        if rb != *mbr {
            return Err(OptionA2Error::IntegrityMismatch(
                "512-byte MBR readback mismatch after write".to_string(),
            ));
        }

        #[cfg(target_os = "linux")]
        if !self.auth.allow_regular_file {
            // Update p1 and p3 in live kernel via BLKPG without disturbing mounted mmcblk0p2!
            let _ = blkpg::sync_p1_p3_from_mbr(&f, mbr)?;
        }
        drop(f);
        Ok(())
    }

    fn p1_dir(&self) -> &Path {
        &self.p1_dir
    }

    fn p3_dir(&self) -> &Path {
        &self.p3_dir
    }

    fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return clear_dir_contents(&self.p1_dir);
        }
        let dev_str = self.p1_dev.to_string_lossy();
        let mkfs_args = build_mkfs_relfs_args(&dev_str)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        ensure_unmounted(&self.p1_dir, "format-p1-umount")?;
        run_checked_cmd(MKFS_RELFS_BIN, &mkfs_args, "mkfs.relfs")?;
        fs::create_dir_all(&self.p1_dir)
            .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", self.p1_dir.display())))?;
        validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        let mount_opts = format!("noatime,{RELFS_BULK_RESTORE_MOUNT_OPTS}");
        run_checked_cmd(
            "mount",
            &[
                "-t".to_string(),
                "relfs".to_string(),
                "-o".to_string(),
                mount_opts,
                dev_str.into_owned(),
                self.p1_dir.to_string_lossy().into_owned(),
            ],
            "mount-p1-relfs-rw",
        )
    }

    fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return Ok(());
        }
        let dev_str = self.p1_dev.to_string_lossy();
        let fsck_args = build_fsck_relfs_args(&dev_str, false)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        let _ = Command::new("sync").status();
        ensure_unmounted(&self.p1_dir, "fsck-p1-umount")?;
        run_checked_cmd(FSCK_RELFS_BIN, &fsck_args, "fsck.relfs")?;
        run_checked_cmd(
            "mount",
            &[
                "-t".to_string(),
                "relfs".to_string(),
                "-o".to_string(),
                "ro,noatime".to_string(),
                dev_str.into_owned(),
                self.p1_dir.to_string_lossy().into_owned(),
            ],
            "mount-p1-relfs-ro-verify",
        )
    }

    fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return clear_dir_contents(&self.p3_dir);
        }
        let p3_dev_str = self.p3_dev.to_string_lossy().into_owned();
        let mkfs_args = option_a2_ffx00::pid1_helper::build_mkfs_ext4_args(&p3_dev_str)?;
        ensure_unmounted(&self.p3_dir, "format-p3-umount")?;
        let mkfs_bin = find_mkfs_ext4_bin();
        run_checked_cmd(mkfs_bin, &mkfs_args, "mkfs.ext4")?;
        mount_ext4_partition(&self.p3_dev, &self.p3_dir, false, "mount-p3-ext4-rw")
    }

    fn ffx00_path(&self) -> &Path {
        &self.ffx00_path
    }

    fn boot1_path(&self) -> Option<&Path> {
        self.boot1_path.as_deref()
    }

    fn write_auth(&self) -> WriteSafetyAuth {
        self.auth
    }

    fn sync_scratch_media(&mut self) -> Result<(), String> {
        if self.auth.allow_regular_file {
            // Offline host/CI test mode: fsync the scratch directory directly without stalling
            // the host with a global kernel `sync()`.
            let f = fs::File::open(&self.scratch_dir)
                .map_err(|e| format!("open scratch dir {}: {e}", self.scratch_dir.display()))?;
            if let Err(e) = f.sync_all()
                && !matches!(e.raw_os_error(), Some(22) | Some(45) | Some(95))
            {
                return Err(format!(
                    "fsync scratch dir {}: {e}",
                    self.scratch_dir.display()
                ));
            }
            return Ok(());
        }
        let dev = resolve_mount_source(&self.scratch_dir);
        if dev.is_none() {
            eprintln!(
                "GL_SCRATCH_SYNC_WARN: could not resolve /dev/* block device for {} from /proc/mounts; running kernel sync() barrier only",
                self.scratch_dir.display()
            );
        }
        option_a2_ffx00::pid1_helper::sync_scratch_media_device(dev.as_deref())
    }

    fn on_progress(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute_p1_copy: bool,
    ) {
        let (kind, mono_pct) = self.progress_throttle.classify_monotonic(
            phase,
            pct,
            eta,
            multi_minute_p1_copy,
            std::time::Instant::now(),
        );
        if matches!(kind, option_a2_ffx00::path_a::ProgressEmitKind::Skip) {
            return;
        }
        let eta_txt = eta.unwrap_or("");
        println!(
            "PATH_A_PROGRESS: phase={} pct={} eta={} multi_minute={}",
            phase.label(),
            mono_pct,
            eta_txt,
            usize::from(multi_minute_p1_copy)
        );
        if matches!(
            kind,
            option_a2_ffx00::path_a::ProgressEmitKind::FullUiAndSerial
        ) && let Some(ref pfile) = self.progress_file
        {
            let tmp = pfile.with_extension(format!("tmp.{}", std::process::id()));
            let payload = format!(
                "{{\"phase\":\"{}\",\"pct\":{},\"eta\":\"{}\",\"multiMinute\":{}}}\n",
                json_escape_cli(phase.label()),
                mono_pct,
                json_escape_cli(eta_txt),
                if multi_minute_p1_copy {
                    "true"
                } else {
                    "false"
                }
            );
            if let Ok(mut f) = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
            {
                if f.write_all(payload.as_bytes()).is_ok() {
                    let _ = fs::rename(&tmp, pfile);
                } else {
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }
}

fn cmd_path_a_install(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut mbr_dev = PathBuf::from("/dev/mmcblk0");
    let mut p1_dev = PathBuf::from("/dev/mmcblk0p1");
    let mut p1_dir = PathBuf::from("/tmp/mnt/resources");
    let mut p3_dev = PathBuf::from("/dev/mmcblk0p3");
    let mut p3_dir = PathBuf::from("/tmp/mzd-p3");
    let mut scratch_dir: Option<PathBuf> = None;
    let mut rootfs_dir: Option<PathBuf> = None;
    let mut rootfs_tar: Option<PathBuf> = None;
    let mut rootfs_tar_sha256: Option<Digest> = None;
    let mut os_id: Option<String> = None;
    let mut os_name = String::from("<unnamed>");
    let mut os_version: Option<String> = None;
    let mut boot_mode = SlotBootMode::SwitchRoot;
    let mut kexec_kernel: Option<PathBuf> = None;
    let mut kexec_dtb: Option<PathBuf> = None;
    let mut kexec_initramfs: Option<PathBuf> = None;
    let mut mb_kernel: Option<PathBuf> = None;
    let mut mb_initramfs: Option<PathBuf> = None;
    let mut cmdline = DEFAULT_LINUX7_CMDLINE.to_string();
    let mut boot1: Option<PathBuf> = None;
    let mut min_scratch_bytes = MIN_SCRATCH_FREE_BYTES;
    let mut progress_file: Option<PathBuf> = None;
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--mbr-dev" => mbr_dev = PathBuf::from(next_val(args, &mut i, "--mbr-dev")?),
                "--p1-dev" => p1_dev = PathBuf::from(next_val(args, &mut i, "--p1-dev")?),
                "--p1-dir" => p1_dir = PathBuf::from(next_val(args, &mut i, "--p1-dir")?),
                "--p3-dev" => p3_dev = PathBuf::from(next_val(args, &mut i, "--p3-dev")?),
                "--p3-dir" => p3_dir = PathBuf::from(next_val(args, &mut i, "--p3-dir")?),
                "--scratch-dir" => {
                    scratch_dir = Some(PathBuf::from(next_val(args, &mut i, "--scratch-dir")?))
                }
                "--rootfs-dir" => {
                    rootfs_dir = Some(PathBuf::from(next_val(args, &mut i, "--rootfs-dir")?))
                }
                "--rootfs-tar" => {
                    rootfs_tar = Some(PathBuf::from(next_val(args, &mut i, "--rootfs-tar")?))
                }
                "--rootfs-tar-sha256" => {
                    let raw = next_val(args, &mut i, "--rootfs-tar-sha256")?;
                    rootfs_tar_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --rootfs-tar-sha256: {e}"))?,
                    );
                }
                "--os-id" => {
                    let raw = next_val(args, &mut i, "--os-id")?;
                    if !mzd_boot_layout::boot_state::is_valid_os_id(&raw) {
                        return Err(format!("invalid --os-id `{raw}`"));
                    }
                    os_id = Some(raw);
                }
                "--os-name" => os_name = next_val(args, &mut i, "--os-name")?,
                "--os-version" => os_version = Some(next_val(args, &mut i, "--os-version")?),
                "--boot-mode" => {
                    let raw = next_val(args, &mut i, "--boot-mode")?;
                    boot_mode = SlotBootMode::parse(&raw)
                        .ok_or_else(|| format!("invalid --boot-mode `{raw}`"))?;
                }
                "--kexec-kernel" => {
                    kexec_kernel = Some(PathBuf::from(next_val(args, &mut i, "--kexec-kernel")?))
                }
                "--kexec-dtb" => {
                    kexec_dtb = Some(PathBuf::from(next_val(args, &mut i, "--kexec-dtb")?))
                }
                "--kexec-initramfs" => {
                    kexec_initramfs =
                        Some(PathBuf::from(next_val(args, &mut i, "--kexec-initramfs")?))
                }
                "--mzd-boot-kernel" => {
                    mb_kernel = Some(PathBuf::from(next_val(args, &mut i, "--mzd-boot-kernel")?))
                }
                "--mzd-boot-initramfs" => {
                    mb_initramfs = Some(PathBuf::from(next_val(
                        args,
                        &mut i,
                        "--mzd-boot-initramfs",
                    )?))
                }
                "--cmdline" => cmdline = next_val(args, &mut i, "--cmdline")?,
                "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--min-scratch-bytes" => {
                    let raw = next_val(args, &mut i, "--min-scratch-bytes")?;
                    min_scratch_bytes = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --min-scratch-bytes `{raw}`"))?;
                }
                "--progress-file" => {
                    progress_file = Some(PathBuf::from(next_val(args, &mut i, "--progress-file")?))
                }
                "--allow-regular-file" => auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    auth.confirmed_device_size = Some(
                        raw.parse::<u64>()
                            .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?,
                    );
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("PATH_A_INSTALL_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let rootfs_source = match (rootfs_dir, rootfs_tar, rootfs_tar_sha256) {
        (Some(_), Some(_), _) => {
            eprintln!("PATH_A_INSTALL_FAIL: --rootfs-dir and --rootfs-tar are mutually exclusive");
            return 1;
        }
        (Some(_), None, Some(_)) => {
            eprintln!("PATH_A_INSTALL_FAIL: --rootfs-tar-sha256 requires --rootfs-tar");
            return 1;
        }
        (Some(d), None, None) => option_a2_ffx00::path_a::RootfsSource::Directory(d),
        (None, Some(t), sha) => option_a2_ffx00::path_a::RootfsSource::TarFile {
            path: t,
            expected_sha256: sha,
        },
        (None, None, _) => {
            eprintln!("PATH_A_INSTALL_FAIL: one of --rootfs-dir or --rootfs-tar is required");
            return 1;
        }
    };

    let (Some(ffx00_path), Some(scratch_dir), Some(mb_k), Some(mb_ir)) =
        (target, scratch_dir, mb_kernel, mb_initramfs)
    else {
        eprintln!(
            "PATH_A_INSTALL_FAIL: --target, --scratch-dir, --rootfs-dir|--rootfs-tar, --mzd-boot-kernel, and --mzd-boot-initramfs are required"
        );
        return 1;
    };

    let mut ops = StockPathAOps {
        scratch_dir: scratch_dir.clone(),
        mbr_dev,
        p1_dev,
        p1_dir,
        p3_dev,
        p3_dir,
        ffx00_path,
        boot1_path: boot1,
        auth,
        progress_file,
        progress_throttle: option_a2_ffx00::path_a::ProgressEmitThrottle::new(),
    };
    let opts = PathAInstallOptions {
        scratch_dir,
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: min_scratch_bytes,
        policy: ShrinkPolicy::default(),
        os_spec: SlotOsInstallSpec {
            os_id,
            os_name,
            os_version,
            boot_mode,
            rootfs_source,
            kexec_kernel,
            kexec_dtb,
            kexec_initramfs,
            cmdline: Some(cmdline.clone()),
        },
        mzd_boot_payload: MzdBootPayloadSpec {
            kernel_zimage_dtb: mb_k,
            initramfs_cpio: mb_ir,
            cmdline,
            expected_stock_sha256: None,
        },
        two_stage: None,
        stop_after_stage_for_test: None,
    };

    if !auth.allow_regular_file {
        let jpath = opts
            .scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        if jpath.is_file()
            && let Ok(j) = load_recovery_journal(&jpath)
            && j.operation == RecoveryOperation::Install
            && matches!(
                j.stage,
                RecoveryStage::InstallP3Populated | RecoveryStage::InstallMzdBootFlashed
            )
            && !is_path_mounted(&ops.p3_dir)
            && let Err(e) =
                mount_ext4_partition(&ops.p3_dev, &ops.p3_dir, false, "resume-mount-p3-ext4-rw")
        {
            eprintln!("PATH_A_INSTALL_FAIL: {e}");
            return 2;
        }
    }

    match execute_path_a_install_or_resume(&mut ops, &opts) {
        Ok(rep) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                if let Err(e) = ensure_unmounted(&ops.p3_dir, "post-install-p3-umount") {
                    eprintln!("PATH_A_INSTALL_FAIL: {e}");
                    return 2;
                }
            }
            println!(
                "PATH_A_INSTALL_OK: resumed={} slot={} p3_start={} p3_sectors={} p1_tree_sha256={} mzd_boot_sha256={} recovery_cleaned={}",
                rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                rep.slot_installed.as_str(),
                rep.p3_start_sector,
                rep.p3_sectors,
                rep.p1_tree_sha256,
                rep.mzd_boot_flash.mzd_boot_sha256,
                usize::from(rep.recovery_cleaned),
            );
            0
        }
        Err(e) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                let _ = ensure_unmounted(&ops.p3_dir, "err-install-p3-umount");
            }
            eprintln!("PATH_A_INSTALL_FAIL: {e}");
            2
        }
    }
}

fn cmd_path_a_swap(args: &[String]) -> i32 {
    let mut p3_dir: Option<PathBuf> = None;
    let mut rootfs_dir: Option<PathBuf> = None;
    let mut rootfs_tar: Option<PathBuf> = None;
    let mut rootfs_tar_sha256: Option<Digest> = None;
    let mut os_id: Option<String> = None;
    let mut os_name = String::from("<unnamed>");
    let mut os_version: Option<String> = None;
    let mut boot_mode = SlotBootMode::SwitchRoot;
    let mut kexec_kernel: Option<PathBuf> = None;
    let mut kexec_dtb: Option<PathBuf> = None;
    let mut kexec_initramfs: Option<PathBuf> = None;
    let mut cmdline: Option<String> = None;
    let mut target: Option<PathBuf> = None;
    let mut mb_kernel: Option<PathBuf> = None;
    let mut mb_initramfs: Option<PathBuf> = None;
    let mut boot1: Option<PathBuf> = None;
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--p3-dir" => p3_dir = Some(PathBuf::from(next_val(args, &mut i, "--p3-dir")?)),
                "--rootfs-dir" => {
                    rootfs_dir = Some(PathBuf::from(next_val(args, &mut i, "--rootfs-dir")?))
                }
                "--rootfs-tar" => {
                    rootfs_tar = Some(PathBuf::from(next_val(args, &mut i, "--rootfs-tar")?))
                }
                "--rootfs-tar-sha256" => {
                    let raw = next_val(args, &mut i, "--rootfs-tar-sha256")?;
                    rootfs_tar_sha256 = Some(
                        Digest::from_hex(&raw)
                            .map_err(|e| format!("invalid --rootfs-tar-sha256: {e}"))?,
                    );
                }
                "--os-id" => {
                    let raw = next_val(args, &mut i, "--os-id")?;
                    if !mzd_boot_layout::boot_state::is_valid_os_id(&raw) {
                        return Err(format!("invalid --os-id `{raw}`"));
                    }
                    os_id = Some(raw);
                }
                "--os-name" => os_name = next_val(args, &mut i, "--os-name")?,
                "--os-version" => os_version = Some(next_val(args, &mut i, "--os-version")?),
                "--boot-mode" => {
                    let raw = next_val(args, &mut i, "--boot-mode")?;
                    boot_mode = SlotBootMode::parse(&raw)
                        .ok_or_else(|| format!("invalid --boot-mode `{raw}`"))?;
                }
                "--kexec-kernel" => {
                    kexec_kernel = Some(PathBuf::from(next_val(args, &mut i, "--kexec-kernel")?))
                }
                "--kexec-dtb" => {
                    kexec_dtb = Some(PathBuf::from(next_val(args, &mut i, "--kexec-dtb")?))
                }
                "--kexec-initramfs" => {
                    kexec_initramfs =
                        Some(PathBuf::from(next_val(args, &mut i, "--kexec-initramfs")?))
                }
                "--cmdline" => cmdline = Some(next_val(args, &mut i, "--cmdline")?),
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--mzd-boot-kernel" => {
                    mb_kernel = Some(PathBuf::from(next_val(args, &mut i, "--mzd-boot-kernel")?))
                }
                "--mzd-boot-initramfs" => {
                    mb_initramfs = Some(PathBuf::from(next_val(
                        args,
                        &mut i,
                        "--mzd-boot-initramfs",
                    )?))
                }
                "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--allow-regular-file" => auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    auth.confirmed_device_size = Some(
                        raw.parse::<u64>()
                            .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?,
                    );
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("PATH_A_SWAP_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let rootfs_source = match (rootfs_dir, rootfs_tar, rootfs_tar_sha256) {
        (Some(_), Some(_), _) => {
            eprintln!("PATH_A_SWAP_FAIL: --rootfs-dir and --rootfs-tar are mutually exclusive");
            return 1;
        }
        (Some(_), None, Some(_)) => {
            eprintln!("PATH_A_SWAP_FAIL: --rootfs-tar-sha256 requires --rootfs-tar");
            return 1;
        }
        (Some(d), None, None) => option_a2_ffx00::path_a::RootfsSource::Directory(d),
        (None, Some(t), sha) => option_a2_ffx00::path_a::RootfsSource::TarFile {
            path: t,
            expected_sha256: sha,
        },
        (None, None, _) => {
            eprintln!("PATH_A_SWAP_FAIL: one of --rootfs-dir or --rootfs-tar is required");
            return 1;
        }
    };

    let Some(p3_dir) = p3_dir else {
        eprintln!("PATH_A_SWAP_FAIL: --p3-dir and --rootfs-dir|--rootfs-tar are required");
        return 1;
    };

    let os_spec = SlotOsInstallSpec {
        os_id,
        os_name,
        os_version,
        boot_mode,
        rootfs_source,
        kexec_kernel,
        kexec_dtb,
        kexec_initramfs,
        cmdline: cmdline.clone(),
    };
    let mb_spec_opt = match (target.as_ref(), mb_kernel, mb_initramfs) {
        (Some(_), Some(k), Some(ir)) => Some(MzdBootPayloadSpec {
            kernel_zimage_dtb: k,
            initramfs_cpio: ir,
            cmdline: cmdline.unwrap_or_else(|| DEFAULT_LINUX7_CMDLINE.to_string()),
            expected_stock_sha256: None,
        }),
        _ => None,
    };
    let mb_tuple = match (target.as_deref(), mb_spec_opt.as_ref()) {
        (Some(t), Some(spec)) => Some((t, spec, boot1.as_deref(), auth)),
        _ => None,
    };

    match execute_path_a_ab_swap(&p3_dir, &os_spec, mb_tuple) {
        Ok(rep) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
            }
            let mb_skipped = rep
                .mzd_boot_flash
                .as_ref()
                .map(|f| usize::from(f.skipped_identical))
                .unwrap_or(1);
            println!(
                "PATH_A_SWAP_OK: prev_slot={} target_slot={} default_os={} rootfs_sha256={} mzd_boot_skipped={}",
                rep.previous_active_slot.as_str(),
                rep.target_slot.as_str(),
                rep.default_os.as_str(),
                rep.rootfs_sha256,
                mb_skipped,
            );
            0
        }
        Err(e) => {
            eprintln!("PATH_A_SWAP_FAIL: {e}");
            2
        }
    }
}

fn cmd_path_a_uninstall(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut mbr_dev = PathBuf::from("/dev/mmcblk0");
    let mut p1_dev = PathBuf::from("/dev/mmcblk0p1");
    let mut p1_dir = PathBuf::from("/tmp/mnt/resources");
    let mut p3_dir = PathBuf::from("/tmp/mzd-p3");
    let mut scratch_dir: Option<PathBuf> = None;
    let mut os_id: Option<String> = None;
    let mut os_name = String::from("<unnamed>");
    let mut boot1: Option<PathBuf> = None;
    let mut stock_toob_fallback: Option<PathBuf> = None;
    let mut min_scratch_bytes = MIN_SCRATCH_FREE_BYTES;
    let mut progress_file: Option<PathBuf> = None;
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--mbr-dev" => mbr_dev = PathBuf::from(next_val(args, &mut i, "--mbr-dev")?),
                "--p1-dev" => p1_dev = PathBuf::from(next_val(args, &mut i, "--p1-dev")?),
                "--p1-dir" => p1_dir = PathBuf::from(next_val(args, &mut i, "--p1-dir")?),
                "--p3-dir" => p3_dir = PathBuf::from(next_val(args, &mut i, "--p3-dir")?),
                "--scratch-dir" => {
                    scratch_dir = Some(PathBuf::from(next_val(args, &mut i, "--scratch-dir")?))
                }
                "--os-id" => {
                    let raw = next_val(args, &mut i, "--os-id")?;
                    if !mzd_boot_layout::boot_state::is_valid_os_id(&raw) {
                        return Err(format!("invalid --os-id `{raw}`"));
                    }
                    os_id = Some(raw);
                }
                "--os-name" => os_name = next_val(args, &mut i, "--os-name")?,
                "--boot1" => boot1 = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--stock-toob-fallback" => {
                    stock_toob_fallback = Some(PathBuf::from(next_val(
                        args,
                        &mut i,
                        "--stock-toob-fallback",
                    )?))
                }
                "--min-scratch-bytes" => {
                    let raw = next_val(args, &mut i, "--min-scratch-bytes")?;
                    min_scratch_bytes = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --min-scratch-bytes `{raw}`"))?;
                }
                "--progress-file" => {
                    progress_file = Some(PathBuf::from(next_val(args, &mut i, "--progress-file")?))
                }
                "--allow-regular-file" => auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    auth.confirmed_device_size = Some(
                        raw.parse::<u64>()
                            .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?,
                    );
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let (Some(ffx00_path), Some(scratch_dir)) = (target, scratch_dir) else {
        eprintln!("PATH_A_UNINSTALL_FAIL: --target and --scratch-dir are required");
        return 1;
    };

    let mut ops = StockPathAOps {
        scratch_dir: scratch_dir.clone(),
        mbr_dev,
        p1_dev,
        p1_dir,
        p3_dev: PathBuf::from("/dev/mmcblk0p3"),
        p3_dir,
        ffx00_path,
        boot1_path: boot1,
        auth,
        progress_file,
        progress_throttle: option_a2_ffx00::path_a::ProgressEmitThrottle::new(),
    };
    let opts = PathAUninstallOptions {
        scratch_dir,
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: min_scratch_bytes,
        os_name,
        expected_stock_sha256: None,
        stock_toob_fallback,
        stop_after_stage_for_test: None,
    };

    if !auth.allow_regular_file {
        let jpath = opts
            .scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        if uninstall_needs_p3_mount(&jpath)
            && !is_path_mounted(&ops.p3_dir)
            && ops.p3_dev.exists()
            && let Err(e) =
                mount_ext4_partition(&ops.p3_dev, &ops.p3_dir, true, "pre-uninstall-mount-p3-ro")
        {
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            return 2;
        }
    }

    match execute_path_a_uninstall_or_resume(&mut ops, &opts) {
        Ok(rep) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                let _ = ensure_unmounted(&ops.p3_dir, "post-uninstall-p3-umount");
            }
            println!(
                "PATH_A_UNINSTALL_OK: resumed={} p1_tree_sha256={} mbr_sha256={} sector0_sha256={} boot1_scrubbed={} recovery_cleaned={}",
                rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                rep.restored_p1_tree_sha256,
                rep.restored_mbr_sha256,
                rep.restored_sector0_sha256,
                usize::from(rep.boot1_scrubbed),
                usize::from(rep.recovery_cleaned),
            );
            0
        }
        Err(e) => {
            if !auth.allow_regular_file {
                let _ = Command::new("sync").status();
                let _ = ensure_unmounted(&ops.p3_dir, "err-uninstall-p3-umount");
            }
            eprintln!("PATH_A_UNINSTALL_FAIL: {e}");
            2
        }
    }
}

fn cmd_stage2_menu(args: &[String]) -> i32 {
    use option_a2_ffx00::stage2_menu::{
        BootStateTomlStore, Stage2InitialScreen, Stage2SessionConfig, build_initial_menu_state,
    };

    let mut initial_screen = Stage2InitialScreen::Menu;
    let mut p3_dir = PathBuf::from("/tmp/mzd-p3");
    let mut data_dir = PathBuf::from("/tmp/mzd-data");
    let mut ffx00_path = PathBuf::from("/dev/ffx00");
    let mut boot1_path: Option<PathBuf> = None;
    let mut carrier_bin = PathBuf::from("/bin/mzd-carrier");
    let mut kexec_module = PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko");
    let mut bench_stdin = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--initial-screen" => {
                    let raw = next_val(args, &mut i, "--initial-screen")?;
                    initial_screen = Stage2InitialScreen::parse(&raw).ok_or_else(|| {
                        format!(
                            "invalid --initial-screen `{raw}` (expected menu|confirm-install|confirm-restore|recovery)"
                        )
                    })?;
                }
                "--p3-dir" => p3_dir = PathBuf::from(next_val(args, &mut i, "--p3-dir")?),
                "--data-dir" => data_dir = PathBuf::from(next_val(args, &mut i, "--data-dir")?),
                "--target" => ffx00_path = PathBuf::from(next_val(args, &mut i, "--target")?),
                "--boot1" => boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--carrier-bin" => {
                    carrier_bin = PathBuf::from(next_val(args, &mut i, "--carrier-bin")?);
                }
                "--kexec-module" => {
                    kexec_module = PathBuf::from(next_val(args, &mut i, "--kexec-module")?);
                }
                "--bench-stdin" => bench_stdin = true,
                "--dry-run" => dry_run = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("STAGE2_MENU_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let cfg = Stage2SessionConfig {
        initial_screen,
        bench_stdin,
        ..Stage2SessionConfig::default()
    };
    let mut store = BootStateTomlStore::new(&data_dir, !dry_run);

    if dry_run {
        let state = build_initial_menu_state(&store, &cfg);
        println!(
            "STAGE2_MENU_DRY_RUN_OK: initial_screen={} installed={} first_time={} default_os={:?} bench_stdin={}",
            initial_screen.as_str(),
            state.installed_name,
            usize::from(state.is_first_time_install),
            state.default_os,
            usize::from(bench_stdin),
        );
        return 0;
    }

    #[cfg(target_os = "linux")]
    {
        use option_a2_ffx00::stage2_menu::linux_stage2::{LinuxStage2Hardware, LinuxStage2Paths};
        use option_a2_ffx00::stage2_menu::run_stage2_session;

        let paths = LinuxStage2Paths {
            ffx00_path,
            boot1_path,
            p3_dir,
            data_dir,
            carrier_bin,
            kexec_module,
            ..LinuxStage2Paths::default()
        };
        let mut hw = LinuxStage2Hardware::new(paths, cfg.clone(), None, false);
        match run_stage2_session(&cfg, &mut store, &mut hw) {
            Ok(reason) => {
                println!("STAGE2_MENU_OK: exit={reason:?}");
                0
            }
            Err(e) => {
                eprintln!("STAGE2_MENU_FAIL: {e}");
                2
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            &mut store,
            p3_dir,
            ffx00_path,
            boot1_path,
            carrier_bin,
            kexec_module,
        );
        eprintln!(
            "STAGE2_MENU_FAIL: live /dev/fb0 Stage 2 menu requires Linux ARMv7 (pass --dry-run on host)"
        );
        2
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_mount_path, resolve_mount_source_from_mounts, uninstall_needs_p3_mount};
    use mzd_boot_layout::recovery::{
        RecoveryJournal, RecoveryOperation, RecoveryStage, save_recovery_journal_atomic,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn resolve_mount_source_picks_longest_dev_mount_and_unescapes_spaces() {
        let mounts = "\
/dev/root / relfs ro 0 0\n\
tmpfs /tmp tmpfs rw 0 0\n\
/dev/sdb1 /tmp/mnt/sda1 vfat rw,noatime 0 0\n\
/dev/sdc1 /tmp/mnt/My\\040USB vfat rw,noatime 0 0\n";
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/sda1")),
            Some(PathBuf::from("/dev/sdb1"))
        );
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/sda1/MZD_RECOVERY")),
            Some(PathBuf::from("/dev/sdb1"))
        );
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/My USB/MZD_RECOVERY")),
            Some(PathBuf::from("/dev/sdc1"))
        );
        // Non-/dev/ tmpfs mount must NOT be returned as a block device.
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/some-scratch")),
            None
        );
    }

    #[test]
    fn normalize_mount_path_strips_trailing_slashes_and_preserves_root() {
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources/")),
            "/tmp/mnt/resources"
        );
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources///")),
            "/tmp/mnt/resources"
        );
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources")),
            "/tmp/mnt/resources"
        );
        assert_eq!(normalize_mount_path(Path::new("/")), "/");
        assert_eq!(normalize_mount_path(Path::new("///")), "/");
    }

    #[test]
    fn uninstall_needs_p3_mount_covers_fresh_and_backup_started_resume() {
        let dir = std::env::temp_dir().join(format!("mzd-main-p3-need-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("journal.toml");

        // Fresh uninstall (no journal yet) needs p3 mounted RO to read factory backups.
        assert!(uninstall_needs_p3_mount(&jpath));

        // Power cut during UninstallBackupP1Started still needs p3 mounted RO on resume!
        let mut j = RecoveryJournal::new(RecoveryOperation::Uninstall, "Greenlight 0.4.0");
        assert_eq!(j.stage, RecoveryStage::UninstallBackupP1Started);
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(uninstall_needs_p3_mount(&jpath));

        // Once backup is verified on USB/SD, p3 is no longer needed.
        let dummy_sha = "a".repeat(64);
        j.p1_tar_sha256 = Some(dummy_sha.clone());
        j.p1_tree_sha256 = Some(dummy_sha.clone());
        j.mbr_factory_sha256 = Some(dummy_sha.clone());
        j.ffx00_sector0_sha256 = Some(dummy_sha);
        j.stage = RecoveryStage::UninstallBackupP1Verified;
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        j.stage = RecoveryStage::UninstallSector0Restored;
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        // Wrong operation (Install) does not request uninstall p3 mount.
        let j_inst = RecoveryJournal::new(RecoveryOperation::Install, "Greenlight 0.5.0");
        save_recovery_journal_atomic(&jpath, &j_inst).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
