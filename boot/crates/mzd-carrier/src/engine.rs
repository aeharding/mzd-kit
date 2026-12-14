// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick chainload orchestrator (`dry_run` and `execute_boot`).
//!
//! Enforces the strict contract from `docs/boot-spec.md`:
//! 1. Parse and strictly validate `cmu-boot.toml` (schema v1).
//! 2. Check FMVSS 111 Reverse GPIO interlock (`defer_on_reverse`) and early-boot
//!    escape hatch (`hold-back`) BEFORE burning an attempt or hashing payloads.
//! 3. Check persisted anti-bootloop attempt budget (fail closed if exhausted or corrupt).
//! 4. Verify SHA-256 of all 4 payloads (`kexec_module` zero-TOCTOU in-memory,
//!    `kernel`/`dtb`/`initramfs` streaming 64 KiB).
//! 5. Atomically decrement & `fsync` (file + parent dir) `cmu-boot.state` BEFORE quiesce/kexec.
//! 6. Quiesce storage (`sync()` + `MS_REMOUNT | MS_RDONLY` on `/tmp/mnt/data_persist`).
//! 7. Execute `SYS_init_module(oc_kexec.ko)`.
//!
//! Any failure at any stage falls through cleanly to stock Mazda Connect with a
//! structured diagnostic and deterministic exit code.

use crate::manifest::{BootManifest, EscapeHatch, ManifestError, PayloadKind};
use crate::platform::{ChainloadPlatform, KexecRequest};
use crate::stager::{
    StagedSummary, module_supports_glk2_cached, module_supports_glk2_dtb_r2,
    module_supports_ibc_emu, prepare_cached_stage_payload_with_initramfs,
};
use crate::state::{self, BootState, BootStatus, STATE_SCHEMA_V1, StateError};
use crate::verify::{self, VerificationReport, VerifyError};
use std::fmt;
use std::path::Path;

/// Structured reason why the chainloader chose to fall through to stock Mazda Connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallthroughReason {
    Manifest(ManifestError),
    Integrity(VerifyError),
    AttemptsExhausted { max_attempts: u32, boot_count: u64 },
    CorruptState(String),
    ReverseEngaged,
    ReverseProbeFailed(String),
    EscapeHatchTriggered(EscapeHatch),
    EscapeProbeFailed(String),
    SkipOnceRequested,
    StatePersistFailed(String),
    StorageQuiesceFailed(String),
    KernelStagingFailed(String),
    KexecFailed(String),
}

impl FallthroughReason {
    /// Deterministic process exit code for carrier hook integration (`/usr/bin/autostart`).
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Manifest(_) => 10,
            Self::Integrity(_) => 11,
            Self::AttemptsExhausted { .. } | Self::CorruptState(_) => 12,
            Self::ReverseEngaged | Self::ReverseProbeFailed(_) => 13,
            Self::EscapeHatchTriggered(_)
            | Self::EscapeProbeFailed(_)
            | Self::SkipOnceRequested => 14,
            Self::StatePersistFailed(_)
            | Self::StorageQuiesceFailed(_)
            | Self::KernelStagingFailed(_)
            | Self::KexecFailed(_) => 15,
        }
    }

    pub fn code_label(&self) -> &'static str {
        match self {
            Self::Manifest(_) => "MANIFEST_INVALID",
            Self::Integrity(_) => "INTEGRITY_FAILED",
            Self::AttemptsExhausted { .. } => "ATTEMPTS_EXHAUSTED",
            Self::CorruptState(_) => "STATE_CORRUPT",
            Self::ReverseEngaged => "REVERSE_ENGAGED",
            Self::ReverseProbeFailed(_) => "REVERSE_PROBE_FAILED",
            Self::EscapeHatchTriggered(_) => "ESCAPE_HATCH_TRIGGERED",
            Self::EscapeProbeFailed(_) => "ESCAPE_PROBE_FAILED",
            Self::SkipOnceRequested => "SKIP_ONCE_REQUESTED",
            Self::StatePersistFailed(_) => "STATE_PERSIST_FAILED",
            Self::StorageQuiesceFailed(_) => "STORAGE_QUIESCE_FAILED",
            Self::KernelStagingFailed(_) => "KERNEL_STAGING_FAILED",
            Self::KexecFailed(_) => "KEXEC_FAILED",
        }
    }
}

