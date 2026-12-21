// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe Commander-only state machine for `mzd-boot` (Screens 1..10, Path A).
//!
//! Strictly matches the approved minimalist monochrome visual spec:
//! - Standard `Cancel`-default 2-step confirmation screens (never accidental destructive clicks)
//! - Mazda physical `★` Favorites button (`VIP 0x00a9`, legacy `0x00b6`) toggles power-on default OS (`Custom`/`Stock`)
//! - Option 2A live USB/SD scratch gate (`>= 3 GiB` writable) on `ConfirmUninstall`
//! - Clean 2-row `Cancel` / `Install` confirmation with `Install <Name>?` title and quiet `mzd-boot` version transition note
//! - Live USB hotplug keeps `Restore Factory` visible
//! - Calm progress screens with real `%`, dynamic ETA, and ACC-shutoff guidance lock all inputs

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Default display label when an installed or USB OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Default installed OS display name when none is configured.
pub const DEFAULT_INSTALLED_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default USB OS display name when `cmu-boot.toml` omits `name`.
pub const DEFAULT_USB_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default Crash Recovery countdown before booting stock Mazda Connect (seconds).
pub const DEFAULT_RECOVERY_COUNTDOWN_S: u8 = 12;
/// Default auto-restart countdown shown on `Install Complete` / `Update Complete` (seconds).
pub const DEFAULT_COMPLETE_AUTO_RESTART_S: u8 = 3;

/// Maximum combined display label length (`32` name + `1` space + `24` version).
pub const MAX_DISPLAY_LABEL_LEN: usize = 57;

/// Sanitize a display OS name (printable ASCII only, trimmed, capped at 32 chars).
pub fn sanitize_os_name(raw: Option<&str>, fallback: &str) -> String {
    sanitize_ascii_bounded(raw, 32, fallback)
}

/// Sanitize a pre-formatted `<Name>` or `<Name> <Version>` display label (capped at 57 chars).
pub fn sanitize_os_label(raw: Option<&str>, fallback: &str) -> String {
    sanitize_ascii_bounded(raw, MAX_DISPLAY_LABEL_LEN, fallback)
}

fn sanitize_ascii_bounded(raw: Option<&str>, max_len: usize, fallback: &str) -> String {
    let Some(s) = raw else {
        return fallback.to_string();
    };
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(max_len)
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Sanitize an optional short ASCII OS version (<= 24 chars); returns `None` if omitted/blank.
pub fn sanitize_os_version(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(24)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Format `<Name> <Version>` when `version` is non-empty (skipping duplicate appends if
/// `<Name>` already contains `<Version>`), or `<Name>` (`<unnamed>` when omitted) with zero
/// trailing whitespace when `version` is absent.
pub fn format_os_label(name: Option<&str>, version: Option<&str>) -> String {
    match sanitize_os_version(version) {
        Some(ver) => {
            let full = sanitize_os_label(name, DEFAULT_UNNAMED_OS);
            if full.contains(ver.as_str()) {
                full
            } else {
                let base = sanitize_os_name(name, DEFAULT_UNNAMED_OS);
                format!("{base} {ver}")
            }
        }
        None => sanitize_os_label(name, DEFAULT_UNNAMED_OS),
    }
}

/// Split a combined OS label such as `"Greenlight 0.4.0"` or `"MyOS v1.0"` into
/// `(base_name, Some(version))`, or `(trimmed, None)` when no trailing version token is present.
pub fn split_os_name_version(full: &str) -> (&str, Option<&str>) {
    let trimmed = full.trim();
    if let Some(idx) = trimmed.rfind(' ') {
        let base = trimmed[..idx].trim_end();
        let tail = &trimmed[idx + 1..];
        if !base.is_empty() && !tail.is_empty() {
            let bytes = tail.as_bytes();
            let looks_like_ver = bytes[0].is_ascii_digit()
                || (matches!(bytes[0], b'v' | b'V')
                    && bytes.get(1).is_some_and(u8::is_ascii_digit));
            if looks_like_ver {
                return (base, Some(tail));
            }
        }
    }
    (trimmed, None)
}

fn strip_trailing_version<'a>(name: &'a str, ver: &str) -> &'a str {
    let trimmed = name.trim();
    if let Some(prefix) = trimmed.strip_suffix(ver) {
        let base = prefix.trim_end();
        if !base.is_empty() && prefix.len() > base.len() {
            return base;
        }
    }
    trimmed
}

/// Extract the first 8 ASCII hex digits of a SHA-256 string (trimmed), or `None` if absent
/// or not starting with 8 valid ASCII hexadecimal characters.
pub fn short_sha8(raw: Option<&str>) -> Option<&str> {
    let s = raw?.trim();
    let prefix = s.get(..8)?;
    if prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(prefix)
    } else {
        None
    }
}

/// Return `true` when an existing installed OS and a target USB bundle represent the same OS
/// (preferring explicit non-empty `id` equality when both sides provide `id`, otherwise falling
/// back to non-empty, non-`<unnamed>` base-name ASCII case-insensitive equality).
pub fn is_same_os_identity(
    installed_id: Option<&str>,
    installed_base: &str,
    usb_id: Option<&str>,
    usb_base: &str,
) -> bool {
    let inst_id = installed_id.map(str::trim).filter(|s| !s.is_empty());
    let target_id = usb_id.map(str::trim).filter(|s| !s.is_empty());
    match (inst_id, target_id) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => {
            let a = installed_base.trim();
            let b = usb_base.trim();
            !a.is_empty()
                && !b.is_empty()
                && a != DEFAULT_UNNAMED_OS
                && b != DEFAULT_UNNAMED_OS
                && a.eq_ignore_ascii_case(b)
        }
    }
}

/// Compute lowercase 8-char SHA-256 transition `(old8, new8)` for a same-OS non-release upgrade
/// when both builds share the same version string (or both omit version) and carry distinct
/// valid `rootfs_tar_sha256` prefixes.
pub fn compute_upgrade_sha_transition(
    installed_ver: Option<&str>,
    installed_rootfs_sha256: Option<&str>,
    usb_ver: Option<&str>,
    usb_rootfs_sha256: Option<&str>,
) -> Option<(String, String)> {
    let inst_v = installed_ver.map(str::trim).filter(|s| !s.is_empty());
    let usb_v = usb_ver.map(str::trim).filter(|s| !s.is_empty());
    let same_ver = match (inst_v, usb_v) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    };
    if !same_ver {
        return None;
    }
    let old8 = short_sha8(installed_rootfs_sha256)?.to_ascii_lowercase();
    let new8 = short_sha8(usb_rootfs_sha256)?.to_ascii_lowercase();
    if old8 == new8 {
        return None;
    }
    Some((old8, new8))
}

fn normalize_mzd_boot_version(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('v').or_else(|| t.strip_prefix('V')) {
        if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return rest;
        }
    }
    t
}

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00a9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOsChoice {
    Custom,
    Stock,
}

/// Writable removable scratch medium (`>= 3 GiB` free) detected for Option 2A Uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchMedia {
    UsbDrive,
    SdCard,
}

impl ScratchMedia {
    pub const fn ready_text(self) -> &'static str {
        match self {
            Self::UsbDrive => "USB drive ready for temporary backup.",
            Self::SdCard => "SD card ready for temporary backup.",
        }
    }
}

/// Specific reason an inserted removable SD card cannot serve as temporary backup storage
/// during Option 2A Restore Factory (shown in amber instead of the generic USB prompt).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchIssue {
    /// SD card formatted with exFAT (Stock 3.0.35 lacks an exFAT kernel driver).
    ExfatSd,
    /// SD card formatted with NTFS (Stock 3.0.35 lacks an NTFS kernel driver).
    NtfsSd,
    /// SD card sector 0 is all zeros (unformatted / wiped media).
    UnformattedSd,
    /// Writable FAT32/ext4 SD card with less than 3 GiB free.
    InsufficientSpaceSd,
    /// Hardware write-protected (`/sys/block/sdX/ro == 1`) or write-locked SD card.
    ReadOnlySd,
}

impl ScratchIssue {
    pub const fn guidance_text(self) -> &'static str {
        match self {
            Self::ExfatSd => "SD card is exFAT. Use FAT32 SD or USB (3 GB free).",
            Self::NtfsSd => "SD card is NTFS. Use FAT32 SD or USB (3 GB free).",
            Self::UnformattedSd => "SD card is unformatted. Format as FAT32 (3 GB free).",
            Self::InsufficientSpaceSd => "SD card needs 3 GB free for temporary backup.",
            Self::ReadOnlySd => "SD card is read-only. Use another SD or USB drive.",
        }
    }
}

/// Completion screen kind shown after a successful Install, Update, or Restore Factory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteKind {
    Install,
    Update,
    Restore,
}

impl CompleteKind {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Install => "Install Complete",
            Self::Update => "Update Complete",
            Self::Restore => "Restore Complete",
        }
    }

    /// True iff this completion screen MUST hard-gate restart on physical USB/SD removal.
    ///
    /// Restore Factory boots back into Stock Mazda Connect where leaving an installer USB
    /// plugged in would re-trigger `jci-autoupdate`. Install and Update boot directly into
    /// the installed custom OS (`MZB1_ACTION_INSTALL_COMPLETE`), where `mzdd` suppresses
    /// identical-bundle USB prompts, so a calm auto-restart without forcing unplug is safe.
    pub const fn requires_media_removal(self) -> bool {
        matches!(self, Self::Restore)
    }

    /// Single-line status copy rendered under the completion title (strictly ASCII `0x20..=0x7e`).
    pub fn prompt_text(self, media_removed: bool, auto_restart_s: Option<u8>) -> String {
        if self.requires_media_removal() {
            if media_removed {
                "Drive removed.".to_string()
            } else {
                "Unplug USB/SD drive to restart.".to_string()
            }
        } else if let Some(secs) = auto_restart_s {
            let s = secs.max(1);
            format!("Restarting in {s}s...")
        } else {
            "Press OK to restart.".to_string()
        }
    }
}

/// Calm, driver-safe error screen categories (zero raw errno or technical jargon).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorScreenKind {
    InstallFailedPreWrite,
    UpdateFailedPreWrite,
    RestoreFailedPreWrite,
    RecoverySafeToResume,
    LowBatteryPreWrite,
    UnsupportedStorage { code: &'static str },
}

impl ErrorScreenKind {
    pub const fn title(self) -> &'static str {
        match self {
            Self::InstallFailedPreWrite => "Install Failed",
            Self::UpdateFailedPreWrite => "Update Failed",
            Self::RestoreFailedPreWrite => "Restore Failed",
            Self::RecoverySafeToResume => "Operation Interrupted",
            Self::LowBatteryPreWrite => "Battery Too Low",
            Self::UnsupportedStorage { .. } => "Unsupported System",
        }
    }

    pub const fn body(self) -> &'static str {
        match self {
            Self::InstallFailedPreWrite
            | Self::UpdateFailedPreWrite
            | Self::RestoreFailedPreWrite => {
                "Your car was not modified. Check the USB drive and try again."
            }
            Self::RecoverySafeToResume => {
                "Your backup is safe on the USB/SD drive. Leave the drive plugged in and restart to resume automatically."
            }
            Self::LowBatteryPreWrite => {
                "Car battery is below 11.0 V. Start the engine and try again. No changes were made."
            }
            Self::UnsupportedStorage { .. } => {
                "This Mazda CMU layout isn't supported yet. No changes were made."
            }
        }
    }

    /// Optional concise diagnostic code shown in muted text below the calm error body.
    pub const fn diagnostic_code(self) -> Option<&'static str> {
        match self {
            Self::UnsupportedStorage { code } => Some(code),
            _ => None,
        }
    }

    /// Primary button label for this error screen.
    pub const fn button_label(self, can_return_to_menu: bool) -> &'static str {
        match self {
            Self::UnsupportedStorage { .. } => "Exit",
            _ if can_return_to_menu => "Back to Menu",
            _ => "Restart",
        }
    }
}

/// Verified `#38` Stage 1 + `#37` Stage 2 two-stage bootloader payloads bundled on a USB stick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoStageBundleInfo {
    pub stage1_bin_path: PathBuf,
    pub stage1_bin_sha256: String,
    pub stage1_version: String,
    pub stage2_overlay_path: PathBuf,
    pub stage2_overlay_sha256: String,
    pub slot_initramfs_path: Option<PathBuf>,
    pub slot_initramfs_sha256: Option<String>,
}

