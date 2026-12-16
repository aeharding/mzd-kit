// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot` CLI: read-only preflight, dry-run eMMC layout planner, factory revert
//! verifier, Fast USB Live-CD Dev Boot override, and Stock Mazda 3.0.35 escape.
//!
//! Strictly `#![forbid(unsafe_code)]`; performs ZERO internal flash writes.

#![forbid(unsafe_code)]

use mzd_boot_kexec::kexec::{
    compute_mzd_boot_payload_sha256_bytes, ensure_internal_fastboot_cmdline, execute_kexec_plan,
    native_kexec_transport, plan_stock_kexec_from_toob_file, run_live_usb_override,
    verify_os_bundle, KexecPlan, LiveUsbOptions, LiveUsbOutcome, VerifiedBundleReport,
    DEFAULT_STOCK_TOOB_PATH,
};
use mzd_boot_kexec::sha256::Sha256;
use mzd_boot_kexec::toob::{
    parse_mbr_sector0, read_regular_bounded, read_ro_prefix_exact, verify_bootloader_preflight_ro,
    TOOB_SECTOR_SIZE,
};
use mzd_boot_kexec::zimage::splice_zimage_with_dtb;
use mzd_boot_layout::boot_state::{
    load_boot_state, save_boot_state_atomic, BootSelection, DefaultOs, SlotBootMode,
};
use mzd_boot_layout::mzb1::{Mzb1Arbitration, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::{
    read_mzb1_from_boot1, update_mzb1_atomic_on_boot1, DEFAULT_BOOT1_DEV,
};
use mzd_boot_layout::{
    plan_factory_revert, plan_install, FactoryMbrLayout, InstallPlan, RegionProfile, RevertPlan,
    ShrinkPolicy, HARDWARE_EMMC_TOTAL_SECTORS, MIB, SECTOR_SIZE,
};
use mzd_boot_menu::hw_linux::{
    check_early_boot_trigger, remount_p3_mountpoint, run_hosted_usb_prompt, run_standalone_menu,
    sync_filesystems, HostedPromptConfig, StandaloneMenuConfig, DEFAULT_USB_SETTLE_MS,
};
use mzd_boot_menu::png::write_xrgb8888_png;
use mzd_boot_menu::render::{render_menu, Canvas, SCREEN_H, SCREEN_W};
use mzd_boot_menu::state::{
    sanitize_os_label, sanitize_os_version, split_os_name_version, CompleteKind, DefaultOsChoice,
    ErrorScreenKind, InitialScreen, MenuAction, MenuState, ProgressKind, ReturnScreen,
    ScratchIssue, ScratchMedia, Screen, UsbBundleInfo, DEFAULT_INSTALLED_NAME,
    DEFAULT_RECOVERY_COUNTDOWN_S, DEFAULT_USB_NAME,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Exit code matching FMVSS 111 Reverse-gear kexec deferral.
const EXIT_DEFERRED_ON_REVERSE: u8 = 13;

fn print_usage() {
    eprintln!(
        "mzd-boot {} (ZERO internal flash writes)\n\
         \n\
         Usage:\n\
           mzd-boot preflight [--mtd0 <PATH>] [--mtd2 <PATH>] [--mtd3 <PATH>] [--mbr <PATH>] [--total-sectors <N>] [--json]\n\
           mzd-boot plan [--region na|4a|eu | --used-mib <MiB>] [--p1-mib <MiB>] [--min-p3-mib <MiB>] [--json]\n\
           mzd-boot verify-revert [--region na|4a|eu | --used-mib <MiB>] [--p1-mib <MiB>] [--json]\n\
           mzd-boot verify-bundle --boot-dir <DIR> [--json]\n\
           mzd-boot boot-state <show|select|settle|set-default> --state <PATH> [--default custom|stock] [--force-custom] [--dry-run] [--json]\n\
           mzd-boot mzb1 <read|settle|set-next-action> [--boot1 <PATH>] [--allow-regular-file]\n\
                         [--action none|boot-menu|boot-stock|boot-custom-once|install-complete] [--dry-run] [--json]\n\
           mzd-boot menu [--check-trigger] [--probe-ms <MS>] [--recovery [--countdown <S>]] [--boot-state <PATH>]\n\
                         [--initial-screen <menu|confirm-install|confirm-restore>] [--usb-settle-ms <MS>] [--bench-stdin]\n\
                         [--installed-name <NAME>] [--installed-version <VER>] [--usb-name <NAME>] [--usb-version <VER>]\n\
                         [--first-install] [--installed-boot-sha256 <HEX>] [--usb-boot-sha256 <HEX>] [--usb-boot-version <VER>]\n\
                         [--default-os <custom|stock>] [--scratch-ready <none|usb|sd>] [--no-scratch-gate]\n\
                         [--stock-toob <PATH>] [--carrier-bin <PATH>] [--option-a2-bin <PATH>] [--drm-device <PATH>]\n\
                         [--dump-png <PATH> --screen <main|recovery|usb|confirm-uninstall|confirm-install|popup|first-install|installing|uninstalling> [--focus <N>] [--step <N>] [--pct <N>] [--eta-secs <N>] [--paused]]\n\
           mzd-boot usb-prompt --stdin-keys --no-hw-io --bundle-dir <DIR> [--os-name <NAME>] [--os-version <VER>]\n\
                               [--installed-name <NAME>] [--installed-version <VER>] [--stock-toob <PATH>] [--drm-device <PATH>]\n\
                               [--allow-install | --no-install] [--headless] [--dump-png <PATH>]\n\
           mzd-boot live-usb-boot (--usb-dir <DIR> | --scan-dev) [--poll-ms <MS>] [--cmdline-file <PATH>]\n\
                                  [--stock-toob <PATH>] [--reverse-gpio <PATH>] [--reverse-active-low|--reverse-active-high]\n\
                                  [--escape-flag <PATH>] [--no-evdev] [--dry-run] [--load-only] [--json]\n\
           mzd-boot reboot-stock [--stock-toob <PATH>] [--dry-run] [--load-only] [--json]\n\
           mzd-boot --help",
        env!("CARGO_PKG_VERSION")
    );
}

struct CmdResult {
    code: ExitCode,
    output: String,
}

impl CmdResult {
    fn ok(output: String) -> Self {
        Self {
            code: ExitCode::SUCCESS,
            output,
        }
    }
}

fn parse_u64_flag(flag: &str, val: Option<&String>) -> Result<u64, String> {
    let raw = val.ok_or_else(|| format!("{flag} requires a numeric argument"))?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid integer for {flag}: {raw}"))
}

fn require_str<'a>(flag: &str, val: Option<&'a String>) -> Result<&'a str, String> {
    val.map(String::as_str)
        .ok_or_else(|| format!("{flag} requires an argument"))
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn format_plan_json(label: &str, plan: &InstallPlan) -> String {
    let orig_p1_mib = plan.factory.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let new_p1_mib = plan.installed.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = plan.installed.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p3_mib = plan.installed.p3.size_mib(SECTOR_SIZE).unwrap_or(0);
    format!(
        "{{\n\
         \x20 \"mode\": \"dry_run\",\n\
         \x20 \"profile\": \"{label}\",\n\
         \x20 \"used_p1_bytes\": {},\n\
         \x20 \"required_p1_bytes\": {},\n\
         \x20 \"factory_p1\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}}},\n\
         \x20 \"shrunk_p1\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"headroom_mib\": {}}},\n\
         \x20 \"preserved_p2\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"untouched\": true}},\n\
         \x20 \"carved_p3\": {{\"start_sector\": {}, \"sectors\": {}, \"mib\": {}, \"type\": \"0x83\"}},\n\
         \x20 \"slots\": {{\"usable_mib\": {}, \"slot_a_mib\": {}, \"slot_b_mib\": {}, \"persist_mib\": {}, \"ext4_overhead_mib\": {}, \"slack_mib\": {}}}\n\
         }}",
        plan.used_p1_bytes,
        plan.required_p1_bytes,
        plan.factory.p1.start_sector,
        plan.factory.p1.sector_count,
        orig_p1_mib,
        plan.installed.p1.start_sector,
        plan.installed.p1.sector_count,
        new_p1_mib,
        plan.p1_headroom_bytes / MIB,
        plan.installed.p2.start_sector,
        plan.installed.p2.sector_count,
        p2_mib,
        plan.installed.p3.start_sector,
        plan.installed.p3.sector_count,
        p3_mib,
        plan.slot_budget.usable_mib,
        plan.slot_budget.slot_a_mib,
        plan.slot_budget.slot_b_mib,
        plan.slot_budget.persist_mib,
        plan.slot_budget.ext4_overhead_mib,
        plan.slot_budget.unallocated_slack_mib,
    )
}

fn format_plan_human(label: &str, plan: &InstallPlan) -> String {
    let orig_p1_mib = plan.factory.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let new_p1_mib = plan.installed.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = plan.installed.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p3_mib = plan.installed.p3.size_mib(SECTOR_SIZE).unwrap_or(0);
    format!(
        "mzd-boot DRY-RUN PLAN (profile={label}, ZERO writes performed)\n\
         -------------------------------------------------------------\n\
         Factory mmcblk0p1 : start={:<9} sectors={:<9} ({orig_p1_mib} MiB)\n\
         Live p1 used      : {:.2} MiB ({} B)\n\
         Shrunk  mmcblk0p1 : start={:<9} sectors={:<9} ({new_p1_mib} MiB, +{} MiB RelFS headroom)\n\
         Untouched mmcblk0p2: start={:<9} sectors={:<9} ({p2_mib} MiB, BIT-IDENTICAL)\n\
         Carved  mmcblk0p3 : start={:<9} sectors={:<9} ({p3_mib} MiB, ext4 0x83)\n\
         A/B Slot Budget   : Slot A={} MiB | Slot B={} MiB | Persist={} MiB | ext4 overhead={} MiB",
        plan.factory.p1.start_sector,
        plan.factory.p1.sector_count,
        (plan.used_p1_bytes as f64) / (MIB as f64),
        plan.used_p1_bytes,
        plan.installed.p1.start_sector,
        plan.installed.p1.sector_count,
        plan.p1_headroom_bytes / MIB,
        plan.installed.p2.start_sector,
        plan.installed.p2.sector_count,
        plan.installed.p3.start_sector,
        plan.installed.p3.sector_count,
        plan.slot_budget.slot_a_mib,
        plan.slot_budget.slot_b_mib,
        plan.slot_budget.persist_mib,
        plan.slot_budget.ext4_overhead_mib,
    )
}

fn format_revert_output(label: &str, revert: &RevertPlan, json: bool) -> String {
    let p1_mib = revert.restored.p1.size_mib(SECTOR_SIZE).unwrap_or(0);
    let p2_mib = revert.restored.p2.size_mib(SECTOR_SIZE).unwrap_or(0);
    if json {
        format!(
            "{{\n\
             \x20 \"mode\": \"dry_run_verify_revert\",\n\
             \x20 \"profile\": \"{label}\",\n\
             \x20 \"factory_mbr_bit_exact\": true,\n\
             \x20 \"restored_p1_mib\": {p1_mib},\n\
             \x20 \"preserved_p2_mib\": {p2_mib},\n\
             \x20 \"reclaimed_p3_sectors\": {}\n\
             }}",
            revert.reclaimed_p3_sectors
        )
    } else {
        format!(
            "REVERT_VERIFY_OK (profile={label}): factory MBR restored bit-for-bit (p1={p1_mib} MiB, p2={p2_mib} MiB untouched, removed p3={} sectors)",
            revert.reclaimed_p3_sectors
        )
    }
}

fn format_kexec_plan(tag: &str, plan: &KexecPlan, json: bool) -> String {
    if json {
        let segs: Vec<String> = plan
            .segments
            .iter()
            .map(|s| {
                format!(
                    "{{\"name\": \"{}\", \"phys\": \"0x{:08x}\", \"bytes\": {}, \"memsz\": {}}}",
                    s.name,
                    s.phys_addr,
                    s.data.len(),
                    s.mem_size
                )
            })
            .collect();
        format!(
            "{{\n\
             \x20 \"status\": \"{}\",\n\
             \x20 \"entry_phys\": \"0x{:08x}\",\n\
             \x20 \"mach_type\": \"0x{:08x}\",\n\
             \x20 \"arg_phys\": \"0x{:08x}\",\n\
             \x20 \"kernel_phys\": \"0x{:08x}\",\n\
             \x20 \"kernel_sha256\": \"{}\",\n\
             \x20 \"segments\": [{}]\n\
             }}",
            json_escape(tag),
            plan.entry_phys,
            plan.mach_type,
            plan.arg_phys,
            plan.kernel_phys,
            plan.kernel_sha256,
            segs.join(", ")
        )
    } else {
        let mut lines = vec![format!(
            "{tag}: entry=0x{:08x} mach=0x{:08x} arg=0x{:08x} kernel=0x{:08x} segments={}",
            plan.entry_phys,
            plan.mach_type,
            plan.arg_phys,
            plan.kernel_phys,
            plan.segments.len()
        )];
        for seg in &plan.segments {
            lines.push(format!(
                "  - {:<16} phys=0x{:08x} bytes={:<10} memsz={}",
                seg.name,
                seg.phys_addr,
                seg.data.len(),
                seg.mem_size
            ));
        }
        lines.join("\n")
    }
}

fn build_factory(p1_mib_override: Option<u64>) -> Result<FactoryMbrLayout, String> {
    let mut factory = FactoryMbrLayout::hardware_factory();
    if let Some(p1_mib) = p1_mib_override {
        let p1_sectors = p1_mib
            .checked_mul(mzd_boot_layout::SECTORS_PER_MIB)
            .ok_or_else(|| "p1_mib overflow".to_string())?;
        let p1_end = factory
            .p1
            .start_sector
            .checked_add(p1_sectors)
            .ok_or_else(|| "p1_end overflow".to_string())?;
        factory.p1.sector_count = p1_sectors;
        if factory.disk.total_sectors < p1_end {
            factory.disk.total_sectors = p1_end;
        }
    }
    Ok(factory)
}

fn run_plan_or_revert(subcmd: &str, args: &[String]) -> Result<CmdResult, String> {
    let mut region = RegionProfile::Na;
    let mut used_mib_override = None;
    let mut p1_mib_override = None;
    let mut min_p3_mib_override = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--region" => {
                let raw = require_str("--region", args.get(i + 1))?;
                region = RegionProfile::parse(raw)
                    .ok_or_else(|| format!("unknown region '{raw}' (expected na, 4a, or eu)"))?;
                i += 2;
            }
            "--used-mib" => {
                used_mib_override = Some(parse_u64_flag("--used-mib", args.get(i + 1))?);
                i += 2;
            }
            "--p1-mib" => {
                p1_mib_override = Some(parse_u64_flag("--p1-mib", args.get(i + 1))?);
                i += 2;
            }
            "--min-p3-mib" => {
                min_p3_mib_override = Some(parse_u64_flag("--min-p3-mib", args.get(i + 1))?);
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let factory = build_factory(p1_mib_override)?;
    let mut policy = ShrinkPolicy::default();
    if let Some(min_p3) = min_p3_mib_override {
        policy.min_p3_mib = min_p3;
    }

    let (label, used_bytes) = match used_mib_override {
        Some(mib) => (
            format!("custom-{mib}mib"),
            mib.checked_mul(MIB)
                .ok_or_else(|| "used_mib overflow".to_string())?,
        ),
        None => (
            region.as_str().to_string(),
            region.typical_resources_used_bytes(),
        ),
    };

    let plan = plan_install(&factory, used_bytes, &policy).map_err(|e| e.to_string())?;
    let out = if subcmd == "verify-revert" {
        let revert = plan_factory_revert(&factory, &plan.installed).map_err(|e| e.to_string())?;
        format_revert_output(&label, &revert, json)
    } else if json {
        format_plan_json(&label, &plan)
    } else {
        format_plan_human(&label, &plan)
    };
    Ok(CmdResult::ok(out))
}

fn run_preflight(args: &[String]) -> Result<CmdResult, String> {
    let mut mtd0 = PathBuf::from("/dev/mtd0");
    let mut mtd2 = PathBuf::from("/dev/mtd2");
    let mut mtd3 = PathBuf::from("/dev/mtd3");
    let mut mbr_path: Option<PathBuf> = None;
    let mut total_sectors = HARDWARE_EMMC_TOTAL_SECTORS;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mtd0" => {
                mtd0 = PathBuf::from(require_str("--mtd0", args.get(i + 1))?);
                i += 2;
            }
            "--mtd2" => {
                mtd2 = PathBuf::from(require_str("--mtd2", args.get(i + 1))?);
                i += 2;
            }
            "--mtd3" => {
                mtd3 = PathBuf::from(require_str("--mtd3", args.get(i + 1))?);
                i += 2;
            }
            "--mbr" => {
                mbr_path = Some(PathBuf::from(require_str("--mbr", args.get(i + 1))?));
                i += 2;
            }
            "--total-sectors" => {
                total_sectors = parse_u64_flag("--total-sectors", args.get(i + 1))?;
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let report = verify_bootloader_preflight_ro(&mtd0, &mtd2, &mtd3).map_err(|e| e.to_string())?;
    let mbr_layout = match mbr_path {
        Some(ref p) => {
            let s0 = read_ro_prefix_exact(p, TOOB_SECTOR_SIZE).map_err(|e| e.to_string())?;
            Some(parse_mbr_sector0(&s0, total_sectors).map_err(|e| e.to_string())?)
        }
        None => None,
    };

    let all_ok = report.all_allowlisted();
    let out = if json {
        let mbr_json = match mbr_layout {
            Some(m) => format!(
                "{{\"valid\": true, \"p1_start\": {}, \"p1_sectors\": {}, \"p2_start\": {}, \"p2_sectors\": {}}}",
                m.p1.start_sector, m.p1.sector_count, m.p2.start_sector, m.p2.sector_count
            ),
            None => "null".to_string(),
        };
        format!(
            "{{\n\
             \x20 \"mode\": \"preflight_ro\",\n\
             \x20 \"allowlisted\": {all_ok},\n\
             \x20 \"mtd0\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
             \x20 \"mtd2\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
             \x20 \"mtd3\": {{\"sha256\": \"{}\", \"allowlisted\": {}}},\n\
             \x20 \"mbr\": {mbr_json}\n\
             }}",
            report.mtd0.sha256,
            report.mtd0.allowlisted,
            report.mtd2.sha256,
            report.mtd2.allowlisted,
            report.mtd3.sha256,
            report.mtd3.allowlisted
        )
    } else {
        let mut lines = vec![
            format!(
                "mzd-boot PREFLIGHT (read-only): {}",
                if all_ok { "PASS" } else { "FAIL" }
            ),
            format!(
                "  mtd0 (IBS) : {} [{}]",
                report.mtd0.sha256,
                if report.mtd0.allowlisted {
                    "ALLOWLISTED"
                } else {
                    "UNRECOGNIZED"
                }
            ),
            format!(
                "  mtd2 (IBC1): {} [{}]",
                report.mtd2.sha256,
                if report.mtd2.allowlisted {
                    "ALLOWLISTED"
                } else {
                    "UNRECOGNIZED"
                }
            ),
            format!(
                "  mtd3 (IBC2): {} [{}]",
                report.mtd3.sha256,
                if report.mtd3.allowlisted {
                    "ALLOWLISTED"
                } else {
                    "UNRECOGNIZED"
                }
            ),
        ];
        if let Some(m) = mbr_layout {
            lines.push(format!(
                "  mmcblk0 MBR: VALID factory layout (p1={}..+{}, p2={}..+{})",
                m.p1.start_sector, m.p1.sector_count, m.p2.start_sector, m.p2.sector_count
            ));
        }
        lines.join("\n")
    };

    if !all_ok {
        return Err(format!(
            "bootloader preflight rejected unrecognized SPI-NOR hash\n{out}"
        ));
    }
    Ok(CmdResult::ok(out))
}

fn run_live_usb_boot(args: &[String]) -> Result<CmdResult, String> {
    let mut opts = LiveUsbOptions::default();
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--usb-dir" => {
                opts.usb_dir = Some(PathBuf::from(require_str("--usb-dir", args.get(i + 1))?));
                i += 2;
            }
            "--scan-dev" => {
                opts.scan_dev = true;
                i += 1;
            }
            "--poll-ms" => {
                opts.poll_ms = parse_u64_flag("--poll-ms", args.get(i + 1))?;
                i += 2;
            }
            "--cmdline-file" => {
                opts.cmdline_path = PathBuf::from(require_str("--cmdline-file", args.get(i + 1))?);
                i += 2;
            }
            "--stock-toob" => {
                opts.stock_toob_path = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--reverse-gpio" => {
                opts.reverse_gpio_path = Some(PathBuf::from(require_str(
                    "--reverse-gpio",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--reverse-active-low" => {
                opts.reverse_active_low = Some(true);
                i += 1;
            }
            "--reverse-active-high" => {
                opts.reverse_active_low = Some(false);
                i += 1;
            }
            "--escape-flag" => {
                opts.extra_escape_flags.push(PathBuf::from(require_str(
                    "--escape-flag",
                    args.get(i + 1),
                )?));
                i += 2;
            }
            "--no-evdev" => {
                opts.probe_evdev = false;
                i += 1;
            }
            "--dry-run" => {
                opts.dry_run = true;
                i += 1;
            }
            "--load-only" => {
                opts.load_only = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    opts.stock_toob_path = resolve_stock_toob_default(&opts.stock_toob_path);
    let mut transport = native_kexec_transport();
    let outcome = run_live_usb_override(&opts, transport.as_mut()).map_err(|e| e.to_string())?;
    match outcome {
        LiveUsbOutcome::AlreadyLiveUsb => Ok(CmdResult::ok(if json {
            "{\"status\": \"already_live_usb\"}".to_string()
        } else {
            "LIVE_USB_ALREADY_ACTIVE (mzd_boot.live_usb=1 set; skipping re-kexec)".to_string()
        })),
        LiveUsbOutcome::NoUsbFound => Ok(CmdResult::ok(if json {
            "{\"status\": \"no_live_usb\"}".to_string()
        } else {
            "NO_LIVE_USB_FOUND (continuing normal internal boot)".to_string()
        })),
        LiveUsbOutcome::SkippedOnce { source } => Ok(CmdResult::ok(if json {
            format!(
                "{{\"status\": \"skipped_once\", \"source\": \"{}\"}}",
                json_escape(&source)
            )
        } else {
            format!("LIVE_USB_SKIPPED_ONCE ({source})")
        })),
        LiveUsbOutcome::DeferredOnReverse { source } => Ok(CmdResult {
            code: ExitCode::from(EXIT_DEFERRED_ON_REVERSE),
            output: if json {
                format!(
                    "{{\"status\": \"deferred_on_reverse\", \"source\": \"{}\"}}",
                    json_escape(&source)
                )
            } else {
                format!(
                    "LIVE_USB_DEFERRED_ON_REVERSE ({source}: FMVSS 111 camera active; refusing kexec)"
                )
            },
        }),
        LiveUsbOutcome::EscapeWithoutStock { reason } => Ok(CmdResult::ok(if json {
            format!(
                "{{\"status\": \"escape_without_stock\", \"reason\": \"{}\"}}",
                json_escape(&reason)
            )
        } else {
            format!("ESCAPE_TRIGGERED_NO_STOCK ({reason})")
        })),
        LiveUsbOutcome::StockEscape { reason, plan } => Ok(CmdResult::ok(format_kexec_plan(
            &format!("STOCK_ESCAPE ({reason})"),
            &plan,
            json,
        ))),
        LiveUsbOutcome::LiveUsbReady {
            source,
            manifest,
            plan,
        } => {
            let tag = if opts.dry_run {
                format!("LIVE_USB_DRY_RUN_OK ({} from {source})", manifest.name)
            } else if opts.load_only {
                format!("LIVE_USB_LOADED ({} from {source})", manifest.name)
            } else {
                format!("LIVE_USB_KEXEC ({} from {source})", manifest.name)
            };
            Ok(CmdResult::ok(format_kexec_plan(&tag, &plan, json)))
        }
    }
}

fn format_bundle_report(report: &VerifiedBundleReport, json: bool) -> String {
    if json {
        let kexec_module_json = match (
            &report.kexec_module_path,
            report.kexec_module_bytes,
            &report.kexec_module_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\"}}",
                json_escape(&p.display().to_string())
            ),
            _ => "null".to_string(),
        };
        let initramfs_json = match (
            &report.initramfs_path,
            report.initramfs_bytes,
            &report.initramfs_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\"}}",
                json_escape(&p.display().to_string())
            ),
            _ => "null".to_string(),
        };
        let mzd_boot_initramfs_json = match (
            &report.mzd_boot_initramfs_path,
            report.mzd_boot_initramfs_bytes,
            &report.mzd_boot_initramfs_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\"}}",
                json_escape(&p.display().to_string())
            ),
            _ => "null".to_string(),
        };
        let dtb_bootargs_json = match &report.dtb_bootargs {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        let cmdline_json = match &report.cmdline {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        let id_json = match &report.id {
            Some(v) => format!("\"{}\"", json_escape(v)),
            None => "null".to_string(),
        };
        let version_json = match &report.version {
            Some(v) => format!("\"{}\"", json_escape(v)),
            None => "null".to_string(),
        };
        let stage1_bin_json = match (
            &report.stage1_bin_path,
            report.stage1_bin_bytes,
            &report.stage1_bin_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => {
                let ver = match &report.stage1_version {
                    Some(v) => format!("\"{}\"", json_escape(v)),
                    None => "null".to_string(),
                };
                format!(
                    "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\", \"version\": {ver}}}",
                    json_escape(&p.display().to_string())
                )
            }
            _ => "null".to_string(),
        };
        let stage2_overlay_json = match (
            &report.stage2_overlay_path,
            report.stage2_overlay_bytes,
            &report.stage2_overlay_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\"}}",
                json_escape(&p.display().to_string())
            ),
            _ => "null".to_string(),
        };
        let slot_initramfs_json = match (
            &report.slot_initramfs_path,
            report.slot_initramfs_bytes,
            &report.slot_initramfs_sha256,
        ) {
            (Some(p), Some(bytes), Some(sha)) => format!(
                "{{\"path\": \"{}\", \"bytes\": {bytes}, \"sha256\": \"{sha}\"}}",
                json_escape(&p.display().to_string())
            ),
            _ => "null".to_string(),
        };
        let rootfs_tar_sha_json = match &report.rootfs_tar_sha256 {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        format!(
            "{{\n\
             \x20 \"status\": \"BUNDLE_VERIFY_OK\",\n\
             \x20 \"schema\": {},\n\
             \x20 \"id\": {id_json},\n\
             \x20 \"name\": \"{}\",\n\
             \x20 \"version\": {version_json},\n\
             \x20 \"display_name\": \"{}\",\n\
             \x20 \"board\": \"{}\",\n\
             \x20 \"kexec_module\": {kexec_module_json},\n\
             \x20 \"kernel\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\"}},\n\
             \x20 \"dtb\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\", \"bootargs\": {dtb_bootargs_json}}},\n\
             \x20 \"initramfs\": {initramfs_json},\n\
             \x20 \"mzd_boot_initramfs\": {mzd_boot_initramfs_json},\n\
             \x20 \"stage1_bin\": {stage1_bin_json},\n\
             \x20 \"stage2_overlay\": {stage2_overlay_json},\n\
             \x20 \"slot_initramfs\": {slot_initramfs_json},\n\
             \x20 \"rootfs_tar_sha256\": {rootfs_tar_sha_json},\n\
             \x20 \"cmdline\": {cmdline_json},\n\
             \x20 \"safety\": {{\"max_unsettled_boots\": {}, \"defer_on_reverse\": {}, \"escape_hatch\": \"{}\"}}\n\
             }}",
            report.schema,
            json_escape(&report.name),
            json_escape(&report.display_name),
            json_escape(&report.board),
            json_escape(&report.kernel_path.display().to_string()),
            report.kernel_bytes,
            report.kernel_sha256,
            json_escape(&report.dtb_path.display().to_string()),
            report.dtb_bytes,
            report.dtb_sha256,
            report.max_unsettled_boots,
            report.defer_on_reverse,
            json_escape(&report.escape_hatch),
        )
    } else {
        let mut lines = vec![format!(
            "BUNDLE_VERIFY_OK: name=\"{}\" board={} schema={}",
            report.display_name, report.board, report.schema
        )];
        if let Some(ref id) = report.id {
            lines.push(format!("  id        : {id}"));
        }
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.kexec_module_path,
            report.kexec_module_bytes,
            &report.kexec_module_sha256,
        ) {
            lines.push(format!(
                "  kexec_mod : {} ({bytes} B, sha256={sha})",
                p.display()
            ));
        }
        lines.push(format!(
            "  kernel    : {} ({} B, sha256={})",
            report.kernel_path.display(),
            report.kernel_bytes,
            report.kernel_sha256
        ));
        lines.push(format!(
            "  dtb       : {} ({} B, sha256={})",
            report.dtb_path.display(),
            report.dtb_bytes,
            report.dtb_sha256
        ));
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.initramfs_path,
            report.initramfs_bytes,
            &report.initramfs_sha256,
        ) {
            lines.push(format!(
                "  initramfs : {} ({bytes} B, sha256={sha})",
                p.display()
            ));
        } else {
            lines.push("  initramfs : none (kernel-embedded or omitted)".to_string());
        }
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.mzd_boot_initramfs_path,
            report.mzd_boot_initramfs_bytes,
            &report.mzd_boot_initramfs_sha256,
        ) {
            lines.push(format!(
                "  mzd_boot  : {} ({bytes} B, sha256={sha})",
                p.display()
            ));
        }
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.stage1_bin_path,
            report.stage1_bin_bytes,
            &report.stage1_bin_sha256,
        ) {
            let ver = report.stage1_version.as_deref().unwrap_or("unknown");
            lines.push(format!(
                "  stage1    : {} ({bytes} B, v{ver}, sha256={sha})",
                p.display()
            ));
        }
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.stage2_overlay_path,
            report.stage2_overlay_bytes,
            &report.stage2_overlay_sha256,
        ) {
            lines.push(format!(
                "  stage2_ov : {} ({bytes} B, sha256={sha})",
                p.display()
            ));
        }
        if let (Some(p), Some(bytes), Some(sha)) = (
            &report.slot_initramfs_path,
            report.slot_initramfs_bytes,
            &report.slot_initramfs_sha256,
        ) {
            lines.push(format!(
                "  slot_ir   : {} ({bytes} B, sha256={sha})",
                p.display()
            ));
        }
        if let Some(ref rf_sha) = report.rootfs_tar_sha256 {
            lines.push(format!("  rootfs.tar: sha256={rf_sha}"));
        }
        lines.push(format!(
            "  safety    : max_unsettled_boots={} defer_on_reverse={} escape_hatch={}",
            report.max_unsettled_boots, report.defer_on_reverse, report.escape_hatch
        ));
        lines.join("\n")
    }
}