impl fmt::Display for FallthroughReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Manifest(e) => write!(f, "manifest validation failed: {e}"),
            Self::Integrity(e) => write!(f, "payload integrity check failed: {e}"),
            Self::AttemptsExhausted {
                max_attempts,
                boot_count,
            } => write!(
                f,
                "anti-bootloop attempts exhausted (0/{max_attempts} remaining after {boot_count} boot(s))"
            ),
            Self::CorruptState(msg) => write!(f, "corrupt boot state: {msg}"),
            Self::ReverseEngaged => {
                write!(f, "Reverse gear GPIO asserted (FMVSS 111 defer_on_reverse)")
            }
            Self::ReverseProbeFailed(msg) => {
                write!(
                    f,
                    "Reverse gear GPIO unreadable (FMVSS 111 fail-closed): {msg}"
                )
            }
            Self::EscapeHatchTriggered(h) => {
                write!(f, "escape hatch `{h}` asserted by user")
            }
            Self::EscapeProbeFailed(msg) => write!(f, "escape hatch probe failed: {msg}"),
            Self::SkipOnceRequested => write!(
                f,
                "one-shot skip_next_boot requested (Reboot to Stock Mazda); cleared for next ignition"
            ),
            Self::StatePersistFailed(msg) => {
                write!(f, "failed to persist/fsync decremented boot counter: {msg}")
            }
            Self::StorageQuiesceFailed(msg) => write!(f, "storage quiesce failed: {msg}"),
            Self::KernelStagingFailed(msg) => write!(f, "DDR3 kernel staging failed: {msg}"),
            Self::KexecFailed(msg) => write!(f, "kexec module handoff failed: {msg}"),
        }
    }
}

/// Result of `dry-run` (zero side effects on disk or hardware).
#[derive(Debug)]
pub enum DryRunOutcome {
    WouldChainload {
        manifest: Box<BootManifest>,
        report: VerificationReport,
        existing_state: Option<BootState>,
        planned_state: BootState,
        reset_for_new_manifest: bool,
    },
    WouldFallthrough {
        reason: FallthroughReason,
        manifest: Option<Box<BootManifest>>,
    },
}

/// Result of `execute_boot`.
#[derive(Debug)]
pub enum BootOutcome {
    /// `SYS_init_module` returned `Ok(())` (in production on ARMv7, jump never returns).
    Chainloaded {
        manifest: Box<BootManifest>,
        report: VerificationReport,
        persisted_state: BootState,
        staged_summary: Option<StagedSummary>,
    },
    /// Safely declined kexec -> fall through to stock Mazda Connect.
    FallthroughToStock { reason: FallthroughReason },
}