/// Verified USB OS bundle currently plugged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub bundle_dir: PathBuf,
    /// Optional stable slug identifier from `cmu-boot.toml` (`id = "greenlight"`).
    pub id: Option<String>,
    pub name: String,
    pub version: Option<String>,
    pub kernel_path: PathBuf,
    pub kernel_sha256: String,
    pub dtb_path: PathBuf,
    pub dtb_sha256: String,
    pub initramfs_path: Option<PathBuf>,
    pub initramfs_sha256: Option<String>,
    /// Optional verified `#37 + #38` Two-Stage bootloader payloads (`stage1_bin` + `stage2_overlay`).
    pub two_stage: Option<TwoStageBundleInfo>,
    /// Optional precomputed SHA-256 of `rootfs.tar` from `cmu-boot.toml` / `SHA256SUMS`.
    pub rootfs_tar_sha256: Option<String>,
    pub cmdline: Option<String>,
    /// Deterministic SHA-256 of the standalone `mzd-boot` payload bundled on this USB stick
    /// (Stage 1 `MZD1` SHA-256 for Two-Stage bundles).
    pub bundled_mzd_boot_sha256: Option<String>,
    /// Optional short ASCII version of the bundled `mzd-boot` (e.g. `"1.0.0"`).
    pub bundled_mzd_boot_version: Option<String>,
    /// Optional OS-sourced first-time install tips loaded from `boot/install-tips.txt` (or
    /// `install-tips.txt` beside `cmu-boot.toml`). Displayed strictly on full multi-minute
    /// first-time installs, never on fast upgrades or Restore Factory.
    pub install_tips: Vec<String>,
}

impl UsbBundleInfo {
    /// Return `(base_name, optional_version)` cleanly without duplicating trailing version strings.
    pub fn name_and_version(&self) -> (&str, Option<&str>) {
        if let Some(ver) = self
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let base = strip_trailing_version(&self.name, ver);
            let base = if base.is_empty() {
                DEFAULT_USB_NAME
            } else {
                base
            };
            (base, Some(ver))
        } else {
            let (base, ver) = split_os_name_version(&self.name);
            if base.is_empty() {
                (DEFAULT_USB_NAME, None)
            } else {
                (base, ver)
            }
        }
    }
}

/// Requested initial screen when launching standalone `mzd-boot menu`
/// (`--initial-screen <menu|confirm-install|confirm-restore>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitialScreen {
    #[default]
    Menu,
    ConfirmInstall,
    ConfirmRestore,
}

impl InitialScreen {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "menu" => Some(Self::Menu),
            "confirm-install" => Some(Self::ConfirmInstall),
            "confirm-restore" => Some(Self::ConfirmRestore),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Menu => "menu",
            Self::ConfirmInstall => "confirm-install",
            Self::ConfirmRestore => "confirm-restore",
        }
    }
}

/// Which top-level screen a confirmation modal returns to on `Cancel` / `Back`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnScreen {
    Main,
    Recovery,
    MainWithUsb,
    ParkedPopup,
    /// Direct entry via `--initial-screen confirm-install|confirm-restore`:
    /// `Cancel` / `Back` exits directly back to the caller's OS (`BootInstalled`
    /// when a Path A OS is installed, or `BootStock` on first-time install from Stock).
    ExitToCaller,
}

/// Active calm monochrome progress screen (`Screen 8` / `Screen 9` / `Screen 10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    /// First-time Path A install (multi-minute `p1` shrink/restore with USB/SD).
    FirstTimeInstall,
    /// Fast thrash-free Path A OS swap to a different OS (`~5–15 s`, zero `p1` touch).
    Installing,
    /// Fast thrash-free Path A in-place upgrade of the same OS (`~5–15 s`, zero `p1` touch).
    Upgrading,
    /// Option 2A full Uninstall (multi-minute `p1` restore with USB/SD).
    Uninstalling,
}

/// Progress step index (`0 = Verifying 25%`, `1 = active work`, `2 = Restarting 100%`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressStep {
    pub pct: u8,
    pub label: &'static str,
    pub eta_secs: Option<u16>,
    pub done: bool,
}

pub const FIRST_INSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Restoring Mazda resources",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const INSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Installing",
        eta_secs: Some(15),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const UPGRADE_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Upgrading",
        eta_secs: Some(15),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

pub const UNINSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 0,
        label: "Preparing",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 50,
        label: "Restoring Mazda resources",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Complete",
        eta_secs: None,
        done: true,
    },
];

/// Format dynamic ETA cleanly from seconds remaining (never hardcodes "2-4 min").
pub fn format_eta_secs(eta_secs: Option<u16>) -> Option<String> {
    let s = eta_secs?;
    if s == 0 {
        return None;
    }
    if s < 45 {
        Some("Less than 1 min remaining".to_string())
    } else {
        let mins = s.div_ceil(60);
        Some(format!("About {mins} min remaining"))
    }
}

/// Current visible `mzd-boot` screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Screen 1: Hold Back at startup (`Boot <Name>`, `Boot Mazda Connect`, `Uninstall <Name>`).
    Main { focus: usize },
    /// Screen 2: 3× failed boots (`Boot Mazda Connect`, `Retry <Name>`, `Uninstall <Name>`).
    Recovery {
        focus: usize,
        countdown_s: u8,
        paused: bool,
    },
    /// Screen 3: Main menu with live USB OS stick plugged in (keeps `Uninstall <Name>` visible).
    MainWithUsb { focus: usize },
    /// Screen 4: Confirm Uninstall (`Cancel` focused by default -> `Uninstall`, gated by 3 GB USB/SD).
    ConfirmUninstall {
        focus: usize,
        return_to: ReturnScreen,
    },
    /// Screen 5: Confirm Install (`Cancel` focused by default -> `Install`).
    ConfirmInstall {
        focus: usize,
        return_to: ReturnScreen,
    },
    /// Screen 6: Hosted parked USB popup (`Cancel` focused by default, `Try`, optional `Install`).
    ParkedPopup { focus: usize },
    /// Screen 8 / 9 / 10: Calm monochrome progress (all inputs locked).
    Progress {
        kind: ProgressKind,
        step_idx: usize,
        pct_override: Option<u8>,
        eta_secs_override: Option<u16>,
    },
    /// Post-action completion screen: Restore Factory requires unplugging USB/SD before Restart;
    /// Install/Update show a calm auto-restart countdown (with immediate OK override).
    ActionComplete {
        kind: CompleteKind,
        media_removed: bool,
        auto_restart_s: Option<u8>,
    },
    /// Calm error screen explaining safety state and offering Back to Menu or Restart.
    Error {
        kind: ErrorScreenKind,
        can_return_to_menu: bool,
    },
}

/// Strictly Commander-knob-only input events (zero touch events exist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuInput {
    RotateCw,
    RotateCcw,
    Left,
    Right,
    OkPress,
    OkRelease,
    Back,
    /// Mazda physical `★` Favorites button (`VIP 0x00a9`, legacy `0x00b6`), toggles default OS on bootable rows.
    Favorite,
    Preempt,
    Tick1s,
    UsbInserted(Box<UsbBundleInfo>),
    UsbRemoved,
    /// Live removable USB/SD (`>= 3 GiB` writable) scratch media change for Option 2A Uninstall.
    ScratchMediaChanged(Option<ScratchMedia>),
    /// Specific SD scratch issue (exFAT / NTFS / <3 GB / read-only) detected when no scratch media is ready.
    ScratchIssueChanged(Option<ScratchIssue>),
    /// Watched removable drive was physically unplugged while on `Screen::ActionComplete`.
    WatchedMediaRemoved,
}

/// Parse a single ASCII byte from `--stdin-keys` hosted mode.
/// Whitespace (`\r`, `\n`, ` `) returns `None`.
pub fn parse_stdin_key_byte(b: u8) -> Option<MenuInput> {
    match b {
        b'+' | b'd' | b'D' => Some(MenuInput::RotateCw),
        b'-' | b'u' | b'U' => Some(MenuInput::RotateCcw),
        b'l' | b'L' => Some(MenuInput::Left),
        b'r' | b'R' => Some(MenuInput::Right),
        b'p' | b'P' => Some(MenuInput::OkPress),
        b'o' | b'O' => Some(MenuInput::OkRelease),
        b'b' | b'B' => Some(MenuInput::Back),
        b'f' | b'F' | b'*' => Some(MenuInput::Favorite),
        b'q' | b'Q' => Some(MenuInput::Preempt),
        b' ' | b'\r' | b'\n' | b'\t' => None,
        _ => None,
    }
}

/// Silence timeout before a lone `ESC` (`0x1b`) byte is emitted as [`MenuInput::Back`].
pub const BENCH_STDIN_ESC_TIMEOUT: Duration = Duration::from_millis(60);
/// Silence timeout before an incomplete CSI/SS3 sequence resets cleanly back to normal decoding.
const BENCH_STDIN_SEQ_ABORT_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchEscState {
    Normal,
    Esc { since: Instant },
    Csi { since: Instant, param_len: u8 },
    Ss3 { since: Instant },
}

/// Streaming byte decoder for strictly opt-in `--bench-stdin` serial/UART HIL control.
///
/// Decodes ANSI arrow keys (`ESC [ A/B/C/D` and `ESC O A/B/C/D`), standalone `ESC`, single-byte
/// UART keys (`j`=RotateCw, `k`=RotateCcw, `\r`/`\n`=OkPress with `\r\n` dedup, `q`=Back), and
/// delegates all remaining hosted `--stdin-keys` tokens (`+`/`-`/`d`/`u`/`l`/`r`/`p`/`o`/`b`/`f`/`*`)
/// directly to [`parse_stdin_key_byte`].
#[derive(Debug, Clone)]
pub struct BenchStdinDecoder {
    esc: BenchEscState,
    last_was_cr: bool,
}

impl Default for BenchStdinDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl BenchStdinDecoder {
    pub fn new() -> Self {
        Self {
            esc: BenchEscState::Normal,
            last_was_cr: false,
        }
    }

    /// Feed one raw byte read from non-blocking stdin and append any decoded [`MenuInput`] events.
    pub fn push_byte(&mut self, b: u8, now: Instant, out: &mut Vec<MenuInput>) {
        match self.esc {
            BenchEscState::Normal => {
                if b == 0x1b {
                    self.last_was_cr = false;
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.decode_normal_byte(b, out);
                }
            }
            BenchEscState::Esc { .. } => match b {
                b'[' => {
                    self.esc = BenchEscState::Csi {
                        since: now,
                        param_len: 0,
                    };
                }
                b'O' => {
                    self.esc = BenchEscState::Ss3 { since: now };
                }
                0x1b => {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Esc { since: now };
                }
                _ => {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Normal;
                    self.decode_normal_byte(b, out);
                }
            },
            BenchEscState::Csi { since, param_len } => {
                if (0x20..=0x3f).contains(&b) {
                    if param_len < 8 {
                        self.esc = BenchEscState::Csi {
                            since,
                            param_len: param_len + 1,
                        };
                    } else {
                        self.esc = BenchEscState::Normal;
                    }
                } else if (0x40..=0x7e).contains(&b) {
                    if let Some(ev) = Self::decode_arrow_final(b) {
                        out.push(ev);
                    }
                    self.esc = BenchEscState::Normal;
                } else if b == 0x1b {
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.esc = BenchEscState::Normal;
                }
            }
            BenchEscState::Ss3 { .. } => {
                if let Some(ev) = Self::decode_arrow_final(b) {
                    out.push(ev);
                    self.esc = BenchEscState::Normal;
                } else if b == 0x1b {
                    self.esc = BenchEscState::Esc { since: now };
                } else {
                    self.esc = BenchEscState::Normal;
                }
            }
        }
    }

    /// Flush a pending lone `ESC` byte as [`MenuInput::Back`] once [`BENCH_STDIN_ESC_TIMEOUT`]
    /// has elapsed without a `[` / `O` follow-up, or reset stale partial escape sequences.
    pub fn flush_timeout(&mut self, now: Instant, out: &mut Vec<MenuInput>) {
        match self.esc {
            BenchEscState::Normal => {}
            BenchEscState::Esc { since } => {
                if now.saturating_duration_since(since) >= BENCH_STDIN_ESC_TIMEOUT {
                    out.push(MenuInput::Back);
                    self.esc = BenchEscState::Normal;
                }
            }
            BenchEscState::Csi { since, .. } | BenchEscState::Ss3 { since } => {
                if now.saturating_duration_since(since) >= BENCH_STDIN_SEQ_ABORT_TIMEOUT {
                    self.esc = BenchEscState::Normal;
                }
            }
        }
    }

