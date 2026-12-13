// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe Commander-only state machine for `mzd-boot` (Screens 1..10, Path A).
//!
//! Strictly matches the approved minimalist monochrome visual spec:
//! - Standard `Cancel`-default 2-step confirmation screens (never accidental destructive clicks)
//! - Mazda physical `★` Favorites button (`VIP 0x00b6`) toggles power-on default OS (`Custom`/`Stock`)
//! - Option 2A live USB/SD scratch gate (`>= 3 GiB` writable) on `ConfirmUninstall`
//! - Consistent `Uninstall` verb and `Overwrites <Name>.` install subtitle
//! - Live USB hotplug keeps `Uninstall <Name>` visible
//! - Calm progress screens with real `%`, dynamic ETA, and ACC-shutoff guidance lock all inputs

#![forbid(unsafe_code)]

use std::path::PathBuf;

/// Default display label when an installed or USB OS omits `name`.
pub const DEFAULT_UNNAMED_OS: &str = "<unnamed>";
/// Default installed OS display name when none is configured.
pub const DEFAULT_INSTALLED_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default USB OS display name when `cmu-boot.toml` omits `name`.
pub const DEFAULT_USB_NAME: &str = DEFAULT_UNNAMED_OS;
/// Default Crash Recovery countdown before booting stock Mazda Connect (seconds).
pub const DEFAULT_RECOVERY_COUNTDOWN_S: u8 = 12;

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

/// Power-on default OS selection toggled via the Mazda physical `★` Favorites button (`VIP 0x00b6`).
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
            Self::UsbDrive => "USB drive ready (will not erase your files)",
            Self::SdCard => "SD card ready (will not erase your files)",
        }
    }
}

/// Verified USB OS bundle currently plugged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub bundle_dir: PathBuf,
    pub name: String,
    pub kernel_path: PathBuf,
    pub kernel_sha256: String,
    pub dtb_path: PathBuf,
    pub dtb_sha256: String,
    pub initramfs_path: Option<PathBuf>,
    pub initramfs_sha256: Option<String>,
    pub cmdline: Option<String>,
}

/// Which top-level screen a confirmation modal returns to on `Cancel` / `Back`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnScreen {
    Main,
    Recovery,
    MainWithUsb,
    ParkedPopup,
}

/// Active calm monochrome progress screen (`Screen 8` / `Screen 9` / `Screen 10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    /// First-time Path A install (multi-minute `p1` shrink/restore with USB/SD).
    FirstTimeInstall,
    /// Fast thrash-free Path A A/B OS swap / update (`~5–15 s`, zero `p1` touch).
    Installing,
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
        pct: 22,
        label: "Backing up Mazda system",
        eta_secs: Some(150),
        done: false,
    },
    ProgressStep {
        pct: 64,
        label: "Restoring Mazda system",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Restarting",
        eta_secs: None,
        done: true,
    },
];

pub const INSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 25,
        label: "Verifying",
        eta_secs: None,
        done: false,
    },
    ProgressStep {
        pct: 64,
        label: "Installing",
        eta_secs: Some(15),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Restarting",
        eta_secs: None,
        done: true,
    },
];