/// Evaluate the full chainload policy without mutating `cmu-boot.state`, remounting
/// storage, or invoking `SYS_init_module`.
pub fn dry_run(
    boot_dir: &Path,
    manifest_path: &Path,
    platform: &mut dyn ChainloadPlatform,
) -> DryRunOutcome {
    let manifest = match BootManifest::from_file(manifest_path) {
        Ok(m) => m,
        Err(e) => {
            return DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Manifest(e),
                manifest: None,
            };
        }
    };

    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return DryRunOutcome::WouldFallthrough {
            reason,
            manifest: Some(Box::new(manifest)),
        };
    }

    let (existing_state, planned_state, reset_for_new_manifest) =
        if platform.skip_bootloop_tracking() {
            (
                None,
                BootState {
                    schema: STATE_SCHEMA_V1,
                    status: BootStatus::Settled,
                    remaining_attempts: manifest.safety.max_unsettled_boots,
                    max_attempts: manifest.safety.max_unsettled_boots,
                    boot_count: 0,
                    manifest_sha256: Some(manifest.fingerprint()),
                    skip_next_boot: false,
                },
                false,
            )
        } else {
            let existing_state = match state::load_state(boot_dir) {
                Ok(st) => st,
                Err(e) => {
                    return DryRunOutcome::WouldFallthrough {
                        reason: map_state_error(e),
                        manifest: Some(Box::new(manifest)),
                    };
                }
            };

            if existing_state.as_ref().is_some_and(|st| st.skip_next_boot) {
                return DryRunOutcome::WouldFallthrough {
                    reason: FallthroughReason::SkipOnceRequested,
                    manifest: Some(Box::new(manifest)),
                };
            }

            let plan = match state::plan_next_attempt(existing_state.as_ref(), &manifest) {
                Ok(p) => p,
                Err(e) => {
                    return DryRunOutcome::WouldFallthrough {
                        reason: map_state_error(e),
                        manifest: Some(Box::new(manifest)),
                    };
                }
            };
            (existing_state, plan.next_state, plan.reset_for_new_manifest)
        };

    let report = match verify::verify_all_streaming(boot_dir, &manifest) {
        Ok(r) => r,
        Err(e) => {
            return DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Integrity(e),
                manifest: Some(Box::new(manifest)),
            };
        }
    };

    DryRunOutcome::WouldChainload {
        manifest: Box::new(manifest),
        report,
        existing_state,
        planned_state,
        reset_for_new_manifest,
    }
}