    fn decode_arrow_final(b: u8) -> Option<MenuInput> {
        match b {
            b'A' => Some(MenuInput::RotateCcw),
            b'B' => Some(MenuInput::RotateCw),
            b'C' => Some(MenuInput::Right),
            b'D' => Some(MenuInput::Left),
            _ => None,
        }
    }

    fn decode_normal_byte(&mut self, b: u8, out: &mut Vec<MenuInput>) {
        match b {
            b'\r' => {
                self.last_was_cr = true;
                out.push(MenuInput::OkPress);
            }
            b'\n' => {
                if self.last_was_cr {
                    self.last_was_cr = false;
                } else {
                    out.push(MenuInput::OkPress);
                }
            }
            b'j' | b'J' => {
                self.last_was_cr = false;
                out.push(MenuInput::RotateCw);
            }
            b'k' | b'K' => {
                self.last_was_cr = false;
                out.push(MenuInput::RotateCcw);
            }
            b'q' | b'Q' => {
                self.last_was_cr = false;
                out.push(MenuInput::Back);
            }
            other => {
                self.last_was_cr = false;
                if let Some(ev) = parse_stdin_key_byte(other) {
                    out.push(ev);
                }
            }
        }
    }
}

/// Action requested by the state machine for the host runner to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    None,
    BootInstalled,
    BootStock,
    TryUsb(Box<UsbBundleInfo>),
    InstallUsb(Box<UsbBundleInfo>),
    UninstallStock,
    /// User toggled the power-on default OS via `★` Favorites; persist to `MZB1 v2` on `boot1` and stay in menu!
    PersistDefaultOs(DefaultOsChoice),
    /// Driver confirmed `[Restart]` on `Screen::ActionComplete` or `Screen::Error`.
    Restart,
    Dismiss,
    Preempted,
}

impl MenuAction {
    /// Concise, log-safe static label for structured `MZD_BOOT_MENU_ACTION` / Reverse-interlock
    /// telemetry (never dumps raw paths or multi-line debug state).
    pub const fn log_label(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BootInstalled => "boot-installed",
            Self::BootStock => "boot-stock",
            Self::TryUsb(_) => "try-usb",
            Self::InstallUsb(_) => "install-usb",
            Self::UninstallStock => "uninstall-stock",
            Self::PersistDefaultOs(_) => "persist-default",
            Self::Restart => "restart",
            Self::Dismiss => "dismiss",
            Self::Preempted => "preempted",
        }
    }
}

/// Complete `mzd-boot` UI state.
#[derive(Debug, Clone)]
pub struct MenuState {
    pub version: String,
    /// Optional stable OS slug identifier (`p4:/mzd-boot/os/meta.toml` `id = "greenlight"`).
    pub installed_id: Option<String>,
    pub installed_name: String,
    pub installed_version: Option<String>,
    /// Recorded SHA-256 of the currently installed OS's `rootfs.tar` (`meta.toml`).
    pub installed_rootfs_sha256: Option<String>,
    /// Recorded SHA-256 (Stage 1 `MZD1`) of currently installed `/dev/ffx00` `mzd-boot`
    /// (`None` on first-time install).
    pub installed_mzd_boot_sha256: Option<String>,
    /// True when no custom OS is installed yet (first-time install shows `<Name> <Ver>` +
    /// `Exit`/`Cancel` / `Install`, writing Stage 1, Stage 2 `p3`, and OS data `p4`).
    pub is_first_time_install: bool,
    /// True when a direct-entry confirm screen (`ReturnScreen::ExitToCaller`) was launched from
    /// Stock Mazda Connect (`mzd_boot.confirm_install=1`) so `Exit`/`Back` returns straight to
    /// Stock Mazda Connect even when Two-Stage `p3`/`p4` is already installed.
    pub cancel_exits_to_stock: bool,
    pub default_os: DefaultOsChoice,
    /// Require a writable `>= 3 GiB` USB/SD scratch drive on `ConfirmUninstall`.
    pub require_scratch_for_uninstall: bool,
    pub scratch_media: Option<ScratchMedia>,
    /// Specific amber guidance when an inserted SD card is unsuitable (exFAT / NTFS / <3 GB / RO).
    pub scratch_issue: Option<ScratchIssue>,
    /// Transient inline amber notice shown on Main/MainWithUsb (e.g. `"Could not save default."`).
    pub status_notice: Option<String>,
    pub allow_install: bool,
    pub allow_uninstall: bool,
    pub usb: Option<UsbBundleInfo>,
    pub screen: Screen,
}