pub const UNINSTALL_STEPS: [ProgressStep; 3] = [
    ProgressStep {
        pct: 22,
        label: "Backing up Mazda system",
        eta_secs: Some(150),
        done: false,
    },
    ProgressStep {
        pct: 64,
        label: "Restoring Mazda system",
        eta_secs: Some(90),
        done: false,
    },
    ProgressStep {
        pct: 100,
        label: "Restarting",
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
    /// Mazda physical `★` Favorites button (`VIP 0x00b6`, toggles default OS on bootable rows).
    Favorite,
    Preempt,
    Tick1s,
    UsbInserted(Box<UsbBundleInfo>),
    UsbRemoved,
    /// Live removable USB/SD (`>= 3 GiB` writable) scratch media change for Option 2A Uninstall.
    ScratchMediaChanged(Option<ScratchMedia>),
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

/// Action requested by the state machine for the host runner to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MenuAction {
    None,
    BootInstalled,
    BootStock,
    TryUsb(Box<UsbBundleInfo>),
    InstallUsb(Box<UsbBundleInfo>),
    UninstallStock,
    /// User toggled the power-on default OS via `★` Favorites; persist to `boot-state.toml` and stay in menu!
    PersistDefaultOs(DefaultOsChoice),
    Dismiss,
    Preempted,
}

/// Complete `mzd-boot` UI state.
#[derive(Debug, Clone)]
pub struct MenuState {
    pub version: String,
    pub installed_name: String,
    pub default_os: DefaultOsChoice,
    /// Require a writable `>= 3 GiB` USB/SD scratch drive on `ConfirmUninstall` (true for Path A
    /// `mmcblk0p3` installs; false for legacy Split-TOOB installs without `mmcblk0p3`).
    pub require_scratch_for_uninstall: bool,
    pub scratch_media: Option<ScratchMedia>,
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
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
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
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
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
            installed_name: sanitize_os_label(installed_name, DEFAULT_INSTALLED_NAME),
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: false,
            scratch_media: None,
            allow_install,
            allow_uninstall: false,
            usb: Some(usb),
            screen: Screen::ParkedPopup { focus: 0 },
        }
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
        }
    }

    fn return_to_screen(&mut self, target: ReturnScreen) {
        self.screen = match target {
            ReturnScreen::Main => {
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
            MenuInput::Tick1s => {
                if let Screen::Recovery {
                    focus,
                    countdown_s,
                    paused,
                } = self.screen
                {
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
                MenuAction::None
            }
            MenuInput::UsbInserted(info) => {
                self.usb = Some(*info);
                // Intentionally only transition from `Main` -> `MainWithUsb`; `Recovery` keeps
                // its 12s auto-rescue countdown active so a forgotten USB stick cannot disarm
                // automatic crash-loop fallback to Mazda Connect.
                if matches!(self.screen, Screen::Main { .. }) {
                    self.screen = Screen::MainWithUsb { focus: 0 };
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
                self.rotate(1);
                MenuAction::None
            }
            MenuInput::RotateCcw | MenuInput::Left => {
                self.rotate(-1);
                MenuAction::None
            }
            MenuInput::Favorite => self.handle_favorite(),
            MenuInput::Back => self.handle_back(),
            MenuInput::OkPress => self.handle_ok(),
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
        let step = |f: usize| -> usize { ((f as isize + delta).rem_euclid(n as isize)) as usize };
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
            Screen::Progress { .. } => self.screen,
        };
    }

    fn handle_back(&mut self) -> MenuAction {
        match self.screen {
            Screen::ConfirmUninstall { return_to, .. }
            | Screen::ConfirmInstall { return_to, .. } => {
                self.return_to_screen(return_to);
                MenuAction::None
            }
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
            Screen::Progress { .. } => MenuAction::None,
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
                    self.return_to_screen(return_to);
                    MenuAction::None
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
                    self.return_to_screen(return_to);
                    MenuAction::None
                } else if let Some(usb) = self.usb.clone() {
                    self.screen = Screen::Progress {
                        kind: ProgressKind::Installing,
                        step_idx: 0,
                        pct_override: None,
                        eta_secs_override: None,
                    };
                    MenuAction::InstallUsb(Box::new(usb))
                } else {
                    self.return_to_screen(return_to);
                    MenuAction::None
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
        }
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
            return MenuAction::None;
        }
        act
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_usb(name: &str) -> UsbBundleInfo {
        UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            name: name.to_string(),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: Some(PathBuf::from("/mnt/usb/boot/initramfs.cpio.zst")),
            initramfs_sha256: Some("11".repeat(32)),
            cmdline: None,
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

        // Focus 0 = Boot Greenlight -> ★ switches default back to Custom
        st.handle_input(MenuInput::RotateCw);
        assert_eq!(
            st.handle_input(MenuInput::Favorite),
            MenuAction::PersistDefaultOs(DefaultOsChoice::Custom)
        );
        assert_eq!(st.default_os, DefaultOsChoice::Custom);
    }

    #[test]
    fn confirm_uninstall_gates_on_3gb_scratch_media_and_unlocks_live() {
        let mut st = MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true);
        st.handle_input(MenuInput::RotateCcw); // focus 2 (Uninstall)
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
        legacy.handle_input(MenuInput::RotateCcw); // Uninstall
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
}
