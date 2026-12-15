// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware/OS platform abstraction (`ChainloadPlatform`) for safety interlocks,
//! storage quiesce/restore, and `SYS_init_module(oc_kexec.ko)` handoff.
//!
//! - On Linux (`#[cfg(target_os = "linux")]`), [`LinuxPlatform`] talks directly to
//!   sysfs Reverse GPIO (`/sys/class/gpio/Reverse/value` or `/sys/class/gpio/gpio43/value`,
//!   unexporting GPIO 43 immediately if `mzd-carrier` itself exported it so stock
//!   `cmu_io`/`vim_app` never sees `-EBUSY`), Linux `evdev` (`O_NONBLOCK` + `EVIOCGKEY`),
//!   `sync()` + `mount(MS_REMOUNT | MS_RDONLY)` on `/tmp/mnt/data_persist` (with RW
//!   restore on failed kexec or late Reverse abort), and `SYS_init_module` (ARM EABI #128,
//!   100% compatible with stock Mazda Connect Linux 3.0.35!).
//! - On macOS/non-Linux hosts, [`HostStubPlatform`] supports `dry-run` inspection while
//!   failing closed on missing explicit `--reverse-gpio` paths and live kexec.
//! - [`MockPlatform`] provides a deterministic, inspectable mock (including multi-step
//!   Reverse sequences for TOCTOU testing).

use crate::manifest::EscapeHatch;
use crate::sha256::{Digest, Sha256};
use crate::stager::{
    AlignedStagePayload, GLKX_FLAG_STOCK_PID1, IbcEmuMode, MockStagingRegion, PHYS_TRAMP,
    PreparedCachedPayload, StagedPayloadPlan, StagedSummary, clear_handoff_header,
    resolve_glk2_flags, write_glk2_handoff_header_with_flags,
};
#[cfg(target_os = "linux")]
use crate::stager::{HDR_MAP_BYTES, StagingRegion, USER_VADDR_LIMIT_32};
use crate::state::state_file_path;
use crate::vault::{
    DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, MAX_VAULT_HANDOFF_BYTES, PHYS_VAULT,
    load_vault_cache_file, zeroize_bytes,
};
#[cfg(target_os = "linux")]
use crate::vault::{VaultPackSources, collect_vault_bundle};
use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Bounded UTF-8 read for sysfs/procfs files (never allocates unbounded memory).
fn read_bounded_to_string(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut raw = String::new();
    file.take(max_bytes + 1).read_to_string(&mut raw)?;
    if raw.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds {max_bytes}-byte limit", path.display()),
        ));
    }
    Ok(raw)
}

/// Verified handoff payload passed to [`ChainloadPlatform::kexec_load_module`].
///
/// `mzd-carrier` pins the verified `zImage || dtb` payload in userspace RAM, publishes
/// the 32-byte `"GLK2"` handoff descriptor at `0x37ff1000` via
/// [`ChainloadPlatform::stage_kernel_cached_v2`], and passes the tiny ~6 KiB `oc_kexec_jump.ko`
/// in `module_bytes` to `SYS_init_module`. The target kernel consumes bootargs from DTB
/// `chosen/bootargs`.
#[derive(Debug)]
pub struct KexecRequest<'a> {
    /// Exact verified bytes of `oc_kexec_jump.ko` (zero-TOCTOU).
    pub module_bytes: &'a [u8],
    pub module_path: &'a Path,
    pub kernel_path: &'a Path,
    pub dtb_path: &'a Path,
    pub initramfs_path: Option<&'a Path>,
    pub cmdline: Option<&'a str>,
    pub module_params: &'a str,
}

/// Errors produced by hardware interlock checks, storage quiesce, staging, or `SYS_init_module`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    ReverseProbe(String),
    EscapeProbe(String),
    StorageQuiesce(String),
    KernelStaging(String),
    KexecFailed(String),
    UnsupportedHost(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReverseProbe(s) => write!(f, "reverse GPIO probe failed: {s}"),
            Self::EscapeProbe(s) => write!(f, "escape hatch probe failed: {s}"),
            Self::StorageQuiesce(s) => write!(f, "storage quiesce failed: {s}"),
            Self::KernelStaging(s) => write!(f, "DDR3 kernel+dtb staging failed: {s}"),
            Self::KexecFailed(s) => write!(f, "kexec init_module failed: {s}"),
            Self::UnsupportedHost(s) => write!(f, "unsupported host platform: {s}"),
        }
    }
}

impl std::error::Error for PlatformError {}

/// Testable boundary between chainloader logic and OS/hardware primitives.
pub trait ChainloadPlatform {
    /// Check hardware Reverse gear GPIO (FMVSS 111).
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError>;

    /// Check whether the configured early-boot escape hatch (e.g. `hold-back`) is asserted.
    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError>;

    /// Flush caches (`sync()`) and remount writable carrier storage (`/tmp/mnt/data_persist`)
    /// read-only (`MS_REMOUNT | MS_RDONLY`).
    fn quiesce_storage(&mut self) -> Result<(), PlatformError>;

    /// Best-effort rollback: if `quiesce_storage()` flipped `quiesce_mount_path` from RW to RO,
    /// remount it back RW before falling through to stock Mazda Connect (e.g., if `SYS_init_module`
    /// returned an error or a late Reverse check aborted handoff).
    fn restore_storage(&mut self) -> Result<(), PlatformError>;

    /// Cached `GLK2` staging (#45): pins the assembled `zImage || dtb` payload in userspace
    /// RAM (`mlock`) and writes only the 32-byte `"GLK2"` descriptor at `0x37ff1000` so
    /// `oc_kexec_jump.ko` streams it into `MT_DEVICE_CACHED` DDR3 via `__copy_from_user`.
    fn stage_kernel_cached_v2(
        &mut self,
        _prepared: PreparedCachedPayload,
        _plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "GLK2 cached staging requires Linux ARMv7".to_string(),
        ))
    }

    /// Best-effort rollback: invalidate `hdr[0..8] = 0` at `0x37ff1000` so no stale `"GLK2"`
    /// magic remains in DDR3 on a late Reverse abort or failed `SYS_init_module`.
    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError>;

    /// Best-effort stage `<8 KiB` `GLV1` RAM vault at `0x37ff2000` (or zero-scrub the slot
    /// if no valid vault cache is present). Non-fatal by design (Linux 7 falls back to `/dev/sda4`).
    /// Returns number of validated `GLV1` bytes staged (`0` if empty/scrubbed).
    fn stage_vault_for_boot(&mut self, _boot_dir: &Path) -> Result<usize, PlatformError> {
        Ok(0)
    }

    /// Best-effort rollback: zero-scrub the 8 KiB `GLV1` RAM vault slot (`0x37ff2000..0x37ff3fff`)
    /// so secret pairing keys never remain in DDR3 when falling through to stock Mazda Connect.
    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Load and execute the verified kexec module via `SYS_init_module`.
    /// On real silicon, a successful jump does not return.
    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError>;

    /// Return the active Gate 2A RAM-only IBC 1.68.21 emulation mode (default `Disabled`).
    fn ibc_emu_mode(&self) -> IbcEmuMode {
        IbcEmuMode::Disabled
    }

    /// Optional extra kernel cmdline tokens appended into the staged DTB's `/chosen/bootargs`
    /// in memory before `GLK2` handoff (e.g. `mzd_boot.stock_pid1=1` for Stock OEM -> PID-1
    /// Flash-Helper handoff, without mutating the verified DTB file on USB).
    fn extra_cmdline(&self) -> Option<&str> {
        None
    }

    /// When `true` (`--no-bootloop-track`), bypass reading, checking, and mutating
    /// `cmu-boot.state` so explicit interactive user launches (`Try` / `Install` clicks from
    /// Stock OEM prompt) never trigger or burn anti-bootloop attempts. Unattended cold-boot
    /// chainloading MUST leave this `false`.
    fn skip_bootloop_tracking(&self) -> bool {
        false
    }
}

/// Configuration for the platform hardware probe paths (used by both Linux and host stub).
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    /// Candidate sysfs GPIO value paths for Reverse sense (`DI_VIP_SHIFTR`, GPIO 43).
    pub reverse_gpio_paths: Vec<PathBuf>,
    /// True if caller explicitly passed `--reverse-gpio` / `GREENLIGHT_BOOT_REVERSE_GPIO_PATH`.
    pub explicit_reverse_gpio: bool,
    /// Optional sysfs GPIO number to temporarily export if none of `reverse_gpio_paths` exist yet.
    pub reverse_gpio_export_num: Option<u32>,
    /// Polarity of Reverse GPIO when no sysfs `active_low` sibling attribute is present
    /// (or when `explicit_reverse_polarity == true`).
    ///
    /// Hardware truth (`docs/mazda-gen1-hardware.md` §8.2 5-way double-inversion proof):
    /// - Raw hardware `GPIO43` (`DI_VIP_SHIFTR`) is **active-HIGH** (`0` = Park, `1` = Reverse).
    /// - Stock Mazda 3.0.35 exports `/sys/class/gpio/Reverse` with `active_low = 1`, inverting
    ///   `/sys/class/gpio/Reverse/value` to **active-low** (`1` = Park, `0` = Reverse).
    ///
    /// When `explicit_reverse_polarity == false`, `LinuxPlatform` inspects the sibling sysfs
    /// `active_low` attribute (`"1"` -> active-low, `"0"` -> raw active-HIGH) automatically so
    /// BOTH `/sys/class/gpio/Reverse/value` AND raw `/sys/class/gpio/gpio43/value` stay accurate!
    pub reverse_active_low: bool,
    /// True if caller explicitly passed `--reverse-active-low` / `--reverse-active-high`
    /// (overrides automatic sibling sysfs `active_low` detection).
    pub explicit_reverse_polarity: bool,
    /// Optional flag files that trigger the `hold-back` escape hatch if present.
    pub escape_flag_paths: Vec<PathBuf>,
    /// Input device directory scanned with `EVIOCGKEY` on Linux for `hold-back`.
    pub input_dev_dir: PathBuf,
    /// Linux `EV_KEY` keycodes treated as the Commander "Back" button (`KEY_BACK=158`, `KEY_BACKSPACE=14`, `KEY_ESC=1`).
    pub escape_keycodes: Vec<u16>,
    /// Writable stock mountpoint to remount read-only before kexec.
    pub quiesce_mount_path: PathBuf,
    /// Optional `CMUBOOT` boot directory whose containing non-root mountpoint is strictly
    /// remounted read-only before kexec (populated automatically by `mzd-carrier boot`).
    pub boot_mount_path: Option<PathBuf>,
    /// Allow `EBUSY` fallback (`FIFREEZE` + double `sync()`) on `quiesce_mount_path` when a stock
    /// daemon already holds an open writable fd (e.g. Stock Mazda `sm_svclauncher` `reflash.log`
    /// on `/tmp/mnt/data_persist`). Non-`EBUSY` errors and `boot_mount_path` always fail closed.
    pub tolerate_busy_stock_quiesce: bool,
    /// Path to `/proc/mounts` for verifying whether `quiesce_mount_path` is mounted.
    pub proc_mounts_path: PathBuf,
    /// Carrier physical-memory device used by `KexecMode::Staged` (`/dev/mem` on Mazda Linux 3.0.35).
    pub dev_mem_path: PathBuf,
    /// Physical base offset mapped in `dev_mem_path` (default `PHYS_TRAMP = 0x37ff0000`).
    pub dev_mem_phys_offset: u64,
    /// Sysfs CPU topology directory scanned for secondary-CPU hotplug offline (`cpu[1..N]/online`)
    /// prior to `SYS_init_module` so secondary cores exit Cortex-A9 SCU coherency cleanly before
    /// `oc_kexec_jump.ko` asserts `SRC_SCR.CORE1_ENABLE = 0`.
    pub cpu_sysfs_dir: PathBuf,
    /// Procfs root scanned prior to `SYS_init_module` to `SIGSTOP` + drain active PU-domain
    /// (`/dev/galcore`, `/dev/graphics/galcore`, `/dev/mxc_vpu`) userspace clients so GC2000/VPU
    /// AXI bursts drain idle before `oc_kexec_jump.ko` asserts PU reset & GPC power-gate.
    pub proc_dir: PathBuf,
    /// Optional explicit pre-packed `<8 KiB` `GLV1` vault cache file (`mzd-vault.bin`).
    /// When `None`, `stage_vault_for_boot` auto-checks `<boot_dir>/mzd-vault.bin`
    /// (falling back read-only to legacy `<boot_dir>/greenlight-vault.bin`).
    pub vault_file: Option<PathBuf>,
    /// Optional `GL_DATA` directory to pack into `<8 KiB` `GLV1` RAM vault if no pre-packed
    /// `vault_file` is present.
    pub vault_dir: Option<PathBuf>,
    /// Physical offset for the 8 KiB `GLV1` vault slot (default `PHYS_VAULT = 0x37ff2000`).
    pub vault_phys_offset: u64,
    /// Opt-in Gate 2A RAM-only IBC 1.68.21 emulation mode (`Disabled` in normal boots).
    pub ibc_emu_mode: IbcEmuMode,
    /// Optional extra kernel cmdline tokens appended into staged DTB `/chosen/bootargs` in RAM.
    pub extra_cmdline: Option<String>,
    /// Bypass `cmu-boot.state` anti-bootloop checks and writes (opt-in `--no-bootloop-track` for
    /// explicit interactive user clicks; always `false` for unattended cold-boot hooks).
    pub skip_bootloop_tracking: bool,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            reverse_gpio_paths: vec![
                PathBuf::from("/sys/class/gpio/Reverse/value"),
                PathBuf::from("/sys/class/gpio/gpio43/value"),
            ],
            explicit_reverse_gpio: false,
            reverse_gpio_export_num: Some(43),
            reverse_active_low: true,
            explicit_reverse_polarity: false,
            escape_flag_paths: vec![
                PathBuf::from("/tmp/mzd-escape-hatch"),
                PathBuf::from("/run/mzd-escape-hatch"),
                PathBuf::from("/tmp/greenlight-escape-hatch"),
                PathBuf::from("/run/greenlight-escape-hatch"),
            ],
            input_dev_dir: PathBuf::from("/dev/input"),
            escape_keycodes: vec![158, 14, 1], // KEY_BACK, KEY_BACKSPACE, KEY_ESC
            quiesce_mount_path: PathBuf::from("/tmp/mnt/data_persist"),
            boot_mount_path: None,
            tolerate_busy_stock_quiesce: true,
            proc_mounts_path: PathBuf::from("/proc/mounts"),
            dev_mem_path: PathBuf::from("/dev/mem"),
            dev_mem_phys_offset: PHYS_TRAMP,
            cpu_sysfs_dir: PathBuf::from("/sys/devices/system/cpu"),
            proc_dir: PathBuf::from("/proc"),
            vault_file: None,
            vault_dir: None,
            vault_phys_offset: PHYS_VAULT,
            ibc_emu_mode: IbcEmuMode::Disabled,
            extra_cmdline: None,
            skip_bootloop_tracking: false,
        }
    }
}