/// Execute the complete zero-brick chainload contract.
pub fn execute_boot(
    boot_dir: &Path,
    manifest_path: &Path,
    module_params: &str,
    platform: &mut dyn ChainloadPlatform,
) -> BootOutcome {
    // 1. Parse & strictly validate manifest.
    let manifest = match BootManifest::from_file(manifest_path) {
        Ok(m) => m,
        Err(e) => {
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Manifest(e),
            };
        }
    };

    // 2. Check Reverse GPIO (FMVSS 111) & Escape Hatch BEFORE burning an attempt or hashing.
    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    // 3. Check persisted anti-bootloop attempt budget & one-shot `skip_next_boot` flag (#29),
    //    unless explicitly disabled for interactive user launches (`--no-bootloop-track`).
    let skip_bootloop = platform.skip_bootloop_tracking();
    let next_state = if skip_bootloop {
        BootState {
            schema: STATE_SCHEMA_V1,
            status: BootStatus::Settled,
            remaining_attempts: manifest.safety.max_unsettled_boots,
            max_attempts: manifest.safety.max_unsettled_boots,
            boot_count: 0,
            manifest_sha256: Some(manifest.fingerprint()),
            skip_next_boot: false,
        }
    } else {
        let existing_state = match state::load_state(boot_dir) {
            Ok(st) => st,
            Err(e) => {
                return BootOutcome::FallthroughToStock {
                    reason: map_state_error(e),
                };
            }
        };
        if let Some(ref st) = existing_state
            && st.skip_next_boot
        {
            if let Err(e) = state::clear_skip_once(boot_dir, st) {
                return BootOutcome::FallthroughToStock {
                    reason: FallthroughReason::StatePersistFailed(e.to_string()),
                };
            }
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::SkipOnceRequested,
            };
        }
        match state::plan_next_attempt(existing_state.as_ref(), &manifest) {
            Ok(p) => p.next_state,
            Err(e) => {
                return BootOutcome::FallthroughToStock {
                    reason: map_state_error(e),
                };
            }
        }
    };

    // 4. Verify SHA-256 of all active payloads in a single RAM pass (`kexec_module`, `kernel`,
    //    `dtb`, and optional external `initramfs` for separate-initrd fastboot bundles).
    let loaded = match verify::verify_and_load_boot_payloads(boot_dir, &manifest) {
        Ok(v) => v,
        Err(e) => {
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(e),
            };
        }
    };
    let report = loaded.report;
    let module_bytes = loaded.module_bytes;
    let staged_buffers = loaded.staged_buffers;
    let initramfs_path = loaded.initramfs_path;

    // 4a. Fail closed BEFORE burning an attempt or quiescing storage if --ibc-emu was requested
    //     but the verified oc_kexec_jump.ko does not advertise glkx_ibc_emu=1, or if external
    //     manifest.initramfs was provided alongside --ibc-emu.
    if platform.ibc_emu_mode().is_enabled() && !module_supports_ibc_emu(&module_bytes) {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(
                "kexec_module does not advertise glkx_ibc_emu=1; refusing --ibc-emu boot"
                    .to_string(),
            ),
        };
    }
    if platform.ibc_emu_mode().is_enabled() && staged_buffers.initramfs_bytes.is_some() {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KernelStagingFailed(
                "external manifest.initramfs is unsupported with --ibc-emu; use embedded-initrd zImage"
                    .to_string(),
            ),
        };
    }

    // 4b. Re-check Reverse + Escape Hatch AFTER multi-second payload hashing and BEFORE
    //     burning an anti-bootloop attempt (closes FMVSS 111 Reverse TOCTOU race!).
    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    // 5. ATOMIC COMMIT POINT: decrement & fsync (file + parent dir) BEFORE quiesce & kexec
    //    (skipped for explicit interactive `--no-bootloop-track` launches).
    if !skip_bootloop && let Err(e) = state::save_state_atomic(boot_dir, &next_state) {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StatePersistFailed(e.to_string()),
        };
    }

    // 6. Clean storage quiesce: sync() + remount /tmp/mnt/data_persist RO.
    if let Err(e) = platform.quiesce_storage() {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StorageQuiesceFailed(e.to_string()),
        };
    }

    // 6a. GLK2 cached staging for `oc_kexec_jump.ko`: stage optional `<8 KiB` `GLV1` RAM vault at
    //     0x37ff2000 (non-fatal; Linux 7 falls back to `/dev/sda4`), pin assembled `zImage || dtb`
    //     in userspace RAM, and publish the 32-byte `"GLK2"` descriptor at 0x37ff1000.
    let vault_staged = match platform.stage_vault_for_boot(boot_dir) {
        Ok(bytes) => bytes > 0,
        Err(e) => {
            eprintln!(
                "WARN: stage_vault_for_boot failed ({e}); proceeding with /dev/sda4 fallback"
            );
            false
        }
    };

    if !module_supports_glk2_cached(&module_bytes) {
        eprintln!(
            "WARN: kexec_module does not advertise glkx_abi=v2_cached; continuing with GLK2 handoff"
        );
    }

    if staged_buffers.initramfs_bytes.is_some() && !module_supports_glk2_dtb_r2(&module_bytes) {
        eprintln!(
            "WARN: kexec_module does not advertise glkx_dtb_r2=1; if booting a CONFIG_ARM_ATAG_DTB_COMPAT=y kernel, rebuild oc_kexec_jump.ko so stale 0x10000100 ATAGs cannot override linux,initrd-start"
        );
    }

    let staged_summary = match prepare_cached_stage_payload_with_initramfs(
        staged_buffers.kernel_bytes,
        &staged_buffers.dtb_bytes,
        staged_buffers.initramfs_bytes.as_deref(),
        platform.extra_cmdline(),
        platform.ibc_emu_mode(),
    )
    .map_err(|e| e.to_string())
    .and_then(|(stage_plan, prepared)| {
        platform
            .stage_kernel_cached_v2(prepared, &stage_plan)
            .map_err(|e| e.to_string())
    }) {
        Ok(summary) => Some(summary),
        Err(msg) => {
            if vault_staged {
                let _ = platform.clear_staged_vault();
            }
            let _ = platform.clear_staged_kernel();
            let _ = platform.restore_storage();
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::KernelStagingFailed(msg),
            };
        }
    };

    // 6b. Final FMVSS 111 Reverse check immediately BEFORE SYS_init_module!
    //     If Reverse asserted during fsync/quiesce/staging, invalidate GLK2 header,
    //     zero-scrub any staged RAM vault, restore stock storage RW, and fall through cleanly.
    if manifest.safety.defer_on_reverse {
        match platform.is_reverse_engaged() {
            Ok(true) => {
                if vault_staged {
                    let _ = platform.clear_staged_vault();
                }
                if staged_summary.is_some() {
                    let _ = platform.clear_staged_kernel();
                }
                let _ = platform.restore_storage();
                return BootOutcome::FallthroughToStock {
                    reason: FallthroughReason::ReverseEngaged,
                };
            }
            Ok(false) => {}
            Err(e) => {
                if vault_staged {
                    let _ = platform.clear_staged_vault();
                }
                if staged_summary.is_some() {
                    let _ = platform.clear_staged_kernel();
                }
                let _ = platform.restore_storage();
                return BootOutcome::FallthroughToStock {
                    reason: FallthroughReason::ReverseProbeFailed(e.to_string()),
                };
            }
        }
    }

    // 7. Invoke SYS_init_module(oc_kexec*.ko) with exact verified module bytes.
    let module_path = payload_path(&report, PayloadKind::KexecModule);
    let kernel_path = payload_path(&report, PayloadKind::Kernel);
    let dtb_path = payload_path(&report, PayloadKind::Dtb);

    let req = KexecRequest {
        module_bytes: &module_bytes,
        module_path,
        kernel_path,
        dtb_path,
        initramfs_path: initramfs_path.as_deref(),
        cmdline: manifest.cmdline.as_deref(),
        module_params,
    };

    if let Err(e) = platform.kexec_load_module(&req) {
        // Zero-scrub vault, invalidate GLKX header (if staged), and restore stock storage RW!
        if vault_staged {
            let _ = platform.clear_staged_vault();
        }
        if staged_summary.is_some() {
            let _ = platform.clear_staged_kernel();
        }
        let _ = platform.restore_storage();
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(e.to_string()),
        };
    }

    BootOutcome::Chainloaded {
        manifest: Box::new(manifest),
        report,
        persisted_state: next_state,
        staged_summary,
    }
}

