// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-boot` CLI: read-only preflight, dry-run eMMC layout planner, factory revert
//! verifier, Fast USB Live-CD Dev Boot override, and Stock Mazda 3.0.35 escape.
//!
//! Strictly `#![forbid(unsafe_code)]`; performs ZERO internal flash writes.

#![forbid(unsafe_code)]

use mzd_boot_kexec::kexec::{
    execute_kexec_plan, native_kexec_transport, plan_stock_kexec_from_toob_file,
    run_live_usb_override, verify_os_bundle, KexecPlan, LiveUsbOptions, LiveUsbOutcome,
    VerifiedBundleReport, DEFAULT_STOCK_TOOB_PATH,
};
use mzd_boot_kexec::toob::{
    parse_mbr_sector0, read_ro_prefix_exact, verify_bootloader_preflight_ro, TOOB_SECTOR_SIZE,
};
use mzd_boot_layout::{
    plan_factory_revert, plan_install, FactoryMbrLayout, InstallPlan, RegionProfile, RevertPlan,
    ShrinkPolicy, HARDWARE_EMMC_TOTAL_SECTORS, MIB, SECTOR_SIZE,
};
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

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
        let dtb_bootargs_json = match &report.dtb_bootargs {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        let cmdline_json = match &report.cmdline {
            Some(s) => format!("\"{}\"", json_escape(s)),
            None => "null".to_string(),
        };
        format!(
            "{{\n\
             \x20 \"status\": \"BUNDLE_VERIFY_OK\",\n\
             \x20 \"schema\": {},\n\
             \x20 \"name\": \"{}\",\n\
             \x20 \"board\": \"{}\",\n\
             \x20 \"kexec_module\": {kexec_module_json},\n\
             \x20 \"kernel\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\"}},\n\
             \x20 \"dtb\": {{\"path\": \"{}\", \"bytes\": {}, \"sha256\": \"{}\", \"bootargs\": {dtb_bootargs_json}}},\n\
             \x20 \"initramfs\": {initramfs_json},\n\
             \x20 \"cmdline\": {cmdline_json},\n\
             \x20 \"safety\": {{\"max_unsettled_boots\": {}, \"defer_on_reverse\": {}, \"escape_hatch\": \"{}\"}}\n\
             }}",
            report.schema,
            json_escape(&report.name),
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
            report.name, report.board, report.schema
        )];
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
        "preflight" => run_preflight(&args[2..]),
        "live-usb-boot" => run_live_usb_boot(&args[2..]),
        "reboot-stock" => run_reboot_stock(&args[2..]),
        other => Err(format!(
            "unknown subcommand '{other}' (expected preflight, plan, verify-revert, verify-bundle, live-usb-boot, or reboot-stock)"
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
}