/// Parse a sysfs GPIO value file (`"0\n"` or `"1\n"`) with configured polarity.
pub fn parse_gpio_value(raw: &str, active_low: bool) -> Result<bool, String> {
    match raw.trim() {
        "0" => Ok(active_low),
        "1" => Ok(!active_low),
        other => Err(format!(
            "unexpected GPIO value {other:?} (expected '0' or '1')"
        )),
    }
}

/// Return `true` if the parent directory of `value_path` is a raw numeric sysfs GPIO
/// node (e.g. `/sys/class/gpio/gpio43/value`), whose hardware polarity is active-HIGH.
fn is_raw_numbered_gpio_node(value_path: &Path) -> bool {
    let Some(name) = value_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    name.strip_prefix("gpio")
        .map(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

/// Resolve the effective active-low polarity for a Mazda Gen-1 `DI_VIP_SHIFTR` (GPIO 43)
/// sysfs `value` path (FMVSS 111 fail-closed).
///
/// Raw `GPIO43` is active-HIGH (`0` = Park, `1` = Reverse):
/// - If `explicit_override` is `Some(flag)` (`--reverse-active-low` / `--reverse-active-high`),
///   returns `Ok(flag)` unconditionally.
/// - Otherwise inspects sibling `active_low`:
///   - `"1"` -> `Ok(true)` (stock 3.0.35 `/sys/class/gpio/Reverse`: `0` = Reverse, `1` = Park)
///   - `"0"` -> `Ok(false)` (raw `/sys/class/gpio/gpio43`: `1` = Reverse, `0` = Park)
///   - `NotFound` -> `Ok(false)` if parent dir is raw `gpio<digits>` (active-HIGH!), else `Ok(default_active_low)`
///   - Any other I/O error or unexpected content -> `Err(...)` (fail-closed -> exit 13!)
pub fn resolve_gpio_active_low(
    value_path: &Path,
    default_active_low: bool,
    explicit_override: Option<bool>,
) -> Result<bool, String> {
    if let Some(flag) = explicit_override {
        return Ok(flag);
    }
    let Some(parent) = value_path.parent() else {
        return Ok(default_active_low);
    };
    let active_low_path = parent.join("active_low");
    match read_bounded_to_string(&active_low_path, 16) {
        Ok(raw) => match raw.trim() {
            "1" => Ok(true),
            "0" => Ok(false),
            other => Err(format!(
                "corrupt sysfs {} value {other:?} (expected '0' or '1')",
                active_low_path.display()
            )),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if is_raw_numbered_gpio_node(value_path) {
                Ok(false)
            } else {
                Ok(default_active_low)
            }
        }
        Err(e) => Err(format!("failed reading {}: {e}", active_low_path.display())),
    }
}

/// Mount status parsed from `/proc/mounts` for a target mountpoint.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum MountState {
    NotMounted,
    MountedReadOnly,
    MountedReadWrite,
}

/// Normalize a mountpoint path by stripping redundant trailing slashes (preserving `"/"`).
pub fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Decode `/proc/mounts` octal escape sequences (e.g. `\040`, `\011`, `\012`, `\134`).
fn unescape_proc_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|&b| (b'0'..=b'7').contains(&b))
        {
            let val =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/proc/mounts` content to determine the current mount status of `target`.
///
/// Normalizes trailing slashes and decodes `/proc/mounts` octal escapes (`\040`, etc.).
/// Uses the *last* matching entry (shadowed mounts win in Linux VFS).
pub fn parse_proc_mounts_state(proc_mounts: &str, target: &str) -> MountState {
    let norm_target = normalize_mount_path(target);
    let mut state = MountState::NotMounted;
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let _fstype = fields.next();
        let Some(opts) = fields.next() else { continue };
        let mnt = normalize_mount_path(&unescape_proc_mount_path(raw_mnt));
        if mnt == norm_target {
            let is_ro = opts.split(',').any(|opt| opt == "ro");
            state = if is_ro {
                MountState::MountedReadOnly
            } else {
                MountState::MountedReadWrite
            };
        }
    }
    state
}

/// Find the deepest (longest-prefix) mountpoint in `/proc/mounts` containing `path`.
///
/// Uses the *last* entry for any given mountpoint (shadowed mounts win in Linux VFS).
pub fn find_containing_mount(proc_mounts: &str, path: &str) -> Option<(String, MountState)> {
    let norm_path = normalize_mount_path(path);
    let mut best: Option<(String, MountState)> = None;
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let _dev = fields.next();
        let Some(raw_mnt) = fields.next() else {
            continue;
        };
        let _fstype = fields.next();
        let Some(opts) = fields.next() else { continue };
        let mnt = normalize_mount_path(&unescape_proc_mount_path(raw_mnt));
        let matches = mnt == "/"
            || norm_path == mnt
            || norm_path
                .strip_prefix(mnt.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if !matches {
            continue;
        }
        let state = if opts.split(',').any(|opt| opt == "ro") {
            MountState::MountedReadOnly
        } else {
            MountState::MountedReadWrite
        };
        let replace = match &best {
            None => true,
            Some((prev_mnt, _)) => mnt.len() >= prev_mnt.len(),
        };
        if replace {
            best = Some((mnt, state));
        }
    }
    best
}

/// A mount target scheduled for pre-kexec storage quiesce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuiesceTarget {
    pub mount_point: String,
    /// If true (stock secondary mounts like `/tmp/mnt/data_persist`), an `EBUSY` remount
    /// falls back to `FIFREEZE` (when supported) + double `sync()` instead of aborting kexec.
    /// If false (`CMUBOOT`), `EBUSY` fails closed.
    pub allow_ebusy: bool,
    /// True when `/proc/mounts` was unreadable so `ENOENT`/`EINVAL` means "not mounted".
    pub mount_state_unknown: bool,
}

/// Recorded state of mounts transitioned during `quiesce_mounts_with_ops` for clean rollback.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QuiesceRollbackState {
    pub remounted_ro: Vec<String>,
    pub frozen: Vec<String>,
}

/// Low-level OS mount/freeze operations boundary (enables deterministic unit testing without root).
pub trait QuiesceOps {
    fn sync(&mut self);
    /// Remount `mount_point` read-only; returns `Err(errno)` on failure.
    fn remount_ro(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Remount `mount_point` read-write; returns `Err(errno)` on failure.
    fn remount_rw(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Freeze `mount_point` (`ioctl(FIFREEZE)`); returns `Err(errno)` on failure.
    fn freeze_fs(&mut self, mount_point: &str) -> Result<(), i32>;
    /// Thaw `mount_point` (`ioctl(FITHAW)`); returns `Err(errno)` on failure.
    fn thaw_fs(&mut self, mount_point: &str) -> Result<(), i32>;
}

/// Build the ordered, deduplicated list of mountpoints to quiesce before kexec.
///
/// 1. If `boot_mount_path` resolves (via `/proc/mounts`) to a non-root RW mountpoint (`CMUBOOT`),
///    it is queued FIRST as **strict** (`allow_ebusy = false`).
/// 2. If `quiesce_mount_path` (default `/tmp/mnt/data_persist`) is mounted RW (or `/proc/mounts`
///    is unavailable) and not already queued above, it is queued with `allow_ebusy = tolerate_busy_stock`.
pub fn plan_quiesce_targets(
    proc_mounts: Option<&str>,
    boot_mount_path: Option<&str>,
    quiesce_mount_path: &str,
    tolerate_busy_stock: bool,
) -> Vec<QuiesceTarget> {
    let mut targets = Vec::new();

    if let (Some(contents), Some(boot_raw)) = (proc_mounts, boot_mount_path)
        && let Some((mp, state)) = find_containing_mount(contents, boot_raw)
        && mp != "/"
        && state == MountState::MountedReadWrite
    {
        targets.push(QuiesceTarget {
            mount_point: mp,
            allow_ebusy: false,
            mount_state_unknown: false,
        });
    }

    let stock_mp = normalize_mount_path(quiesce_mount_path);
    if !targets.iter().any(|t| t.mount_point == stock_mp) {
        let known_state = proc_mounts.map(|contents| parse_proc_mounts_state(contents, &stock_mp));
        match known_state {
            Some(MountState::NotMounted) | Some(MountState::MountedReadOnly) => {}
            Some(MountState::MountedReadWrite) => {
                targets.push(QuiesceTarget {
                    mount_point: stock_mp,
                    allow_ebusy: tolerate_busy_stock,
                    mount_state_unknown: false,
                });
            }
            None => {
                targets.push(QuiesceTarget {
                    mount_point: stock_mp,
                    allow_ebusy: tolerate_busy_stock,
                    mount_state_unknown: true,
                });
            }
        }
    }

    targets
}

/// Execute storage quiesce across all planned targets with atomic rollback on failure.
pub fn quiesce_mounts_with_ops(
    targets: &[QuiesceTarget],
    ops: &mut dyn QuiesceOps,
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    // 1. Flush all dirty page-cache buffers globally (including CMUBOOT FAT32 & stock relfs).
    ops.sync();

    for target in targets {
        match ops.remount_ro(&target.mount_point) {
            Ok(()) => {
                rollback.remounted_ro.push(target.mount_point.clone());
            }
            Err(errno)
                if target.mount_state_unknown
                    && (errno == libc::ENOENT || errno == libc::EINVAL) =>
            {
                // /proc/mounts unavailable and target is not mounted.
            }
            Err(errno) if target.allow_ebusy && errno == libc::EBUSY => {
                // Stock Mazda `sm_svclauncher -l jciUpdateS` holds `O_WRONLY` on
                // `/tmp/mnt/data_persist/reflash/reflash.log` by the time USB SD enumerates.
                // Attempt `FIFREEZE` (when non-root & supported by filesystem), then double-sync().
                let mut froze = false;
                if target.mount_point != "/" && ops.freeze_fs(&target.mount_point).is_ok() {
                    rollback.frozen.push(target.mount_point.clone());
                    froze = true;
                }
                ops.sync();
                eprintln!(
                    "WARN: quiesce_storage: {} busy (EBUSY, open stock fd); {}",
                    target.mount_point,
                    if froze {
                        "quiesced via FIFREEZE + sync()"
                    } else {
                        "flushed cleanly via double sync()"
                    }
                );
            }
            Err(errno) => {
                let err = io::Error::from_raw_os_error(errno);
                // Roll back any already-quiesced mounts before returning Err!
                let _ = restore_mounts_with_ops(ops, rollback);
                return Err(PlatformError::StorageQuiesce(format!(
                    "remount RO failed for {}: {err}",
                    target.mount_point
                )));
            }
        }
    }

    // Final global sync after all remounts/freezes.
    ops.sync();
    Ok(())
}

/// Restore all frozen and remounted-RO mounts back to active read-write state.
pub fn restore_mounts_with_ops(
    ops: &mut dyn QuiesceOps,
    rollback: &mut QuiesceRollbackState,
) -> Result<(), PlatformError> {
    let mut first_err: Option<PlatformError> = None;

    for target in rollback.frozen.drain(..).rev() {
        if let Err(errno) = ops.thaw_fs(&target)
            && first_err.is_none()
        {
            let err = io::Error::from_raw_os_error(errno);
            first_err = Some(PlatformError::StorageQuiesce(format!(
                "FITHAW restore failed for {target}: {err}"
            )));
        }
    }

    for target in rollback.remounted_ro.drain(..).rev() {
        if let Err(errno) = ops.remount_rw(&target)
            && first_err.is_none()
        {
            let err = io::Error::from_raw_os_error(errno);
            first_err = Some(PlatformError::StorageQuiesce(format!(
                "remount RW restore failed for {target}: {err}"
            )));
        }
    }

    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Parse a sysfs CPU directory name (`"cpu1"`, `"cpu2"`, ...) into a secondary CPU ID (`>= 1`).
/// Always returns `None` for `"cpu0"` (boot CPU) and non-numeric entries (`"cpufreq"`, `"cpuidle"`).
pub fn parse_secondary_cpu_id(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("cpu")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id = digits.parse::<u32>().ok()?;
    (id > 0).then_some(id)
}

/// Discover all secondary CPU `online` sysfs paths (`cpu1/online`, `cpu2/online`, ...) under
/// `cpu_sysfs_dir`, sorted ascending by CPU ID. Never includes `cpu0`.
pub fn discover_secondary_cpu_online_paths(cpu_sysfs_dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = fs::read_dir(cpu_sysfs_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(cpu_id) = parse_secondary_cpu_id(name_str) else {
            continue;
        };
        let cpu_dir = entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&cpu_dir) else {
            continue;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            continue;
        }
        let online_path = cpu_dir.join("online");
        if fs::symlink_metadata(&online_path).is_ok() {
            found.push((cpu_id, online_path));
        }
    }
    found.sort_by_key(|(cpu_id, _)| *cpu_id);
    found
}

/// Read a sysfs `cpu<N>/online` attribute (`"0"` or `"1"`) safely (`O_NOFOLLOW | O_CLOEXEC`).
fn read_sysfs_cpu_online(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut raw = String::new();
    file.take(17).read_to_string(&mut raw)?;
    if raw.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds 16-byte limit", path.display()),
        ));
    }
    match raw.trim() {
        "1" => Ok(true),
        "0" => Ok(false),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "unexpected cpu online value {other:?} in {}",
                path.display()
            ),
        )),
    }
}

/// Write `"0\n"` or `"1\n"` to an existing sysfs `cpu<N>/online` attribute (`O_NOFOLLOW | O_CLOEXEC`,
/// never `O_CREAT`).
fn write_sysfs_cpu_online(path: &Path, online: bool) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        ));
    }
    file.write_all(if online { b"1\n" } else { b"0\n" })
}

/// RAII guard that cleanly offlines secondary CPUs (`cpu[1..N]/online <- 0`) before soft-kexec
/// and automatically restores every offlined CPU back online (`1`) in reverse order on drop
/// (e.g., if `SYS_init_module` returns an error and we fall through to stock Mazda Connect).
#[derive(Debug)]
pub struct SecondaryCpuOfflineGuard {
    offlined_paths: Vec<PathBuf>,
}

impl SecondaryCpuOfflineGuard {
    const MAX_RETRIES: usize = 5;
    const RETRY_DELAY_MS: u64 = 20;

    /// Offline all currently-online secondary CPUs under `cpu_sysfs_dir`.
    ///
    /// - CPUs already reading `"0"` are untouched (and not re-onlined on rollback).
    /// - Transient `EBUSY`/`EAGAIN`/`EINTR` writes are retried briefly (up to 5 tries).
    /// - `ENOSYS`/`EOPNOTSUPP` (kernel without hotplug for that CPU) logs a warning and continues.
    /// - Any other error (symlink `ELOOP`, permission denied, readback staying `"1"`) fails closed
    ///   and immediately restores any CPUs already offlined via `Drop`.
    pub fn offline_all(cpu_sysfs_dir: &Path) -> Result<Self, PlatformError> {
        let mut guard = Self {
            offlined_paths: Vec::new(),
        };

        for (cpu_id, online_path) in discover_secondary_cpu_online_paths(cpu_sysfs_dir) {
            let is_online = match read_sysfs_cpu_online(&online_path) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(PlatformError::KexecFailed(format!(
                        "failed reading cpu{cpu_id} online state ({}): {e}",
                        online_path.display()
                    )));
                }
            };
            if !is_online {
                continue;
            }

            let mut succeeded = false;
            let mut unsupported = false;
            let mut last_err = String::new();
            let mut recorded_for_rollback = false;

            for attempt in 0..Self::MAX_RETRIES {
                match write_sysfs_cpu_online(&online_path, false) {
                    Ok(()) => {
                        if !recorded_for_rollback {
                            guard.offlined_paths.push(online_path.clone());
                            recorded_for_rollback = true;
                        }
                        match read_sysfs_cpu_online(&online_path) {
                            Ok(false) => {
                                succeeded = true;
                                break;
                            }
                            Ok(true) => {
                                last_err = format!(
                                    "cpu{cpu_id} ({}) remained online after writing 0",
                                    online_path.display()
                                );
                            }
                            Err(e) => {
                                last_err = format!(
                                    "failed confirming cpu{cpu_id} offline ({}): {e}",
                                    online_path.display()
                                );
                            }
                        }
                    }
                    Err(e)
                        if matches!(
                            e.raw_os_error(),
                            Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP)
                        ) =>
                    {
                        eprintln!(
                            "WARN: kexec_load_module: cpu{cpu_id} hotplug offline unsupported ({e}); continuing pinned to CPU0"
                        );
                        unsupported = true;
                        break;
                    }
                    Err(e)
                        if matches!(
                            e.raw_os_error(),
                            Some(libc::EBUSY) | Some(libc::EAGAIN) | Some(libc::EINTR)
                        ) =>
                    {
                        last_err = format!(
                            "transient error offlining cpu{cpu_id} ({}): {e}",
                            online_path.display()
                        );
                    }
                    Err(e) => {
                        return Err(PlatformError::KexecFailed(format!(
                            "failed to offline cpu{cpu_id} ({}): {e}",
                            online_path.display()
                        )));
                    }
                }
                if attempt + 1 < Self::MAX_RETRIES {
                    std::thread::sleep(std::time::Duration::from_millis(Self::RETRY_DELAY_MS));
                }
            }

            if !succeeded && !unsupported {
                return Err(PlatformError::KexecFailed(last_err));
            }
        }

        Ok(guard)
    }

    pub fn offlined_paths(&self) -> &[PathBuf] {
        &self.offlined_paths
    }
}

impl Drop for SecondaryCpuOfflineGuard {
    fn drop(&mut self) {
        for path in self.offlined_paths.drain(..).rev() {
            let _ = write_sysfs_cpu_online(&path, true);
        }
    }
}

/// Return `true` if a `/proc/<pid>/fd/*` symlink target refers to an i.MX6 PU-domain device
/// (Vivante GPU `/dev/galcore*` or CODA960 VPU `/dev/mxc_vpu*`).
///
/// Never matches display/VIP/watchdog devices (`/dev/fb*`, `/dev/spidev*`, `/dev/cmu_io`, etc.)
/// so `lvds_service` and `vim_app` (`DO_WDI`) continue uninterrupted.
pub fn is_pu_device_path(target: &str) -> bool {
    let clean = target.strip_suffix(" (deleted)").unwrap_or(target);
    clean == "/dev/galcore"
        || clean == "/dev/graphics/galcore"
        || clean == "/dev/mxc_vpu"
        || clean
            .strip_prefix("/dev/galcore")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        || clean
            .strip_prefix("/dev/mxc_vpu")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// Parse the single-character Linux process state from `/proc/<pid>/stat` (e.g. `'R'`, `'S'`,
/// `'D'`, `'T'`, `'t'`, `'Z'`). Uses the last `')'` so process names containing spaces or
/// parentheses are parsed unambiguously.
pub fn parse_proc_stat_state(raw: &str) -> Option<char> {
    let close_paren = raw.rfind(')')?;
    raw[close_paren + 1..].trim_start().chars().next()
}

/// Read whether every thread of `pid` under `proc_dir` is already stopped (`'T'`/`'t'`) or exited.
/// Returns `Ok(true)` if the process is gone or all threads are stopped, `Ok(false)` if any thread
/// is still runnable/sleeping/in-syscall (`'R'`/`'S'`/`'D'`).
pub fn is_pid_fully_stopped_or_gone(proc_dir: &Path, pid: u32) -> bool {
    let pid_dir = proc_dir.join(pid.to_string());
    if !pid_dir.exists() {
        return true;
    }
    let task_dir = pid_dir.join("task");
    if let Ok(tasks) = fs::read_dir(&task_dir) {
        let mut saw_task = false;
        for entry in tasks.flatten() {
            saw_task = true;
            let stat_path = entry.path().join("stat");
            if let Ok(raw) = read_bounded_to_string(&stat_path, 4096)
                && let Some(st) = parse_proc_stat_state(&raw)
                && !matches!(st, 'T' | 't' | 'Z' | 'X')
            {
                return false;
            }
        }
        if saw_task {
            return true;
        }
    }
    match read_bounded_to_string(&pid_dir.join("stat"), 4096) {
        Ok(raw) => match parse_proc_stat_state(&raw) {
            Some(st) => matches!(st, 'T' | 't' | 'Z' | 'X'),
            None => false,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Extract the optional pathname column from a Linux `/proc/<pid>/maps` line
/// (`addr perms offset dev inode    pathname...`), resilient to arbitrary column padding
/// while preserving trailing `" (deleted)"` markers.
fn proc_maps_pathname(line: &str) -> Option<&str> {
    let mut s = line.trim_start();
    for _ in 0..5 {
        let end = s.find(char::is_whitespace)?;
        s = s[end..].trim_start();
    }
    let path = s.trim_end();
    (!path.is_empty()).then_some(path)
}

/// Return `true` if `pid_dir` (`/proc/<pid>`) currently references a PU-domain device via either
/// an open `/proc/<pid>/fd/*` descriptor or a `/proc/<pid>/maps` mapping.
fn pid_dir_holds_pu_device(pid_dir: &Path) -> bool {
    if let Ok(fds) = fs::read_dir(pid_dir.join("fd")) {
        for fd_entry in fds.flatten() {
            if let Ok(target) = fs::read_link(fd_entry.path())
                && let Some(target_str) = target.to_str()
                && is_pu_device_path(target_str)
            {
                return true;
            }
        }
    }
    if let Ok(maps) = read_bounded_to_string(&pid_dir.join("maps"), 256 * 1024) {
        for line in maps.lines() {
            if let Some(pathname) = proc_maps_pathname(line)
                && is_pu_device_path(pathname)
            {
                return true;
            }
        }
    }
    false
}

/// Discover all live userspace PIDs (`pid > 1`, not in `exclude_pids`, not already stopped/zombie)
/// under `proc_dir` holding an open fd or mapping to a PU-domain device (`/dev/galcore*` or `/dev/mxc_vpu*`).
pub fn discover_pu_client_pids(proc_dir: &Path, exclude_pids: &[u32]) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || exclude_pids.contains(&pid) {
            continue;
        }
        // Skip processes already stopped/zombie so we never spuriously SIGCONT them on rollback.
        let pid_dir = entry.path();
        if let Ok(raw_stat) = read_bounded_to_string(&pid_dir.join("stat"), 4096)
            && let Some(st) = parse_proc_stat_state(&raw_stat)
            && matches!(st, 'T' | 't' | 'Z' | 'X')
        {
            continue;
        }
        if pid_dir_holds_pu_device(&pid_dir) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    pids
}

/// Signal/sleep abstraction for [`PuClientQuiesceGuard`] (enables deterministic host testing
/// without signaling arbitrary OS processes).
pub trait ProcessQuiesceOps {
    /// Send `SIGSTOP` to `pid`; returns `Ok(true)` if delivered, `Ok(false)` if process exited (`ESRCH`).
    fn sigstop(&mut self, pid: u32) -> io::Result<bool>;
    /// Send `SIGCONT` to `pid` (best-effort rollback).
    fn sigcont(&mut self, pid: u32);
    /// Sleep for `ms` milliseconds.
    fn sleep_ms(&mut self, ms: u64);
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxProcessQuiesceOps;

#[cfg(target_os = "linux")]
impl ProcessQuiesceOps for LinuxProcessQuiesceOps {
    fn sigstop(&mut self, pid: u32) -> io::Result<bool> {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return Ok(false);
        };
        if raw_pid <= 1 {
            return Ok(false);
        }
        let rc = unsafe { libc::kill(raw_pid, libc::SIGSTOP) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        Err(err)
    }

    fn sigcont(&mut self, pid: u32) {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid)
            && raw_pid > 1
        {
            unsafe {
                let _ = libc::kill(raw_pid, libc::SIGCONT);
            }
        }
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// RAII guard that pauses active userspace Vivante GC2000/GC320/GC355 (`/dev/galcore`) and
/// CODA960 VPU (`/dev/mxc_vpu`) clients via `SIGSTOP` and waits for in-flight AXI GPU/VPU bursts
/// to drain idle BEFORE `oc_kexec_jump.ko` asserts `SRC_SCR.pu_rst` + `GPC_CNTR.gpu_vpu_pdn_req`!
///
/// Asserting i.MX6Q PU reset / GPC power-gate mid-GC2000 AXI burst deadlocks the NIC-301 AXI
/// interconnect permanently between breadcrumbs `'P'` and `'Q'`. On any kexec error rollback,
/// `Drop` sends `SIGCONT` to every process we paused (that is still in stopped `'T'` state) so
/// stock Mazda Connect UI resumes cleanly.
pub struct PuClientQuiesceGuard<O: ProcessQuiesceOps> {
    proc_dir: PathBuf,
    stopped_pids: Vec<u32>,
    ops: O,
}

impl<O: ProcessQuiesceOps> PuClientQuiesceGuard<O> {
    const STOP_WAIT_POLL_MS: u64 = 5;
    const STOP_WAIT_MAX_POLLS: usize = 30; // up to 150 ms for threads to exit ioctl -> T state
    const HW_DRAIN_MS: u64 = 150; // allow in-flight GC2000/VPU command buffers to finish idle
    const MAX_SCAN_PASSES: usize = 2;

    /// Discover, `SIGSTOP`, and drain all active PU-domain clients under `proc_dir`.
    pub fn quiesce(proc_dir: &Path, exclude_pids: &[u32], mut ops: O) -> Self {
        let mut stopped_pids: Vec<u32> = Vec::new();

        for _pass in 0..Self::MAX_SCAN_PASSES {
            let candidates = discover_pu_client_pids(proc_dir, exclude_pids);
            let mut newly_stopped = Vec::new();
            for pid in candidates {
                if stopped_pids.contains(&pid) {
                    continue;
                }
                match ops.sigstop(pid) {
                    Ok(true) => {
                        stopped_pids.push(pid);
                        newly_stopped.push(pid);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!(
                            "WARN: kexec_load_module: failed SIGSTOP on PU client pid {pid}: {e}"
                        );
                    }
                }
            }
            if newly_stopped.is_empty() {
                break;
            }
            // Wait until every newly signaled process reaches stopped ('T') state across all
            // threads so no thread remains mid-ioctl(/dev/galcore) submitting a new GPU command.
            for _ in 0..Self::STOP_WAIT_MAX_POLLS {
                if newly_stopped
                    .iter()
                    .all(|&pid| is_pid_fully_stopped_or_gone(proc_dir, pid))
                {
                    break;
                }
                ops.sleep_ms(Self::STOP_WAIT_POLL_MS);
            }
            // Let any already-queued GC2000/GC320/VPU hardware command buffer drain 100% idle.
            ops.sleep_ms(Self::HW_DRAIN_MS);
        }

        Self {
            proc_dir: proc_dir.to_path_buf(),
            stopped_pids,
            ops,
        }
    }

    pub fn stopped_pids(&self) -> &[u32] {
        &self.stopped_pids
    }

    pub fn ops(&self) -> &O {
        &self.ops
    }
}

impl<O: ProcessQuiesceOps> Drop for PuClientQuiesceGuard<O> {
    fn drop(&mut self) {
        for pid in self.stopped_pids.drain(..).rev() {
            // Only send SIGCONT if the PID still exists AND is either in stopped ('T'/'t') state
            // or still holds a PU device fd/mapping (guards against signaling an unrelated reused
            // PID while still resuming a client transiently in 'D' state at drop time).
            let pid_dir = self.proc_dir.join(pid.to_string());
            let still_ours = match read_bounded_to_string(&pid_dir.join("stat"), 4096) {
                Ok(raw) => {
                    matches!(parse_proc_stat_state(&raw), Some('T' | 't'))
                        || pid_dir_holds_pu_device(&pid_dir)
                }
                Err(_) => false,
            };
            if still_ours {
                self.ops.sigcont(pid);
            }
        }
    }
}

/// RAII guard that pins the calling thread strictly to CPU 0 (`sched_setaffinity`) before
/// offlining secondary CPUs and invoking `SYS_init_module(oc_kexec_jump.ko)`.
///
/// Running `oc_kexec_jump.ko` on CPU 1 causes CPU 1 to stop CPU 0 via `smp_send_stop()` and
/// then hardware-reset itself via `SRC_SCR.CORE1_ENABLE = 0`! On error rollback, `Drop`
/// restores the previous CPU affinity mask cleanly.
#[cfg(target_os = "linux")]
struct Cpu0AffinityGuard {
    prev_set: Option<libc::cpu_set_t>,
}

#[cfg(target_os = "linux")]
impl Cpu0AffinityGuard {
    fn pin_current_thread_to_cpu0() -> Result<Self, PlatformError> {
        let mut prev_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        let have_prev = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut prev_set) == 0
        };

        let mut target_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::CPU_ZERO(&mut target_set);
            libc::CPU_SET(0, &mut target_set);
        }

        let rc = unsafe {
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &target_set)
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(PlatformError::KexecFailed(format!(
                "sched_setaffinity(CPU0) failed (refusing unsafe non-CPU0 kexec): {err}"
            )));
        }

        let guard = Self {
            prev_set: have_prev.then_some(prev_set),
        };

        // Confirm migration onto CPU 0 completed (ARM EABI SYS_getcpu #345, Linux >= 2.6.19).
        let cpu = unsafe { libc::sched_getcpu() };
        if cpu > 0 {
            return Err(PlatformError::KexecFailed(format!(
                "thread remained on CPU {cpu} after sched_setaffinity(CPU0)"
            )));
        }

        Ok(guard)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Cpu0AffinityGuard {
    fn drop(&mut self) {
        if let Some(ref prev) = self.prev_set {
            unsafe {
                let _ = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), prev);
            }
        }
    }
}

/// RAII volatile `/dev/mem` mapping strictly confined to the 8 KiB trampoline + `"GLK2"`
/// handoff descriptor pages (`0x37ff0000..0x37ff2000`).
#[cfg(target_os = "linux")]
struct MappedDevMem {
    ptr: *mut u32,
    byte_len: usize,
}

#[cfg(target_os = "linux")]
impl MappedDevMem {
    fn open_and_map(
        path: &Path,
        phys_offset: u64,
        map_bytes: usize,
    ) -> Result<Self, PlatformError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

        if !phys_offset.is_multiple_of(4096) || map_bytes != HDR_MAP_BYTES {
            return Err(PlatformError::KernelStaging(format!(
                "invalid /dev/mem mapping request: offset=0x{phys_offset:x} len={map_bytes} (expected {HDR_MAP_BYTES})"
            )));
        }
        let end_offset = phys_offset.checked_add(map_bytes as u64).ok_or_else(|| {
            PlatformError::KernelStaging("mapping offset + len overflow".to_string())
        })?;
        let off = libc::off_t::try_from(phys_offset).map_err(|_| {
            PlatformError::KernelStaging(format!("phys_offset 0x{phys_offset:x} overflows off_t"))
        })?;

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| {
                PlatformError::KernelStaging(format!("open {} failed: {e}", path.display()))
            })?;

        let meta = file.metadata().map_err(|e| {
            PlatformError::KernelStaging(format!("fstat {} failed: {e}", path.display()))
        })?;
        let ft = meta.file_type();
        if ft.is_char_device() {
            // Real `/dev/mem`: strictly confined to the 8 KiB GLK2 header window [0x37ff0000, 0x37ff2000).
            if phys_offset != PHYS_TRAMP || map_bytes != HDR_MAP_BYTES {
                return Err(PlatformError::KernelStaging(format!(
                    "refusing char device mapping [0x{phys_offset:x}, 0x{end_offset:x}) outside GLK2 header window [0x{PHYS_TRAMP:x}, 0x{:x})",
                    PHYS_TRAMP + (HDR_MAP_BYTES as u64)
                )));
            }
        } else if ft.is_file() {
            // Regular backing file (Linux test harness): enforce length >= end_offset to prevent SIGBUS!
            if meta.len() < end_offset {
                return Err(PlatformError::KernelStaging(format!(
                    "backing file {} too small ({} bytes < required {end_offset} bytes)",
                    path.display(),
                    meta.len()
                )));
            }
        } else {
            return Err(PlatformError::KernelStaging(format!(
                "refusing non-char/non-regular staging target {} (block devices, FIFOs, sockets, dirs forbidden)",
                path.display()
            )));
        }

        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            return Err(PlatformError::KernelStaging(format!(
                "mmap({}, offset=0x{phys_offset:x}, len={map_bytes}) failed: {err}",
                path.display()
            )));
        }

        Ok(Self {
            ptr: raw.cast::<u32>(),
            byte_len: map_bytes,
        })
    }
}

#[cfg(target_os = "linux")]
impl StagingRegion for MappedDevMem {
    fn len_words(&self) -> usize {
        self.byte_len / 4
    }

    fn read_word(&self, word_idx: usize) -> u32 {
        assert!(word_idx < self.len_words(), "MappedDevMem read OOB");
        unsafe { std::ptr::read_volatile(self.ptr.add(word_idx)) }
    }

    fn write_word(&mut self, word_idx: usize, val: u32) {
        assert!(word_idx < self.len_words(), "MappedDevMem write OOB");
        unsafe { std::ptr::write_volatile(self.ptr.add(word_idx), val) }
    }
}

#[cfg(target_os = "linux")]
impl Drop for MappedDevMem {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.cast::<libc::c_void>(), self.byte_len);
        }
    }
}

/// Real Linux `mount(2)` / `sync(2)` / `FIFREEZE` / `FITHAW` implementation of [`QuiesceOps`].
#[cfg(target_os = "linux")]
struct LinuxQuiesceOps;

#[cfg(target_os = "linux")]
impl LinuxQuiesceOps {
    // Linux `<linux/fs.h>`:
    //   FIFREEZE = _IOWR('X', 119, int) = 0xC0045877
    //   FITHAW   = _IOWR('X', 120, int) = 0xC0045878
    const FIFREEZE: libc::c_ulong = 0xC004_5877;
    const FITHAW: libc::c_ulong = 0xC004_5878;

    fn run_fs_ioctl(mount_point: &str, request: libc::c_ulong) -> Result<(), i32> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(mount_point)
            .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))?;
        let rc = unsafe { libc::ioctl(dir.as_raw_fd(), request as _, 0 as libc::c_int) };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl QuiesceOps for LinuxQuiesceOps {
    fn sync(&mut self) {
        unsafe {
            libc::sync();
        }
    }

    fn remount_ro(&mut self, mount_point: &str) -> Result<(), i32> {
        use std::ffi::CString;

        let c_target = CString::new(mount_point).map_err(|_| libc::EINVAL)?;
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                c_target.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT | libc::MS_RDONLY,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }

    fn remount_rw(&mut self, mount_point: &str) -> Result<(), i32> {
        use std::ffi::CString;

        let c_target = CString::new(mount_point).map_err(|_| libc::EINVAL)?;
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                c_target.as_ptr(),
                std::ptr::null(),
                libc::MS_REMOUNT,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        Ok(())
    }

    fn freeze_fs(&mut self, mount_point: &str) -> Result<(), i32> {
        Self::run_fs_ioctl(mount_point, Self::FIFREEZE)
    }

    fn thaw_fs(&mut self, mount_point: &str) -> Result<(), i32> {
        Self::run_fs_ioctl(mount_point, Self::FITHAW)
    }
}

/// RAII guard holding the contiguous `GLK2` userspace payload pinned in RAM (`mlock`) across
/// Step 6b -> Step 7 `SYS_init_module(oc_kexec_jump.ko)`, automatically `munlock`ing on drop.
#[cfg(target_os = "linux")]
struct PinnedStagePayload {
    buffer: AlignedStagePayload,
    locked: bool,
}

#[cfg(target_os = "linux")]
impl PinnedStagePayload {
    fn pin(buffer: AlignedStagePayload) -> Self {
        let rc = unsafe { libc::mlock(buffer.as_ptr().cast::<libc::c_void>(), buffer.byte_len()) };
        Self {
            buffer,
            locked: rc == 0,
        }
    }

    fn as_ptr(&self) -> *const u8 {
        self.buffer.as_ptr()
    }
}

#[cfg(target_os = "linux")]
impl Drop for PinnedStagePayload {
    fn drop(&mut self) {
        if self.locked {
            unsafe {
                let _ = libc::munlock(
                    self.buffer.as_ptr().cast::<libc::c_void>(),
                    self.buffer.byte_len(),
                );
            }
        }
    }
}

/// Real Linux platform implementation (ARMv7 Linux 3.0.35 carrier & mainline Linux 7).
#[cfg(target_os = "linux")]
pub struct LinuxPlatform {
    cfg: PlatformConfig,
    /// Tracks mounts transitioned RO or frozen during `quiesce_storage()` for rollback.
    quiesce_rollback: QuiesceRollbackState,
    /// Tracks whether `stage_kernel_cached_v2()` mapped/touched the DDR3 handoff header.
    staged_in_ram: bool,
    /// Tracks whether `stage_vault_for_boot()` wrote a `GLV1` vault into DDR3 `0x37ff2000`.
    vault_staged_in_ram: bool,
    /// Contiguous `mlock`ed userspace payload kept alive across `SYS_init_module` in `GLK2` mode.
    pinned_v2_payload: Option<PinnedStagePayload>,
}

#[cfg(target_os = "linux")]
impl Drop for LinuxPlatform {
    fn drop(&mut self) {
        // Defense in depth: never leave a frozen filesystem wedged if dropped before kexec.
        if !self.quiesce_rollback.frozen.is_empty() {
            let mut ops = LinuxQuiesceOps;
            for target in self.quiesce_rollback.frozen.drain(..).rev() {
                let _ = ops.thaw_fs(&target);
            }
        }
    }
}

#[cfg(target_os = "linux")]
impl LinuxPlatform {
    pub fn new(cfg: PlatformConfig) -> Self {
        Self {
            cfg,
            quiesce_rollback: QuiesceRollbackState::default(),
            staged_in_ram: false,
            vault_staged_in_ram: false,
            pinned_v2_payload: None,
        }
    }

    fn read_reverse_gpio(&self) -> Result<bool, PlatformError> {
        let explicit_override = self
            .cfg
            .explicit_reverse_polarity
            .then_some(self.cfg.reverse_active_low);

        // 1. Try existing candidate paths first without mutating sysfs.
        for path in &self.cfg.reverse_gpio_paths {
            if path.exists() {
                let raw = read_bounded_to_string(path, 64).map_err(|e| {
                    PlatformError::ReverseProbe(format!("failed reading {}: {e}", path.display()))
                })?;
                let eff_active_low =
                    resolve_gpio_active_low(path, self.cfg.reverse_active_low, explicit_override)
                        .map_err(PlatformError::ReverseProbe)?;
                return parse_gpio_value(&raw, eff_active_low)
                    .map_err(|e| PlatformError::ReverseProbe(format!("{}: {e}", path.display())));
            }
        }

        // 2. Fallback: temporarily export GPIO 43 (DI_VIP_SHIFTR), read it, and ALWAYS
        //    unexport it afterward so stock Mazda `cmu_io`/`vim_app` never hits `-EBUSY`!
        //    Freshly exported raw `gpio43` has `active_low = 0` (raw hardware active-HIGH),
        //    while explicit `--reverse-active-low` / `--reverse-active-high` still takes precedence!
        if let Some(gpio_num) = self.cfg.reverse_gpio_export_num {
            let export_path = Path::new("/sys/class/gpio/export");
            let unexport_path = Path::new("/sys/class/gpio/unexport");
            let fallback = PathBuf::from(format!("/sys/class/gpio/gpio{gpio_num}/value"));
            if export_path.exists()
                && !fallback.exists()
                && fs::write(export_path, format!("{gpio_num}\n")).is_ok()
            {
                let result = if fallback.exists() {
                    resolve_gpio_active_low(&fallback, false, explicit_override)
                        .map_err(PlatformError::ReverseProbe)
                        .and_then(|eff_active_low| {
                            read_bounded_to_string(&fallback, 64)
                                .map_err(|e| {
                                    PlatformError::ReverseProbe(format!(
                                        "failed reading exported {}: {e}",
                                        fallback.display()
                                    ))
                                })
                                .and_then(|raw| {
                                    parse_gpio_value(&raw, eff_active_low).map_err(|e| {
                                        PlatformError::ReverseProbe(format!(
                                            "{}: {e}",
                                            fallback.display()
                                        ))
                                    })
                                })
                        })
                } else {
                    Err(PlatformError::ReverseProbe(format!(
                        "exported gpio{gpio_num} value node did not appear"
                    )))
                };
                // Unconditionally release our temporary export before returning.
                let _ = fs::write(unexport_path, format!("{gpio_num}\n"));
                return result;
            }
        }

        let tried: Vec<String> = self
            .cfg
            .reverse_gpio_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        Err(PlatformError::ReverseProbe(format!(
            "no Reverse GPIO sysfs node found (tried: {})",
            tried.join(", ")
        )))
    }

    fn check_evdev_hold_back(&self) -> bool {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        // Linux asm-generic/ioctl.h:
        //   EVIOCGKEY(len) = _IOC(_IOC_READ=2, 'E'=0x45, 0x18, len)
        // With len = 96 bytes (covers KEY_MAX = 0x2ff = 767):
        //   (2 << 30) | (96 << 16) | (0x45 << 8) | 0x18 = 0x80604518
        const KEY_BYTES: usize = 96;
        const EVIOCGKEY_96: libc::c_ulong = (2u32 << 30) as libc::c_ulong
            | ((KEY_BYTES as libc::c_ulong) << 16)
            | ((b'E' as libc::c_ulong) << 8)
            | 0x18;

        let Ok(entries) = fs::read_dir(&self.cfg.input_dev_dir) else {
            return false;
        };

        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("event") {
                continue;
            }
            let Ok(file) = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(entry.path())
            else {
                continue;
            };
            let mut key_bits = [0u8; KEY_BYTES];
            let rc =
                unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGKEY_96 as _, key_bits.as_mut_ptr()) };
            if rc < 0 {
                continue;
            }
            for &code in &self.cfg.escape_keycodes {
                let byte_idx = (code as usize) / 8;
                let bit_mask = 1u8 << ((code as usize) % 8);
                if byte_idx < KEY_BYTES && (key_bits[byte_idx] & bit_mask) != 0 {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(target_os = "linux")]
impl ChainloadPlatform for LinuxPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        self.read_reverse_gpio()
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        match hatch {
            EscapeHatch::None => Ok(false),
            EscapeHatch::HoldBack => {
                if std::env::var("MZD_ESCAPE_HATCH").as_deref() == Ok("1")
                    || std::env::var("GREENLIGHT_ESCAPE_HATCH").as_deref() == Ok("1")
                {
                    return Ok(true);
                }
                if self.cfg.escape_flag_paths.iter().any(|p| p.exists()) {
                    return Ok(true);
                }
                Ok(self.check_evdev_hold_back())
            }
        }
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        let resolved_mount = fs::canonicalize(&self.cfg.quiesce_mount_path)
            .unwrap_or_else(|_| self.cfg.quiesce_mount_path.clone());
        let raw_target = resolved_mount.to_str().ok_or_else(|| {
            PlatformError::StorageQuiesce("non-UTF-8 quiesce mount path".to_string())
        })?;

        let resolved_boot: Option<String> = match self.cfg.boot_mount_path {
            Some(ref boot_path) => {
                let canon = fs::canonicalize(boot_path).unwrap_or_else(|_| boot_path.clone());
                let s = canon.to_str().ok_or_else(|| {
                    PlatformError::StorageQuiesce("non-UTF-8 boot mount path".to_string())
                })?;
                Some(s.to_string())
            }
            None => None,
        };

        let proc_mounts = read_bounded_to_string(&self.cfg.proc_mounts_path, 1024 * 1024).ok();
        let targets = plan_quiesce_targets(
            proc_mounts.as_deref(),
            resolved_boot.as_deref(),
            raw_target,
            self.cfg.tolerate_busy_stock_quiesce,
        );

        let mut ops = LinuxQuiesceOps;
        quiesce_mounts_with_ops(&targets, &mut ops, &mut self.quiesce_rollback)
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        let mut ops = LinuxQuiesceOps;
        restore_mounts_with_ops(&mut ops, &mut self.quiesce_rollback)
    }

    fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        let ptr_addr = prepared.buffer.as_ptr() as usize as u64;
        if ptr_addr == 0
            || !ptr_addr.is_multiple_of(4)
            || ptr_addr >= USER_VADDR_LIMIT_32
            || (plan.payload_aligned_bytes as u64) > (USER_VADDR_LIMIT_32 - ptr_addr)
        {
            return Err(PlatformError::UnsupportedHost(format!(
                "GLK2 cached staging requires a 32-bit userspace virtual address below 0x{USER_VADDR_LIMIT_32:08x} (got 0x{ptr_addr:x})"
            )));
        }

        let pinned = PinnedStagePayload::pin(prepared.buffer);
        let user_vaddr = pinned.as_ptr() as usize as u32;
        // Map ONLY the 8 KiB trampoline + handoff header pages (0x37ff0000..0x37ff2000):
        // ZERO bulk uncached /dev/mem writes!
        let mut mapped = MappedDevMem::open_and_map(
            &self.cfg.dev_mem_path,
            self.cfg.dev_mem_phys_offset,
            HDR_MAP_BYTES,
        )?;
        self.staged_in_ram = true;
        if prepared.stock_pid1 && self.cfg.ibc_emu_mode.is_enabled() {
            clear_handoff_header(&mut mapped);
            self.staged_in_ram = false;
            return Err(PlatformError::KernelStaging(
                "GLKX_FLAG_STOCK_PID1 is mutually exclusive with IBC emulation".to_string(),
            ));
        }
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot, self.cfg.ibc_emu_mode)
        };
        let summary = write_glk2_handoff_header_with_flags(
            &mut mapped,
            plan,
            prepared.fnv1a,
            user_vaddr,
            flags,
            std::process::id(),
        )
        .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;
        self.pinned_v2_payload = Some(pinned);
        Ok(summary)
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.pinned_v2_payload = None;
        if !self.staged_in_ram {
            return Ok(());
        }
        self.staged_in_ram = false;
        let mut mapped = MappedDevMem::open_and_map(
            &self.cfg.dev_mem_path,
            self.cfg.dev_mem_phys_offset,
            HDR_MAP_BYTES,
        )?;
        clear_handoff_header(&mut mapped);
        Ok(())
    }

    fn stage_vault_for_boot(&mut self, boot_dir: &Path) -> Result<usize, PlatformError> {
        let mut resolved_blob: Option<Vec<u8>> = None;

        // 1. Explicit `--vault-file` or `<boot_dir>/mzd-vault.bin` (with read-only legacy fallback).
        let file_cand = self.cfg.vault_file.clone().unwrap_or_else(|| {
            let primary = boot_dir.join(DEFAULT_VAULT_CACHE_FILENAME);
            if primary.exists() {
                primary
            } else {
                let legacy = boot_dir.join(LEGACY_VAULT_CACHE_FILENAME);
                if legacy.exists() { legacy } else { primary }
            }
        });
        if file_cand.exists() {
            match load_vault_cache_file(&file_cand) {
                Ok(b) => resolved_blob = Some(b),
                Err(e) => {
                    eprintln!(
                        "WARN: stage_vault_for_boot: ignoring invalid vault cache {} ({e}); Linux 7 will fall back to /dev/sda4",
                        file_cand.display()
                    );
                }
            }
        }

        // 2. Optional `--vault-dir` (`GL_DATA` directory) fallback when no pre-packed cache exists.
        if resolved_blob.is_none()
            && let Some(ref vdir) = self.cfg.vault_dir
        {
            let sources = VaultPackSources {
                data_dir: Some(vdir.clone()),
                ..VaultPackSources::default()
            };
            match collect_vault_bundle(&sources).and_then(|b| {
                if b.is_empty() {
                    Ok(Vec::new())
                } else {
                    b.encode()
                }
            }) {
                Ok(b) if !b.is_empty() => resolved_blob = Some(b),
                Ok(_) => {}
                Err(e) => {
                    eprintln!(
                        "WARN: stage_vault_for_boot: skipping vault dir {} ({e}); Linux 7 will fall back to /dev/sda4",
                        vdir.display()
                    );
                }
            }
        }

        let staged_len = resolved_blob.as_ref().map_or(0, Vec::len);
        let write_res = write_vault_handoff_mem(
            &self.cfg.dev_mem_path,
            self.cfg.vault_phys_offset,
            resolved_blob.as_deref(),
        );
        if let Some(ref mut b) = resolved_blob {
            zeroize_bytes(b);
        }
        write_res?;
        self.vault_staged_in_ram = staged_len > 0;
        Ok(staged_len)
    }

    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        if !self.vault_staged_in_ram {
            return Ok(());
        }
        self.vault_staged_in_ram = false;
        write_vault_handoff_mem(&self.cfg.dev_mem_path, self.cfg.vault_phys_offset, None)
    }

    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        use std::ffi::CString;

        if req.module_bytes.is_empty() {
            return Err(PlatformError::KexecFailed(
                "refusing to load empty kexec module".to_string(),
            ));
        }
        let c_params = CString::new(req.module_params).map_err(|_| {
            PlatformError::KexecFailed("module_params contains interior NUL".to_string())
        })?;

        // 1. Pause & drain active userspace Vivante GC2000/GC320/GC355 (/dev/galcore*) and
        //    CODA960 VPU (/dev/mxc_vpu*) clients BEFORE offlining secondary CPUs or invoking
        //    SYS_init_module(oc_kexec_jump.ko) so all in-flight GPU/VPU AXI bursts finish idle
        //    before oc_kexec_jump.ko asserts SRC_SCR.pu_rst + GPC_CNTR.gpu_vpu_pdn_req ('P'->'Q')!
        //    Declared FIRST so on any error rollback Rust drops guards in exact reverse order:
        //      (a) `_cpu_offline_guard` re-onlines cpu[N..1]
        //      (b) `_cpu0_guard` restores original multi-CPU affinity
        //      (c) `_pu_quiesce_guard` sends SIGCONT so stock Mazda UI resumes cleanly!
        let self_pid = std::process::id();
        let parent_pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
        let exclude_pids = [self_pid, parent_pid];
        let _pu_quiesce_guard = PuClientQuiesceGuard::quiesce(
            &self.cfg.proc_dir,
            &exclude_pids,
            LinuxProcessQuiesceOps,
        );

        // 1b. Pause Stock `74.00.324A`'s `lvds_service` (`SIGSTOP` -> RAII `SIGCONT` on error
        //     rollback) and disarm BOTH MAX9259 (0x80) and MAX9260 (0x90) HDCP with PWM=0 over
        //     `/dev/ttymxc0` BEFORE offlining CPUs or invoking `SYS_init_module(oc_kexec_jump.ko)`.
        //     Covers BOTH warm-Stock `boot` (`Try`) AND `kexec-stock --via-kexec-module`
        //     (`Install` / `Resume` / `Restore`) from a single choke point!
        let _lvds_guard = crate::kexec_stock::LvdsServicePauseGuard::pause_matching(
            &self.cfg.proc_dir,
            crate::kexec_stock::STOCK_LVDS_SERVICE_COMM,
            self_pid,
            LinuxProcessQuiesceOps,
        );
        crate::kexec_stock::blank_lvds_backlight_with_stopped_count(
            _lvds_guard.stopped_pids().len(),
        );

        // 2. Pin this thread strictly to CPU 0 BEFORE offlining secondary CPUs or invoking
        //    SYS_init_module(oc_kexec_jump.ko).
        let _cpu0_guard = Cpu0AffinityGuard::pin_current_thread_to_cpu0()?;

        // 3. Cleanly offline secondary CPUs (/sys/devices/system/cpu/cpu[1..N]/online <- 0) so
        //    stock Linux 3.0.35 runs imx_cpu_die() (L1 clean+invalidate, ACTLR.SMP=0, SCU
        //    coherency exit, WFI) BEFORE oc_kexec_jump.ko clears SRC_SCR.CORE1_ENABLE!
        let _cpu_offline_guard = SecondaryCpuOfflineGuard::offline_all(&self.cfg.cpu_sysfs_dir)?;

        // 4. Use SYS_init_module (ARM EABI #128), NOT SYS_finit_module (added in Linux 3.8),
        //    for full compatibility with stock Mazda Connect Linux 3.0.35!
        //    Note: Mazda Gen-1 v1 `oc_kexec.ko` embeds `zImage+dtb` via `.incbin` and reads
        //    bootargs from DTB `chosen/bootargs`; `req.module_params` forwards any CLI overrides.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_init_module,
                req.module_bytes.as_ptr(),
                req.module_bytes.len() as libc::c_ulong,
                c_params.as_ptr(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::KexecFailed(format!(
                "SYS_init_module({}) failed: {err}",
                req.module_path.display()
            )));
        }
        Ok(())
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.cfg.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.cfg.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.cfg.skip_bootloop_tracking
    }
}

/// Non-Linux host stub (macOS/desktop): allows `dry-run` testing against local files
/// while failing closed on missing explicit `--reverse-gpio` paths and live kexec.
#[cfg(not(target_os = "linux"))]
pub struct HostStubPlatform {
    cfg: PlatformConfig,
}

#[cfg(not(target_os = "linux"))]
impl HostStubPlatform {
    pub fn new(cfg: PlatformConfig) -> Self {
        Self { cfg }
    }
}

#[cfg(not(target_os = "linux"))]
impl ChainloadPlatform for HostStubPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        let explicit_override = self
            .cfg
            .explicit_reverse_polarity
            .then_some(self.cfg.reverse_active_low);
        for path in &self.cfg.reverse_gpio_paths {
            if path.exists() {
                let raw = read_bounded_to_string(path, 64).map_err(|e| {
                    PlatformError::ReverseProbe(format!("failed reading {}: {e}", path.display()))
                })?;
                let eff_active_low =
                    resolve_gpio_active_low(path, self.cfg.reverse_active_low, explicit_override)
                        .map_err(PlatformError::ReverseProbe)?;
                return parse_gpio_value(&raw, eff_active_low)
                    .map_err(|e| PlatformError::ReverseProbe(format!("{}: {e}", path.display())));
            }
        }
        if self.cfg.explicit_reverse_gpio {
            let tried: Vec<String> = self
                .cfg
                .reverse_gpio_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            return Err(PlatformError::ReverseProbe(format!(
                "explicit Reverse GPIO path not found: {}",
                tried.join(", ")
            )));
        }
        Ok(false)
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        match hatch {
            EscapeHatch::None => Ok(false),
            EscapeHatch::HoldBack => {
                if std::env::var("MZD_ESCAPE_HATCH").as_deref() == Ok("1")
                    || std::env::var("GREENLIGHT_ESCAPE_HATCH").as_deref() == Ok("1")
                {
                    return Ok(true);
                }
                Ok(self.cfg.escape_flag_paths.iter().any(|p| p.exists()))
            }
        }
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "storage quiesce (MS_REMOUNT|MS_RDONLY) requires Linux".to_string(),
        ))
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kexec_load_module(&mut self, _req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "SYS_init_module kexec handoff requires Linux ARMv7".to_string(),
        ))
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.cfg.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.cfg.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.cfg.skip_bootloop_tracking
    }
}

/// Read the 8 KiB `GLV1` RAM vault handoff slot from physical memory (default `/dev/mem` at
/// `0x37ff2000`) or a regular backing file (for host tests), optionally zero-scrubbing the slot
/// immediately after reading so secret pairing keys never linger in DDR3 (#45).
///
/// Safety invariants:
/// - Opens with `O_NOFOLLOW | O_CLOEXEC` (and `O_SYNC` for char devices).
/// - On a real char device (`/dev/mem`), strictly refuses any physical address other than
///   `PHYS_VAULT` (`0x37ff2000`) so arbitrary RAM/MMIO reads or writes are impossible.
/// - Rejects block devices, FIFOs, sockets, symlinks, and directories.
pub fn read_vault_handoff_mem(
    dev_path: Option<&Path>,
    phys_addr: u64,
    scrub: bool,
) -> Result<Vec<u8>, PlatformError> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    let path = dev_path.unwrap_or_else(|| Path::new("/dev/mem"));
    if !phys_addr.is_multiple_of(4096) {
        return Err(PlatformError::KernelStaging(format!(
            "vault phys_addr 0x{phys_addr:x} is not 4 KiB page-aligned"
        )));
    }
    let end_off = phys_addr
        .checked_add(MAX_VAULT_HANDOFF_BYTES as u64)
        .ok_or_else(|| PlatformError::KernelStaging("vault offset overflow".to_string()))?;

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true).write(scrub);
    let mut flags = libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if dev_path.is_none() || path == Path::new("/dev/mem") {
        flags |= libc::O_SYNC;
    }
    open_opts.custom_flags(flags);

    let mut file = open_opts.open(path).map_err(|e| {
        PlatformError::KernelStaging(format!("open {} for vault failed: {e}", path.display()))
    })?;
    let meta = file.metadata().map_err(|e| {
        PlatformError::KernelStaging(format!("fstat {} for vault failed: {e}", path.display()))
    })?;
    let ft = meta.file_type();

    if ft.is_char_device() {
        if phys_addr != PHYS_VAULT {
            return Err(PlatformError::KernelStaging(format!(
                "refusing char device vault access at 0x{phys_addr:x} (strictly confined to PHYS_VAULT 0x{PHYS_VAULT:x})"
            )));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::sync::atomic::{Ordering, fence};

            let off = libc::off_t::try_from(phys_addr).map_err(|_| {
                PlatformError::KernelStaging(format!("phys_addr 0x{phys_addr:x} overflows off_t"))
            })?;
            let prot = if scrub {
                libc::PROT_READ | libc::PROT_WRITE
            } else {
                libc::PROT_READ
            };
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    MAX_VAULT_HANDOFF_BYTES,
                    prot,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    off,
                )
            };
            if raw == libc::MAP_FAILED {
                let err = io::Error::last_os_error();
                return Err(PlatformError::KernelStaging(format!(
                    "mmap({}, 0x{phys_addr:x}, {MAX_VAULT_HANDOFF_BYTES}) failed: {err}",
                    path.display()
                )));
            }
            let ptr = raw.cast::<u32>();
            let words = MAX_VAULT_HANDOFF_BYTES / 4;
            let mut out = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
            fence(Ordering::SeqCst);
            for i in 0..words {
                let w = unsafe { std::ptr::read_volatile(ptr.add(i)) };
                out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            if scrub {
                fence(Ordering::SeqCst);
                for i in 0..words {
                    unsafe { std::ptr::write_volatile(ptr.add(i), 0u32) };
                }
                fence(Ordering::SeqCst);
            }
            unsafe {
                libc::munmap(raw, MAX_VAULT_HANDOFF_BYTES);
            }
            return Ok(out);
        }
        #[cfg(not(target_os = "linux"))]
        {
            return Err(PlatformError::UnsupportedHost(
                "char device /dev/mem vault read requires Linux".to_string(),
            ));
        }
    }

    if ft.is_file() {
        if meta.len() < end_off {
            return Err(PlatformError::KernelStaging(format!(
                "vault backing file {} too small ({} < {end_off} bytes)",
                path.display(),
                meta.len()
            )));
        }
        file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
            PlatformError::KernelStaging(format!("seek {} to 0x{phys_addr:x}: {e}", path.display()))
        })?;
        let mut out = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
        file.read_exact(&mut out).map_err(|e| {
            PlatformError::KernelStaging(format!("read vault from {}: {e}", path.display()))
        })?;
        if scrub {
            file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
                PlatformError::KernelStaging(format!("seek {} for scrub: {e}", path.display()))
            })?;
            // Heap-allocated to keep stack frames tiny under Stock Linux 3.0.35's 128 KiB stack.
            let zeros = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
            file.write_all(&zeros).map_err(|e| {
                PlatformError::KernelStaging(format!("scrub vault in {}: {e}", path.display()))
            })?;
            let _ = file.sync_data();
        }
        return Ok(out);
    }

    Err(PlatformError::KernelStaging(format!(
        "refusing non-char/non-regular vault target {}",
        path.display()
    )))
}

/// Write a validated `<= 8 KiB` `GLV1` vault blob (or zero-scrub the 8 KiB slot when `blob` is
/// `None`) into physical `0x37ff2000..0x37ff3fff` (or a regular test backing file) before kexec.
///
/// Safety: Strictly confined to `PHYS_VAULT` (`0x37ff2000`) on real `/dev/mem` char devices.
pub fn write_vault_handoff_mem(
    dev_path: &Path,
    phys_addr: u64,
    blob: Option<&[u8]>,
) -> Result<(), PlatformError> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    if !phys_addr.is_multiple_of(4096) {
        return Err(PlatformError::KernelStaging(format!(
            "vault phys_addr 0x{phys_addr:x} is not 4 KiB page-aligned"
        )));
    }
    if let Some(b) = blob
        && b.len() > MAX_VAULT_HANDOFF_BYTES
    {
        return Err(PlatformError::KernelStaging(format!(
            "vault blob {} exceeds {MAX_VAULT_HANDOFF_BYTES} bytes",
            b.len()
        )));
    }
    let end_off = phys_addr
        .checked_add(MAX_VAULT_HANDOFF_BYTES as u64)
        .ok_or_else(|| PlatformError::KernelStaging("vault offset overflow".to_string()))?;

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_SYNC | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dev_path)
        .map_err(|e| {
            PlatformError::KernelStaging(format!(
                "open {} for vault write: {e}",
                dev_path.display()
            ))
        })?;
    let meta = file.metadata().map_err(|e| {
        PlatformError::KernelStaging(format!("fstat {} for vault write: {e}", dev_path.display()))
    })?;
    let ft = meta.file_type();

    // Heap-allocated to keep stack frames tiny under Stock Linux 3.0.35's 128 KiB stack.
    let mut page = vec![0u8; MAX_VAULT_HANDOFF_BYTES];
    if let Some(b) = blob {
        page[..b.len()].copy_from_slice(b);
    }

    if ft.is_char_device() {
        if phys_addr != PHYS_VAULT {
            crate::vault::zeroize_bytes(&mut page);
            return Err(PlatformError::KernelStaging(format!(
                "refusing char device vault write at 0x{phys_addr:x} (strictly confined to PHYS_VAULT 0x{PHYS_VAULT:x})"
            )));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            use std::sync::atomic::{Ordering, fence};

            let off = libc::off_t::try_from(phys_addr).map_err(|_| {
                PlatformError::KernelStaging(format!("phys_addr 0x{phys_addr:x} overflows off_t"))
            })?;
            let raw = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    MAX_VAULT_HANDOFF_BYTES,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    off,
                )
            };
            if raw == libc::MAP_FAILED {
                crate::vault::zeroize_bytes(&mut page);
                let err = io::Error::last_os_error();
                return Err(PlatformError::KernelStaging(format!(
                    "mmap({}, 0x{phys_addr:x}, {MAX_VAULT_HANDOFF_BYTES}) failed: {err}",
                    dev_path.display()
                )));
            }
            let ptr = raw.cast::<u32>();
            let words = MAX_VAULT_HANDOFF_BYTES / 4;
            // Write magic word 0 LAST after barrier so a partial write can never look valid!
            unsafe { std::ptr::write_volatile(ptr, 0u32) };
            fence(Ordering::SeqCst);
            for i in 1..words {
                let w = u32::from_le_bytes(page[i * 4..i * 4 + 4].try_into().unwrap());
                unsafe { std::ptr::write_volatile(ptr.add(i), w) };
            }
            fence(Ordering::SeqCst);
            let w0 = u32::from_le_bytes(page[0..4].try_into().unwrap());
            unsafe { std::ptr::write_volatile(ptr, w0) };
            fence(Ordering::SeqCst);
            unsafe {
                libc::munmap(raw, MAX_VAULT_HANDOFF_BYTES);
            }
            crate::vault::zeroize_bytes(&mut page);
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            crate::vault::zeroize_bytes(&mut page);
            return Err(PlatformError::UnsupportedHost(
                "char device /dev/mem vault write requires Linux".to_string(),
            ));
        }
    }

    if ft.is_file() {
        if meta.len() < end_off {
            crate::vault::zeroize_bytes(&mut page);
            return Err(PlatformError::KernelStaging(format!(
                "vault backing file {} too small ({} < {end_off} bytes)",
                dev_path.display(),
                meta.len()
            )));
        }
        file.seek(SeekFrom::Start(phys_addr)).map_err(|e| {
            crate::vault::zeroize_bytes(&mut page);
            PlatformError::KernelStaging(format!(
                "seek {} for vault write: {e}",
                dev_path.display()
            ))
        })?;
        let res = file.write_all(&page);
        crate::vault::zeroize_bytes(&mut page);
        res.map_err(|e| {
            PlatformError::KernelStaging(format!("write vault to {}: {e}", dev_path.display()))
        })?;
        let _ = file.sync_data();
        return Ok(());
    }

    crate::vault::zeroize_bytes(&mut page);
    Err(PlatformError::KernelStaging(format!(
        "refusing non-char/non-regular vault target {}",
        dev_path.display()
    )))
}

/// Construct the native platform implementation for the current OS.
pub fn native_platform(cfg: PlatformConfig) -> Box<dyn ChainloadPlatform> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxPlatform::new(cfg))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStubPlatform::new(cfg))
    }
}

/// Recorded platform call events for deterministic ordering assertions in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformEvent {
    CheckReverse,
    CheckEscapeHatch(EscapeHatch),
    QuiesceStorage,
    RestoreStorage,
    StageKernelCachedV2 {
        payload_bytes: usize,
        fnv1a: u32,
        in_place_boot: bool,
    },
    ClearStagedKernel,
    StageVaultForBoot {
        vault_bytes: usize,
    },
    ClearStagedVault,
    KexecLoadModule {
        module_len: usize,
        module_sha256: Digest,
    },
}

/// Deterministic mock implementation of [`ChainloadPlatform`] for exhaustive testing.
#[derive(Debug)]
pub struct MockPlatform {
    /// Optional per-call queue for `is_reverse_engaged()` (pops front each call; falls back to `reverse_result`).
    pub reverse_sequence: VecDeque<Result<bool, PlatformError>>,
    pub reverse_result: Result<bool, PlatformError>,
    pub escape_sequence: VecDeque<Result<bool, PlatformError>>,
    pub escape_result: Result<bool, PlatformError>,
    pub quiesce_result: Result<(), PlatformError>,
    pub restore_result: Result<(), PlatformError>,
    /// Optional forced error/override for `stage_kernel_cached_v2()`. When `None`, writes the
    /// real 32-byte `"GLK2"` descriptor into `mock_ddr3` and pins the payload buffer!
    pub stage_result: Option<Result<StagedSummary, PlatformError>>,
    /// Populated by `stage_kernel_cached_v2()` with the 8 KiB `[PHYS_TRAMP..]` header window.
    pub mock_ddr3: Option<MockStagingRegion>,
    pub kexec_result: Result<(), PlatformError>,
    /// Optional boot dir whose `cmu-boot.state` is snapshotted right at quiesce & kexec!
    pub inspect_boot_dir: Option<PathBuf>,
    pub events: Vec<PlatformEvent>,
    pub state_snapshot_at_quiesce: Option<String>,
    pub state_snapshot_at_kexec: Option<String>,
    pub last_kexec_bytes: Option<Vec<u8>>,
    pub last_kexec_cmdline: Option<String>,
    pub last_kexec_params: Option<String>,
    /// Populated by `stage_vault_for_boot()` when `<boot_dir>/mzd-vault.bin` (or legacy fallback) is present.
    pub mock_vault_blob: Option<Vec<u8>>,
    /// Held alive across `kexec_load_module()` in `GLK2` v2 cached mode (dropped on `clear_staged_kernel`).
    pub mock_pinned_v2_payload: Option<AlignedStagePayload>,
    /// Records whether `mock_pinned_v2_payload` was still live when `kexec_load_module()` ran.
    pub v2_payload_live_at_kexec: bool,
    /// Opt-in Gate 2A RAM-only IBC 1.68.21 emulation mode for mock testing.
    pub ibc_emu_mode: IbcEmuMode,
    /// Optional extra kernel cmdline tokens appended into staged DTB `/chosen/bootargs` in RAM.
    pub extra_cmdline: Option<String>,
    /// Bypass `cmu-boot.state` checks/writes (`--no-bootloop-track`) for mock testing.
    pub skip_bootloop_tracking: bool,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self {
            reverse_sequence: VecDeque::new(),
            reverse_result: Ok(false),
            escape_sequence: VecDeque::new(),
            escape_result: Ok(false),
            quiesce_result: Ok(()),
            restore_result: Ok(()),
            stage_result: None,
            mock_ddr3: None,
            kexec_result: Ok(()),
            inspect_boot_dir: None,
            events: Vec::new(),
            state_snapshot_at_quiesce: None,
            state_snapshot_at_kexec: None,
            last_kexec_bytes: None,
            last_kexec_cmdline: None,
            last_kexec_params: None,
            mock_vault_blob: None,
            mock_pinned_v2_payload: None,
            v2_payload_live_at_kexec: false,
            ibc_emu_mode: IbcEmuMode::Disabled,
            extra_cmdline: None,
            skip_bootloop_tracking: false,
        }
    }
}

impl MockPlatform {
    pub fn with_state_inspection(boot_dir: &Path) -> Self {
        Self {
            inspect_boot_dir: Some(boot_dir.to_path_buf()),
            ..Self::default()
        }
    }
}

impl ChainloadPlatform for MockPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckReverse);
        if let Some(next) = self.reverse_sequence.pop_front() {
            return next;
        }
        self.reverse_result.clone()
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckEscapeHatch(hatch));
        if let Some(next) = self.escape_sequence.pop_front() {
            return next;
        }
        self.escape_result.clone()
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::QuiesceStorage);
        if let Some(ref dir) = self.inspect_boot_dir {
            self.state_snapshot_at_quiesce = fs::read_to_string(state_file_path(dir)).ok();
        }
        self.quiesce_result.clone()
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::RestoreStorage);
        self.restore_result.clone()
    }

    fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        if let Some(ref forced) = self.stage_result {
            let res = forced.clone();
            if let Ok(summary) = res {
                self.events.push(PlatformEvent::StageKernelCachedV2 {
                    payload_bytes: summary.payload_bytes,
                    fnv1a: summary.fnv1a,
                    in_place_boot: summary.in_place_boot,
                });
            }
            return res;
        }
        // Only map header pages (8 KiB), never full payload DDR3!
        let mut region = MockStagingRegion::for_header();
        let synthetic_vaddr: u32 = 0x1000_4000;
        if prepared.stock_pid1 && self.ibc_emu_mode.is_enabled() {
            return Err(PlatformError::KernelStaging(
                "GLKX_FLAG_STOCK_PID1 is mutually exclusive with IBC emulation".to_string(),
            ));
        }
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot, self.ibc_emu_mode)
        };
        let summary = write_glk2_handoff_header_with_flags(
            &mut region,
            plan,
            prepared.fnv1a,
            synthetic_vaddr,
            flags,
            std::process::id(),
        )
        .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;
        self.mock_ddr3 = Some(region);
        self.mock_pinned_v2_payload = Some(prepared.buffer);
        self.events.push(PlatformEvent::StageKernelCachedV2 {
            payload_bytes: summary.payload_bytes,
            fnv1a: summary.fnv1a,
            in_place_boot: summary.in_place_boot,
        });
        Ok(summary)
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::ClearStagedKernel);
        self.mock_pinned_v2_payload = None;
        if let Some(ref mut region) = self.mock_ddr3 {
            clear_handoff_header(region);
        }
        Ok(())
    }

    fn stage_vault_for_boot(&mut self, boot_dir: &Path) -> Result<usize, PlatformError> {
        let primary = boot_dir.join(DEFAULT_VAULT_CACHE_FILENAME);
        let cand = if primary.exists() {
            primary
        } else {
            let legacy = boot_dir.join(LEGACY_VAULT_CACHE_FILENAME);
            if legacy.exists() { legacy } else { primary }
        };
        let blob = if cand.exists() {
            load_vault_cache_file(&cand).ok()
        } else {
            None
        };
        let vault_bytes = blob.as_ref().map_or(0, Vec::len);
        self.mock_vault_blob = blob;
        if vault_bytes > 0 {
            self.events
                .push(PlatformEvent::StageVaultForBoot { vault_bytes });
        }
        Ok(vault_bytes)
    }

    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        if let Some(ref mut b) = self.mock_vault_blob {
            zeroize_bytes(b);
            self.events.push(PlatformEvent::ClearStagedVault);
        }
        self.mock_vault_blob = None;
        Ok(())
    }

    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        let digest = Sha256::hash_bytes(req.module_bytes);
        self.v2_payload_live_at_kexec = self.mock_pinned_v2_payload.is_some();
        self.events.push(PlatformEvent::KexecLoadModule {
            module_len: req.module_bytes.len(),
            module_sha256: digest,
        });
        if let Some(ref dir) = self.inspect_boot_dir {
            self.state_snapshot_at_kexec = fs::read_to_string(state_file_path(dir)).ok();
        }
        self.last_kexec_bytes = Some(req.module_bytes.to_vec());
        self.last_kexec_cmdline = req.cmdline.map(str::to_string);
        self.last_kexec_params = Some(req.module_params.to_string());
        self.kexec_result.clone()
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.skip_bootloop_tracking
    }
}

/// i.MX6Q WDOG1 peripheral base physical address (`WDOG1_WCR`, page-aligned).
/// Proven bit-exact in `#38` Stage 1 (`cmu_gen1.c:1767`) and `oc_kexec_jump.c:304`.
pub const IMX6Q_WDOG1_PHYS_BASE: u64 = 0x020B_C000;
/// Single 4 KiB page mapping window for `WDOG1_WCR`.
pub const IMX6Q_WDOG1_MAP_BYTES: usize = 4096;
/// 16-bit `WDOG1_WCR` value (`WDE=1, SRS=0, WDA=0, WT=0`) asserting immediate i.MX6Q warm reset
/// (`< 50 ms` instead of Stock `3.0.35`'s 15–21 s VIP watchdog timeout hang on `reboot(RESTART)`).
pub const IMX6Q_WDOG1_WCR_WARM_RESET: u16 = 0x0004;

/// Trigger an immediate i.MX6Q `WDOG1` warm reset (`WDOG1_WCR @ 0x020bc000 = 0x0004`) via `/dev/mem`
/// (the single Layer-0 `/dev/mem` boundary authorized by `AGENTS.md` #4 / safety Gate `[11/20]`).
///
/// Safety guarantees:
/// - `dry_run == true`: validates path (refusing symlinks if present) with zero writes.
/// - Real char device (`/dev/mem`): permitted ONLY on `#[cfg(all(target_os = "linux", target_arch = "arm"))]`
///   and strictly confined to the single 4 KiB page at `IMX6Q_WDOG1_PHYS_BASE` (`0x020B_C000`).
/// - Regular backing file (`>= 4096 B`, Linux test harness): writes LE `0x0004` at offset 0 via
///   `mmap` so unit/integration tests verify the exact 16-bit write without touching hardware.
pub fn trigger_imx6q_wdog1_warm_reset(
    dev_mem_path: Option<&Path>,
    dry_run: bool,
) -> Result<&'static str, PlatformError> {
    let path = dev_mem_path.unwrap_or_else(|| Path::new("/dev/mem"));
    if let Ok(sym) = fs::symlink_metadata(path)
        && sym.file_type().is_symlink()
    {
        return Err(PlatformError::KexecFailed(format!(
            "refusing symlink WDOG1 target {}",
            path.display()
        )));
    }
    if dry_run {
        return Ok("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)");
    }

    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

        // On Stock 3.0.35 (`CONFIG_DEVTMPFS=n`), `/dev/mem` (char 1:1) may not exist yet in PID-1.
        if dev_mem_path.is_none() && fs::symlink_metadata(path).is_err() {
            let c_path = std::ffi::CString::new("/dev/mem").expect("static /dev/mem");
            let rdev = ((1u64 << 8) | 1u64) as libc::dev_t;
            // SAFETY: Valid NUL-terminated path and Linux char major 1 / minor 1 (`mem`).
            let rc = unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFCHR | 0o600, rdev) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(PlatformError::KexecFailed(format!(
                        "mknod /dev/mem (1:1) failed: {err}"
                    )));
                }
            }
        }

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| {
                PlatformError::KexecFailed(format!(
                    "open {} for WDOG1 reset failed: {e}",
                    path.display()
                ))
            })?;
        let meta = file.metadata().map_err(|e| {
            PlatformError::KexecFailed(format!("fstat {} failed: {e}", path.display()))
        })?;
        let ft = meta.file_type();

        let (map_offset, is_real_hw) = if ft.is_char_device() {
            #[cfg(not(target_arch = "arm"))]
            {
                return Err(PlatformError::UnsupportedHost(
                    "live char-device WDOG1 warm reset is restricted to Linux ARMv7 i.MX6Q"
                        .to_string(),
                ));
            }
            #[cfg(target_arch = "arm")]
            {
                if path != Path::new("/dev/mem") {
                    return Err(PlatformError::KexecFailed(format!(
                        "refusing char-device WDOG1 reset on non-/dev/mem target {}",
                        path.display()
                    )));
                }
                (IMX6Q_WDOG1_PHYS_BASE, true)
            }
        } else if ft.is_file() {
            if meta.len() < IMX6Q_WDOG1_MAP_BYTES as u64 {
                return Err(PlatformError::KexecFailed(format!(
                    "WDOG1 test file {} too small ({} < {IMX6Q_WDOG1_MAP_BYTES} bytes)",
                    path.display(),
                    meta.len()
                )));
            }
            (0u64, false)
        } else {
            return Err(PlatformError::KexecFailed(format!(
                "refusing non-char/non-regular WDOG1 target {}",
                path.display()
            )));
        };

        let off = libc::off_t::try_from(map_offset).map_err(|_| {
            PlatformError::KexecFailed(format!("WDOG1 map offset 0x{map_offset:x} overflows off_t"))
        })?;
        // SAFETY: Valid open fd, page-aligned offset, and bounded 4 KiB window.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                IMX6Q_WDOG1_MAP_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                off,
            )
        };
        if raw == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            return Err(PlatformError::KexecFailed(format!(
                "mmap({}, offset=0x{map_offset:x}, len={IMX6Q_WDOG1_MAP_BYTES}) failed: {err}",
                path.display()
            )));
        }

        if is_real_hw {
            println!(
                "WDOG1_WARM_RESET: writing 0x{:04x} to 0x{:08x}",
                IMX6Q_WDOG1_WCR_WARM_RESET, IMX6Q_WDOG1_PHYS_BASE
            );
            let _ = io::stdout().flush();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // SAFETY: `raw` is page-aligned (`align >= 4096`) and writable for `IMX6Q_WDOG1_MAP_BYTES`.
        unsafe {
            std::ptr::write_volatile(raw.cast::<u16>(), IMX6Q_WDOG1_WCR_WARM_RESET);
        }

        if is_real_hw {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        // SAFETY: `raw` was returned by `libc::mmap` with length `IMX6Q_WDOG1_MAP_BYTES`.
        unsafe {
            let _ = libc::munmap(raw, IMX6Q_WDOG1_MAP_BYTES);
        }

        if is_real_hw {
            Err(PlatformError::KexecFailed(
                "i.MX6Q WDOG1 warm reset did not trigger within 250 ms".to_string(),
            ))
        } else {
            Ok("WDOG1_WARM_RESET_TEST_FILE_OK")
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        Err(PlatformError::UnsupportedHost(
            "live WDOG1 warm reset requires Linux ARMv7 i.MX6Q".to_string(),
        ))
    }
}