fn check_safety_interlocks(
    manifest: &BootManifest,
    platform: &mut dyn ChainloadPlatform,
) -> Option<FallthroughReason> {
    if manifest.safety.defer_on_reverse {
        match platform.is_reverse_engaged() {
            Ok(true) => return Some(FallthroughReason::ReverseEngaged),
            Ok(false) => {}
            Err(e) => return Some(FallthroughReason::ReverseProbeFailed(e.to_string())),
        }
    }

    if manifest.safety.escape_hatch != EscapeHatch::None {
        match platform.is_escape_hatch_triggered(manifest.safety.escape_hatch) {
            Ok(true) => {
                return Some(FallthroughReason::EscapeHatchTriggered(
                    manifest.safety.escape_hatch,
                ));
            }
            Ok(false) => {}
            Err(e) => return Some(FallthroughReason::EscapeProbeFailed(e.to_string())),
        }
    }

    None
}

fn map_state_error(err: StateError) -> FallthroughReason {
    match err {
        StateError::Exhausted {
            max_attempts,
            boot_count,
        } => FallthroughReason::AttemptsExhausted {
            max_attempts,
            boot_count,
        },
        StateError::InvalidPolicy { reason } => FallthroughReason::CorruptState(reason),
        StateError::Corrupt { path, reason } => {
            FallthroughReason::CorruptState(format!("{}: {reason}", path.display()))
        }
        StateError::Io { path, source } => {
            FallthroughReason::CorruptState(format!("{}: {source}", path.display()))
        }
    }
}

fn payload_path(report: &VerificationReport, kind: PayloadKind) -> &Path {
    report
        .payloads
        .iter()
        .find(|p| p.kind == kind)
        .expect("VerificationReport always includes all 4 payloads")
        .resolved_path
        .as_path()
}