fn run_verify_bundle(args: &[String]) -> Result<CmdResult, String> {
    let mut boot_dir: Option<PathBuf> = None;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" => {
                boot_dir = Some(PathBuf::from(require_str("--boot-dir", args.get(i + 1))?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let dir = boot_dir.ok_or_else(|| "verify-bundle requires --boot-dir <DIR>".to_string())?;
    let report = verify_os_bundle(&dir).map_err(|e| e.to_string())?;
    Ok(CmdResult::ok(format_bundle_report(&report, json)))
}

const POST_SWITCH_ROOT_STOCK_TOOB_PATH: &str = "/run/mzd-boot/ffx00-stock.bin";

/// Gate USB `<usb>/MZD_RECOVERY/stock-ffx00.bin` fallback staging strictly to explicit Stock
/// `mzd_boot.confirm_install=1` handoffs so `Try` / `Hold Back` on Car B can never pick up a
/// stale snapshot left on a USB stick from Car A (P1-1).
fn resolve_usb_stock_toob_fallback_dst(
    has_stock: bool,
    is_confirm_install_cmdline: bool,
) -> Option<PathBuf> {
    (!has_stock && is_confirm_install_cmdline)
        .then(|| PathBuf::from(POST_SWITCH_ROOT_STOCK_TOOB_PATH))
}

/// Direct-entry confirm screens launched from Stock (`mzd_boot.confirm_install=1`) or on a
/// Bone-Stock first-time install MUST return to Stock Mazda Connect on `Cancel`/`Back`, whereas
/// `next-action=confirm-install|confirm-restore` from a running Path A OS returns straight to
/// the installed Path A OS via `switch_root` (P1-2).
const fn should_cancel_exit_to_stock(
    is_first_time_install: bool,
    is_confirm_install_cmdline: bool,
) -> bool {
    is_first_time_install || is_confirm_install_cmdline
}

fn resolve_stock_toob_default(configured: &Path) -> PathBuf {
    if configured == Path::new(DEFAULT_STOCK_TOOB_PATH) && !configured.exists() {
        let post_sr = Path::new(POST_SWITCH_ROOT_STOCK_TOOB_PATH);
        if post_sr.exists() {
            return post_sr.to_path_buf();
        }
    }
    configured.to_path_buf()
}

fn run_reboot_stock(args: &[String]) -> Result<CmdResult, String> {
    let mut stock_toob = PathBuf::from(DEFAULT_STOCK_TOOB_PATH);
    let mut dry_run = false;
    let mut load_only = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stock-toob" => {
                stock_toob = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--load-only" => {
                load_only = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let stock_toob = resolve_stock_toob_default(&stock_toob);
    let plan = plan_stock_kexec_from_toob_file(&stock_toob).map_err(|e| e.to_string())?;
    if !dry_run {
        let mut transport = native_kexec_transport();
        execute_kexec_plan(&plan, transport.as_mut(), load_only).map_err(|e| e.to_string())?;
    }
    let tag = if dry_run {
        "REBOOT_STOCK_DRY_RUN_OK"
    } else if load_only {
        "REBOOT_STOCK_LOADED"
    } else {
        "REBOOT_STOCK_KEXEC"
    };
    Ok(CmdResult::ok(format_kexec_plan(tag, &plan, json)))
}

fn read_installed_os_name_and_version(
    explicit_name: Option<&str>,
    explicit_ver: Option<&str>,
) -> (String, Option<String>) {
    if let Some(name) = explicit_name {
        let clean = sanitize_os_label(Some(name), DEFAULT_INSTALLED_NAME);
        if let Some(ver) = sanitize_os_version(explicit_ver) {
            return (clean, Some(ver));
        }
        let (base, ver) = split_os_name_version(&clean);
        return (base.to_string(), ver.map(ToString::to_string));
    }
    let from_name = fs::read_to_string("/etc/mzd/os-name").ok();
    let from_ver = if explicit_ver.is_some() {
        None
    } else {
        fs::read_to_string("/etc/mzd/os-version").ok()
    };
    let clean = sanitize_os_label(from_name.as_deref(), DEFAULT_INSTALLED_NAME);
    if let Some(ver) = sanitize_os_version(explicit_ver.or(from_ver.as_deref())) {
        return (clean, Some(ver));
    }
    let (base, ver) = split_os_name_version(&clean);
    (base.to_string(), ver.map(ToString::to_string))
}

fn version_badge() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

/// Atomically persist `default_os` (`★` Favorites toggle) to `boot-state.toml`.
/// If the containing `mmcblk0p3` mount is currently read-only (`EROFS`), uses direct Linux
/// `mount(NULL, mnt, NULL, MS_REMOUNT | ...)` (never BusyBox `/etc/fstab` `mount -o remount`)
/// to briefly remount `rw,sync`, writes atomically (`tmp -> fsync -> rename`), calls `sync(2)`,
/// and unconditionally remounts `ro`. Fails loudly on any error instead of silently swallowing!
fn persist_default_os_to_boot_state(path: &Path, choice: DefaultOsChoice) -> Result<(), String> {
    let mut bs =
        load_boot_state(path).map_err(|e| format!("load boot-state {}: {e}", path.display()))?;
    bs.set_default_os(match choice {
        DefaultOsChoice::Custom => DefaultOs::Custom,
        DefaultOsChoice::Stock => DefaultOs::Stock,
    });
    match save_boot_state_atomic(path, &bs) {
        Ok(()) => {
            sync_filesystems();
            Ok(())
        }
        Err(first_err) => {
            // `<mnt>/mzd-boot/boot-state.toml` -> mountpoint is grandparent directory (`<mnt>`).
            let Some(mnt) = path.parent().and_then(|d| d.parent()) else {
                return Err(format!("save boot-state {}: {first_err}", path.display()));
            };
            remount_p3_mountpoint(mnt, true, true).map_err(|rem_err| {
                format!(
                    "save boot-state {} failed ({first_err}); remount rw failed ({rem_err})",
                    path.display()
                )
            })?;
            let write_res = save_boot_state_atomic(path, &bs);
            sync_filesystems();
            if let Err(ro_err) = remount_p3_mountpoint(mnt, false, false) {
                eprintln!(
                    "MZD_BOOT_DEFAULT_PERSIST_WARN: remount {} ro failed: {ro_err}",
                    mnt.display()
                );
            }
            write_res.map_err(|e| format!("save boot-state {} after remount: {e}", path.display()))
        }
    }
}

struct MenuCliArgs {
    check_trigger: bool,
    probe_ms: u64,
    recovery: bool,
    countdown_s: u8,
    paused: bool,
    installed_name_arg: Option<String>,
    installed_ver_arg: Option<String>,
    usb_name_arg: Option<String>,
    usb_ver_arg: Option<String>,
    first_install_override: bool,
    installed_boot_sha_override: Option<String>,
    usb_boot_sha_override: Option<String>,
    usb_boot_ver_override: Option<String>,
    boot_state_path: Option<PathBuf>,
    default_os_override: Option<DefaultOsChoice>,
    scratch_ready_override: Option<Option<ScratchMedia>>,
    scratch_issue_override: Option<ScratchIssue>,
    media_removed_override: bool,
    status_notice_override: Option<String>,
    no_scratch_gate: bool,
    stock_toob: PathBuf,
    carrier_bin: PathBuf,
    option_a2_bin: PathBuf,
    drm_device: Option<PathBuf>,
    dump_png: Option<PathBuf>,
    dump_screen: String,
    dump_focus: usize,
    dump_step: usize,
    dump_pct: Option<u8>,
    dump_eta_secs: Option<u16>,
    allow_install_override: Option<bool>,
    allow_uninstall_override: Option<bool>,
    initial_screen: InitialScreen,
    usb_settle_ms: u64,
    bench_stdin: bool,
    show_help: bool,
}

fn parse_menu_args(args: &[String]) -> Result<MenuCliArgs, String> {
    let mut parsed = MenuCliArgs {
        check_trigger: false,
        probe_ms: 0,
        recovery: false,
        countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
        paused: false,
        installed_name_arg: None,
        installed_ver_arg: None,
        usb_name_arg: None,
        usb_ver_arg: None,
        first_install_override: false,
        installed_boot_sha_override: None,
        usb_boot_sha_override: None,
        usb_boot_ver_override: None,
        boot_state_path: None,
        default_os_override: None,
        scratch_ready_override: None,
        scratch_issue_override: None,
        media_removed_override: false,
        status_notice_override: None,
        no_scratch_gate: false,
        stock_toob: PathBuf::from(DEFAULT_STOCK_TOOB_PATH),
        carrier_bin: PathBuf::from("/bin/mzd-carrier"),
        option_a2_bin: PathBuf::from("/bin/option-a2-ffx00"),
        drm_device: None,
        dump_png: None,
        dump_screen: String::from("main"),
        dump_focus: 0,
        dump_step: 1,
        dump_pct: None,
        dump_eta_secs: None,
        allow_install_override: None,
        allow_uninstall_override: None,
        initial_screen: InitialScreen::Menu,
        usb_settle_ms: DEFAULT_USB_SETTLE_MS,
        bench_stdin: false,
        show_help: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--check-trigger" => {
                parsed.check_trigger = true;
                i += 1;
            }
            "--probe-ms" => {
                parsed.probe_ms = parse_u64_flag("--probe-ms", args.get(i + 1))?;
                i += 2;
            }
            "--initial-screen" => {
                let raw = require_str("--initial-screen", args.get(i + 1))?;
                parsed.initial_screen = InitialScreen::parse(raw).ok_or_else(|| {
                    format!(
                        "invalid --initial-screen '{raw}' (expected menu, confirm-install, or confirm-restore)"
                    )
                })?;
                i += 2;
            }
            "--usb-settle-ms" => {
                parsed.usb_settle_ms =
                    parse_u64_flag("--usb-settle-ms", args.get(i + 1))?.min(5_000);
                i += 2;
            }
            "--bench-stdin" => {
                parsed.bench_stdin = true;
                i += 1;
            }
            "--recovery" => {
                parsed.recovery = true;
                i += 1;
            }
            "--countdown" => {
                let n = parse_u64_flag("--countdown", args.get(i + 1))?;
                parsed.countdown_s = n.clamp(1, 99) as u8;
                i += 2;
            }
            "--paused" => {
                parsed.paused = true;
                i += 1;
            }
            "--installed-name" => {
                parsed.installed_name_arg =
                    Some(require_str("--installed-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--installed-version" => {
                parsed.installed_ver_arg =
                    Some(require_str("--installed-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--usb-name" => {
                parsed.usb_name_arg = Some(require_str("--usb-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--usb-version" => {
                parsed.usb_ver_arg =
                    Some(require_str("--usb-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--first-install" => {
                parsed.first_install_override = true;
                i += 1;
            }
            "--installed-boot-sha256" => {
                parsed.installed_boot_sha_override =
                    Some(require_str("--installed-boot-sha256", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--usb-boot-sha256" => {
                parsed.usb_boot_sha_override =
                    Some(require_str("--usb-boot-sha256", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--usb-boot-version" => {
                parsed.usb_boot_ver_override =
                    Some(require_str("--usb-boot-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--boot-state" => {
                parsed.boot_state_path =
                    Some(PathBuf::from(require_str("--boot-state", args.get(i + 1))?));
                i += 2;
            }
            "--default-os" => {
                let raw = require_str("--default-os", args.get(i + 1))?;
                parsed.default_os_override = Some(match raw {
                    "custom" => DefaultOsChoice::Custom,
                    "stock" => DefaultOsChoice::Stock,
                    other => {
                        return Err(format!(
                            "invalid --default-os '{other}' (expected custom or stock)"
                        ));
                    }
                });
                i += 2;
            }
            "--scratch-ready" => {
                let raw = require_str("--scratch-ready", args.get(i + 1))?;
                parsed.scratch_ready_override = Some(match raw {
                    "none" => None,
                    "usb" => Some(ScratchMedia::UsbDrive),
                    "sd" => Some(ScratchMedia::SdCard),
                    other => {
                        return Err(format!(
                            "invalid --scratch-ready '{other}' (expected none, usb, or sd)"
                        ));
                    }
                });
                i += 2;
            }
            "--scratch-issue" => {
                let raw = require_str("--scratch-issue", args.get(i + 1))?;
                parsed.scratch_issue_override = Some(match raw {
                    "exfat-sd" => ScratchIssue::ExfatSd,
                    "ntfs-sd" => ScratchIssue::NtfsSd,
                    "unformatted-sd" => ScratchIssue::UnformattedSd,
                    "low-space-sd" => ScratchIssue::InsufficientSpaceSd,
                    "ro-sd" => ScratchIssue::ReadOnlySd,
                    other => {
                        return Err(format!(
                            "invalid --scratch-issue '{other}' (expected exfat-sd, ntfs-sd, unformatted-sd, low-space-sd, or ro-sd)"
                        ));
                    }
                });
                i += 2;
            }
            "--media-removed" => {
                parsed.media_removed_override = true;
                i += 1;
            }
            "--status-notice" => {
                parsed.status_notice_override =
                    Some(require_str("--status-notice", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--no-scratch-gate" => {
                parsed.no_scratch_gate = true;
                i += 1;
            }
            "--pct" => {
                let n = parse_u64_flag("--pct", args.get(i + 1))?;
                parsed.dump_pct = Some(n.min(100) as u8);
                i += 2;
            }
            "--eta-secs" => {
                let n = parse_u64_flag("--eta-secs", args.get(i + 1))?;
                parsed.dump_eta_secs = Some(n.min(u16::MAX as u64) as u16);
                i += 2;
            }
            "--stock-toob" => {
                parsed.stock_toob = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--carrier-bin" => {
                parsed.carrier_bin = PathBuf::from(require_str("--carrier-bin", args.get(i + 1))?);
                i += 2;
            }
            "--option-a2-bin" => {
                parsed.option_a2_bin =
                    PathBuf::from(require_str("--option-a2-bin", args.get(i + 1))?);
                i += 2;
            }
            "--drm-device" => {
                parsed.drm_device =
                    Some(PathBuf::from(require_str("--drm-device", args.get(i + 1))?));
                i += 2;
            }
            "--dump-png" => {
                parsed.dump_png = Some(PathBuf::from(require_str("--dump-png", args.get(i + 1))?));
                i += 2;
            }
            "--screen" => {
                parsed.dump_screen = require_str("--screen", args.get(i + 1))?.to_string();
                i += 2;
            }
            "--focus" => {
                parsed.dump_focus = parse_u64_flag("--focus", args.get(i + 1))? as usize;
                i += 2;
            }
            "--step" => {
                parsed.dump_step = parse_u64_flag("--step", args.get(i + 1))? as usize;
                i += 2;
            }
            "--allow-install" => {
                parsed.allow_install_override = Some(true);
                i += 1;
            }
            "--no-install" => {
                parsed.allow_install_override = Some(false);
                i += 1;
            }
            "--no-uninstall" => {
                parsed.allow_uninstall_override = Some(false);
                i += 1;
            }
            "-h" | "--help" => {
                parsed.show_help = true;
                return Ok(parsed);
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }
    Ok(parsed)
}

fn run_menu(args: &[String]) -> Result<CmdResult, String> {
    let MenuCliArgs {
        check_trigger,
        probe_ms,
        recovery,
        countdown_s,
        paused,
        installed_name_arg,
        installed_ver_arg,
        usb_name_arg,
        usb_ver_arg,
        first_install_override,
        installed_boot_sha_override,
        usb_boot_sha_override,
        usb_boot_ver_override,
        boot_state_path,
        default_os_override,
        scratch_ready_override,
        scratch_issue_override,
        media_removed_override,
        status_notice_override,
        no_scratch_gate,
        stock_toob,
        carrier_bin,
        option_a2_bin,
        drm_device,
        dump_png,
        dump_screen,
        dump_focus,
        dump_step,
        dump_pct,
        dump_eta_secs,
        allow_install_override,
        allow_uninstall_override,
        initial_screen,
        usb_settle_ms,
        bench_stdin,
        show_help,
    } = parse_menu_args(args)?;

    if show_help {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }

    if check_trigger {
        let (triggered, usb_opt) = check_early_boot_trigger(probe_ms)?;
        return if triggered {
            let reason = match usb_opt {
                Some(u) => format!("MENU_TRIGGERED: usb={}", u.name),
                None => "MENU_TRIGGERED: back_held".to_string(),
            };
            Ok(CmdResult::ok(reason))
        } else {
            Ok(CmdResult {
                code: ExitCode::from(1),
                output: String::new(),
            })
        };
    }

    let loaded_boot_state = boot_state_path
        .as_deref()
        .and_then(|p| load_boot_state(p).ok());
    let (installed_name, installed_version) = if installed_name_arg.is_some() {
        read_installed_os_name_and_version(
            installed_name_arg.as_deref(),
            installed_ver_arg.as_deref(),
        )
    } else if let Some(ref bs) = loaded_boot_state {
        let active = bs.slot(bs.effective_slot());
        if active.present {
            let base = sanitize_os_label(Some(&active.os_name), DEFAULT_INSTALLED_NAME);
            let ver = sanitize_os_version(
                installed_ver_arg
                    .as_deref()
                    .or(active.os_version.as_deref()),
            );
            (base, ver)
        } else {
            (
                DEFAULT_INSTALLED_NAME.to_string(),
                sanitize_os_version(installed_ver_arg.as_deref()),
            )
        }
    } else {
        read_installed_os_name_and_version(None, installed_ver_arg.as_deref())
    };
    let installed_mzd_boot_sha256 = installed_boot_sha_override.or_else(|| {
        loaded_boot_state
            .as_ref()
            .and_then(|bs| bs.mzd_boot_sha256.clone())
    });
    let initial_default_os = default_os_override.unwrap_or_else(|| {
        loaded_boot_state
            .as_ref()
            .map(|bs| match bs.default_os {
                DefaultOs::Custom => DefaultOsChoice::Custom,
                DefaultOs::Stock => DefaultOsChoice::Stock,
            })
            .unwrap_or(DefaultOsChoice::Custom)
    });
    let initial_scratch = scratch_ready_override.unwrap_or(None);
    // Option 2A 3 GB USB/SD scratch gate applies strictly to Path A `mmcblk0p3` installs;
    // legacy non-`p3` Split-TOOB installs keep Zero-USB uninstall unlocked seamlessly!
    let require_scratch_for_uninstall = !no_scratch_gate
        && (boot_state_path.is_some()
            || Path::new("/dev/mmcblk0p3").exists()
            || scratch_ready_override.is_some()
            || dump_png.is_some());
    let stock_toob = resolve_stock_toob_default(&stock_toob);
    let has_stock = stock_toob.is_file();
    let allow_install = allow_install_override.unwrap_or(has_stock || dump_png.is_some());
    let allow_uninstall = allow_uninstall_override.unwrap_or(has_stock || dump_png.is_some());

    if let Some(png_path) = dump_png {
        let usb_name = sanitize_os_label(usb_name_arg.as_deref(), DEFAULT_USB_NAME);
        let usb_ver = sanitize_os_version(usb_ver_arg.as_deref());
        let dummy_usb = UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: None,
            name: usb_name,
            version: usb_ver,
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            mzd_boot_initramfs_path: None,
            mzd_boot_initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: usb_boot_sha_override,
            bundled_mzd_boot_version: sanitize_os_version(usb_boot_ver_override.as_deref()),
            install_tips: Vec::new(),
        };
        let (screen, usb) = match dump_screen.as_str() {
            "main" => (Screen::Main { focus: dump_focus }, None),
            "recovery" => (
                Screen::Recovery {
                    focus: dump_focus,
                    countdown_s,
                    paused,
                },
                None,
            ),
            "usb" => (Screen::MainWithUsb { focus: dump_focus }, Some(dummy_usb)),
            "confirm-uninstall" => (
                Screen::ConfirmUninstall {
                    focus: dump_focus,
                    return_to: ReturnScreen::Main,
                },
                None,
            ),
            "confirm-install" => (
                Screen::ConfirmInstall {
                    focus: dump_focus,
                    return_to: ReturnScreen::MainWithUsb,
                },
                Some(dummy_usb),
            ),
            "popup" => (Screen::ParkedPopup { focus: dump_focus }, Some(dummy_usb)),
            "first-install" => (
                Screen::Progress {
                    kind: ProgressKind::FirstTimeInstall,
                    step_idx: dump_step,
                    pct_override: dump_pct,
                    eta_secs_override: dump_eta_secs,
                },
                Some(dummy_usb),
            ),
            "installing" => (
                Screen::Progress {
                    kind: ProgressKind::Installing,
                    step_idx: dump_step,
                    pct_override: dump_pct,
                    eta_secs_override: dump_eta_secs,
                },
                Some(dummy_usb),
            ),
            "uninstalling" => (
                Screen::Progress {
                    kind: ProgressKind::Uninstalling,
                    step_idx: dump_step,
                    pct_override: dump_pct,
                    eta_secs_override: dump_eta_secs,
                },
                None,
            ),
            "complete-install" => (
                Screen::ActionComplete {
                    kind: CompleteKind::Install,
                    media_removed: media_removed_override,
                },
                None,
            ),
            "complete-restore" => (
                Screen::ActionComplete {
                    kind: CompleteKind::Restore,
                    media_removed: media_removed_override,
                },
                None,
            ),
            "error-install" => (
                Screen::Error {
                    kind: ErrorScreenKind::InstallFailedPreWrite,
                    can_return_to_menu: true,
                },
                None,
            ),
            "error-update" => (
                Screen::Error {
                    kind: ErrorScreenKind::UpdateFailedPreWrite,
                    can_return_to_menu: true,
                },
                None,
            ),
            "error-restore" => (
                Screen::Error {
                    kind: ErrorScreenKind::RestoreFailedPreWrite,
                    can_return_to_menu: true,
                },
                None,
            ),
            "error-recovery" => (
                Screen::Error {
                    kind: ErrorScreenKind::RecoverySafeToResume,
                    can_return_to_menu: false,
                },
                None,
            ),
            other => {
                return Err(format!(
                    "unknown --screen '{other}' (expected main, recovery, usb, confirm-uninstall, confirm-install, popup, first-install, installing, uninstalling, complete-install, complete-restore, error-install, error-update, error-restore, or error-recovery)"
                ));
            }
        };
        let state = MenuState {
            version: version_badge(),
            installed_name,
            installed_version,
            installed_mzd_boot_sha256,
            is_first_time_install: first_install_override,
            cancel_exits_to_stock: false,
            default_os: initial_default_os,
            require_scratch_for_uninstall,
            scratch_media: initial_scratch,
            scratch_issue: scratch_issue_override,
            status_notice: status_notice_override,
            allow_install,
            allow_uninstall,
            usb,
            screen,
        };
        let mut canvas = Canvas::new();
        render_menu(&state, &mut canvas);
        write_xrgb8888_png(&png_path, &canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
            .map_err(|e| format!("write PNG {}: {e}", png_path.display()))?;
        return Ok(CmdResult::ok(format!(
            "DUMP_PNG_OK: screen={dump_screen} path={}",
            png_path.display()
        )));
    }

    let path_a_p3_present = Path::new("/dev/mmcblk0p3").exists();
    let cmdline_raw = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let is_live_usb = cmdline_raw
        .split_whitespace()
        .any(|t| t == "mzd_boot.live_usb=1");
    let is_confirm_install_cmdline = cmdline_raw
        .split_whitespace()
        .any(|t| t == "mzd_boot.confirm_install=1");
    let is_first_time_install = first_install_override
        || (!path_a_p3_present
            && loaded_boot_state.is_none()
            && (is_live_usb
                || is_confirm_install_cmdline
                || initial_screen == InitialScreen::ConfirmInstall));
    let effective_allow_uninstall =
        allow_uninstall_override.unwrap_or(allow_uninstall && !is_first_time_install);
    let effective_default_os = if is_first_time_install && default_os_override.is_none() {
        DefaultOsChoice::Stock
    } else {
        initial_default_os
    };

    let mut state = if recovery {
        MenuState::new_recovery(
            version_badge(),
            Some(&installed_name),
            countdown_s,
            allow_install,
            effective_allow_uninstall,
        )
    } else {
        MenuState::new_main(
            version_badge(),
            Some(&installed_name),
            None,
            allow_install,
            effective_allow_uninstall,
        )
    };
    state.installed_version = installed_version;
    state.installed_mzd_boot_sha256 = installed_mzd_boot_sha256;
    state.is_first_time_install = is_first_time_install;
    state.cancel_exits_to_stock =
        should_cancel_exit_to_stock(is_first_time_install, is_confirm_install_cmdline);
    state.default_os = effective_default_os;
    state.require_scratch_for_uninstall = require_scratch_for_uninstall;
    state.scratch_media = initial_scratch;
    state.scratch_issue = scratch_issue_override;
    let stock_toob_fallback_dst =
        resolve_usb_stock_toob_fallback_dst(has_stock, is_confirm_install_cmdline);
    let mut cfg = StandaloneMenuConfig {
        drm_device: drm_device.clone(),
        probe_ms,
        skip_hw_probe: false,
        initial_screen: if recovery {
            InitialScreen::Menu
        } else {
            initial_screen
        },
        usb_settle_ms,
        stock_toob_fallback_dst,
        bench_stdin,
        watch_removed_dev: None,
        skip_initial_screen_override: false,
        ..StandaloneMenuConfig::default()
    };
    let stock_toob = resolve_stock_toob_default(&stock_toob);
    loop {
        let bs_path_for_cb = boot_state_path.clone();
        // Keep `outcome` alive across `execute_standalone_menu_action` so any active USB mountpoint
        // (for TryUsb / InstallUsb) and progress DRM scanout stay intact until action execution ends!
        let outcome = run_standalone_menu(&mut state, &cfg, move |choice| {
            if let Some(ref p) = bs_path_for_cb {
                persist_default_os_to_boot_state(p, choice)
            } else {
                Err("no boot-state.toml path configured".to_string())
            }
        })?;
        let action = outcome.action.clone();
        let outcome_usb_dev = outcome.usb_dev.clone();
        let effective_stock_toob = outcome
            .recovered_stock_toob
            .as_deref()
            .unwrap_or(&stock_toob)
            .to_path_buf();
        let installed_base_name = state.installed_base_name().to_string();
        let res = execute_standalone_menu_action(
            action.clone(),
            &installed_base_name,
            boot_state_path.as_deref(),
            &effective_stock_toob,
            &carrier_bin,
            &option_a2_bin,
            outcome.scratch_dev.as_deref(),
            outcome_usb_dev.as_deref(),
        );
        match res {
            Ok(cmd_res) if cmd_res.output == "MENU_ACTION: install_usb_path_a_swap" => {
                // Drop `outcome` FIRST so USB is cleanly unmounted & DRM master is released before
                // presenting `"Install Complete — Remove the USB drive, then press OK to restart."`!
                drop(outcome);
                let mut done_state =
                    MenuState::new_complete(version_badge(), CompleteKind::Install, false);
                let done_cfg = StandaloneMenuConfig {
                    drm_device: drm_device.clone(),
                    probe_ms: 0,
                    skip_hw_probe: true,
                    initial_screen: InitialScreen::Menu,
                    usb_settle_ms: 0,
                    stock_toob_fallback_dst: None,
                    bench_stdin,
                    watch_removed_dev: outcome_usb_dev,
                    skip_initial_screen_override: true,
                    ..StandaloneMenuConfig::default()
                };
                match run_standalone_menu(&mut done_state, &done_cfg, |_| Ok(())) {
                    Ok(done_outcome) => match resolve_post_swap_complete_step(&done_outcome.action)
                    {
                        PostSwapCompleteStep::Restart => {
                            return execute_standalone_menu_action(
                                MenuAction::Restart,
                                &installed_base_name,
                                boot_state_path.as_deref(),
                                &effective_stock_toob,
                                &carrier_bin,
                                &option_a2_bin,
                                None,
                                None,
                            );
                        }
                        PostSwapCompleteStep::Preempted => {
                            return Ok(CmdResult {
                                code: ExitCode::from(12),
                                output: "MENU_ACTION: preempted".to_string(),
                            });
                        }
                        PostSwapCompleteStep::ReturnSwapOk => return Ok(cmd_res),
                    },
                    Err(done_err) => {
                        eprintln!("MZD_BOOT_COMPLETE_SCREEN_WARN: {done_err}");
                        return Ok(cmd_res);
                    }
                }
            }
            Ok(cmd_res) => return Ok(cmd_res),
            Err(err_msg) => {
                eprintln!("MZD_BOOT_ACTION_ERROR: {err_msg}");
                drop(outcome);
                let err_kind = match action {
                    MenuAction::UninstallStock => ErrorScreenKind::RestoreFailedPreWrite,
                    MenuAction::InstallUsb(_) if !state.is_first_time_install => {
                        ErrorScreenKind::UpdateFailedPreWrite
                    }
                    _ => ErrorScreenKind::InstallFailedPreWrite,
                };
                state.screen = Screen::Error {
                    kind: err_kind,
                    can_return_to_menu: true,
                };
                cfg.skip_initial_screen_override = true;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostSwapCompleteStep {
    Restart,
    Preempted,
    ReturnSwapOk,
}

fn resolve_post_swap_complete_step(done_action: &MenuAction) -> PostSwapCompleteStep {
    match done_action {
        MenuAction::Restart => PostSwapCompleteStep::Restart,
        MenuAction::Preempted => PostSwapCompleteStep::Preempted,
        _ => PostSwapCompleteStep::ReturnSwapOk,
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct StagedInstallBundle {
    kernel_guard: TempFileGuard,
    kernel_sha256: String,
    initramfs: Option<(PathBuf, String)>,
    mzd_boot_payload_sha256: Option<String>,
    os_id: Option<String>,
    os_name: String,
    os_version: Option<String>,
    rootfs_tar_sha256: Option<String>,
    cmdline: String,
}

/// Bounded read caps matching `mzd-boot-kexec` & `mzd-carrier` flash-helper limits.
const MAX_INSTALL_KERNEL_BYTES: u64 = 18 * 1024 * 1024;
const MAX_INSTALL_DTB_BYTES: u64 = 1024 * 1024;
const MAX_INSTALL_INITRAMFS_BYTES: u64 = 16 * 1024 * 1024;

/// Re-verify a USB OS bundle right before flashing (eliminating TOCTOU swap/tamper), splice
/// `zImage + DTB` cleanly for Mazda IBC Split-TOOB `type=0`, and stage the spliced kernel into
/// `stage_dir` with its exact SHA-256 digest.
fn stage_spliced_install_kernel(
    usb: &UsbBundleInfo,
    stage_dir: &Path,
) -> Result<StagedInstallBundle, String> {
    let rep = verify_os_bundle(&usb.bundle_dir)
        .map_err(|e| format!("re-verify USB bundle before install: {e}"))?;
    if rep.kernel_sha256 != usb.kernel_sha256 {
        return Err(
            "USB bundle kernel SHA-256 changed since menu opened (refusing install)".to_string(),
        );
    }
    if rep.dtb_sha256 != usb.dtb_sha256 {
        return Err(
            "USB bundle DTB SHA-256 changed since menu opened (refusing install)".to_string(),
        );
    }
    let rep_ir_sha = rep.initramfs_sha256.clone();
    if rep_ir_sha != usb.initramfs_sha256 {
        return Err(
            "USB bundle initramfs SHA-256 changed since menu opened (refusing install)".to_string(),
        );
    }
    let rep_mb_ir_sha = rep.mzd_boot_initramfs_sha256.clone();
    if rep_mb_ir_sha != usb.mzd_boot_initramfs_sha256 {
        return Err(
            "USB bundle mzd_boot_initramfs SHA-256 changed since menu opened (refusing install)"
                .to_string(),
        );
    }

    let kernel_path = usb.bundle_dir.join(&rep.kernel_path);
    let dtb_path = usb.bundle_dir.join(&rep.dtb_path);
    let kernel_bytes = read_regular_bounded(&kernel_path, MAX_INSTALL_KERNEL_BYTES)
        .map_err(|e| format!("read verified USB kernel {}: {e}", kernel_path.display()))?;
    let dtb_bytes = read_regular_bounded(&dtb_path, MAX_INSTALL_DTB_BYTES)
        .map_err(|e| format!("read verified USB DTB {}: {e}", dtb_path.display()))?;
    // Re-check exact hashes on the bytes we just read before splicing.
    if Sha256::hash_bytes(&kernel_bytes).to_string() != usb.kernel_sha256 {
        return Err("USB kernel bytes changed during read (refusing install)".to_string());
    }
    if Sha256::hash_bytes(&dtb_bytes).to_string() != usb.dtb_sha256 {
        return Err("USB DTB bytes changed during read (refusing install)".to_string());
    }

    let prepared = splice_zimage_with_dtb(&kernel_bytes, &dtb_bytes)
        .map_err(|e| format!("splice USB zImage+DTB for Split-TOOB install: {e}"))?;
    let spliced_sha = Sha256::hash_bytes(&prepared.bytes).to_string();

    fs::create_dir_all(stage_dir)
        .map_err(|e| format!("create install stage dir {}: {e}", stage_dir.display()))?;
    let staged_path = stage_dir.join(format!(
        "mzd-boot-install-kernel-{}.dtb",
        std::process::id()
    ));
    let _ = fs::remove_file(&staged_path);
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_path)
            .map_err(|e| {
                format!(
                    "create spliced install kernel {}: {e}",
                    staged_path.display()
                )
            })?;
        f.write_all(&prepared.bytes).map_err(|e| {
            format!(
                "write spliced install kernel {}: {e}",
                staged_path.display()
            )
        })?;
    }

    let effective_cmdline = ensure_internal_fastboot_cmdline(rep.cmdline.as_deref());

    // Prefer dedicated slim `mzd_boot_initramfs` (`<= 17.808 MiB` combined with zImage+DTB)
    // for `/dev/ffx00` Path A installs & bootloader updates; fall back to `initramfs` when omitted.
    let chosen_ir = match (rep.mzd_boot_initramfs_path, rep_mb_ir_sha) {
        (Some(p), Some(sha)) => Some((p, sha)),
        _ => match (rep.initramfs_path, rep_ir_sha) {
            (Some(p), Some(sha)) => Some((p, sha)),
            _ => None,
        },
    };
    let (initramfs, mzd_boot_payload_sha256) = match chosen_ir {
        Some((p, sha)) => {
            let ir_path = usb.bundle_dir.join(p);
            let ir_bytes =
                read_regular_bounded(&ir_path, MAX_INSTALL_INITRAMFS_BYTES).map_err(|e| {
                    format!(
                        "read verified USB install initramfs {}: {e}",
                        ir_path.display()
                    )
                })?;
            if Sha256::hash_bytes(&ir_bytes).to_string() != sha {
                return Err(
                    "USB install initramfs bytes changed during read (refusing install)"
                        .to_string(),
                );
            }
            let mb_sha = compute_mzd_boot_payload_sha256_bytes(
                &prepared.bytes,
                &ir_bytes,
                &effective_cmdline,
            )
            .to_hex();
            (Some((ir_path, sha)), Some(mb_sha))
        }
        None => (None, None),
    };

    // P2-3: Preserve raw unformatted OS name and version separately for `boot-state.toml` parity.
    let trimmed_name = rep.name.trim();
    let raw_os_name = if trimmed_name.is_empty() {
        "<unnamed>".to_string()
    } else {
        trimmed_name.to_string()
    };
    let raw_os_version = rep
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(StagedInstallBundle {
        kernel_guard: TempFileGuard(staged_path),
        kernel_sha256: spliced_sha,
        initramfs,
        mzd_boot_payload_sha256,
        os_id: rep.id,
        os_name: raw_os_name,
        os_version: raw_os_version,
        rootfs_tar_sha256: rep.rootfs_tar_sha256,
        cmdline: effective_cmdline,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallUsbDispatch {
    /// Existing Path A `mmcblk0p3` + USB `rootfs/`: thrash-free A/B slot swap on `p3`,
    /// skipping `/dev/ffx00` completely when `update_mzd_boot == false` (P1-4).
    PathASwap { update_mzd_boot: bool },
    /// First-time Path A install (`mmcblk0p3` absent + USB `rootfs/` + initramfs):
    /// Stock 3.0.35 PID-1 Flash-Helper `path-a-install`.
    PathAFirstInstallPid1,
    /// Legacy Split-TOOB single-image install (`rootfs/` absent).
    LegacySplitToobUpdate,
}

fn plan_install_usb_dispatch(
    path_a_p3_present: bool,
    has_rootfs: bool,
    has_initramfs: bool,
    installed_mzd_boot_sha256: Option<&str>,
    target_mzd_boot_sha256: Option<&str>,
) -> InstallUsbDispatch {
    if path_a_p3_present && has_rootfs {
        let same_mzd_boot = match (installed_mzd_boot_sha256, target_mzd_boot_sha256) {
            (Some(inst), Some(tgt)) => inst.eq_ignore_ascii_case(tgt),
            _ => false,
        };
        InstallUsbDispatch::PathASwap {
            update_mzd_boot: !same_mzd_boot && has_initramfs,
        }
    } else if !path_a_p3_present && has_rootfs && has_initramfs {
        InstallUsbDispatch::PathAFirstInstallPid1
    } else {
        InstallUsbDispatch::LegacySplitToobUpdate
    }
}

/// Ext4 mount/remount options for thrash-free `path-a-swap`: explicitly clear `MS_SYNCHRONOUS`
/// (`async`) during extraction so A/B rootfs swap finishes in `< 10 s`, while `Drop` calls `sync`
/// before restoring `ro,sync`.
const P3_SWAP_REMOUNT_RW_OPTS: &str = "remount,rw,async,noatime,nodiratime";
const P3_SWAP_MOUNT_RW_OPTS: &str = "rw,async,noatime,nodiratime,nosuid,nodev";
const P3_SWAP_REMOUNT_RO_OPTS: &str = "remount,ro,sync,noatime,nodiratime";

/// RAII guard mounting or remounting `/dev/mmcblk0p3` read-write strictly for thrash-free
/// `option-a2-ffx00 path-a-swap`, unconditionally syncing and restoring strictly read-only state
/// on drop.
struct P3RwMountGuard {
    dir: PathBuf,
    unmount_on_drop: bool,
}

impl P3RwMountGuard {
    fn acquire(boot_state_path: Option<&Path>) -> Result<Self, String> {
        if let Some(bs_path) = boot_state_path {
            if let Some(mnt) = bs_path.parent().and_then(|d| d.parent()) {
                if bs_path.is_file() {
                    if remount_p3_mountpoint(mnt, true, false).is_ok() {
                        return Ok(Self {
                            dir: mnt.to_path_buf(),
                            unmount_on_drop: false,
                        });
                    }
                    let st = Command::new("mount")
                        .args(["-o", P3_SWAP_REMOUNT_RW_OPTS])
                        .arg(mnt)
                        .status()
                        .map_err(|e| format!("remount {} rw: {e}", mnt.display()))?;
                    if st.success() {
                        return Ok(Self {
                            dir: mnt.to_path_buf(),
                            unmount_on_drop: false,
                        });
                    }
                }
            }
        }
        let mnt = PathBuf::from("/run/mzd-boot/p3-swap");
        fs::create_dir_all(&mnt).map_err(|e| format!("create {}: {e}", mnt.display()))?;
        let direct_ok = Command::new("mount")
            .args(["-t", "ext4", "-o", P3_SWAP_MOUNT_RW_OPTS, "/dev/mmcblk0p3"])
            .arg(&mnt)
            .status()
            .is_ok_and(|s| s.success());
        if !direct_ok {
            let ro_ok = Command::new("mount")
                .args([
                    "-t",
                    "ext4",
                    "-o",
                    "ro,noatime,nodiratime,nosuid,nodev",
                    "/dev/mmcblk0p3",
                ])
                .arg(&mnt)
                .status()
                .is_ok_and(|s| s.success());
            if !ro_ok {
                return Err(format!(
                    "mount /dev/mmcblk0p3 onto {} failed",
                    mnt.display()
                ));
            }
            let rw_ok = Command::new("mount")
                .args(["-o", P3_SWAP_REMOUNT_RW_OPTS])
                .arg(&mnt)
                .status()
                .is_ok_and(|s| s.success());
            if !rw_ok {
                let _ = Command::new("umount").arg(&mnt).status();
                return Err(format!(
                    "remount {} rw,async failed for path-a-swap",
                    mnt.display()
                ));
            }
        }
        Ok(Self {
            dir: mnt,
            unmount_on_drop: true,
        })
    }
}

impl Drop for P3RwMountGuard {
    fn drop(&mut self) {
        sync_filesystems();
        let _ = Command::new("sync").status();
        if remount_p3_mountpoint(&self.dir, false, true).is_err() {
            let _ = Command::new("mount")
                .args(["-o", P3_SWAP_REMOUNT_RO_OPTS])
                .arg(&self.dir)
                .status();
        }
        if self.unmount_on_drop {
            let _ = Command::new("umount").arg(&self.dir).status();
        }
    }
}

fn build_uninstall_carrier_args(
    path_a_p3_present: bool,
    stock_toob: &Path,
    option_a2_bin: &Path,
    installed_name: &str,
    scratch_dev: Option<&Path>,
) -> Vec<String> {
    if path_a_p3_present {
        let mut args = vec![
            "kexec-stock".to_string(),
            "--ffx00-image".to_string(),
            stock_toob.to_string_lossy().into_owned(),
            "--flash-helper-action".to_string(),
            "path-a-uninstall".to_string(),
            "--option-a2-bin".to_string(),
            option_a2_bin.to_string_lossy().into_owned(),
            "--os-name".to_string(),
            installed_name.to_string(),
        ];
        if let Some(dev) = scratch_dev {
            args.push("--scratch-dev".to_string());
            args.push(dev.to_string_lossy().into_owned());
        }
        args
    } else {
        vec![
            "kexec-stock".to_string(),
            "--ffx00-image".to_string(),
            stock_toob.to_string_lossy().into_owned(),
            "--flash-helper-action".to_string(),
            "uninstall".to_string(),
            "--restore-erased-fill".to_string(),
            "--scrub-boot1".to_string(),
            "--option-a2-bin".to_string(),
            option_a2_bin.to_string_lossy().into_owned(),
            "--os-name".to_string(),
            installed_name.to_string(),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetectedUsbRootfs {
    rel: &'static str,
    is_tar: bool,
    expected_sha256: Option<String>,
}

fn lookup_sha256sums_entry(bundle_dir: &Path, target_rel: &str) -> Option<String> {
    let sums_path = bundle_dir.join("SHA256SUMS");
    let meta = fs::symlink_metadata(&sums_path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let raw = fs::read_to_string(&sums_path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hex), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let norm_name = name.trim_start_matches('*').trim_start_matches("./");
        if norm_name == target_rel && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

fn resolve_option_a2_for_usb(default_bin: &Path, bundle_dir: &Path) -> PathBuf {
    if matches!(fs::symlink_metadata(default_bin), Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file())
    {
        return default_bin.to_path_buf();
    }
    for rel in ["option-a2-ffx00", "boot/option-a2-ffx00"] {
        let cand = bundle_dir.join(rel);
        if matches!(fs::symlink_metadata(&cand), Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return cand;
        }
    }
    default_bin.to_path_buf()
}

fn detect_usb_rootfs(
    bundle_dir: &Path,
    manifest_rootfs_tar_sha256: Option<&str>,
) -> Option<DetectedUsbRootfs> {
    for rel in ["rootfs.tar", "boot/rootfs.tar"] {
        let p = bundle_dir.join(rel);
        if matches!(fs::symlink_metadata(&p), Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return Some(DetectedUsbRootfs {
                rel,
                is_tar: true,
                expected_sha256: manifest_rootfs_tar_sha256
                    .map(ToString::to_string)
                    .or_else(|| lookup_sha256sums_entry(bundle_dir, rel)),
            });
        }
    }
    for rel in ["rootfs", "boot/rootfs"] {
        let p = bundle_dir.join(rel);
        if matches!(fs::symlink_metadata(&p), Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir())
        {
            return Some(DetectedUsbRootfs {
                rel,
                is_tar: false,
                expected_sha256: None,
            });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn execute_standalone_menu_action(
    action: MenuAction,
    installed_name: &str,
    boot_state_path: Option<&Path>,
    stock_toob: &Path,
    carrier_bin: &Path,
    option_a2_bin: &Path,
    scratch_dev: Option<&Path>,
    usb_dev: Option<&Path>,
) -> Result<CmdResult, String> {
    match action {
        MenuAction::None
        | MenuAction::BootInstalled
        | MenuAction::Dismiss
        | MenuAction::PersistDefaultOs(_) => {
            Ok(CmdResult::ok("MENU_ACTION: boot_installed".to_string()))
        }
        MenuAction::Preempted => Ok(CmdResult {
            code: ExitCode::from(12),
            output: "MENU_ACTION: preempted".to_string(),
        }),
        MenuAction::Restart => {
            sync_filesystems();
            let _ = Command::new("sync").status();
            let rebooted = Command::new("/bin/busybox")
                .args(["reboot", "-f"])
                .status()
                .is_ok_and(|s| s.success())
                || Command::new("/sbin/reboot")
                    .arg("-f")
                    .status()
                    .is_ok_and(|s| s.success());
            if rebooted {
                Ok(CmdResult::ok("MENU_ACTION: restart".to_string()))
            } else {
                Err("restart command failed".to_string())
            }
        }
        MenuAction::BootStock => {
            if !stock_toob.is_file() {
                if !Path::new("/dev/mmcblk0p3").exists() {
                    // Bone-Stock USB handoff canceled without a cached Stock TOOB snapshot: a clean
                    // hardware reboot boots Bone-Stock Mazda Connect directly from `/dev/ffx00`.
                    let _ = Command::new("sync").status();
                    let rebooted = Command::new("/bin/busybox")
                        .args(["reboot", "-f"])
                        .status()
                        .is_ok_and(|s| s.success())
                        || Command::new("/sbin/reboot")
                            .arg("-f")
                            .status()
                            .is_ok_and(|s| s.success());
                    if rebooted {
                        return Ok(CmdResult::ok("MENU_ACTION: boot_stock_reboot".to_string()));
                    }
                } else {
                    // Path A car missing stock TOOB snapshot: return cleanly rather than trapping.
                    return Ok(CmdResult::ok("MENU_ACTION: boot_installed".to_string()));
                }
            }
            let plan = plan_stock_kexec_from_toob_file(stock_toob).map_err(|e| e.to_string())?;
            let mut transport = native_kexec_transport();
            execute_kexec_plan(&plan, transport.as_mut(), false).map_err(|e| e.to_string())?;
            Ok(CmdResult::ok("MENU_ACTION: boot_stock".to_string()))
        }
        MenuAction::TryUsb(usb) => {
            let opts = LiveUsbOptions {
                usb_dir: Some(usb.bundle_dir),
                cmdline_path: PathBuf::from("/dev/null"),
                stock_toob_path: stock_toob.to_path_buf(),
                probe_evdev: false,
                ..LiveUsbOptions::default()
            };
            let mut transport = native_kexec_transport();
            let outcome =
                run_live_usb_override(&opts, transport.as_mut()).map_err(|e| e.to_string())?;
            if matches!(outcome, LiveUsbOutcome::DeferredOnReverse { .. }) {
                return Ok(CmdResult {
                    code: ExitCode::from(EXIT_DEFERRED_ON_REVERSE),
                    output: "MENU_ACTION: deferred_on_reverse".to_string(),
                });
            }
            Ok(CmdResult::ok("MENU_ACTION: try_usb".to_string()))
        }
        MenuAction::InstallUsb(usb) => {
            let staged = stage_spliced_install_kernel(&usb, Path::new("/tmp"))?;
            let effective_option_a2 = resolve_option_a2_for_usb(option_a2_bin, &usb.bundle_dir);
            let option_a2_bin = effective_option_a2.as_path();
            let path_a_p3_present = Path::new("/dev/mmcblk0p3").exists();
            let rootfs_found =
                detect_usb_rootfs(&usb.bundle_dir, staged.rootfs_tar_sha256.as_deref());
            let pre_installed_mb_sha = boot_state_path
                .and_then(|p| load_boot_state(p).ok())
                .and_then(|bs| bs.mzd_boot_sha256);
            let dispatch = plan_install_usb_dispatch(
                path_a_p3_present,
                rootfs_found.is_some(),
                staged.initramfs.is_some(),
                pre_installed_mb_sha.as_deref(),
                staged.mzd_boot_payload_sha256.as_deref(),
            );

            match dispatch {
                InstallUsbDispatch::PathASwap { .. } => {
                    // P1-4 + P2: Existing Path A `mmcblk0p3` + USB `rootfs.tar` / `rootfs/` -> thrash-free A/B swap!
                    let rf = rootfs_found.ok_or_else(|| "missing rootfs source".to_string())?;
                    let p3_guard = P3RwMountGuard::acquire(boot_state_path)?;
                    let installed_mb_sha =
                        load_boot_state(&p3_guard.dir.join("mzd-boot/boot-state.toml"))
                            .ok()
                            .and_then(|bs| bs.mzd_boot_sha256);
                    let need_mb_update = matches!(
                        plan_install_usb_dispatch(
                            true,
                            true,
                            staged.initramfs.is_some(),
                            installed_mb_sha.as_deref(),
                            staged.mzd_boot_payload_sha256.as_deref(),
                        ),
                        InstallUsbDispatch::PathASwap {
                            update_mzd_boot: true
                        }
                    );

                    let mut swap_cmd = Command::new(option_a2_bin);
                    swap_cmd.args([
                        "path-a-swap",
                        "--p3-dir",
                        &p3_guard.dir.to_string_lossy(),
                        if rf.is_tar {
                            "--rootfs-tar"
                        } else {
                            "--rootfs-dir"
                        },
                        &usb.bundle_dir.join(rf.rel).to_string_lossy(),
                        "--os-name",
                        &staged.os_name,
                        "--cmdline",
                        &staged.cmdline,
                    ]);
                    if let (true, Some(ref rf_sha)) = (rf.is_tar, &rf.expected_sha256) {
                        swap_cmd.args(["--rootfs-tar-sha256", rf_sha]);
                    }
                    if let Some(ref os_id) = staged.os_id {
                        swap_cmd.args(["--os-id", os_id]);
                    }
                    if let Some(ref ver) = staged.os_version {
                        swap_cmd.args(["--os-version", ver]);
                    }
                    let swap_status = swap_cmd.status().map_err(|e| {
                        format!("spawn {} path-a-swap: {e}", option_a2_bin.display())
                    })?;
                    drop(p3_guard);
                    if !swap_status.success() {
                        return Err(format!(
                            "option-a2-ffx00 path-a-swap failed with status {swap_status}"
                        ));
                    }
                    if !need_mb_update {
                        return Ok(CmdResult::ok(
                            "MENU_ACTION: install_usb_path_a_swap".to_string(),
                        ));
                    }

                    // Standalone `mzd-boot` payload changed -> atomically update `/dev/ffx00`
                    // via Stock 3.0.35 PID-1 Flash-Helper and reboot cleanly into the new slot.
                    let mut cmd = Command::new(carrier_bin);
                    cmd.args([
                        "kexec-stock",
                        "--ffx00-image",
                        &stock_toob.to_string_lossy(),
                        "--flash-helper-action",
                        "update",
                        "--option-a2-bin",
                        &option_a2_bin.to_string_lossy(),
                        "--os-name",
                        &staged.os_name,
                        "--kernel",
                        &staged.kernel_guard.0.to_string_lossy(),
                        "--expected-kernel-sha256",
                        &staged.kernel_sha256,
                        "--cmdline",
                        &staged.cmdline,
                    ]);
                    if let Some((ref ir, ref ir_sha)) = staged.initramfs {
                        cmd.args([
                            "--initramfs",
                            &ir.to_string_lossy(),
                            "--expected-initramfs-sha256",
                            ir_sha,
                        ]);
                    }
                    let status = cmd
                        .status()
                        .map_err(|e| format!("spawn {}: {e}", carrier_bin.display()))?;
                    if !status.success() {
                        return Err(format!("carrier update kexec failed with status {status}"));
                    }
                    Ok(CmdResult::ok("MENU_ACTION: install_usb".to_string()))
                }
                InstallUsbDispatch::PathAFirstInstallPid1
                | InstallUsbDispatch::LegacySplitToobUpdate => {
                    let use_path_a_pid1 =
                        matches!(dispatch, InstallUsbDispatch::PathAFirstInstallPid1);
                    let mut cmd = Command::new(carrier_bin);
                    cmd.args([
                        "kexec-stock",
                        "--ffx00-image",
                        &stock_toob.to_string_lossy(),
                        "--flash-helper-action",
                        if use_path_a_pid1 {
                            "path-a-install"
                        } else {
                            "update"
                        },
                        "--option-a2-bin",
                        &option_a2_bin.to_string_lossy(),
                        "--os-name",
                        &staged.os_name,
                        "--kernel",
                        &staged.kernel_guard.0.to_string_lossy(),
                        "--expected-kernel-sha256",
                        &staged.kernel_sha256,
                        "--cmdline",
                        &staged.cmdline,
                    ]);
                    if use_path_a_pid1 {
                        if let Some(ref os_id) = staged.os_id {
                            cmd.args(["--os-id", os_id]);
                        }
                        if let Some(ref ver) = staged.os_version {
                            cmd.args(["--os-version", ver]);
                        }
                        if let Some(ref rf) = rootfs_found {
                            cmd.args(["--rootfs-rel", rf.rel]);
                            if let (true, Some(ref rf_sha)) = (rf.is_tar, &rf.expected_sha256) {
                                cmd.args(["--rootfs-sha256", rf_sha]);
                            }
                        }
                        if let Some(dev) = usb_dev.or(scratch_dev) {
                            cmd.args(["--scratch-dev", &dev.to_string_lossy()]);
                        }
                    }
                    if let Some((ref ir, ref ir_sha)) = staged.initramfs {
                        cmd.args([
                            "--initramfs",
                            &ir.to_string_lossy(),
                            "--expected-initramfs-sha256",
                            ir_sha,
                        ]);
                    }
                    let status = cmd
                        .status()
                        .map_err(|e| format!("spawn {}: {e}", carrier_bin.display()))?;
                    if !status.success() {
                        return Err(format!("carrier update kexec failed with status {status}"));
                    }
                    Ok(CmdResult::ok("MENU_ACTION: install_usb".to_string()))
                }
            }
        }
        MenuAction::UninstallStock => {
            // P1-5: When Path A `mmcblk0p3` is present, route Option 2A Uninstall through Stock
            // 3.0.35 PID-1 `path-a-uninstall` (passing verified `>= 3 GiB` USB/SD scratch dev)
            // instead of legacy Split-TOOB-only `uninstall`!
            let path_a_p3_present = Path::new("/dev/mmcblk0p3").exists();
            let args = build_uninstall_carrier_args(
                path_a_p3_present,
                stock_toob,
                option_a2_bin,
                installed_name,
                scratch_dev,
            );
            let status = Command::new(carrier_bin)
                .args(&args)
                .status()
                .map_err(|e| format!("spawn {}: {e}", carrier_bin.display()))?;
            if !status.success() {
                return Err(format!(
                    "carrier uninstall kexec failed with status {status}"
                ));
            }
            Ok(CmdResult::ok("MENU_ACTION: uninstall_stock".to_string()))
        }
    }
}

fn run_usb_prompt(args: &[String]) -> Result<CmdResult, String> {
    let mut bundle_dir: Option<PathBuf> = None;
    let mut stdin_keys = false;
    let mut no_hw_io = false;
    let mut headless = false;
    let mut os_name_arg: Option<String> = None;
    let mut os_ver_arg: Option<String> = None;
    let mut installed_name_arg: Option<String> = None;
    let mut installed_ver_arg: Option<String> = None;
    let mut stock_toob = PathBuf::from(DEFAULT_STOCK_TOOB_PATH);
    let mut drm_device: Option<PathBuf> = None;
    let mut allow_install_override: Option<bool> = None;
    let mut dump_png: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle-dir" => {
                bundle_dir = Some(PathBuf::from(require_str("--bundle-dir", args.get(i + 1))?));
                i += 2;
            }
            "--stdin-keys" => {
                stdin_keys = true;
                i += 1;
            }
            "--no-hw-io" => {
                no_hw_io = true;
                i += 1;
            }
            "--headless" => {
                headless = true;
                i += 1;
            }
            "--os-name" => {
                os_name_arg = Some(require_str("--os-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--os-version" => {
                os_ver_arg = Some(require_str("--os-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--installed-name" => {
                installed_name_arg =
                    Some(require_str("--installed-name", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--installed-version" => {
                installed_ver_arg =
                    Some(require_str("--installed-version", args.get(i + 1))?.to_string());
                i += 2;
            }
            "--stock-toob" => {
                stock_toob = PathBuf::from(require_str("--stock-toob", args.get(i + 1))?);
                i += 2;
            }
            "--drm-device" => {
                drm_device = Some(PathBuf::from(require_str("--drm-device", args.get(i + 1))?));
                i += 2;
            }
            "--allow-install" => {
                allow_install_override = Some(true);
                i += 1;
            }
            "--no-install" => {
                allow_install_override = Some(false);
                i += 1;
            }
            "--dump-png" => {
                dump_png = Some(PathBuf::from(require_str("--dump-png", args.get(i + 1))?));
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let dir = bundle_dir.ok_or_else(|| "usb-prompt requires --bundle-dir <DIR>".to_string())?;
    let report = verify_os_bundle(&dir).map_err(|e| e.to_string())?;
    let usb_name = sanitize_os_label(
        os_name_arg.as_deref().or(Some(report.name.as_str())),
        DEFAULT_USB_NAME,
    );
    let usb_ver = sanitize_os_version(os_ver_arg.as_deref().or(report.version.as_deref()));
    let (installed_name, installed_version) = read_installed_os_name_and_version(
        installed_name_arg.as_deref(),
        installed_ver_arg.as_deref(),
    );
    let stock_toob = resolve_stock_toob_default(&stock_toob);
    let allow_install = allow_install_override.unwrap_or_else(|| stock_toob.is_file());

    let usb = UsbBundleInfo {
        bundle_dir: dir.clone(),
        id: report.id,
        name: usb_name,
        version: usb_ver,
        kernel_path: dir.join(&report.kernel_path),
        kernel_sha256: report.kernel_sha256.to_string(),
        dtb_path: dir.join(&report.dtb_path),
        dtb_sha256: report.dtb_sha256.to_string(),
        initramfs_path: report.initramfs_path.map(|p| dir.join(p)),
        initramfs_sha256: report.initramfs_sha256.map(|d| d.to_string()),
        mzd_boot_initramfs_path: report.mzd_boot_initramfs_path.map(|p| dir.join(p)),
        mzd_boot_initramfs_sha256: report.mzd_boot_initramfs_sha256,
        two_stage: match (
            report.stage1_bin_path,
            report.stage1_bin_sha256,
            report.stage1_version,
            report.stage2_overlay_path,
            report.stage2_overlay_sha256,
        ) {
            (Some(s1_rel), Some(s1_sha), Some(s1_ver), Some(s2_rel), Some(s2_sha)) => {
                Some(mzd_boot_menu::state::TwoStageBundleInfo {
                    stage1_bin_path: dir.join(s1_rel),
                    stage1_bin_sha256: s1_sha,
                    stage1_version: s1_ver,
                    stage2_overlay_path: dir.join(s2_rel),
                    stage2_overlay_sha256: s2_sha,
                    slot_initramfs_path: report.slot_initramfs_path.map(|p| dir.join(p)),
                    slot_initramfs_sha256: report.slot_initramfs_sha256,
                })
            }
            _ => None,
        },
        rootfs_tar_sha256: report.rootfs_tar_sha256,
        cmdline: report.cmdline,
        bundled_mzd_boot_sha256: report.mzd_boot_payload_sha256,
        bundled_mzd_boot_version: report.mzd_boot_version,
        install_tips: mzd_boot_menu::hw_linux::load_optional_install_tips(&dir),
    };

    let mut state =
        MenuState::new_parked_popup(version_badge(), Some(&installed_name), usb, allow_install);
    state.installed_version = installed_version;

    if let Some(png_path) = dump_png {
        let mut canvas = Canvas::new();
        render_menu(&state, &mut canvas);
        write_xrgb8888_png(&png_path, &canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
            .map_err(|e| format!("write PNG {}: {e}", png_path.display()))?;
        return Ok(CmdResult::ok(format!(
            "DUMP_PNG_OK: screen=popup path={}",
            png_path.display()
        )));
    }

    if !stdin_keys || !no_hw_io {
        return Err(
            "usb-prompt requires `--stdin-keys --no-hw-io` (hosted mode leaves SPI/WDI/LVDS exclusively to the caller)".to_string(),
        );
    }

    let code = run_hosted_usb_prompt(
        &mut state,
        &HostedPromptConfig {
            drm_device,
            headless,
        },
    )?;
    Ok(CmdResult {
        code: ExitCode::from(code),
        output: String::new(),
    })
}

fn run_boot_state(args: &[String]) -> Result<CmdResult, String> {
    if args.is_empty() {
        return Err(
            "boot-state requires a subaction: show, select, settle, or set-default".to_string(),
        );
    }
    let subaction = args[0].as_str();
    let mut state_path: Option<PathBuf> = None;
    let mut default_arg: Option<DefaultOs> = None;
    let mut force_custom = false;
    let mut dry_run = false;
    let mut json = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--state" => {
                state_path = Some(PathBuf::from(require_str("--state", args.get(i + 1))?));
                i += 2;
            }
            "--default" => {
                let raw = require_str("--default", args.get(i + 1))?;
                default_arg = Some(DefaultOs::parse(raw).ok_or_else(|| {
                    format!("invalid --default '{raw}' (expected custom or stock)")
                })?);
                i += 2;
            }
            "--force-custom" => {
                force_custom = true;
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
    }

    let path = state_path.ok_or_else(|| "boot-state requires --state <PATH>".to_string())?;
    let mut st = load_boot_state(&path).map_err(|e| e.to_string())?;

    match subaction {
        "show" => {
            let label = st.active_display_label();
            let out = if json {
                let pending = st
                    .pending_slot
                    .map(|s| format!("\"{}\"", s.as_str()))
                    .unwrap_or_else(|| "null".to_string());
                format!(
                    "{{\n\
                     \x20 \"schema\": {},\n\
                     \x20 \"active_slot\": \"{}\",\n\
                     \x20 \"pending_slot\": {pending},\n\
                     \x20 \"boot_attempts\": {},\n\
                     \x20 \"max_attempts\": {},\n\
                     \x20 \"default_os\": \"{}\",\n\
                     \x20 \"os_label\": \"{}\"\n\
                     }}",
                    st.schema,
                    st.active_slot.as_str(),
                    st.boot_attempts,
                    st.max_attempts,
                    st.default_os.as_str(),
                    json_escape(&label),
                )
            } else {
                format!(
                    "ACTIVE_SLOT={}\nPENDING_SLOT={}\nBOOT_ATTEMPTS={}\nMAX_ATTEMPTS={}\nDEFAULT_OS={}\nOS_LABEL={}",
                    st.active_slot.as_str(),
                    st.pending_slot.map(|s| s.as_str()).unwrap_or(""),
                    st.boot_attempts,
                    st.max_attempts,
                    st.default_os.as_str(),
                    label,
                )
            };
            Ok(CmdResult::ok(out))
        }
        "settle" => {
            st.mark_settled();
            if !dry_run {
                save_boot_state_atomic(&path, &st).map_err(|e| e.to_string())?;
            }
            Ok(CmdResult::ok(format!(
                "BOOT_STATE_SETTLED: active_slot={} default_os={}",
                st.active_slot.as_str(),
                st.default_os.as_str()
            )))
        }
        "set-default" => {
            let target = default_arg.ok_or_else(|| {
                "boot-state set-default requires --default <custom|stock>".to_string()
            })?;
            st.set_default_os(target);
            if !dry_run {
                save_boot_state_atomic(&path, &st).map_err(|e| e.to_string())?;
            }
            Ok(CmdResult::ok(format!(
                "BOOT_STATE_DEFAULT_UPDATED: default_os={}",
                st.default_os.as_str()
            )))
        }
        "select" => {
            let sel = st.plan_boot_selection_with_override(force_custom);
            if !dry_run && !matches!(sel, BootSelection::StockDefault) {
                save_boot_state_atomic(&path, &st).map_err(|e| e.to_string())?;
            }
            let out = match sel {
                BootSelection::StockDefault => {
                    if json {
                        "{\"action\": \"stock_default\"}".to_string()
                    } else {
                        "ACTION=stock_default".to_string()
                    }
                }
                BootSelection::RecoveryMenu { failed_slot } => {
                    let label = st.slot(failed_slot).display_label();
                    if json {
                        format!(
                            "{{\"action\": \"recovery_menu\", \"failed_slot\": \"{}\", \"os_label\": \"{}\"}}",
                            failed_slot.as_str(),
                            json_escape(&label)
                        )
                    } else {
                        format!(
                            "ACTION=recovery_menu\nFAILED_SLOT={}\nOS_LABEL={}",
                            failed_slot.as_str(),
                            label
                        )
                    }
                }
                BootSelection::BootSlot {
                    slot,
                    attempt,
                    max_attempts,
                    meta,
                } => {
                    let label = meta.display_label();
                    let os_id = meta.os_id.as_deref().unwrap_or("");
                    let os_ver = meta.os_version.as_deref().unwrap_or("");
                    let rf_tar_sha = meta.rootfs_tar_sha256.as_deref().unwrap_or("");
                    let k = meta.kernel_relpath.as_deref().unwrap_or("");
                    let d = meta.dtb_relpath.as_deref().unwrap_or("");
                    let ir = meta.initramfs_relpath.as_deref().unwrap_or("");
                    let cl = meta.cmdline.as_deref().unwrap_or("");
                    if json {
                        let os_id_json = match &meta.os_id {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        let os_ver_json = match &meta.os_version {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        let rf_sha_json = match &meta.rootfs_tar_sha256 {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        format!(
                            "{{\"action\": \"boot_slot\", \"slot\": \"{}\", \"boot_mode\": \"{}\", \"rootfs_dir\": \"{}\", \"os_id\": {os_id_json}, \"os_version\": {os_ver_json}, \"rootfs_tar_sha256\": {rf_sha_json}, \"os_label\": \"{}\", \"attempt\": {attempt}, \"max_attempts\": {max_attempts}}}",
                            slot.as_str(),
                            meta.boot_mode.as_str(),
                            json_escape(&meta.rootfs_dir),
                            json_escape(&label),
                        )
                    } else {
                        let mut lines = vec![
                            "ACTION=boot_slot".to_string(),
                            format!("SLOT={}", slot.as_str()),
                            format!("BOOT_MODE={}", meta.boot_mode.as_str()),
                            format!("ROOTFS_DIR={}", meta.rootfs_dir),
                            format!("OS_ID={os_id}"),
                            format!("OS_VERSION={os_ver}"),
                            format!("ROOTFS_TAR_SHA256={rf_tar_sha}"),
                            format!("OS_LABEL={label}"),
                            format!("ATTEMPT={attempt}"),
                            format!("MAX_ATTEMPTS={max_attempts}"),
                        ];
                        if meta.boot_mode == SlotBootMode::Kexec {
                            lines.push(format!("KERNEL={k}"));
                            lines.push(format!("DTB={d}"));
                            lines.push(format!("INITRAMFS={ir}"));
                            lines.push(format!("CMDLINE={cl}"));
                        }
                        lines.join("\n")
                    }
                }
                BootSelection::RolledBackToSlot {
                    failed_slot,
                    fallback_slot,
                    meta,
                } => {
                    let label = meta.display_label();
                    let os_id = meta.os_id.as_deref().unwrap_or("");
                    let os_ver = meta.os_version.as_deref().unwrap_or("");
                    let rf_tar_sha = meta.rootfs_tar_sha256.as_deref().unwrap_or("");
                    let k = meta.kernel_relpath.as_deref().unwrap_or("");
                    let d = meta.dtb_relpath.as_deref().unwrap_or("");
                    let ir = meta.initramfs_relpath.as_deref().unwrap_or("");
                    let cl = meta.cmdline.as_deref().unwrap_or("");
                    if json {
                        let os_id_json = match &meta.os_id {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        let os_ver_json = match &meta.os_version {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        let rf_sha_json = match &meta.rootfs_tar_sha256 {
                            Some(s) => format!("\"{}\"", json_escape(s)),
                            None => "null".to_string(),
                        };
                        format!(
                            "{{\"action\": \"rolled_back\", \"failed_slot\": \"{}\", \"slot\": \"{}\", \"boot_mode\": \"{}\", \"rootfs_dir\": \"{}\", \"os_id\": {os_id_json}, \"os_version\": {os_ver_json}, \"rootfs_tar_sha256\": {rf_sha_json}, \"os_label\": \"{}\"}}",
                            failed_slot.as_str(),
                            fallback_slot.as_str(),
                            meta.boot_mode.as_str(),
                            json_escape(&meta.rootfs_dir),
                            json_escape(&label),
                        )
                    } else {
                        let mut lines = vec![
                            "ACTION=rolled_back".to_string(),
                            format!("FAILED_SLOT={}", failed_slot.as_str()),
                            format!("SLOT={}", fallback_slot.as_str()),
                            format!("BOOT_MODE={}", meta.boot_mode.as_str()),
                            format!("ROOTFS_DIR={}", meta.rootfs_dir),
                            format!("OS_ID={os_id}"),
                            format!("OS_VERSION={os_ver}"),
                            format!("ROOTFS_TAR_SHA256={rf_tar_sha}"),
                            format!("OS_LABEL={label}"),
                        ];
                        if meta.boot_mode == SlotBootMode::Kexec {
                            lines.push(format!("KERNEL={k}"));
                            lines.push(format!("DTB={d}"));
                            lines.push(format!("INITRAMFS={ir}"));
                            lines.push(format!("CMDLINE={cl}"));
                        }
                        lines.join("\n")
                    }
                }
            };
            Ok(CmdResult::ok(out))
        }
        other => Err(format!(
            "unknown boot-state action '{other}' (expected show, select, settle, or set-default)"
        )),
    }
}

fn parse_mzb1_action_flag(raw: &str) -> Result<Mzb1NextAction, String> {
    match raw.trim() {
        "none" => Ok(Mzb1NextAction::None),
        "boot-menu" | "menu" => Ok(Mzb1NextAction::BootMenu),
        "boot-stock" => Ok(Mzb1NextAction::BootStock),
        "boot-custom-once" => Ok(Mzb1NextAction::BootCustomOnce),
        "install-complete" => Ok(Mzb1NextAction::InstallComplete),
        other => Err(format!(
            "invalid --action '{other}' (expected none, boot-menu, boot-stock, boot-custom-once, or install-complete)"
        )),
    }
}

fn mzb1_action_str(a: Mzb1NextAction) -> &'static str {
    match a {
        Mzb1NextAction::None => "none",
        Mzb1NextAction::BootMenu => "boot-menu",
        Mzb1NextAction::BootStock => "boot-stock",
        Mzb1NextAction::BootCustomOnce => "boot-custom-once",
        Mzb1NextAction::InstallComplete => "install-complete",
    }
}

fn format_mzb1_output(status: &str, arb: &Mzb1Arbitration, json: bool) -> String {
    let b = &arb.block;
    let pending_str = match b.pending_slot {
        Some(s) => s.as_str(),
        None => "none",
    };
    let pending_json = match b.pending_slot {
        Some(s) => format!("\"{}\"", s.as_str()),
        None => "null".to_string(),
    };
    let action_s = mzb1_action_str(b.next_action);
    if json {
        format!(
            "{{\n\
             \x20 \"status\": \"{status}\",\n\
             \x20 \"seq\": {},\n\
             \x20 \"active_sector\": {},\n\
             \x20 \"next_write_sector\": {},\n\
             \x20 \"copy_a_valid\": {},\n\
             \x20 \"copy_b_valid\": {},\n\
             \x20 \"active_slot\": \"{}\",\n\
             \x20 \"pending_slot\": {pending_json},\n\
             \x20 \"default_os\": \"{}\",\n\
             \x20 \"next_action\": \"{action_s}\",\n\
             \x20 \"boot_attempts\": {},\n\
             \x20 \"max_attempts\": {},\n\
             \x20 \"stage2_part_num\": {},\n\
             \x20 \"os_part_num\": {},\n\
             \x20 \"p3_start_lba\": {},\n\
             \x20 \"p3_sectors\": {},\n\
             \x20 \"p4_start_lba\": {},\n\
             \x20 \"p4_sectors\": {},\n\
             \x20 \"last_stage1_rc\": {}\n\
             }}",
            b.seq,
            arb.active_sector,
            arb.next_write_sector,
            arb.copy_a_valid,
            arb.copy_b_valid,
            b.active_slot.as_str(),
            b.default_os.as_str(),
            b.boot_attempts,
            b.max_attempts,
            b.stage2_part_num,
            b.os_part_num,
            b.p3_start_lba,
            b.p3_sectors,
            b.p4_start_lba,
            b.p4_sectors,
            b.last_stage1_rc,
        )
    } else {
        format!(
            "STATUS={status}\n\
             SEQ={}\n\
             ACTIVE_SECTOR={}\n\
             ACTIVE_SLOT={}\n\
             PENDING_SLOT={pending_str}\n\
             DEFAULT_OS={}\n\
             NEXT_ACTION={action_s}\n\
             BOOT_ATTEMPTS={}\n\
             MAX_ATTEMPTS={}\n\
             STAGE2_PART={}\n\
             OS_PART={}\n\
             P3_START_LBA={}\n\
             P3_SECTORS={}\n\
             P4_START_LBA={}\n\
             P4_SECTORS={}\n\
             LAST_STAGE1_RC={}",
            b.seq,
            arb.active_sector,
            b.active_slot.as_str(),
            b.default_os.as_str(),
            b.boot_attempts,
            b.max_attempts,
            b.stage2_part_num,
            b.os_part_num,
            b.p3_start_lba,
            b.p3_sectors,
            b.p4_start_lba,
            b.p4_sectors,
            b.last_stage1_rc,
        )
    }
}

fn run_mzb1(args: &[String]) -> Result<CmdResult, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    let sub = args[0].as_str();
    let mut boot1_path = PathBuf::from(DEFAULT_BOOT1_DEV);
    let mut allow_regular = false;
    let mut action_opt: Option<Mzb1NextAction> = None;
    let mut dry_run = false;
    let mut json = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--boot1" => {
                boot1_path = PathBuf::from(require_str("--boot1", args.get(i + 1))?);
                i += 2;
            }
            "--allow-regular-file" => {
                allow_regular = true;
                i += 1;
            }
            "--action" => {
                let raw = require_str("--action", args.get(i + 1))?;
                action_opt = Some(parse_mzb1_action_flag(raw)?);
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "-h" | "--help" => {
                print_usage();
                return Ok(CmdResult::ok(String::new()));
            }
            other => return Err(format!("unknown flag '{other}' for mzb1 {sub}")),
        }
    }

    match sub {
        "read" => {
            let arb = read_mzb1_from_boot1(&boot1_path, allow_regular)?.ok_or_else(|| {
                format!(
                    "no valid MZB1 control block found on {}",
                    boot1_path.display()
                )
            })?;
            Ok(CmdResult::ok(format_mzb1_output(
                "MZB1_READ_OK",
                &arb,
                json,
            )))
        }
        "settle" => {
            if dry_run {
                let mut arb =
                    read_mzb1_from_boot1(&boot1_path, allow_regular)?.ok_or_else(|| {
                        format!(
                            "no valid MZB1 control block found on {}",
                            boot1_path.display()
                        )
                    })?;
                arb.block = arb.block.mark_boot_settled().map_err(|e| e.to_string())?;
                return Ok(CmdResult::ok(format_mzb1_output(
                    "MZB1_SETTLE_DRY_RUN",
                    &arb,
                    json,
                )));
            }
            // Steady-state fast-path: if MZB1 is already settled AND both redundant boot1
            // sectors are intact (no torn sibling to heal), skip the redundant ~160 ms
            // mmcblk0boot1 flash write and force_ro unlock completely.
            let current = read_mzb1_from_boot1(&boot1_path, allow_regular)?.ok_or_else(|| {
                format!(
                    "no valid MZB1 control block found on {}",
                    boot1_path.display()
                )
            })?;
            if current.block.is_settled() && !current.has_torn_sibling() {
                return Ok(CmdResult::ok(format_mzb1_output(
                    "MZB1_SETTLED_OK",
                    &current,
                    json,
                )));
            }
            let arb = update_mzb1_atomic_on_boot1(&boot1_path, allow_regular, |cur| {
                cur.mark_boot_settled().map_err(|e| e.to_string())
            })?;
            sync_filesystems();
            Ok(CmdResult::ok(format_mzb1_output(
                "MZB1_SETTLED_OK",
                &arb,
                json,
            )))
        }
        "set-next-action" => {
            let target_action = action_opt.ok_or_else(|| {
                "mzb1 set-next-action requires --action <none|boot-menu|boot-stock|boot-custom-once|install-complete>"
                    .to_string()
            })?;
            if dry_run {
                let mut arb =
                    read_mzb1_from_boot1(&boot1_path, allow_regular)?.ok_or_else(|| {
                        format!(
                            "no valid MZB1 control block found on {}",
                            boot1_path.display()
                        )
                    })?;
                arb.block.next_action = target_action;
                arb.block.last_stage1_rc = 0;
                return Ok(CmdResult::ok(format_mzb1_output(
                    "MZB1_ACTION_DRY_RUN",
                    &arb,
                    json,
                )));
            }
            let arb = update_mzb1_atomic_on_boot1(&boot1_path, allow_regular, |cur| {
                let mut next = cur.clone();
                next.next_action = target_action;
                next.last_stage1_rc = 0;
                Ok(next)
            })?;
            sync_filesystems();
            Ok(CmdResult::ok(format_mzb1_output(
                "MZB1_NEXT_ACTION_OK",
                &arb,
                json,
            )))
        }
        other => Err(format!(
            "unknown mzb1 subcommand '{other}' (expected read, settle, or set-next-action)"
        )),
    }
}

fn run(args: &[String]) -> Result<CmdResult, String> {
    if args.len() < 2 {
        print_usage();
        return Ok(CmdResult::ok(String::new()));
    }
    match args[1].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(CmdResult::ok(String::new()))
        }
        "plan" | "verify-revert" => run_plan_or_revert(&args[1], &args[2..]),
        "verify-bundle" => run_verify_bundle(&args[2..]),
        "boot-state" => run_boot_state(&args[2..]),
        "mzb1" => run_mzb1(&args[2..]),
        "menu" => run_menu(&args[2..]),
        "usb-prompt" => run_usb_prompt(&args[2..]),
        "preflight" => run_preflight(&args[2..]),
        "live-usb-boot" => run_live_usb_boot(&args[2..]),
        "reboot-stock" => run_reboot_stock(&args[2..]),
        other => Err(format!(
            "unknown subcommand '{other}' (expected preflight, plan, verify-revert, verify-bundle, boot-state, mzb1, menu, usb-prompt, live-usb-boot, or reboot-stock)"
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    match run(&args) {
        Ok(res) => {
            if !res.output.is_empty() {
                println!("{}", res.output);
            }
            res.code
        }
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_kexec::fdt::FDT_MAGIC;
    use mzd_boot_kexec::sha256::Sha256;
    use mzd_boot_kexec::toob::TOOB_MAGIC;
    use mzd_boot_kexec::zimage::ARM_ZIMAGE_MAGIC_LE;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    fn mktemp(tag: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("mzd-boot-cli-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_dtb() -> Vec<u8> {
        let strings = b"bootargs\0";
        let mut st = Vec::new();
        st.extend_from_slice(&1u32.to_be_bytes());
        st.extend_from_slice(&[0u8; 4]);
        st.extend_from_slice(&1u32.to_be_bytes());
        st.extend_from_slice(b"chosen\0\0");
        let ba = b"console=ttymxc1,115200\0";
        st.extend_from_slice(&3u32.to_be_bytes());
        st.extend_from_slice(&(ba.len() as u32).to_be_bytes());
        st.extend_from_slice(&0u32.to_be_bytes());
        st.extend_from_slice(ba);
        st.resize(st.len() + (4 - (ba.len() % 4)) % 4, 0);
        st.extend_from_slice(&2u32.to_be_bytes());
        st.extend_from_slice(&2u32.to_be_bytes());
        st.extend_from_slice(&9u32.to_be_bytes());
        let off_rsv = 48usize;
        let off_struct = off_rsv + 16;
        let off_strings = off_struct + st.len();
        let totalsize = (off_strings + strings.len() + 3) & !3;
        let mut out = Vec::with_capacity(totalsize);
        out.extend_from_slice(&FDT_MAGIC);
        out.extend_from_slice(&(totalsize as u32).to_be_bytes());
        out.extend_from_slice(&(off_struct as u32).to_be_bytes());
        out.extend_from_slice(&(off_strings as u32).to_be_bytes());
        out.extend_from_slice(&(off_rsv as u32).to_be_bytes());
        out.extend_from_slice(&17u32.to_be_bytes());
        out.extend_from_slice(&16u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_be_bytes());
        out.extend_from_slice(&(st.len() as u32).to_be_bytes());
        out.resize(off_rsv, 0);
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&st);
        out.extend_from_slice(strings);
        out.resize(totalsize, 0);
        out
    }

    #[test]
    fn cli_plan_succeeds_for_na_4a_eu_and_json() {
        for region in ["na", "4a", "eu"] {
            let res = run(&s(&["mzd-boot", "plan", "--region", region])).expect("plan ok");
            assert!(res.output.contains("DRY-RUN PLAN"));
            assert!(res.output.contains("BIT-IDENTICAL"));

            let jres =
                run(&s(&["mzd-boot", "plan", "--region", region, "--json"])).expect("json ok");
            assert!(jres.output.contains("\"mode\": \"dry_run\""));
            assert!(jres.output.contains("\"untouched\": true"));
        }
    }

    #[test]
    fn cli_verify_revert_succeeds_and_overflow_fails_closed() {
        let res = run(&s(&["mzd-boot", "verify-revert", "--region", "eu"])).expect("revert ok");
        assert!(res.output.contains("REVERT_VERIFY_OK"));

        let err = run(&s(&["mzd-boot", "plan", "--used-mib", "2800"]))
            .err()
            .unwrap();
        assert!(err.contains("insufficient eMMC slack"));
    }

    #[test]
    fn cli_live_usb_dry_run_and_reverse_exit_13() {
        let dir = mktemp("liveusb");
        fs::create_dir_all(dir.join("boot")).unwrap();
        let mut z = vec![0x42u8; 4096];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        let zlen = z.len() as u32;
        z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
        let d = minimal_dtb();
        let k_sha = Sha256::hash_bytes(&z);
        let d_sha = Sha256::hash_bytes(&d);
        fs::write(dir.join("boot/zImage"), &z).unwrap();
        fs::write(dir.join("boot/cmu.dtb"), &d).unwrap();
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Greenlight Dev\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n\
                 [safety]\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
            ),
        )
        .unwrap();
        let cmdline = dir.join("cmdline");
        fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
        let rev = dir.join("rev");
        fs::write(&rev, "0\n").unwrap();

        let res = run(&s(&[
            "mzd-boot",
            "live-usb-boot",
            "--usb-dir",
            dir.to_str().unwrap(),
            "--cmdline-file",
            cmdline.to_str().unwrap(),
            "--reverse-gpio",
            rev.to_str().unwrap(),
            "--reverse-active-high",
            "--no-evdev",
            "--dry-run",
            "--json",
        ]))
        .expect("dry-run ok");
        assert_eq!(res.code, ExitCode::SUCCESS);
        assert!(res.output.contains("LIVE_USB_DRY_RUN_OK"));

        // Reverse = 1 (active-HIGH) => exit code 13!
        fs::write(&rev, "1\n").unwrap();
        let rev_res = run(&s(&[
            "mzd-boot",
            "live-usb-boot",
            "--usb-dir",
            dir.to_str().unwrap(),
            "--cmdline-file",
            cmdline.to_str().unwrap(),
            "--reverse-gpio",
            rev.to_str().unwrap(),
            "--reverse-active-high",
            "--no-evdev",
            "--dry-run",
        ]))
        .expect("reverse defer ok");
        assert_eq!(rev_res.code, ExitCode::from(EXIT_DEFERRED_ON_REVERSE));
        assert!(rev_res.output.contains("LIVE_USB_DEFERRED_ON_REVERSE"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_reboot_stock_dry_run_and_preflight_fail_closed() {
        let dir = mktemp("stock");
        let mut toob = vec![0u8; 2 * TOOB_SECTOR_SIZE];
        toob[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
        toob[4..8].copy_from_slice(&1u32.to_le_bytes());
        let mut z = vec![0u8; 64];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        toob[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
        toob[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
        toob[0x48..0x4c].copy_from_slice(&64u32.to_le_bytes());
        toob[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
        toob[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());
        toob[512..512 + 64].copy_from_slice(&z);
        let toob_path = dir.join("ffx00-stock.bin");
        fs::write(&toob_path, &toob).unwrap();

        let res = run(&s(&[
            "mzd-boot",
            "reboot-stock",
            "--stock-toob",
            toob_path.to_str().unwrap(),
            "--dry-run",
        ]))
        .expect("reboot-stock dry-run ok");
        assert!(res.output.contains("REBOOT_STOCK_DRY_RUN_OK"));

        // Unrecognized SPI-NOR dumps must fail closed!
        let m0 = dir.join("m0");
        let m2 = dir.join("m2");
        let m3 = dir.join("m3");
        fs::write(&m0, [0xAAu8; 1024]).unwrap();
        fs::write(&m2, [0xBBu8; 1024]).unwrap();
        fs::write(&m3, [0xCCu8; 1024]).unwrap();
        let err = run(&s(&[
            "mzd-boot",
            "preflight",
            "--mtd0",
            m0.to_str().unwrap(),
            "--mtd2",
            m2.to_str().unwrap(),
            "--mtd3",
            m3.to_str().unwrap(),
        ]))
        .err()
        .unwrap();
        assert!(err.contains("unrecognized SPI-NOR hash"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_verify_bundle_valid_optional_initramfs_and_fail_closed_tamper() {
        let dir = mktemp("verify-bundle");
        fs::create_dir_all(dir.join("boot")).unwrap();

        let mut z = vec![0x5Au8; 4096];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        let zlen = z.len() as u32;
        z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
        let d = minimal_dtb();
        let initrd = b"070701minimal-custom-os-initramfsTRAILER!!!\0";

        let k_sha = Sha256::hash_bytes(&z);
        let d_sha = Sha256::hash_bytes(&d);
        let i_sha = Sha256::hash_bytes(initrd);
        fs::write(dir.join("boot/zImage"), &z).unwrap();
        fs::write(dir.join("boot/cmu.dtb"), &d).unwrap();
        fs::write(dir.join("boot/initramfs.cpio"), initrd).unwrap();

        // 1. OS-agnostic bundle WITH initramfs passes human + JSON
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Custom Minimal Linux\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\ninitramfs = \"boot/initramfs.cpio\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\ninitramfs = \"{i_sha}\"\n\
                 [safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
            ),
        )
        .unwrap();

        let res = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
        ]))
        .expect("verify-bundle human ok");
        assert!(res.output.contains("BUNDLE_VERIFY_OK"));
        assert!(res.output.contains("Custom Minimal Linux"));
        assert!(res.output.contains("boot/initramfs.cpio"));

        let jres = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
            "--json",
        ]))
        .expect("verify-bundle json ok");
        assert!(jres.output.contains("\"status\": \"BUNDLE_VERIFY_OK\""));
        assert!(jres.output.contains(&format!("\"sha256\": \"{i_sha}\"")));

        // 2. Kernel-only bundle (omitted initramfs) passes cleanly
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Kernel-Only OS\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let k_only = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
            "--json",
        ]))
        .expect("kernel-only verify-bundle ok");
        assert!(k_only.output.contains("\"initramfs\": null"));

        // 2b. Optional kexec_module is SHA-256 verified when present and rejected on tamper/unpaired
        let kmod = b"\x7fELFmock-kexec-module";
        let km_sha = Sha256::hash_bytes(kmod);
        fs::write(dir.join("boot/oc_kexec_jump.ko"), kmod).unwrap();
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Carrier Bundle\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kexec_module = \"boot/oc_kexec_jump.ko\"\nkernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkexec_module = \"{km_sha}\"\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let km_ok = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
            "--json",
        ]))
        .expect("kexec_module verify-bundle ok");
        assert!(km_ok.output.contains(&format!("\"sha256\": \"{km_sha}\"")));

        fs::write(dir.join("boot/oc_kexec_jump.ko"), b"\x7fELFtampered").unwrap();
        let km_err = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
        ]))
        .err()
        .expect("tampered kexec_module must fail");
        assert!(km_err.contains("kexec_module SHA-256 mismatch"));

        // Unpaired kexec_module (missing [sha256].kexec_module) fails closed
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Unpaired Module\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kexec_module = \"boot/oc_kexec_jump.ko\"\nkernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let km_unpaired = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
        ]))
        .err()
        .expect("unpaired kexec_module must fail");
        assert!(km_unpaired.contains("kexec_module"));

        // 3. Tampered kernel fails closed on SHA-256 mismatch
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Kernel-Only OS\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let mut bad_z = z.clone();
        bad_z[128] ^= 0xFF;
        fs::write(dir.join("boot/zImage"), &bad_z).unwrap();
        let err = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
        ]))
        .err()
        .expect("tampered kernel must fail");
        assert!(err.contains("SHA-256 mismatch"));

        // 4. Bad ARM zImage magic (even with matching SHA-256!) fails closed
        let mut bad_magic = vec![0x00u8; 4096];
        bad_magic[0] = 0xAA;
        let bad_m_sha = Sha256::hash_bytes(&bad_magic);
        fs::write(dir.join("boot/zImage"), &bad_magic).unwrap();
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Bad Magic\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{bad_m_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let err_magic = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
        ]))
        .err()
        .expect("bad zImage magic must fail");
        assert!(err_magic.contains("zImage"));

        // 5. Symlinked payload rejected fail-closed
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::write(dir.join("real-zImage"), &z).unwrap();
            fs::remove_file(dir.join("boot/zImage")).unwrap();
            symlink(dir.join("real-zImage"), dir.join("boot/zImage")).unwrap();
            fs::write(
                dir.join("cmu-boot.toml"),
                format!(
                    "schema = 1\nname = \"Symlink Test\"\nboard = \"mazda-gen1-imx6q\"\n\
                     kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                     [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
                ),
            )
            .unwrap();
            let err_sym = run(&s(&[
                "mzd-boot",
                "verify-bundle",
                "--boot-dir",
                dir.to_str().unwrap(),
            ]))
            .err()
            .expect("symlinked kernel must fail");
            assert!(err_sym.contains("symlink"));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_menu_dump_png_all_screens_and_usb_prompt_contract() {
        let dir = mktemp("menu-cli");
        fs::create_dir_all(dir.join("boot")).unwrap();
        let mut z = vec![0x00u8; 4096];
        z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        let zlen = z.len() as u32;
        z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
        let dtb = minimal_dtb();
        let k_sha = Sha256::hash_bytes(&z);
        let d_sha = Sha256::hash_bytes(&dtb);
        fs::write(dir.join("boot/zImage"), &z).unwrap();
        fs::write(dir.join("boot/cmu.dtb"), &dtb).unwrap();
        // Omit `name` intentionally to verify optional `name` -> "<unnamed>" fallback!
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();

        let vb = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
            "--json",
        ]))
        .expect("verify-bundle with omitted name");
        assert!(vb.output.contains("\"name\": \"<unnamed>\""));
        assert!(vb.output.contains("\"version\": null"));
        assert!(vb.output.contains("\"display_name\": \"<unnamed>\""));

        // Verify optional `name` + `version` formatting (`<Name> <Version>`)
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\n\
                 kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
                 [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
            ),
        )
        .unwrap();
        let vb2 = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--boot-dir",
            dir.to_str().unwrap(),
            "--json",
        ]))
        .expect("verify-bundle with name + version");
        assert!(vb2.output.contains("\"name\": \"Greenlight\""));
        assert!(vb2.output.contains("\"version\": \"0.5.0\""));
        assert!(vb2
            .output
            .contains("\"display_name\": \"Greenlight 0.5.0\""));

        for screen in [
            "main",
            "recovery",
            "usb",
            "confirm-uninstall",
            "confirm-install",
            "popup",
            "first-install",
            "installing",
            "uninstalling",
        ] {
            let png = dir.join(format!("{screen}.png"));
            let res = run(&s(&[
                "mzd-boot",
                "menu",
                "--dump-png",
                png.to_str().unwrap(),
                "--screen",
                screen,
                "--installed-name",
                "Greenlight",
                "--usb-name",
                "MyOS",
            ]))
            .expect("dump-png");
            assert_eq!(res.code, ExitCode::SUCCESS);
            let raw = fs::read(&png).unwrap();
            assert!(raw.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
            // Verify 800x480 IHDR dimensions
            assert_eq!(&raw[16..20], &800u32.to_be_bytes());
            assert_eq!(&raw[20..24], &480u32.to_be_bytes());
        }

        // usb-prompt --dump-png verifies bundle + writes valid 800x480 PNG
        let pop_png = dir.join("usb-prompt.png");
        let pop_res = run(&s(&[
            "mzd-boot",
            "usb-prompt",
            "--bundle-dir",
            dir.to_str().unwrap(),
            "--dump-png",
            pop_png.to_str().unwrap(),
            "--installed-name",
            "Greenlight",
            "--allow-install",
        ]))
        .expect("usb-prompt dump-png");
        assert_eq!(pop_res.code, ExitCode::SUCCESS);
        assert!(fs::read(&pop_png).unwrap().len() > 1000);

        // usb-prompt without --stdin-keys --no-hw-io fails closed
        assert!(run(&s(&[
            "mzd-boot",
            "usb-prompt",
            "--bundle-dir",
            dir.to_str().unwrap(),
        ]))
        .is_err());

        // stage_spliced_install_kernel splices plain zImage + DTB cleanly with exact SHA-256
        // and rejects TOCTOU hash changes fail-closed!
        let usb_info = UsbBundleInfo {
            bundle_dir: dir.clone(),
            id: None,
            name: "Greenlight".to_string(),
            version: Some("0.5.0".to_string()),
            kernel_path: dir.join("boot/zImage"),
            kernel_sha256: k_sha.to_string(),
            dtb_path: dir.join("boot/cmu.dtb"),
            dtb_sha256: d_sha.to_string(),
            initramfs_path: None,
            initramfs_sha256: None,
            mzd_boot_initramfs_path: None,
            mzd_boot_initramfs_sha256: None,
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        };
        let stage_dir = dir.join("stage");
        let staged =
            stage_spliced_install_kernel(&usb_info, &stage_dir).expect("splice zImage+DTB");
        let spliced_bytes = fs::read(&staged.kernel_guard.0).unwrap();
        assert_eq!(spliced_bytes.len(), z.len() + dtb.len());
        assert_eq!(&spliced_bytes[..z.len()], z.as_slice());
        assert_eq!(&spliced_bytes[z.len()..], dtb.as_slice());
        assert_eq!(
            staged.kernel_sha256,
            Sha256::hash_bytes(&spliced_bytes).to_string()
        );
        let staged_path_copy = staged.kernel_guard.0.clone();
        drop(staged);
        assert!(!staged_path_copy.exists());

        // TOCTOU mismatch: expected kernel hash differs from on-disk bundle -> fail closed!
        let mut stale_usb = usb_info;
        stale_usb.kernel_sha256 = "00".repeat(32);
        assert!(stage_spliced_install_kernel(&stale_usb, &stage_dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_boot_state_select_rollback_settle_and_favorites_default() {
        use mzd_boot_layout::boot_state::{BootState, SlotId, SlotMetadata};

        let dir = mktemp("boot-state-cli");
        let st_path = dir.join("boot-state.toml");
        let mut st = BootState::new_empty();
        let mut meta_a = SlotMetadata::empty(SlotId::A);
        meta_a.os_name = "Greenlight".to_string();
        meta_a.os_version = Some("0.4.0".to_string());
        st.commit_slot_install(SlotId::A, meta_a, None).unwrap();
        save_boot_state_atomic(&st_path, &st).unwrap();

        // 1. `show --json` reports Slot A, default=custom, label="Greenlight 0.4.0"
        let mut st_a_id = load_boot_state(&st_path).unwrap();
        st_a_id.slot_a.os_id = Some("greenlight".to_string());
        st_a_id.slot_a.rootfs_tar_sha256 = Some("c".repeat(64));
        save_boot_state_atomic(&st_path, &st_a_id).unwrap();
        let show1 = run(&s(&[
            "mzd-boot",
            "boot-state",
            "show",
            "--state",
            st_path.to_str().unwrap(),
            "--json",
        ]))
        .expect("show");
        assert!(show1.output.contains("\"active_slot\": \"a\""));
        assert!(show1.output.contains("\"default_os\": \"custom\""));
        assert!(show1.output.contains("\"os_label\": \"Greenlight 0.4.0\""));

        // 2. Toggle `★` Favorites default to stock, verify `select` returns stock_default
        //    AND `select --force-custom` overrides stock_default (user picked Boot <OS> in menu)
        let def_stock = run(&s(&[
            "mzd-boot",
            "boot-state",
            "set-default",
            "--state",
            st_path.to_str().unwrap(),
            "--default",
            "stock",
        ]))
        .expect("set-default stock");
        assert!(def_stock.output.contains("default_os=stock"));

        let sel_stock = run(&s(&[
            "mzd-boot",
            "boot-state",
            "select",
            "--state",
            st_path.to_str().unwrap(),
        ]))
        .expect("select stock");
        assert_eq!(sel_stock.output, "ACTION=stock_default");

        let sel_forced = run(&s(&[
            "mzd-boot",
            "boot-state",
            "select",
            "--state",
            st_path.to_str().unwrap(),
            "--force-custom",
        ]))
        .expect("select --force-custom");
        assert!(sel_forced.output.contains("ACTION=boot_slot"));
        assert!(sel_forced.output.contains("SLOT=a"));
        assert!(sel_forced.output.contains("BOOT_MODE=switch_root"));
        assert!(sel_forced.output.contains("OS_ID=greenlight"));
        assert!(sel_forced.output.contains("OS_VERSION=0.4.0"));
        assert!(sel_forced
            .output
            .contains(&format!("ROOTFS_TAR_SHA256={}", "c".repeat(64))));
        assert!(sel_forced.output.contains("OS_LABEL=Greenlight 0.4.0"));

        // Verify `--json` boot-state select also emits os_id, os_version, rootfs_tar_sha256
        let sel_json = run(&s(&[
            "mzd-boot",
            "boot-state",
            "select",
            "--state",
            st_path.to_str().unwrap(),
            "--force-custom",
            "--dry-run",
            "--json",
        ]))
        .expect("select --json");
        assert!(sel_json.output.contains("\"os_id\": \"greenlight\""));
        assert!(sel_json.output.contains("\"os_version\": \"0.4.0\""));
        assert!(sel_json
            .output
            .contains(&format!("\"rootfs_tar_sha256\": \"{}\"", "c".repeat(64))));

        // 3. Stage Slot B (kexec OS) -> pending_slot=b & default_os automatically reset to custom!
        let mut st2 = load_boot_state(&st_path).unwrap();
        let mut meta_b = SlotMetadata::empty(SlotId::B);
        meta_b.os_name = "MyOS".to_string();
        meta_b.os_version = Some("1.2.0".to_string());
        meta_b.boot_mode = SlotBootMode::Kexec;
        meta_b.kernel_relpath = Some("boot/zImage".to_string());
        meta_b.dtb_relpath = Some("boot/imx6q-mazda-cmu.dtb".to_string());
        st2.commit_slot_install(SlotId::B, meta_b, None).unwrap();
        assert_eq!(st2.default_os, DefaultOs::Custom);
        save_boot_state_atomic(&st_path, &st2).unwrap();

        // 3 failed boots of pending Slot B -> 4th select automatically rolls back to Slot A!
        for attempt in 1..=3 {
            let sel = run(&s(&[
                "mzd-boot",
                "boot-state",
                "select",
                "--state",
                st_path.to_str().unwrap(),
            ]))
            .expect("select pending b");
            assert!(sel.output.contains("ACTION=boot_slot"));
            assert!(sel.output.contains("SLOT=b"));
            assert!(sel.output.contains("BOOT_MODE=kexec"));
            assert!(sel.output.contains(&format!("ATTEMPT={attempt}")));
        }
        let rb = run(&s(&[
            "mzd-boot",
            "boot-state",
            "select",
            "--state",
            st_path.to_str().unwrap(),
        ]))
        .expect("auto rollback to a");
        assert!(rb.output.contains("ACTION=rolled_back"));
        assert!(rb.output.contains("FAILED_SLOT=b"));
        assert!(rb.output.contains("SLOT=a"));
        assert!(rb.output.contains("BOOT_MODE=switch_root"));
        assert!(rb.output.contains("OS_ID=greenlight"));
        assert!(rb.output.contains("OS_VERSION=0.4.0"));
        assert!(rb
            .output
            .contains(&format!("ROOTFS_TAR_SHA256={}", "c".repeat(64))));

        // P1-1: Post-A/B-swap Complete screen action resolution dispatches Restart & Preempted!
        assert_eq!(
            resolve_post_swap_complete_step(&MenuAction::Restart),
            PostSwapCompleteStep::Restart
        );
        assert_eq!(
            resolve_post_swap_complete_step(&MenuAction::Preempted),
            PostSwapCompleteStep::Preempted
        );
        assert_eq!(
            resolve_post_swap_complete_step(&MenuAction::Dismiss),
            PostSwapCompleteStep::ReturnSwapOk
        );

        // 4. `settle` resets boot_attempts to 0 cleanly
        let settled = run(&s(&[
            "mzd-boot",
            "boot-state",
            "settle",
            "--state",
            st_path.to_str().unwrap(),
        ]))
        .expect("settle");
        assert!(settled.output.contains("BOOT_STATE_SETTLED: active_slot=a"));
        let after = load_boot_state(&st_path).unwrap();
        assert_eq!(after.boot_attempts, 0);
        assert_eq!(after.pending_slot, None);

        // 5. `menu --dump-png` with `--boot-state` + `--scratch-ready usb` loads label & default
        let png = dir.join("from-state.png");
        let png_res = run(&s(&[
            "mzd-boot",
            "menu",
            "--boot-state",
            st_path.to_str().unwrap(),
            "--scratch-ready",
            "usb",
            "--dump-png",
            png.to_str().unwrap(),
            "--screen",
            "confirm-uninstall",
        ]))
        .expect("menu dump-png from boot-state");
        assert_eq!(png_res.code, ExitCode::SUCCESS);
        assert!(fs::read(&png).unwrap().len() > 1000);

        // 6. `menu --dump-png` unified Confirm Install (different mzd-boot & first-time install)
        let png_diff = dir.join("confirm-install-diff.png");
        let diff_res = run(&s(&[
            "mzd-boot",
            "menu",
            "--boot-state",
            st_path.to_str().unwrap(),
            "--usb-name",
            "MyOS",
            "--usb-version",
            "1.0",
            "--installed-boot-sha256",
            &"a".repeat(64),
            "--usb-boot-sha256",
            &"b".repeat(64),
            "--usb-boot-version",
            "0.5.0",
            "--dump-png",
            png_diff.to_str().unwrap(),
            "--screen",
            "confirm-install",
            "--focus",
            "1",
        ]))
        .expect("menu dump-png confirm-install diff");
        assert_eq!(diff_res.code, ExitCode::SUCCESS);
        let diff_bytes = fs::read(&png_diff).unwrap();
        assert!(diff_bytes.len() > 1000);

        let png_first = dir.join("confirm-install-first.png");
        let first_res = run(&s(&[
            "mzd-boot",
            "menu",
            "--first-install",
            "--usb-name",
            "Greenlight",
            "--usb-version",
            "0.5.0",
            "--dump-png",
            png_first.to_str().unwrap(),
            "--screen",
            "confirm-install",
        ]))
        .expect("menu dump-png confirm-install first");
        assert_eq!(first_res.code, ExitCode::SUCCESS);
        let first_bytes = fs::read(&png_first).unwrap();
        assert!(first_bytes.len() > 1000);
        assert_ne!(diff_bytes, first_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn p1_5_uninstall_carrier_args_route_path_a_vs_legacy_split_toob() {
        let stock = Path::new("/run/mzd-boot/ffx00-stock.bin");
        let a2 = Path::new("/bin/option-a2-ffx00");
        let scratch = Path::new("/dev/sda1");

        // Path A (`mmcblk0p3` present) -> `path-a-uninstall` + `--scratch-dev`
        let pa = build_uninstall_carrier_args(true, stock, a2, "Greenlight 0.5.0", Some(scratch));
        assert!(pa
            .windows(2)
            .any(|w| w == ["--flash-helper-action", "path-a-uninstall"]));
        assert!(pa.windows(2).any(|w| w == ["--scratch-dev", "/dev/sda1"]));
        assert!(!pa.iter().any(|a| a == "--restore-erased-fill"));

        // Legacy Split-TOOB (`mmcblk0p3` absent) -> `uninstall --restore-erased-fill --scrub-boot1`
        let leg = build_uninstall_carrier_args(false, stock, a2, "Greenlight 0.4.0", None);
        assert!(leg
            .windows(2)
            .any(|w| w == ["--flash-helper-action", "uninstall"]));
        assert!(leg.iter().any(|a| a == "--restore-erased-fill"));
        assert!(leg.iter().any(|a| a == "--scrub-boot1"));
    }

    #[test]
    fn p1_2_and_p1_4_install_usb_dispatch_and_direct_ibc_cmdline() {
        // P1-2 Trap B: internal /dev/ffx00 cmdline ALWAYS carries direct_ibc=1 and strips live flags
        assert_eq!(ensure_internal_fastboot_cmdline(None), "mzd.direct_ibc=1");
        assert_eq!(
            ensure_internal_fastboot_cmdline(Some(
                "console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.stock_pid1=1"
            )),
            "console=ttymxc1,115200 mzd.direct_ibc=1"
        );
        assert_eq!(
            ensure_internal_fastboot_cmdline(Some("greenlight.direct_ibc=1 mzd.bench=1")),
            "greenlight.direct_ibc=1 mzd.bench=1"
        );

        // P1-4: Existing Path A mmcblk0p3 + USB rootfs -> PathASwap (auto-skip /dev/ffx00 when identical,
        // update via 3-step Stock-first ONLY when bundled mzd-boot SHA-256 differs!)
        let sha_a = compute_mzd_boot_payload_sha256_bytes(b"k", b"ir", "mzd.direct_ibc=1").to_hex();
        let sha_b =
            compute_mzd_boot_payload_sha256_bytes(b"k2", b"ir", "mzd.direct_ibc=1").to_hex();
        assert_eq!(
            plan_install_usb_dispatch(true, true, true, Some(&sha_a), Some(&sha_a)),
            InstallUsbDispatch::PathASwap {
                update_mzd_boot: false
            }
        );
        // Different bundled mzd-boot SHA-256 triggers 3-step Stock-first overwrite automatically.
        assert_eq!(
            plan_install_usb_dispatch(true, true, true, Some(&sha_a), Some(&sha_b)),
            InstallUsbDispatch::PathASwap {
                update_mzd_boot: true
            }
        );
        // First-time Path A install (p3 absent + rootfs + initramfs) -> PathAFirstInstallPid1
        assert_eq!(
            plan_install_usb_dispatch(false, true, true, None, Some(&sha_a)),
            InstallUsbDispatch::PathAFirstInstallPid1
        );
        // Legacy Split-TOOB without rootfs -> LegacySplitToobUpdate
        assert_eq!(
            plan_install_usb_dispatch(false, false, true, None, Some(&sha_a)),
            InstallUsbDispatch::LegacySplitToobUpdate
        );
    }

    #[test]
    fn detect_usb_rootfs_prefers_tar_and_reads_sha256sums_while_rejecting_symlinks() {
        let dir = std::env::temp_dir().join(format!("mzd-cli-rftar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("rootfs")).unwrap();
        let d_only = detect_usb_rootfs(&dir, None).expect("dir rootfs");
        assert_eq!(d_only.rel, "rootfs");
        assert!(!d_only.is_tar);
        assert!(d_only.expected_sha256.is_none());

        // Adding rootfs.tar + SHA256SUMS prefers FAT32-safe rootfs.tar and picks up its digest!
        let fake_sha = "a".repeat(64);
        let manifest_sha = "b".repeat(64);
        fs::write(dir.join("rootfs.tar"), b"USTAR-DATA").unwrap();
        fs::write(dir.join("SHA256SUMS"), format!("{fake_sha}  rootfs.tar\n")).unwrap();
        let t_pref = detect_usb_rootfs(&dir, None).expect("tar rootfs");
        assert_eq!(t_pref.rel, "rootfs.tar");
        assert!(t_pref.is_tar);
        assert_eq!(t_pref.expected_sha256.as_deref(), Some(fake_sha.as_str()));
        let t_manifest = detect_usb_rootfs(&dir, Some(&manifest_sha)).expect("tar manifest sha");
        assert_eq!(
            t_manifest.expected_sha256.as_deref(),
            Some(manifest_sha.as_str())
        );

        // Symlinked rootfs.tar MUST be ignored (falls back to real directory).
        fs::remove_file(dir.join("rootfs.tar")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", dir.join("rootfs.tar")).unwrap();
            let fb = detect_usb_rootfs(&dir, None).expect("dir fallback");
            assert_eq!(fb.rel, "rootfs");
            assert!(!fb.is_tar);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_spliced_install_kernel_prefers_mzd_boot_initramfs_and_p3_swap_opts_are_async() {
        // P2 swap speed invariant: RW mount/remount MUST use async (never `,sync`) while RO restore syncs.
        assert!(P3_SWAP_REMOUNT_RW_OPTS.contains("async"));
        assert!(!P3_SWAP_REMOUNT_RW_OPTS.contains(",sync"));
        assert!(P3_SWAP_MOUNT_RW_OPTS.contains("async"));
        assert!(!P3_SWAP_MOUNT_RW_OPTS.contains(",sync"));
        assert!(P3_SWAP_REMOUNT_RO_OPTS.contains("ro"));

        let dir = std::env::temp_dir().join(format!("mzd-cli-mb-ir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("boot")).unwrap();

        let mut z = vec![0x5au8; 4096];
        let z_len = z.len() as u32;
        z[0x24..0x28].copy_from_slice(&0x016f_2818u32.to_le_bytes());
        z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
        z[0x2c..0x30].copy_from_slice(&z_len.to_le_bytes());
        let dtb = {
            let mut b = vec![0u8; 64];
            b[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes());
            b[4..8].copy_from_slice(&64u32.to_be_bytes());
            b[8..12].copy_from_slice(&48u32.to_be_bytes());
            b[12..16].copy_from_slice(&60u32.to_be_bytes());
            b[16..20].copy_from_slice(&40u32.to_be_bytes());
            b[20..24].copy_from_slice(&17u32.to_be_bytes());
            b[24..28].copy_from_slice(&16u32.to_be_bytes());
            b[32..36].copy_from_slice(&4u32.to_be_bytes());
            b[36..40].copy_from_slice(&12u32.to_be_bytes());
            b[48..52].copy_from_slice(&1u32.to_be_bytes());
            b[52..56].copy_from_slice(&2u32.to_be_bytes());
            b[56..60].copy_from_slice(&9u32.to_be_bytes());
            b
        };
        let guest_ir = b"guest-live-usb-try-initramfs-large";
        let mb_ir = b"slim-mzd-boot-initramfs";

        fs::write(dir.join("boot/zImage"), &z).unwrap();
        fs::write(dir.join("boot/cmu.dtb"), &dtb).unwrap();
        fs::write(dir.join("boot/guest-initramfs.cpio.zst"), guest_ir).unwrap();
        fs::write(dir.join("boot/mzd-boot-initramfs.cpio.zst"), mb_ir).unwrap();

        let k_sha = Sha256::hash_bytes(&z).to_hex();
        let d_sha = Sha256::hash_bytes(&dtb).to_hex();
        let g_sha = Sha256::hash_bytes(guest_ir).to_hex();
        let mb_sha = Sha256::hash_bytes(mb_ir).to_hex();
        fs::write(
            dir.join("cmu-boot.toml"),
            format!(
                "schema = 1\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\nkernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\ninitramfs = \"boot/guest-initramfs.cpio.zst\"\nmzd_boot_initramfs = \"boot/mzd-boot-initramfs.cpio.zst\"\n\n[sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\ninitramfs = \"{g_sha}\"\nmzd_boot_initramfs = \"{mb_sha}\"\n"
            ),
        )
        .unwrap();

        let usb_info = UsbBundleInfo {
            bundle_dir: dir.clone(),
            id: None,
            name: "Greenlight".to_string(),
            version: Some("0.5.0".to_string()),
            kernel_path: dir.join("boot/zImage"),
            kernel_sha256: k_sha,
            dtb_path: dir.join("boot/cmu.dtb"),
            dtb_sha256: d_sha,
            initramfs_path: Some(dir.join("boot/guest-initramfs.cpio.zst")),
            initramfs_sha256: Some(g_sha),
            mzd_boot_initramfs_path: Some(dir.join("boot/mzd-boot-initramfs.cpio.zst")),
            mzd_boot_initramfs_sha256: Some(mb_sha.clone()),
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        };
        let stage_dir = dir.join("stage");
        let staged =
            stage_spliced_install_kernel(&usb_info, &stage_dir).expect("stage separate mb_ir");
        let (ir_path, ir_sha) = staged.initramfs.as_ref().expect("install initramfs");
        assert_eq!(ir_path, &dir.join("boot/mzd-boot-initramfs.cpio.zst"));
        assert_eq!(ir_sha, &mb_sha);

        // verify-bundle --json includes mzd_boot_initramfs object cleanly
        let verify_res = run_verify_bundle(&[
            "--boot-dir".to_string(),
            dir.to_string_lossy().into_owned(),
            "--json".to_string(),
        ])
        .expect("verify-bundle --json");
        assert!(verify_res.output.contains("\"mzd_boot_initramfs\""));
        assert!(verify_res
            .output
            .contains("boot/mzd-boot-initramfs.cpio.zst"));

        // TOCTOU mismatch on mzd_boot_initramfs MUST fail closed!
        let mut stale = usb_info;
        stale.mzd_boot_initramfs_sha256 = Some("ff".repeat(32));
        assert!(stage_spliced_install_kernel(&stale, &stage_dir).is_err());

        // `mzd_boot.confirm_install=1` is stripped from internal Fast-Boot cmdlines
        assert_eq!(
            ensure_internal_fastboot_cmdline(Some(
                "console=ttymxc1,115200 mzd_boot.confirm_install=1 mzd_boot.live_usb=1"
            )),
            "console=ttymxc1,115200 mzd.direct_ibc=1"
        );

        // `resolve_option_a2_for_usb` prefers on-board binary, falls back to USB non-symlink file
        let usb_a2 = dir.join("option-a2-ffx00");
        fs::write(&usb_a2, b"ELF").unwrap();
        let missing_default = dir.join("nonexistent-a2");
        assert_eq!(resolve_option_a2_for_usb(&missing_default, &dir), usb_a2);
        let onboard_a2 = dir.join("onboard-a2");
        fs::write(&onboard_a2, b"ELF").unwrap();
        assert_eq!(resolve_option_a2_for_usb(&onboard_a2, &dir), onboard_a2);

        // `--initial-screen` rejects invalid values fail-closed
        let bad_init = run(&s(&[
            "mzd-boot",
            "menu",
            "--initial-screen",
            "bogus-screen",
        ]));
        assert!(bad_init.is_err());

        // P1-1: USB `MZD_RECOVERY/stock-ffx00.bin` fallback is gated strictly to `mzd_boot.confirm_install=1`
        assert!(resolve_usb_stock_toob_fallback_dst(false, false).is_none());
        assert!(resolve_usb_stock_toob_fallback_dst(true, true).is_none());
        assert!(resolve_usb_stock_toob_fallback_dst(true, false).is_none());
        assert_eq!(
            resolve_usb_stock_toob_fallback_dst(false, true),
            Some(PathBuf::from(POST_SWITCH_ROOT_STOCK_TOOB_PATH))
        );

        // P1-2: `Cancel`/`Back` returns to Stock on Stock-origin `confirm_install=1` or first-time install,
        // and returns straight to installed Path A OS (`switch_root`) on running-OS `next-action`!
        assert!(should_cancel_exit_to_stock(true, false));
        assert!(should_cancel_exit_to_stock(true, true));
        assert!(should_cancel_exit_to_stock(false, true));
        assert!(!should_cancel_exit_to_stock(false, false));

        // Strictly opt-in `--bench-stdin` CLI parsing: default MUST be false!
        let default_menu = parse_menu_args(&[]).expect("default menu args");
        assert!(!default_menu.bench_stdin);
        assert_eq!(default_menu.initial_screen, InitialScreen::Menu);

        let bench_menu = parse_menu_args(&s(&[
            "--initial-screen",
            "confirm-install",
            "--bench-stdin",
        ]))
        .expect("bench menu args");
        assert!(bench_menu.bench_stdin);
        assert_eq!(bench_menu.initial_screen, InitialScreen::ConfirmInstall);

        assert!(parse_menu_args(&s(&["--bench-stdin=1"])).is_err());

        // `verify-bundle --json` includes top-level `"id"` and `"rootfs_tar_sha256"` (zero unpack!)
        let rf_sha = "5".repeat(64);
        let with_id_toml = fs::read_to_string(dir.join("cmu-boot.toml"))
            .unwrap()
            .replace("schema = 1\n", "schema = 1\nid = \"greenlight\"\n")
            + &format!("rootfs_tar = \"{rf_sha}\"\n");
        fs::write(dir.join("cmu-boot.toml"), &with_id_toml).unwrap();
        let verify_id = run_verify_bundle(&[
            "--boot-dir".to_string(),
            dir.to_string_lossy().into_owned(),
            "--json".to_string(),
        ])
        .expect("verify-bundle --json with id + rootfs_tar_sha256");
        assert!(verify_id.output.contains("\"id\": \"greenlight\""));
        assert!(verify_id
            .output
            .contains(&format!("\"rootfs_tar_sha256\": \"{rf_sha}\"")));

        // `persist_default_os_to_boot_state` persists atomically and fails loudly on bad path
        let bs_dir = dir.join("p3/mzd-boot");
        fs::create_dir_all(&bs_dir).unwrap();
        let bs_path = bs_dir.join("boot-state.toml");
        let mut bs = mzd_boot_layout::boot_state::BootState::new_empty();
        let mut slot_a = mzd_boot_layout::boot_state::SlotMetadata::empty(
            mzd_boot_layout::boot_state::SlotId::A,
        );
        slot_a.present = true;
        slot_a.os_name = "Greenlight".to_string();
        bs.commit_slot_install(mzd_boot_layout::boot_state::SlotId::A, slot_a, None)
            .unwrap();
        save_boot_state_atomic(&bs_path, &bs).unwrap();
        persist_default_os_to_boot_state(&bs_path, DefaultOsChoice::Stock)
            .expect("persist default=stock");
        assert_eq!(
            load_boot_state(&bs_path).unwrap().default_os,
            DefaultOs::Stock
        );
        assert!(persist_default_os_to_boot_state(
            &dir.join("missing/mzd-boot/boot-state.toml"),
            DefaultOsChoice::Custom
        )
        .is_err());

        // New `--dump-png` screens: complete-install, error-install, confirm-uninstall + --scratch-issue unformatted-sd
        for (scr, extra) in [
            ("complete-install", vec![]),
            ("complete-restore", vec!["--media-removed"]),
            ("error-install", vec![]),
            ("error-recovery", vec![]),
            (
                "confirm-uninstall",
                vec!["--scratch-issue", "unformatted-sd"],
            ),
        ] {
            let png = dir.join(format!("{scr}.png"));
            let mut argv = vec![
                "mzd-boot".to_string(),
                "menu".to_string(),
                "--dump-png".to_string(),
                png.to_string_lossy().into_owned(),
                "--screen".to_string(),
                scr.to_string(),
            ];
            for e in extra {
                argv.push(e.to_string());
            }
            let r = run(&argv).expect("dump-png new screen");
            assert_eq!(r.code, ExitCode::SUCCESS);
            assert!(fs::read(&png).unwrap().len() > 1000);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_mzb1_read_settle_set_next_action_and_fail_closed() {
        use mzd_boot_layout::boot_state::SlotId;
        use mzd_boot_layout::mzb1::Mzb1ControlBlock;
        use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;

        let dir = mktemp("cli-mzb1");
        let boot1 = dir.join("boot1.img");
        fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
        let b1_s = boot1.to_string_lossy().into_owned();

        // 1. Blank boot1 fails closed on read/settle/set-next-action!
        assert!(run(&s(&[
            "mzd-boot",
            "mzb1",
            "read",
            "--boot1",
            &b1_s,
            "--allow-regular-file"
        ]))
        .is_err());
        assert!(run(&s(&[
            "mzd-boot",
            "mzb1",
            "settle",
            "--boot1",
            &b1_s,
            "--allow-regular-file"
        ]))
        .is_err());

        // 2. Seed MZB1 with pending_slot = B, boot_attempts = 2
        let init_blk = Mzb1ControlBlock {
            seq: 1,
            active_slot: SlotId::A,
            pending_slot: Some(SlotId::B),
            default_os: DefaultOs::Custom,
            next_action: Mzb1NextAction::None,
            boot_attempts: 2,
            max_attempts: 3,
            stage2_part_num: 3,
            os_part_num: 4,
            p3_start_lba: 2_500_000,
            p3_sectors: 32_768,
            p4_start_lba: 2_532_768,
            p4_sectors: 4_000_000,
            ..Mzb1ControlBlock::default()
        };
        write_mzb1_atomic_to_boot1(&boot1, &init_blk, true).unwrap();

        let rd = run(&s(&[
            "mzd-boot",
            "mzb1",
            "read",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
            "--json",
        ]))
        .expect("mzb1 read");
        assert!(rd.output.contains("\"status\": \"MZB1_READ_OK\""));
        assert!(rd.output.contains("\"pending_slot\": \"b\""));
        assert!(rd.output.contains("\"boot_attempts\": 2"));

        // 3. Settle promotes pending_slot B -> active_slot B and clears boot_attempts = 0!
        let st = run(&s(&[
            "mzd-boot",
            "mzb1",
            "settle",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
        ]))
        .expect("mzb1 settle");
        assert!(st.output.contains("ACTIVE_SLOT=b"));
        assert!(st.output.contains("PENDING_SLOT=none"));
        assert!(st.output.contains("BOOT_ATTEMPTS=0"));
        assert!(st.output.contains("SEQ=2"));

        // 3b. Second settle on an already-settled intact pair is a zero-write no-op (SEQ stays 2)!
        let st_noop = run(&s(&[
            "mzd-boot",
            "mzb1",
            "settle",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
        ]))
        .expect("idempotent zero-write mzb1 settle");
        assert!(st_noop.output.contains("MZB1_SETTLED_OK"));
        assert!(st_noop.output.contains("SEQ=2"));

        // 3c. Corrupting the inactive sibling sector forces settle to self-heal (SEQ=3)!
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = fs::OpenOptions::new().write(true).open(&b1_s).unwrap();
            // Active is sector 5 (seq=2); zero out sibling sector 1 (0x0200).
            f.seek(SeekFrom::Start(512)).unwrap();
            f.write_all(&[0u8; 512]).unwrap();
        }
        let st_heal = run(&s(&[
            "mzd-boot",
            "mzb1",
            "settle",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
        ]))
        .expect("torn-sibling self-heal mzb1 settle");
        assert!(st_heal.output.contains("MZB1_SETTLED_OK"));
        assert!(st_heal.output.contains("SEQ=3"));

        // 4. set-next-action boot-menu -> boot-stock alternates sectors cleanly!
        let act1 = run(&s(&[
            "mzd-boot",
            "mzb1",
            "set-next-action",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
            "--action",
            "boot-menu",
        ]))
        .expect("set-next-action boot-menu");
        assert!(act1.output.contains("NEXT_ACTION=boot-menu"));
        assert!(act1.output.contains("SEQ=4"));

        let act2 = run(&s(&[
            "mzd-boot",
            "mzb1",
            "set-next-action",
            "--boot1",
            &b1_s,
            "--allow-regular-file",
            "--action",
            "boot-stock",
            "--json",
        ]))
        .expect("set-next-action boot-stock");
        assert!(act2.output.contains("\"next_action\": \"boot-stock\""));
        assert!(act2.output.contains("\"seq\": 5"));

        // 5. Hardware mode rejects non-/dev/mmcblk0boot1 path fail-closed!
        assert!(run(&s(&["mzd-boot", "mzb1", "read", "--boot1", &b1_s])).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