impl MenuState {
    pub fn new_main(
        version: impl Into<String>,
        installed_name: Option<&str>,
        usb: Option<UsbBundleInfo>,
        allow_install: bool,
        allow_uninstall: bool,
    ) -> Self {
        let screen = if usb.is_some() {
            Screen::MainWithUsb { focus: 0 }
        } else {
            Screen::Main { focus: 0 }
        };
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install,
            allow_uninstall,
            usb,
            screen,
        }
    }

    pub fn new_recovery(
        version: impl Into<String>,
        installed_name: Option<&str>,
        countdown_s: u8,
        allow_install: bool,
        allow_uninstall: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install,
            allow_uninstall,
            usb: None,
            screen: Screen::Recovery {
                focus: 0,
                countdown_s: countdown_s.max(1),
                paused: false,
            },
        }
    }

    pub fn new_parked_popup(
        version: impl Into<String>,
        installed_name: Option<&str>,
        usb: UsbBundleInfo,
        allow_install: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install,
            allow_uninstall: false,
            usb: Some(usb),
            screen: Screen::ParkedPopup { focus: 0 },
        }
    }

    pub fn new_complete(
        version: impl Into<String>,
        kind: CompleteKind,
        media_removed: bool,
    ) -> Self {
        let auto_restart_s = if kind.requires_media_removal() {
            None
        } else {
            Some(DEFAULT_COMPLETE_AUTO_RESTART_S)
        };
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: DEFAULT_INSTALLED_NAME.to_string(),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install: false,
            allow_uninstall: false,
            usb: None,
            screen: Screen::ActionComplete {
                kind,
                media_removed,
                auto_restart_s,
            },
        }
    }

    pub fn new_error(
        version: impl Into<String>,
        kind: ErrorScreenKind,
        can_return_to_menu: bool,
    ) -> Self {
        Self {
            version: version.into(),
            installed_id: None,
            installed_name: DEFAULT_INSTALLED_NAME.to_string(),
            installed_version: None,
            installed_rootfs_sha256: None,
            installed_mzd_boot_sha256: None,
            is_first_time_install: false,
            cancel_exits_to_stock: false,
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            scratch_issue: None,
            status_notice: None,
            allow_install: false,
            allow_uninstall: false,
            usb: None,
            screen: Screen::Error {
                kind,
                can_return_to_menu,
            },
        }
    }

    /// Return `(base_name, optional_version)` for the currently installed OS without double versions.
    pub fn installed_name_and_version(&self) -> (&str, Option<&str>) {
        if let Some(ver) = self
            .installed_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let base = strip_trailing_version(&self.installed_name, ver);
            let base = if base.is_empty() {
                DEFAULT_INSTALLED_NAME
            } else {
                base
            };
            (base, Some(ver))
        } else {
            let (base, ver) = split_os_name_version(&self.installed_name);
            if base.is_empty() {
                (DEFAULT_INSTALLED_NAME, None)
            } else {
                (base, ver)
            }
        }
    }

    /// Version-free base name for the installed OS (for `Uninstall <OS>`, `Retry <OS>`, etc.).
    pub fn installed_base_name(&self) -> &str {
        self.installed_name_and_version().0
    }

    /// Return `(base_name, optional_version)` for the active USB OS bundle.
    pub fn usb_name_and_version(&self) -> (&str, Option<&str>) {
        match self.usb.as_ref() {
            Some(u) => u.name_and_version(),
            None => (DEFAULT_USB_NAME, None),
        }
    }

    /// True iff this action is an in-place upgrade of the exact same installed OS (not a fresh
    /// first-time install and not an OS swap to a different OS).
    pub fn is_same_os_upgrade(&self) -> bool {
        if self.is_first_time_install {
            return false;
        }
        let Some(usb) = self.usb.as_ref() else {
            return false;
        };
        let (inst_base, _) = self.installed_name_and_version();
        let (usb_base, _) = usb.name_and_version();
        is_same_os_identity(
            self.installed_id.as_deref(),
            inst_base,
            usb.id.as_deref(),
            usb_base,
        )
    }

    /// Return `Some((old8, new8))` (lowercase 8-char SHA-256 prefixes) when upgrading the same OS
    /// between two builds that share the same version string (or both omit version) and carry
    /// distinct `rootfs_tar_sha256` hashes (e.g. non-release builds `fe329cde -> aab38211`).
    pub fn upgrade_sha_transition(&self) -> Option<(String, String)> {
        if !self.is_same_os_upgrade() {
            return None;
        }
        let usb = self.usb.as_ref()?;
        let (_, inst_ver) = self.installed_name_and_version();
        let (_, usb_ver) = usb.name_and_version();
        compute_upgrade_sha_transition(
            inst_ver,
            self.installed_rootfs_sha256.as_deref(),
            usb_ver,
            usb.rootfs_tar_sha256.as_deref(),
        )
    }

    /// True iff the plugged USB bundle includes a standalone `mzd-boot` payload whose SHA-256
    /// differs from the currently installed `mzd-boot` (displays the quiet informational
    /// `mzd-boot <cur> → <new>` line on `ConfirmInstall`).
    pub fn has_different_bundled_mzd_boot(&self) -> bool {
        if self.is_first_time_install {
            return false;
        }
        let Some(usb) = self.usb.as_ref() else {
            return false;
        };
        let Some(bundled) = usb
            .bundled_mzd_boot_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        match self
            .installed_mzd_boot_sha256
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(installed) => !installed.eq_ignore_ascii_case(bundled),
            None => true,
        }
    }

    /// Return `(current_ver, target_label)` for the quiet `mzd-boot` comparison row when
    /// `has_different_bundled_mzd_boot()` is true, or `None` when omitted/identical.
    pub fn mzd_boot_transition_labels(&self) -> Option<(String, String)> {
        if !self.has_different_bundled_mzd_boot() {
            return None;
        }
        let cur_norm = normalize_mzd_boot_version(&self.version);
        let cur = if cur_norm.is_empty() {
            "current".to_string()
        } else {
            cur_norm.to_string()
        };
        let usb_ver = self
            .usb
            .as_ref()
            .and_then(|u| u.bundled_mzd_boot_version.as_deref())
            .and_then(|v| sanitize_os_version(Some(v)));
        let next = match usb_ver {
            Some(v) => {
                let norm = normalize_mzd_boot_version(&v);
                if norm.is_empty() {
                    "bundled".to_string()
                } else if norm.eq_ignore_ascii_case(&cur) {
                    "different".to_string()
                } else {
                    norm.to_string()
                }
            }
            None => "bundled".to_string(),
        };
        Some((cur, next))
    }

    /// True iff the `Uninstall` confirmation action is unlocked (either legacy Zero-USB mode or
    /// Path A Option 2A with a verified `>= 3 GiB` writable USB/SD scratch drive ready).
    pub fn uninstall_ready(&self) -> bool {
        !self.require_scratch_for_uninstall || self.scratch_media.is_some()
    }

    pub fn usb_name(&self) -> &str {
        self.usb
            .as_ref()
            .map(|u| u.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_USB_NAME)
    }

    /// True iff the currently focused row supports the Mazda `★` Favorites default toggle
    /// (`Boot <Name>` or `Boot Mazda Connect` on `Main` / `MainWithUsb`), controlling whether
    /// the contextual footer displays `★ Default`.
    pub fn focus_supports_favorite_default(&self) -> bool {
        match self.screen {
            Screen::Main { focus } => focus == 0 || focus == 1,
            Screen::MainWithUsb { focus } => {
                let usb_rows = if self.allow_install { 2 } else { 1 };
                focus == usb_rows || focus == usb_rows + 1
            }
            _ => false,
        }
    }

    /// Number of selectable rows on the current screen.
    pub fn row_count(&self) -> usize {
        match self.screen {
            Screen::Main { .. } | Screen::Recovery { .. } => {
                if self.allow_uninstall {
                    3
                } else {
                    2
                }
            }
            Screen::MainWithUsb { .. } => {
                let usb_rows = if self.allow_install { 2 } else { 1 };
                let sys_rows = 2;
                let uninst_rows = usize::from(self.allow_uninstall);
                usb_rows + sys_rows + uninst_rows
            }
            Screen::ConfirmUninstall { .. } => {
                // Option 2A gate (Path A only): Uninstall row stays disabled until 3 GB writable USB/SD is ready.
                if self.uninstall_ready() {
                    2
                } else {
                    1
                }
            }
            Screen::ConfirmInstall { .. } => 2,
            Screen::ParkedPopup { .. } => {
                if self.allow_install {
                    3
                } else {
                    2
                }
            }
            Screen::Progress { .. } => 0,
            Screen::ActionComplete { .. } | Screen::Error { .. } => 1,
        }
    }

    /// Apply a requested `--initial-screen` after initial USB/scratch settle.
    /// Direct confirm screens (`ConfirmInstall` / `ConfirmRestore`) fall back cleanly to
    /// `Main` / `MainWithUsb` when their prerequisite (USB bundle / stock backup) is absent.
    pub fn apply_initial_screen(&mut self, initial: InitialScreen) {
        match initial {
            InitialScreen::Menu => {
                if matches!(self.screen, Screen::Main { .. }) && self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                }
            }
            InitialScreen::ConfirmInstall => {
                if self.usb.is_some() && self.allow_install {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                } else {
                    self.screen = Screen::Main { focus: 0 };
                }
            }
            InitialScreen::ConfirmRestore => {
                if self.allow_uninstall {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::ExitToCaller,
                    };
                } else if self.usb.is_some() {
                    self.screen = Screen::MainWithUsb { focus: 0 };
                } else {
                    self.screen = Screen::Main { focus: 0 };
                }
            }
        }
    }

    fn return_to_screen(&mut self, target: ReturnScreen) {
        self.screen = match target {
            ReturnScreen::Main | ReturnScreen::ExitToCaller => {
                if self.usb.is_some() {
                    Screen::MainWithUsb { focus: 0 }
                } else {
                    Screen::Main { focus: 0 }
                }
            }
            ReturnScreen::Recovery => Screen::Recovery {
                focus: 0,
                countdown_s: DEFAULT_RECOVERY_COUNTDOWN_S,
                paused: true,
            },
            ReturnScreen::MainWithUsb => {
                if self.usb.is_some() {
                    Screen::MainWithUsb { focus: 0 }
                } else {
                    Screen::Main { focus: 0 }
                }
            }
            ReturnScreen::ParkedPopup => Screen::ParkedPopup { focus: 0 },
        };
    }

    fn cancel_or_return(&mut self, target: ReturnScreen) -> MenuAction {
        match target {
            ReturnScreen::ExitToCaller => {
                if self.is_first_time_install || self.cancel_exits_to_stock {
                    MenuAction::BootStock
                } else {
                    MenuAction::BootInstalled
                }
            }
            other => {
                self.return_to_screen(other);
                MenuAction::None
            }
        }
    }

    /// Apply one Commander/hotplug/timer event and return the resulting action (if any).
    pub fn handle_input(&mut self, input: MenuInput) -> MenuAction {
        // Progress screens lock ALL user inputs cleanly!
        if matches!(self.screen, Screen::Progress { .. }) {
            return MenuAction::None;
        }

        match input {
            MenuInput::Preempt => MenuAction::Preempted,
            MenuInput::OkRelease => MenuAction::None,
            MenuInput::ScratchMediaChanged(media) => {
                self.scratch_media = media;
                if media.is_some() {
                    self.scratch_issue = None;
                }
                if let Screen::ConfirmUninstall { focus, return_to } = self.screen {
                    if !self.uninstall_ready() && focus > 0 {
                        // Immediately clamp focus back to Cancel if scratch drive is unplugged!
                        self.screen = Screen::ConfirmUninstall {
                            focus: 0,
                            return_to,
                        };
                    }
                }
                MenuAction::None
            }
            MenuInput::ScratchIssueChanged(issue) => {
                self.scratch_issue = issue;
                MenuAction::None
            }
            MenuInput::WatchedMediaRemoved => {
                if let Screen::ActionComplete {
                    kind,
                    auto_restart_s,
                    ..
                } = self.screen
                {
                    self.screen = Screen::ActionComplete {
                        kind,
                        media_removed: true,
                        auto_restart_s,
                    };
                }
                MenuAction::None
            }
            MenuInput::Tick1s => {
                match self.screen {
                    Screen::Recovery {
                        focus,
                        countdown_s,
                        paused,
                    } => {
                        if !paused {
                            if countdown_s <= 1 {
                                return MenuAction::BootStock;
                            }
                            self.screen = Screen::Recovery {
                                focus,
                                countdown_s: countdown_s - 1,
                                paused: false,
                            };
                        }
                    }
                    Screen::ActionComplete {
                        kind,
                        media_removed,
                        auto_restart_s: Some(secs),
                    } if !kind.requires_media_removal() || media_removed => {
                        if secs <= 1 {
                            return MenuAction::Restart;
                        }
                        self.screen = Screen::ActionComplete {
                            kind,
                            media_removed,
                            auto_restart_s: Some(secs - 1),
                        };
                    }
                    _ => {}
                }
                MenuAction::None
            }
            MenuInput::UsbInserted(info) => {
                self.usb = Some(*info);
                // Intentionally only transition from `Main` -> `MainWithUsb`; `Recovery` keeps
                // its 12s auto-rescue countdown active so a forgotten USB stick cannot disarm
                // automatic crash-loop fallback to Mazda Connect.
                // If the driver already scrolled off row 0 on `Main` (e.g. to "Boot Mazda Connect"
                // or "Restore Factory") while async USB verification was running, shift `focus`
                // down by `usb_rows` so their highlighted row never jumps out from under them.
                if let Screen::Main { focus } = self.screen {
                    let usb_rows = if self.allow_install { 2 } else { 1 };
                    let shifted = if focus > 0 {
                        focus.saturating_add(usb_rows)
                    } else {
                        0
                    };
                    self.screen = Screen::MainWithUsb { focus: 0 };
                    let max_idx = self.row_count().saturating_sub(1);
                    self.screen = Screen::MainWithUsb {
                        focus: shifted.min(max_idx),
                    };
                } else if let Screen::ConfirmInstall { focus, return_to } = self.screen {
                    let max_idx = self.row_count().saturating_sub(1);
                    if focus > max_idx {
                        self.screen = Screen::ConfirmInstall {
                            focus: 0,
                            return_to,
                        };
                    }
                }
                MenuAction::None
            }
            MenuInput::UsbRemoved => {
                self.usb = None;
                match self.screen {
                    Screen::MainWithUsb { .. } => {
                        self.screen = Screen::Main { focus: 0 };
                        MenuAction::None
                    }
                    Screen::ConfirmInstall { return_to, .. } => {
                        if return_to == ReturnScreen::ParkedPopup {
                            MenuAction::Preempted
                        } else {
                            self.screen = Screen::Main { focus: 0 };
                            MenuAction::None
                        }
                    }
                    Screen::ParkedPopup { .. } => MenuAction::Preempted,
                    _ => MenuAction::None,
                }
            }
            MenuInput::RotateCw | MenuInput::Right => {
                self.status_notice = None;
                self.rotate(1);
                MenuAction::None
            }
            MenuInput::RotateCcw | MenuInput::Left => {
                self.status_notice = None;
                self.rotate(-1);
                MenuAction::None
            }
            MenuInput::Favorite => {
                self.status_notice = None;
                self.handle_favorite()
            }
            MenuInput::Back => {
                self.status_notice = None;
                self.handle_back()
            }
            MenuInput::OkPress => {
                self.status_notice = None;
                self.handle_ok()
            }
        }
    }

    fn handle_favorite(&mut self) -> MenuAction {
        let target = match self.screen {
            Screen::Main { focus: 0 } => Some(DefaultOsChoice::Custom),
            Screen::Main { focus: 1 } => Some(DefaultOsChoice::Stock),
            Screen::MainWithUsb { focus } => {
                let usb_rows = if self.allow_install { 2 } else { 1 };
                if focus == usb_rows {
                    Some(DefaultOsChoice::Custom)
                } else if focus == usb_rows + 1 {
                    Some(DefaultOsChoice::Stock)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(choice) = target {
            if self.default_os != choice {
                self.default_os = choice;
                return MenuAction::PersistDefaultOs(choice);
            }
        }
        MenuAction::None
    }

    fn rotate(&mut self, delta: isize) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        let step = |f: usize| -> usize {
            (f as isize)
                .saturating_add(delta)
                .clamp(0, (n - 1) as isize) as usize
        };
        self.screen = match self.screen {
            Screen::Main { focus } => Screen::Main { focus: step(focus) },
            Screen::Recovery {
                focus, countdown_s, ..
            } => Screen::Recovery {
                focus: step(focus),
                countdown_s,
                paused: true,
            },
            Screen::MainWithUsb { focus } => Screen::MainWithUsb { focus: step(focus) },
            Screen::ConfirmUninstall { focus, return_to } => Screen::ConfirmUninstall {
                focus: if self.uninstall_ready() {
                    step(focus)
                } else {
                    0
                },
                return_to,
            },
            Screen::ConfirmInstall { focus, return_to } => Screen::ConfirmInstall {
                focus: step(focus),
                return_to,
            },
            Screen::ParkedPopup { focus } => Screen::ParkedPopup { focus: step(focus) },
            Screen::Progress { .. } | Screen::ActionComplete { .. } | Screen::Error { .. } => {
                self.screen
            }
        };
    }

    fn handle_back(&mut self) -> MenuAction {
        match self.screen {
            Screen::ConfirmUninstall { return_to, .. }
            | Screen::ConfirmInstall { return_to, .. } => self.cancel_or_return(return_to),
            Screen::ParkedPopup { .. } => MenuAction::Dismiss,
            Screen::Recovery {
                focus, countdown_s, ..
            } => {
                self.screen = Screen::Recovery {
                    focus,
                    countdown_s,
                    paused: true,
                };
                MenuAction::None
            }
            Screen::Main { .. } | Screen::MainWithUsb { .. } => match self.default_os {
                DefaultOsChoice::Custom => MenuAction::BootInstalled,
                DefaultOsChoice::Stock => MenuAction::BootStock,
            },
            Screen::Error {
                can_return_to_menu: true,
                ..
            } => {
                self.return_to_screen(ReturnScreen::Main);
                MenuAction::None
            }
            Screen::Error {
                kind: ErrorScreenKind::UnsupportedStorage { .. },
                can_return_to_menu: false,
            } => MenuAction::Restart,
            Screen::Progress { .. }
            | Screen::ActionComplete { .. }
            | Screen::Error {
                can_return_to_menu: false,
                ..
            } => MenuAction::None,
        }
    }

    fn handle_ok(&mut self) -> MenuAction {
        match self.screen {
            Screen::Main { focus } => match focus {
                0 => MenuAction::BootInstalled,
                1 => MenuAction::BootStock,
                2 if self.allow_uninstall => {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::Main,
                    };
                    MenuAction::None
                }
                _ => MenuAction::None,
            },
            Screen::Recovery { focus, .. } => match focus {
                0 => MenuAction::BootStock,
                1 => MenuAction::BootInstalled,
                2 if self.allow_uninstall => {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::Recovery,
                    };
                    MenuAction::None
                }
                _ => MenuAction::None,
            },
            Screen::MainWithUsb { focus } => {
                let usb_rows = if self.allow_install { 2 } else { 1 };
                if focus == 0 {
                    if let Some(usb) = self.usb.clone() {
                        MenuAction::TryUsb(Box::new(usb))
                    } else {
                        MenuAction::None
                    }
                } else if self.allow_install && focus == 1 {
                    if self.usb.is_some() {
                        self.screen = Screen::ConfirmInstall {
                            focus: 0,
                            return_to: ReturnScreen::MainWithUsb,
                        };
                    }
                    MenuAction::None
                } else if focus == usb_rows {
                    MenuAction::BootInstalled
                } else if focus == usb_rows + 1 {
                    MenuAction::BootStock
                } else if self.allow_uninstall && focus == usb_rows + 2 {
                    self.screen = Screen::ConfirmUninstall {
                        focus: 0,
                        return_to: ReturnScreen::MainWithUsb,
                    };
                    MenuAction::None
                } else {
                    MenuAction::None
                }
            }
            Screen::ConfirmUninstall { focus, return_to } => {
                if focus == 0 || !self.uninstall_ready() {
                    self.cancel_or_return(return_to)
                } else {
                    self.screen = Screen::Progress {
                        kind: ProgressKind::Uninstalling,
                        step_idx: 0,
                        pct_override: None,
                        eta_secs_override: None,
                    };
                    MenuAction::UninstallStock
                }
            }
            Screen::ConfirmInstall { focus, return_to } => {
                if focus == 0 {
                    self.cancel_or_return(return_to)
                } else if let Some(usb) = self.usb.clone() {
                    let progress_kind = if self.is_first_time_install {
                        ProgressKind::FirstTimeInstall
                    } else if self.is_same_os_upgrade() {
                        ProgressKind::Upgrading
                    } else {
                        ProgressKind::Installing
                    };
                    self.screen = Screen::Progress {
                        kind: progress_kind,
                        step_idx: 0,
                        pct_override: None,
                        eta_secs_override: None,
                    };
                    MenuAction::InstallUsb(Box::new(usb))
                } else {
                    self.cancel_or_return(return_to)
                }
            }
            Screen::ParkedPopup { focus } => match focus {
                0 => MenuAction::Dismiss,
                1 => {
                    if let Some(usb) = self.usb.clone() {
                        MenuAction::TryUsb(Box::new(usb))
                    } else {
                        MenuAction::Dismiss
                    }
                }
                2 if self.allow_install => {
                    self.screen = Screen::ConfirmInstall {
                        focus: 0,
                        return_to: ReturnScreen::ParkedPopup,
                    };
                    MenuAction::None
                }
                _ => MenuAction::Dismiss,
            },
            Screen::Progress { .. } => MenuAction::None,
            Screen::ActionComplete {
                kind,
                media_removed,
                ..
            } => {
                if !kind.requires_media_removal() || media_removed {
                    MenuAction::Restart
                } else {
                    MenuAction::None
                }
            }
            Screen::Error {
                can_return_to_menu, ..
            } => {
                if can_return_to_menu {
                    self.return_to_screen(ReturnScreen::Main);
                    MenuAction::None
                } else {
                    MenuAction::Restart
                }
            }
        }
    }

    /// Return `true` iff `input` can potentially emit an FMVSS 111 Reverse-guarded action
    /// (`BootStock`, `TryUsb`, `InstallUsb`, `UninstallStock`, `Restart`), allowing callers to
    /// skip redundant sysfs Reverse GPIO reads on non-action inputs (`Tick1s` outside active
    /// `Recovery`, `OkRelease`, rotary focus movement, media polls, etc.).
    pub fn input_needs_reverse_check(&self, input: &MenuInput) -> bool {
        match input {
            MenuInput::OkPress | MenuInput::Back => true,
            MenuInput::Tick1s => matches!(
                self.screen,
                Screen::Recovery { paused: false, .. }
                    | Screen::ActionComplete {
                        auto_restart_s: Some(_),
                        ..
                    }
            ),
            _ => false,
        }
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock and report whether
    /// any rendered menu state actually changed (`visual_changed == false` for no-op `Tick1s`,
    /// `OkRelease`, clamped scrolls past row ends, Reverse-suppressed clicks, or unchanged media
    /// polls), eliminating wasted full-screen `/dev/fb0` redraws.
    pub fn handle_input_with_change_report(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> (MenuAction, Option<MenuAction>, bool) {
        let prev_screen = self.screen;
        let prev_default = self.default_os;
        let prev_scratch_media = self.scratch_media;
        let prev_scratch_issue = self.scratch_issue;
        let prev_status_notice = self.status_notice.clone();
        let usb_would_change = match &input {
            MenuInput::UsbInserted(info) => self.usb.as_ref() != Some(info.as_ref()),
            MenuInput::UsbRemoved => self.usb.is_some(),
            _ => false,
        };
        let (act, suppressed) = self.handle_input_with_reverse_guard_report(input, reverse_engaged);
        let visual_changed = self.screen != prev_screen
            || self.default_os != prev_default
            || self.scratch_media != prev_scratch_media
            || self.scratch_issue != prev_scratch_issue
            || self.status_notice != prev_status_notice
            || usb_would_change;
        (act, suppressed, visual_changed)
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock, returning
    /// `(effective_action, suppressed_action)` so callers can log explicit
    /// `MZD_BOOT_REVERSE_SUPPRESSED` diagnostics strictly when an action was actually blocked
    /// (without spamming on `Tick1s` or navigation events while parked in Reverse).
    pub fn handle_input_with_reverse_guard_report(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> (MenuAction, Option<MenuAction>) {
        let prev_screen = self.screen;
        let act = self.handle_input(input);
        if reverse_engaged
            && !matches!(
                act,
                MenuAction::None
                    | MenuAction::BootInstalled
                    | MenuAction::PersistDefaultOs(_)
                    | MenuAction::Dismiss
                    | MenuAction::Preempted
            )
        {
            self.screen = prev_screen;
            return (MenuAction::None, Some(act));
        }
        (act, None)
    }

    /// Apply one input event while enforcing the FMVSS 111 Reverse interlock:
    /// if Reverse gear is engaged and the event would trigger a flash or kexec action
    /// (`BootStock`, `TryUsb`, `InstallUsb`, `UninstallStock`), roll back any transition into
    /// input-locked `Screen::Progress` and suppress the action so the menu remains responsive.
    pub fn handle_input_with_reverse_guard(
        &mut self,
        input: MenuInput,
        reverse_engaged: bool,
    ) -> MenuAction {
        self.handle_input_with_reverse_guard_report(input, reverse_engaged)
            .0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_usb(name: &str) -> UsbBundleInfo {
        UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            id: None,
            name: name.to_string(),
            version: None,
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: Some(PathBuf::from("/mnt/usb/boot/initramfs.cpio.zst")),
            initramfs_sha256: Some("11".repeat(32)),
            two_stage: None,
            rootfs_tar_sha256: None,
            cmdline: None,
            bundled_mzd_boot_sha256: None,
            bundled_mzd_boot_version: None,
            install_tips: Vec::new(),
        }
    }

    #[test]
    fn favorites_star_toggles_default_os_on_bootable_rows_only() {
        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        assert_eq!(st.default_os, DefaultOsChoice::Custom);
        assert!(st.focus_supports_favorite_default());

        // Focus 1 = Boot Mazda Connect -> ★ switches default to Stock and returns PersistDefaultOs
        st.handle_input(MenuInput::RotateCw);
        assert!(st.focus_supports_favorite_default());
        assert_eq!(
            st.handle_input(MenuInput::Favorite),
            MenuAction::PersistDefaultOs(DefaultOsChoice::Stock)
        );
        assert_eq!(st.default_os, DefaultOsChoice::Stock);

        // Focus 2 = Uninstall -> footer hides ★ Default and pressing ★ is a no-op
        st.handle_input(MenuInput::RotateCw);
        assert!(!st.focus_supports_favorite_default());
        assert_eq!(st.handle_input(MenuInput::Favorite), MenuAction::None);
        assert_eq!(st.default_os, DefaultOsChoice::Stock);

        // Focus 2 = Restore Factory -> extra RotateCw clamps at bottom (no wrap)
        st.handle_input(MenuInput::RotateCw);
        assert_eq!(st.screen, Screen::Main { focus: 2 });

        // Rotate back up to Focus 0 = Boot Greenlight -> ★ switches default back to Custom
        st.handle_input(MenuInput::RotateCcw);
        st.handle_input(MenuInput::RotateCcw);
        assert_eq!(st.screen, Screen::Main { focus: 0 });
        assert_eq!(
            st.handle_input(MenuInput::Favorite),
            MenuAction::PersistDefaultOs(DefaultOsChoice::Custom)
        );
        assert_eq!(st.default_os, DefaultOsChoice::Custom);
    }

    #[test]
    fn confirm_uninstall_gates_on_3gb_scratch_media_and_unlocks_live() {
        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st.handle_input(MenuInput::RotateCw); // focus 1 (Boot Mazda Connect)
        st.handle_input(MenuInput::RotateCw); // focus 2 (Restore Factory)
        st.handle_input(MenuInput::OkPress);
        assert_eq!(
            st.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main
            }
        );

        // Without 3 GB USB/SD scratch media: Uninstall is disabled & focus clamps to 0 (Cancel)!
        assert_eq!(st.row_count(), 1);
        st.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main
            }
        );

        // Plug in writable 3 GB USB drive -> unlocks live!
        st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::UsbDrive)));
        assert_eq!(st.row_count(), 2);
        st.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st.screen,
            Screen::ConfirmUninstall {
                focus: 1,
                return_to: ReturnScreen::Main
            }
        );

        // Unplug USB before pressing OK -> immediately clamps focus back to Cancel!
        st.handle_input(MenuInput::ScratchMediaChanged(None));
        assert_eq!(
            st.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main
            }
        );

        // Plug SD card -> rotate to Uninstall -> OK triggers UninstallStock & locks inputs!
        st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::SdCard)));
        st.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st.handle_input(MenuInput::OkPress),
            MenuAction::UninstallStock
        );
        assert!(matches!(
            st.screen,
            Screen::Progress {
                kind: ProgressKind::Uninstalling,
                ..
            }
        ));
        assert_eq!(st.handle_input(MenuInput::Back), MenuAction::None);
        assert_eq!(st.handle_input(MenuInput::Preempt), MenuAction::None);

        // Legacy Split-TOOB without mmcblk0p3 (`require_scratch_for_uninstall = false`):
        // Zero-USB uninstall stays immediately unlocked without needing a 3 GB scratch drive!
        let mut legacy = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        legacy.require_scratch_for_uninstall = false;
        legacy.handle_input(MenuInput::RotateCw); // Boot Mazda Connect
        legacy.handle_input(MenuInput::RotateCw); // Restore Factory
        legacy.handle_input(MenuInput::OkPress);
        assert_eq!(legacy.row_count(), 2);
        legacy.handle_input(MenuInput::RotateCw);
        assert_eq!(
            legacy.handle_input(MenuInput::OkPress),
            MenuAction::UninstallStock
        );
    }

    #[test]
    fn recovery_countdown_pauses_on_rotate_and_auto_boots_stock_on_zero() {
        let mut st = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 2, true, true);
        assert_eq!(st.handle_input(MenuInput::Tick1s), MenuAction::None);
        assert_eq!(
            st.screen,
            Screen::Recovery {
                focus: 0,
                countdown_s: 1,
                paused: false
            }
        );
        assert_eq!(st.handle_input(MenuInput::Tick1s), MenuAction::BootStock);

        let mut st2 = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 3, true, true);
        st2.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st2.screen,
            Screen::Recovery {
                focus: 1,
                countdown_s: 3,
                paused: true
            }
        );
        assert_eq!(st2.handle_input(MenuInput::Tick1s), MenuAction::None);
    }

    #[test]
    fn parked_popup_flow_and_live_usb_hotplug_preserve_uninstall() {
        let mut st = MenuState::new_main("v0.4.0", None, None, true, true);
        assert_eq!(st.installed_name, DEFAULT_INSTALLED_NAME);
        st.handle_input(MenuInput::UsbInserted(Box::new(sample_usb("MyOS"))));
        assert_eq!(st.screen, Screen::MainWithUsb { focus: 0 });
        assert_eq!(st.row_count(), 5);
        st.handle_input(MenuInput::UsbRemoved);
        assert_eq!(st.screen, Screen::Main { focus: 0 });

        let mut pop =
            MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), sample_usb("MyOS"), true);
        assert_eq!(pop.screen, Screen::ParkedPopup { focus: 0 });
        pop.handle_input(MenuInput::RotateCw); // Try
        assert!(matches!(
            pop.handle_input(MenuInput::OkPress),
            MenuAction::TryUsb(_)
        ));

        pop.handle_input(MenuInput::RotateCw); // Install (focus 2)
        assert_eq!(pop.handle_input(MenuInput::OkPress), MenuAction::None);
        assert_eq!(
            pop.screen,
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::ParkedPopup
            }
        );
        pop.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            pop.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
    }

    #[test]
    fn reverse_guard_blocks_flash_and_rolls_back_progress_screen() {
        let mut st = MenuState::new_main(
            "v0.4.0",
            Some("VeryLongCustomOperatingSystemName 0.5.0-rc1"),
            Some(sample_usb("MyOS 1.0")),
            true,
            true,
        );
        assert_eq!(
            st.installed_name,
            "VeryLongCustomOperatingSystemName 0.5.0-rc1"
        );
        assert_eq!(
            format_os_label(Some("Greenlight 0.5.0"), Some("0.5.0")),
            "Greenlight 0.5.0"
        );
        assert_eq!(
            format_os_label(Some("Greenlight"), Some("0.5.0")),
            "Greenlight 0.5.0"
        );
        assert_eq!(format_os_label(None, None), "<unnamed>");
        st.handle_input(MenuInput::RotateCw); // row 1 = Install
        st.handle_input(MenuInput::OkPress);
        st.handle_input(MenuInput::RotateCw); // focus 1 = Install
        assert_eq!(
            st.screen,
            Screen::ConfirmInstall {
                focus: 1,
                return_to: ReturnScreen::MainWithUsb
            }
        );

        // Reverse engaged: pressing OK must NOT enter input-locked Progress and must NOT flash!
        assert_eq!(
            st.handle_input_with_reverse_guard(MenuInput::OkPress, true),
            MenuAction::None
        );
        assert_eq!(
            st.screen,
            Screen::ConfirmInstall {
                focus: 1,
                return_to: ReturnScreen::MainWithUsb
            }
        );
        assert_eq!(
            st.handle_input_with_reverse_guard(MenuInput::Back, true),
            MenuAction::None
        );
        assert_eq!(st.screen, Screen::MainWithUsb { focus: 0 });
    }

    #[test]
    fn split_os_name_version_and_inline_helpers_preserve_names_cleanly() {
        assert_eq!(
            split_os_name_version("Greenlight 0.4.0"),
            ("Greenlight", Some("0.4.0"))
        );
        assert_eq!(split_os_name_version("MyOS v1.0"), ("MyOS", Some("v1.0")));
        assert_eq!(
            split_os_name_version("Greenlight OS"),
            ("Greenlight OS", None)
        );
        assert_eq!(
            split_os_name_version("Project Vega"),
            ("Project Vega", None)
        );
        assert_eq!(split_os_name_version("<unnamed>"), ("<unnamed>", None));

        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight 0.4.0"), None, true, true);
        assert_eq!(
            st.installed_name_and_version(),
            ("Greenlight", Some("0.4.0"))
        );
        assert_eq!(st.installed_base_name(), "Greenlight");

        st.installed_version = Some("0.4.0".to_string());
        assert_eq!(
            st.installed_name_and_version(),
            ("Greenlight", Some("0.4.0"))
        );

        st.installed_name = "CustomOS".to_string();
        st.installed_version = Some("beta-1".to_string());
        assert_eq!(
            st.installed_name_and_version(),
            ("CustomOS", Some("beta-1"))
        );
        assert_eq!(st.installed_base_name(), "CustomOS");
    }

    #[test]
    fn unified_confirm_install_handles_same_different_first_time_and_hosted_modes() {
        let sha_a = "a".repeat(64);
        let sha_b = "b".repeat(64);

        // 1. Same bundled mzd-boot SHA-256 (case-insensitive) -> 2 rows, no mzd-boot line
        let mut usb_same = sample_usb("Greenlight");
        usb_same.version = Some("0.5.0".to_string());
        usb_same.bundled_mzd_boot_sha256 = Some(sha_a.to_ascii_uppercase());
        usb_same.bundled_mzd_boot_version = Some("0.4.0".to_string());

        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), Some(usb_same), true, true);
        st.installed_version = Some("0.4.0".to_string());
        st.installed_mzd_boot_sha256 = Some(sha_a.clone());
        st.handle_input(MenuInput::RotateCw); // Install
        st.handle_input(MenuInput::OkPress); // -> ConfirmInstall
        assert!(!st.has_different_bundled_mzd_boot());
        assert_eq!(st.mzd_boot_transition_labels(), None);
        assert_eq!(st.row_count(), 2);
        st.handle_input(MenuInput::RotateCw); // focus 1 = Install
        assert!(matches!(
            st.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st.screen,
            Screen::Progress {
                kind: ProgressKind::Upgrading,
                ..
            }
        ));

        // 2. Different bundled mzd-boot SHA-256 -> STILL 2 rows (`Cancel` / `Install`),
        //    plus quiet informational `mzd-boot <cur> -> <new>` transition line!
        let mut usb_diff = sample_usb("MyOS");
        usb_diff.version = Some("1.0".to_string());
        usb_diff.bundled_mzd_boot_sha256 = Some(sha_b.clone());
        usb_diff.bundled_mzd_boot_version = Some("v0.5.0".to_string());

        let mut st_diff = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(usb_diff.clone()),
            true,
            true,
        );
        st_diff.installed_version = Some("0.4.0".to_string());
        st_diff.installed_mzd_boot_sha256 = Some(sha_a.clone());
        assert!(st_diff.has_different_bundled_mzd_boot());
        assert_eq!(
            st_diff.mzd_boot_transition_labels(),
            Some(("0.4.0".to_string(), "0.5.0".to_string()))
        );

        // Same version label with different SHA-256 -> "0.4.0 -> different"
        st_diff.usb.as_mut().unwrap().bundled_mzd_boot_version = Some("0.4.0".to_string());
        assert_eq!(
            st_diff.mzd_boot_transition_labels(),
            Some(("0.4.0".to_string(), "different".to_string()))
        );
        // Omitted bundled mzd-boot version with different SHA-256 -> "0.4.0 -> bundled"
        st_diff.usb.as_mut().unwrap().bundled_mzd_boot_version = None;
        assert_eq!(
            st_diff.mzd_boot_transition_labels(),
            Some(("0.4.0".to_string(), "bundled".to_string()))
        );

        st_diff.handle_input(MenuInput::RotateCw);
        st_diff.handle_input(MenuInput::OkPress);
        assert_eq!(st_diff.row_count(), 2);
        st_diff.handle_input(MenuInput::RotateCw); // focus 1 = Install
        assert!(matches!(
            st_diff.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));

        // 3. First-time install -> 2 rows (`Cancel` / `Install <Name> <Ver>`), FirstTimeInstall
        let mut st_first = MenuState::new_main("v0.4.0", None, Some(usb_diff.clone()), true, true);
        st_first.is_first_time_install = true;
        st_first.handle_input(MenuInput::RotateCw);
        st_first.handle_input(MenuInput::OkPress);
        assert!(!st_first.has_different_bundled_mzd_boot());
        assert_eq!(st_first.row_count(), 2);
        st_first.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_first.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_first.screen,
            Screen::Progress {
                kind: ProgressKind::FirstTimeInstall,
                ..
            }
        ));

        // 4. Hosted ParkedPopup preserves 2-row confirm cleanly
        let mut pop = MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), usb_diff, true);
        pop.installed_mzd_boot_sha256 = Some(sha_a);
        pop.handle_input(MenuInput::RotateCw);
        pop.handle_input(MenuInput::RotateCw);
        pop.handle_input(MenuInput::OkPress);
        assert_eq!(pop.row_count(), 2);
    }

    #[test]
    fn initial_screen_direct_confirm_exit_to_caller_and_fallbacks() {
        assert_eq!(InitialScreen::parse("menu"), Some(InitialScreen::Menu));
        assert_eq!(
            InitialScreen::parse("confirm-install"),
            Some(InitialScreen::ConfirmInstall)
        );
        assert_eq!(
            InitialScreen::parse("confirm-restore"),
            Some(InitialScreen::ConfirmRestore)
        );
        assert_eq!(InitialScreen::parse("bogus"), None);

        // 1. Direct confirm-install on Path A (p3 installed): Cancel & Back exit BootInstalled
        let mut st_p3 = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS 1.0")),
            true,
            true,
        );
        st_p3.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(
            st_p3.screen,
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::ExitToCaller,
            }
        );
        assert_eq!(
            st_p3.handle_input(MenuInput::Back),
            MenuAction::BootInstalled
        );
        assert_eq!(
            st_p3.handle_input(MenuInput::OkPress),
            MenuAction::BootInstalled
        );
        st_p3.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_p3.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_p3.screen,
            Screen::Progress {
                kind: ProgressKind::Installing,
                ..
            }
        ));

        // 2. Direct confirm-install first-time from Stock (!p3): Cancel & Back exit BootStock
        let mut st_stock = MenuState::new_main(
            "v0.4.0",
            None,
            Some(sample_usb("Greenlight 0.5.0")),
            true,
            false,
        );
        st_stock.is_first_time_install = true;
        st_stock.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(
            st_stock.handle_input(MenuInput::Back),
            MenuAction::BootStock
        );
        assert_eq!(
            st_stock.handle_input(MenuInput::OkPress),
            MenuAction::BootStock
        );
        st_stock.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_stock.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_stock.screen,
            Screen::Progress {
                kind: ProgressKind::FirstTimeInstall,
                ..
            }
        ));

        // 2b. Existing Path A car (`!is_first_time_install`) launched from Stock Mazda Connect
        // (`mzd_boot.confirm_install=1` -> `cancel_exits_to_stock = true`): Cancel & Back MUST
        // return to Stock Mazda Connect (`BootStock`), NOT force-boot the installed custom OS!
        let mut st_p3_from_stock = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS 1.0")),
            true,
            true,
        );
        st_p3_from_stock.is_first_time_install = false;
        st_p3_from_stock.cancel_exits_to_stock = true;
        st_p3_from_stock.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(
            st_p3_from_stock.handle_input(MenuInput::Back),
            MenuAction::BootStock
        );
        assert_eq!(
            st_p3_from_stock.handle_input(MenuInput::OkPress),
            MenuAction::BootStock
        );

        // 3. Direct confirm-install with no USB found -> falls back cleanly to Main Menu
        let mut st_no_usb = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st_no_usb.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(st_no_usb.screen, Screen::Main { focus: 0 });

        // 4. Direct confirm-restore on Path A: Cancel/Back -> BootInstalled; unlocks live on 3 GB USB
        let mut st_res = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st_res.apply_initial_screen(InitialScreen::ConfirmRestore);
        assert_eq!(
            st_res.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::ExitToCaller,
            }
        );
        assert_eq!(
            st_res.handle_input(MenuInput::Back),
            MenuAction::BootInstalled
        );
        // Locked (no 3 GB scratch media) -> RotateCw stays on Cancel, Ok returns BootInstalled
        st_res.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st_res.handle_input(MenuInput::OkPress),
            MenuAction::BootInstalled
        );
        // Plug in 3 GB USB -> unlocks Restore Factory!
        st_res.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::UsbDrive)));
        st_res.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st_res.handle_input(MenuInput::OkPress),
            MenuAction::UninstallStock
        );
        assert!(matches!(
            st_res.screen,
            Screen::Progress {
                kind: ProgressKind::Uninstalling,
                ..
            }
        ));

        // 5. Direct confirm-restore with allow_uninstall=false -> falls back cleanly to Main Menu
        let mut st_no_res = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, false);
        st_no_res.apply_initial_screen(InitialScreen::ConfirmRestore);
        assert_eq!(st_no_res.screen, Screen::Main { focus: 0 });
    }

    #[test]
    fn bench_stdin_decoder_handles_uart_keys_ansi_arrows_crlf_and_esc() {
        let mut dec = BenchStdinDecoder::new();
        let mut out = Vec::new();
        let t0 = Instant::now();

        // Single-byte UART keys + hosted parse_stdin_key_byte compatibility
        for &b in b"jkJK+-duDUlrpbqQf* " {
            dec.push_byte(b, t0, &mut out);
        }
        assert_eq!(
            out,
            vec![
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::Left,
                MenuInput::Right,
                MenuInput::OkPress,
                MenuInput::Back,
                MenuInput::Back,
                MenuInput::Back,
                MenuInput::Favorite,
                MenuInput::Favorite,
            ]
        );
        out.clear();

        // Enter handling: lone \r, lone \n, and \r\n (deduped to ONE OkPress!), plus \n\n (two)
        for &b in b"\r\n\n\r\r\n" {
            dec.push_byte(b, t0, &mut out);
        }
        assert_eq!(
            out,
            vec![
                MenuInput::OkPress, // \r\n
                MenuInput::OkPress, // \n
                MenuInput::OkPress, // \r
                MenuInput::OkPress, // \r\n
            ]
        );
        out.clear();

        // ANSI CSI & SS3 arrow sequences (including parameterized CSI and ignored F-key)
        for &b in b"\x1b[B\x1b[A\x1b[C\x1b[D\x1bOB\x1bOA\x1b[1;5B\x1b[3~" {
            dec.push_byte(b, t0, &mut out);
        }
        assert_eq!(
            out,
            vec![
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::Right,
                MenuInput::Left,
                MenuInput::RotateCw,
                MenuInput::RotateCcw,
                MenuInput::RotateCw,
            ]
        );
        out.clear();

        // Standalone Esc flushes to Back after BENCH_STDIN_ESC_TIMEOUT (not before!)
        dec.push_byte(0x1b, t0, &mut out);
        dec.flush_timeout(t0 + Duration::from_millis(20), &mut out);
        assert!(out.is_empty());
        dec.flush_timeout(t0 + BENCH_STDIN_ESC_TIMEOUT, &mut out);
        assert_eq!(out, vec![MenuInput::Back]);
        out.clear();

        // Esc followed immediately by another key emits Back then decodes that key
        dec.push_byte(0x1b, t0, &mut out);
        dec.push_byte(b'j', t0 + Duration::from_millis(5), &mut out);
        assert_eq!(out, vec![MenuInput::Back, MenuInput::RotateCw]);
        out.clear();

        // Truncated CSI resets cleanly after abort timeout without emitting bogus events
        dec.push_byte(0x1b, t0, &mut out);
        dec.push_byte(b'[', t0 + Duration::from_millis(1), &mut out);
        dec.flush_timeout(t0 + Duration::from_millis(200), &mut out);
        assert!(out.is_empty());
        dec.push_byte(b'j', t0 + Duration::from_millis(201), &mut out);
        assert_eq!(out, vec![MenuInput::RotateCw]);

        // Hosted parse_stdin_key_byte keeps its exact frozen contract ('q' = Preempt, '\r'/'\n' = None)
        assert_eq!(parse_stdin_key_byte(b'q'), Some(MenuInput::Preempt));
        assert_eq!(parse_stdin_key_byte(b'\r'), None);
        assert_eq!(parse_stdin_key_byte(b'\n'), None);
    }

    #[test]
    fn rotate_clamps_at_top_and_bottom_across_all_screens() {
        // 1. Main (3 rows: 0..=2)
        let mut main = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        main.handle_input(MenuInput::RotateCcw);
        assert_eq!(main.screen, Screen::Main { focus: 0 });
        for _ in 0..5 {
            main.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(main.screen, Screen::Main { focus: 2 });
        main.handle_input(MenuInput::RotateCcw);
        assert_eq!(main.screen, Screen::Main { focus: 1 });

        // 2. MainWithUsb (5 rows: 0..=4)
        let mut usb = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS")),
            true,
            true,
        );
        usb.handle_input(MenuInput::RotateCcw);
        assert_eq!(usb.screen, Screen::MainWithUsb { focus: 0 });
        for _ in 0..8 {
            usb.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(usb.screen, Screen::MainWithUsb { focus: 4 });

        // 3. Recovery (3 rows: 0..=2)
        let mut rec = MenuState::new_recovery("v0.4.0", Some("Greenlight"), 5, true, true);
        rec.handle_input(MenuInput::RotateCcw);
        assert_eq!(
            rec.screen,
            Screen::Recovery {
                focus: 0,
                countdown_s: 5,
                paused: true
            }
        );
        for _ in 0..5 {
            rec.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(
            rec.screen,
            Screen::Recovery {
                focus: 2,
                countdown_s: 5,
                paused: true
            }
        );

        // 4. ConfirmInstall (2 rows: 0..=1)
        let mut ci = MenuState::new_main(
            "v0.4.0",
            Some("Greenlight"),
            Some(sample_usb("MyOS")),
            true,
            true,
        );
        ci.handle_input(MenuInput::RotateCw); // row 1 = Install
        ci.handle_input(MenuInput::OkPress);
        ci.handle_input(MenuInput::RotateCcw);
        assert_eq!(
            ci.screen,
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb
            }
        );
        for _ in 0..4 {
            ci.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(
            ci.screen,
            Screen::ConfirmInstall {
                focus: 1,
                return_to: ReturnScreen::MainWithUsb
            }
        );

        // 5. ConfirmUninstall (2 rows unlocked: 0..=1)
        let mut cu = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        cu.require_scratch_for_uninstall = false;
        cu.handle_input(MenuInput::RotateCw);
        cu.handle_input(MenuInput::RotateCw);
        cu.handle_input(MenuInput::OkPress);
        cu.handle_input(MenuInput::RotateCcw);
        assert_eq!(
            cu.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main
            }
        );
        for _ in 0..4 {
            cu.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(
            cu.screen,
            Screen::ConfirmUninstall {
                focus: 1,
                return_to: ReturnScreen::Main
            }
        );

        // 6. ParkedPopup (3 rows: 0..=2)
        let mut pop =
            MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), sample_usb("MyOS"), true);
        pop.handle_input(MenuInput::RotateCcw);
        assert_eq!(pop.screen, Screen::ParkedPopup { focus: 0 });
        for _ in 0..5 {
            pop.handle_input(MenuInput::RotateCw);
        }
        assert_eq!(pop.screen, Screen::ParkedPopup { focus: 2 });
    }

    #[test]
    fn progress_starts_at_zero_complete_error_and_scratch_issue_transitions() {
        // Initial progress step MUST start at 0% "Preparing" (zero 22% -> 9% jump!)
        assert_eq!(FIRST_INSTALL_STEPS[0].pct, 0);
        assert_eq!(FIRST_INSTALL_STEPS[0].label, "Preparing");
        assert_eq!(INSTALL_STEPS[0].pct, 0);
        assert_eq!(INSTALL_STEPS[0].label, "Preparing");
        assert_eq!(UNINSTALL_STEPS[0].pct, 0);
        assert_eq!(UNINSTALL_STEPS[0].label, "Preparing");
        assert_eq!(FIRST_INSTALL_STEPS[1].label, "Restoring Mazda resources");
        assert_eq!(UNINSTALL_STEPS[1].label, "Restoring Mazda resources");

        // ScratchIssue sets amber notice and clears once valid ScratchMedia arrives
        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st.handle_input(MenuInput::ScratchIssueChanged(Some(
            ScratchIssue::UnformattedSd,
        )));
        assert_eq!(st.scratch_issue, Some(ScratchIssue::UnformattedSd));
        st.handle_input(MenuInput::ScratchMediaChanged(Some(ScratchMedia::SdCard)));
        assert_eq!(st.scratch_issue, None);

        // Status notice clears on next user navigation
        st.status_notice = Some("Could not save default.".to_string());
        st.handle_input(MenuInput::RotateCw);
        assert!(st.status_notice.is_none());

        // ActionComplete(Restore) enforces hard USB/SD-removal gate (OK & Tick1s ignored while
        // media_removed=false), unlocks live on WatchedMediaRemoved, and still honors FMVSS 111
        // Reverse interlock!
        let mut restore_done = MenuState::new_complete("v0.4.0", CompleteKind::Restore, false);
        assert_eq!(restore_done.handle_input(MenuInput::Back), MenuAction::None);
        assert_eq!(
            restore_done.handle_input(MenuInput::Tick1s),
            MenuAction::None,
            "Restore Complete MUST NOT auto-restart while USB/SD is still plugged in"
        );
        assert_eq!(
            restore_done.handle_input(MenuInput::OkPress),
            MenuAction::None,
            "Restore Complete Restart MUST stay gated while USB/SD drive is still plugged in"
        );
        restore_done.handle_input(MenuInput::WatchedMediaRemoved);
        assert_eq!(
            restore_done.screen,
            Screen::ActionComplete {
                kind: CompleteKind::Restore,
                media_removed: true,
                auto_restart_s: None,
            }
        );
        assert_eq!(
            restore_done.handle_input_with_reverse_guard(MenuInput::OkPress, true),
            MenuAction::None,
            "FMVSS 111 Reverse interlock MUST block Restart while in Reverse"
        );
        assert_eq!(
            restore_done.handle_input_with_reverse_guard(MenuInput::OkPress, false),
            MenuAction::Restart
        );

        // ActionComplete(Install / Update) does NOT require USB unplug: starts a 3s auto-restart
        // countdown, allows immediate OK restart even while media_removed=false, and honors
        // FMVSS 111 Reverse interlock on BOTH Tick1s auto-restart and OK press!
        for kind in [CompleteKind::Install, CompleteKind::Update] {
            let mut done = MenuState::new_complete("v0.4.0", kind, false);
            assert_eq!(
                done.screen,
                Screen::ActionComplete {
                    kind,
                    media_removed: false,
                    auto_restart_s: Some(DEFAULT_COMPLETE_AUTO_RESTART_S),
                }
            );
            assert!(done.input_needs_reverse_check(&MenuInput::Tick1s));
            assert_eq!(
                done.handle_input_with_reverse_guard(MenuInput::OkPress, true),
                MenuAction::None,
                "FMVSS 111 Reverse interlock MUST block immediate OK Restart"
            );
            assert_eq!(done.handle_input(MenuInput::Tick1s), MenuAction::None);
            assert_eq!(
                done.screen,
                Screen::ActionComplete {
                    kind,
                    media_removed: false,
                    auto_restart_s: Some(2),
                }
            );
            assert_eq!(done.handle_input(MenuInput::Tick1s), MenuAction::None);
            assert_eq!(
                done.screen,
                Screen::ActionComplete {
                    kind,
                    media_removed: false,
                    auto_restart_s: Some(1),
                }
            );
            // Reverse engaged on final tick holds at 1s and suppresses Restart!
            let (act, sup, changed) = done.handle_input_with_change_report(MenuInput::Tick1s, true);
            assert_eq!(act, MenuAction::None);
            assert_eq!(sup, Some(MenuAction::Restart));
            assert!(!changed);
            assert_eq!(
                done.screen,
                Screen::ActionComplete {
                    kind,
                    media_removed: false,
                    auto_restart_s: Some(1),
                }
            );
            // Clearing Reverse lets final tick auto-restart cleanly!
            assert_eq!(
                done.handle_input_with_reverse_guard(MenuInput::Tick1s, false),
                MenuAction::Restart
            );

            // Immediate OK press restarts right away without waiting for 3s or USB unplug!
            let mut fast_ok = MenuState::new_complete("v0.4.0", kind, false);
            assert_eq!(
                fast_ok.handle_input_with_reverse_guard(MenuInput::OkPress, false),
                MenuAction::Restart
            );
        }

        // Error screen with can_return_to_menu=true returns to Main on OK or Back
        let mut err_menu =
            MenuState::new_error("v0.4.0", ErrorScreenKind::UpdateFailedPreWrite, true);
        assert_eq!(err_menu.handle_input(MenuInput::OkPress), MenuAction::None);
        assert_eq!(err_menu.screen, Screen::Main { focus: 0 });

        // Error screen with can_return_to_menu=false triggers Restart on OK and ignores Back
        let mut err_reboot =
            MenuState::new_error("v0.4.0", ErrorScreenKind::RecoverySafeToResume, false);
        assert_eq!(err_reboot.handle_input(MenuInput::Back), MenuAction::None);
        assert_eq!(
            err_reboot.handle_input(MenuInput::OkPress),
            MenuAction::Restart
        );

        // UnsupportedStorage refusal screen exits cleanly on OK or Back with zero writes
        let mut unsup = MenuState::new_error(
            "v0.4.0",
            ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" },
            false,
        );
        assert_eq!(
            ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" }.button_label(false),
            "Exit"
        );
        assert_eq!(
            ErrorScreenKind::UnsupportedStorage { code: "CMU-B1-01" }.diagnostic_code(),
            Some("CMU-B1-01")
        );
        assert_eq!(unsup.handle_input(MenuInput::Back), MenuAction::Restart);
        assert_eq!(unsup.handle_input(MenuInput::OkPress), MenuAction::Restart);
    }

    #[test]
    fn visual_change_report_skips_redraw_on_noop_tick_release_and_clamped_scroll() {
        let mut st = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(sample_usb("Greenlight")),
            true,
            false,
        );
        st.is_first_time_install = true;
        st.apply_initial_screen(InitialScreen::ConfirmInstall);
        assert_eq!(
            st.screen,
            Screen::ConfirmInstall {
                focus: 0,
                return_to: ReturnScreen::ExitToCaller,
            }
        );

        // No-op inputs on ConfirmInstall MUST report `visual_changed == false` and skip Reverse IO.
        assert!(!st.input_needs_reverse_check(&MenuInput::Tick1s));
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::Tick1s, false);
        assert_eq!((act, sup, changed), (MenuAction::None, None, false));

        assert!(!st.input_needs_reverse_check(&MenuInput::OkRelease));
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::OkRelease, false);
        assert_eq!((act, sup, changed), (MenuAction::None, None, false));

        // Clamped scroll past row 0 -> 0 redraws!
        assert!(!st.input_needs_reverse_check(&MenuInput::RotateCcw));
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCcw, false);
        assert_eq!((act, sup, changed), (MenuAction::None, None, false));

        // Real scroll 0 -> 1 triggers redraw!
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCw, false);
        assert_eq!((act, sup, changed), (MenuAction::None, None, true));
        assert_eq!(
            st.screen,
            Screen::ConfirmInstall {
                focus: 1,
                return_to: ReturnScreen::ExitToCaller,
            }
        );

        // Clamped scroll past row 1 -> 0 redraws!
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::RotateCw, false);
        assert_eq!((act, sup, changed), (MenuAction::None, None, false));

        // Reverse-suppressed OK click rolls back `Progress` -> `visual_changed == false`!
        assert!(st.input_needs_reverse_check(&MenuInput::OkPress));
        let (act, sup, changed) = st.handle_input_with_change_report(MenuInput::OkPress, true);
        assert_eq!(act, MenuAction::None);
        assert!(matches!(sup, Some(MenuAction::InstallUsb(_))));
        assert!(!changed);

        // Active Recovery countdown STILL needs Reverse check + redraw on Tick1s; paused does not.
        let mut rec = MenuState::new_recovery("v2.0.0", Some("Greenlight"), 3, false, false);
        assert!(rec.input_needs_reverse_check(&MenuInput::Tick1s));
        let (act, _, changed) = rec.handle_input_with_change_report(MenuInput::Tick1s, false);
        assert_eq!(act, MenuAction::None);
        assert!(changed);
        let (_, _, changed_pause) = rec.handle_input_with_change_report(MenuInput::Back, false);
        assert!(changed_pause);
        assert!(!rec.input_needs_reverse_check(&MenuInput::Tick1s));
        let (act, _, changed_idle) = rec.handle_input_with_change_report(MenuInput::Tick1s, false);
        assert_eq!((act, changed_idle), (MenuAction::None, false));
    }

    #[test]
    fn usb_inserted_preserves_cursor_focus_when_user_scrolled_off_row_zero() {
        // 1. User idle on row 0 (`Boot Greenlight`) -> USB arrival focuses row 0 (`Try USB`)
        let mut st_idle = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, true);
        st_idle.handle_input(MenuInput::UsbInserted(Box::new(sample_usb("MyOS"))));
        assert_eq!(st_idle.screen, Screen::MainWithUsb { focus: 0 });

        // 2. User already scrolled to row 1 (`Boot Mazda Connect`) with allow_install=true
        //    (`usb_rows = 2`) -> focus shifts cleanly to row 3 (`Boot Mazda Connect`)!
        let mut st_stock = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, true);
        st_stock.handle_input(MenuInput::RotateCw);
        assert_eq!(st_stock.screen, Screen::Main { focus: 1 });
        st_stock.handle_input(MenuInput::UsbInserted(Box::new(sample_usb("MyOS"))));
        assert_eq!(st_stock.screen, Screen::MainWithUsb { focus: 3 });
        assert_eq!(
            st_stock.handle_input(MenuInput::OkPress),
            MenuAction::BootStock
        );

        // 3. User already scrolled to row 2 (`Restore Factory`) with allow_install=true
        //    -> focus shifts cleanly to row 4 (`Restore Factory`)!
        let mut st_restore = MenuState::new_main("v2.0.0", Some("Greenlight"), None, true, true);
        st_restore.handle_input(MenuInput::RotateCw);
        st_restore.handle_input(MenuInput::RotateCw);
        assert_eq!(st_restore.screen, Screen::Main { focus: 2 });
        st_restore.handle_input(MenuInput::UsbInserted(Box::new(sample_usb("MyOS"))));
        assert_eq!(st_restore.screen, Screen::MainWithUsb { focus: 4 });
        assert_eq!(
            st_restore.handle_input(MenuInput::OkPress),
            MenuAction::None
        );
        assert_eq!(
            st_restore.screen,
            Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::MainWithUsb
            }
        );

        // 4. allow_install=false (`usb_rows = 1`) -> row 1 (`Boot Mazda Connect`) shifts to row 2!
        let mut st_try_only = MenuState::new_main("v2.0.0", Some("Greenlight"), None, false, true);
        st_try_only.handle_input(MenuInput::RotateCw);
        assert_eq!(st_try_only.screen, Screen::Main { focus: 1 });
        st_try_only.handle_input(MenuInput::UsbInserted(Box::new(sample_usb("MyOS"))));
        assert_eq!(st_try_only.screen, Screen::MainWithUsb { focus: 2 });
        assert_eq!(
            st_try_only.handle_input(MenuInput::OkPress),
            MenuAction::BootStock
        );
    }

    #[test]
    fn same_os_upgrade_and_short_sha_transition_cover_all_four_scenarios() {
        // short_sha8 edge cases
        assert_eq!(short_sha8(None), None);
        assert_eq!(short_sha8(Some("")), None);
        assert_eq!(short_sha8(Some("fe329cd")), None);
        assert_eq!(short_sha8(Some("zzzzzzzz1234")), None);
        assert_eq!(short_sha8(Some("  FE329CDE00112233  ")), Some("FE329CDE"));
        assert_eq!(short_sha8(Some("→→→→→→→→")), None);

        // UPGRADE_STEPS contract
        assert_eq!(UPGRADE_STEPS[0].pct, 0);
        assert_eq!(UPGRADE_STEPS[0].label, "Preparing");
        assert_eq!(UPGRADE_STEPS[1].label, "Upgrading");
        assert_eq!(UPGRADE_STEPS[2].pct, 100);
        assert_eq!(UPGRADE_STEPS[2].label, "Complete");
        assert!(UPGRADE_STEPS[2].done);

        let sha_old = "FE329CDE".to_string() + &"0".repeat(56);
        let sha_new = "aab38211".to_string() + &"1".repeat(56);

        // 1. First-time install -> never an upgrade, enters FirstTimeInstall
        let mut usb_gl_dev = sample_usb("Greenlight");
        usb_gl_dev.id = Some("greenlight".to_string());
        usb_gl_dev.version = Some("2.0.0".to_string());
        usb_gl_dev.rootfs_tar_sha256 = Some(sha_new.clone());

        let mut st_first =
            MenuState::new_main("v2.0.0", None, Some(usb_gl_dev.clone()), true, false);
        st_first.is_first_time_install = true;
        assert!(!st_first.is_same_os_upgrade());
        assert_eq!(st_first.upgrade_sha_transition(), None);
        st_first.apply_initial_screen(InitialScreen::ConfirmInstall);
        st_first.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_first.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_first.screen,
            Screen::Progress {
                kind: ProgressKind::FirstTimeInstall,
                ..
            }
        ));

        // 2. OS swap (Greenlight -> OtherOS, distinct ids even if names match) -> Installing
        let mut usb_other = sample_usb("OtherOS");
        usb_other.id = Some("otheros".to_string());
        usb_other.version = Some("1.0.0".to_string());
        usb_other.rootfs_tar_sha256 = Some(sha_new.clone());
        let mut st_swap = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(usb_other.clone()),
            true,
            true,
        );
        st_swap.installed_id = Some("greenlight".to_string());
        st_swap.installed_version = Some("2.0.0".to_string());
        st_swap.installed_rootfs_sha256 = Some(sha_old.clone());
        assert!(!st_swap.is_same_os_upgrade());
        assert_eq!(st_swap.upgrade_sha_transition(), None);
        st_swap.apply_initial_screen(InitialScreen::ConfirmInstall);
        st_swap.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_swap.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_swap.screen,
            Screen::Progress {
                kind: ProgressKind::Installing,
                ..
            }
        ));

        // Distinct non-empty ids MUST override matching display names
        let mut usb_same_name_diff_id = usb_other;
        usb_same_name_diff_id.name = "Greenlight".to_string();
        let mut st_diff_id = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(usb_same_name_diff_id),
            true,
            true,
        );
        st_diff_id.installed_id = Some("greenlight".to_string());
        assert!(!st_diff_id.is_same_os_upgrade());

        // Fallback when either id is omitted: matches on non-<unnamed> name case-insensitively,
        // and rejects `<unnamed>` vs `<unnamed>`.
        let mut usb_unnamed = sample_usb(DEFAULT_UNNAMED_OS);
        usb_unnamed.id = None;
        let st_unnamed = MenuState::new_main("v2.0.0", None, Some(usb_unnamed), true, true);
        assert!(!st_unnamed.is_same_os_upgrade());

        // 3. Release upgrade (Greenlight 2.0.0 -> 2.1.0) -> Upgrading, no SHA transition
        let mut usb_gl_rel = usb_gl_dev.clone();
        usb_gl_rel.version = Some("2.1.0".to_string());
        let mut st_rel =
            MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_gl_rel), true, true);
        st_rel.installed_id = Some("GREENLIGHT".to_string());
        st_rel.installed_version = Some("2.0.0".to_string());
        st_rel.installed_rootfs_sha256 = Some(sha_old.clone());
        assert!(st_rel.is_same_os_upgrade());
        assert_eq!(st_rel.upgrade_sha_transition(), None);
        st_rel.apply_initial_screen(InitialScreen::ConfirmInstall);
        st_rel.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_rel.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_rel.screen,
            Screen::Progress {
                kind: ProgressKind::Upgrading,
                ..
            }
        ));

        // 4. Non-release dev upgrade (Greenlight 2.0.0 -> 2.0.0, distinct rootfs SHAs)
        let mut st_dev = MenuState::new_main(
            "v2.0.0",
            Some("Greenlight"),
            Some(usb_gl_dev.clone()),
            true,
            true,
        );
        st_dev.installed_id = Some("greenlight".to_string());
        st_dev.installed_version = Some("2.0.0".to_string());
        st_dev.installed_rootfs_sha256 = Some(sha_old.clone());
        assert!(st_dev.is_same_os_upgrade());
        assert_eq!(
            st_dev.upgrade_sha_transition(),
            Some(("fe329cde".to_string(), "aab38211".to_string()))
        );

        // Identical rootfs SHA -> None
        let mut st_same_sha = st_dev.clone();
        st_same_sha.installed_rootfs_sha256 = Some(sha_new.to_ascii_uppercase());
        assert_eq!(st_same_sha.upgrade_sha_transition(), None);

        // Versionless (None -> None) with distinct SHAs -> Some((old8, new8))
        let mut usb_verless = usb_gl_dev;
        usb_verless.version = None;
        let mut st_verless =
            MenuState::new_main("v2.0.0", Some("Greenlight"), Some(usb_verless), true, true);
        st_verless.installed_id = Some("greenlight".to_string());
        st_verless.installed_version = None;
        st_verless.installed_rootfs_sha256 = Some(sha_old);
        assert_eq!(
            st_verless.upgrade_sha_transition(),
            Some(("fe329cde".to_string(), "aab38211".to_string()))
        );

        st_dev.apply_initial_screen(InitialScreen::ConfirmInstall);
        st_dev.handle_input(MenuInput::RotateCw);
        assert!(matches!(
            st_dev.handle_input(MenuInput::OkPress),
            MenuAction::InstallUsb(_)
        ));
        assert!(matches!(
            st_dev.screen,
            Screen::Progress {
                kind: ProgressKind::Upgrading,
                ..
            }
        ));
    }
}
