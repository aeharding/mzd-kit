// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin Stock `3.0.35` PID-1 `/dev/fb0` adapter over the single canonical `mzd-boot-menu`
//! proportional-Inter renderer (`mzd_boot_menu::render`) and framebuffer scanout backend
//! (`mzd_boot_menu::fbdev::Fb0Display`).
//!
//! Zero duplicated font atlases, zero duplicated pixel blending or layout code, and zero external
//! crate dependencies. Strictly best-effort: if `/dev/fb0` is absent or unsupported, every call
//! degrades to a no-op so NAND/eMMC flashing never fails due to display I/O.

use mzd_boot_menu::fbdev::Fb0Display;
pub use mzd_boot_menu::fbdev::xrgb8888_to_rgb565;
use mzd_boot_menu::render::{
    SCREEN_H, SCREEN_W, StandaloneErrorFrame, StandaloneProgressFrame, render_standalone_complete,
    render_standalone_error, render_standalone_progress,
};
use mzd_boot_menu::state::{CompleteKind, ProgressKind};

pub const FB_W: usize = SCREEN_W;
pub const FB_H: usize = SCREEN_H;

/// Progress action kind for Install, Same-OS Upgrade, OS Swap, or Restore Factory screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FbProgressKind {
    Installing,
    Upgrading,
    Uninstalling,
}

impl FbProgressKind {
    const fn to_progress_kind(self) -> ProgressKind {
        match self {
            Self::Installing => ProgressKind::Installing,
            Self::Upgrading => ProgressKind::Upgrading,
            Self::Uninstalling => ProgressKind::Uninstalling,
        }
    }

    const fn to_complete_kind(self) -> CompleteKind {
        match self {
            Self::Installing => CompleteKind::Install,
            Self::Upgrading => CompleteKind::Update,
            Self::Uninstalling => CompleteKind::Restore,
        }
    }
}

/// Real-time progress snapshot for `/dev/fb0` (real `%`, overall ETA, and multi-minute `p1`
/// engine-running caution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FbProgressSpec<'a> {
    pub kind: FbProgressKind,
    pub os_name: &'a str,
    pub transition: Option<(&'a str, &'a str)>,
    pub pct: u8,
    pub step_label: &'a str,
    pub eta_label: Option<&'a str>,
    pub multi_minute_p1_copy: bool,
    pub done: bool,
    pub tip: Option<&'a str>,
}

/// Render an 800×480 `XRGB8888` progress frame via the shared `mzd-boot-menu::render` engine.
pub fn render_progress_frame_detailed(spec: &FbProgressSpec<'_>) -> Vec<u32> {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    render_standalone_progress(&StandaloneProgressFrame {
        kind: spec.kind.to_progress_kind(),
        os_name: spec.os_name,
        transition: spec.transition,
        pct: spec.pct,
        step_label: spec.step_label,
        eta_label: spec.eta_label,
        multi_minute_p1_copy: spec.multi_minute_p1_copy,
        done: spec.done,
        tip: spec.tip,
        version,
    })
    .pixels
}

/// Convenience wrapper for 3-step PID-1 progress screens (`step_idx` in `0..=2`).
pub fn render_progress_frame(kind: FbProgressKind, os_name: &str, step_idx: usize) -> Vec<u32> {
    let (pct, step_label, done) = match (kind, step_idx) {
        (FbProgressKind::Installing, 0) => (0u8, "Preparing", false),
        (FbProgressKind::Installing, 1) => (64u8, "Installing", false),
        (FbProgressKind::Installing, _) => (100u8, "Complete", true),
        (FbProgressKind::Upgrading, 0) => (0u8, "Preparing", false),
        (FbProgressKind::Upgrading, 1) => (64u8, "Upgrading", false),
        (FbProgressKind::Upgrading, _) => (100u8, "Complete", true),
        (FbProgressKind::Uninstalling, 0) => (0u8, "Preparing", false),
        (FbProgressKind::Uninstalling, 1) => (64u8, "Restoring", false),
        (FbProgressKind::Uninstalling, _) => (100u8, "Complete", true),
    };
    render_progress_frame_detailed(&FbProgressSpec {
        kind,
        os_name,
        transition: None,
        pct,
        step_label,
        eta_label: None,
        multi_minute_p1_copy: false,
        done,
        tip: None,
    })
}

/// Completion confirm screen shown in Stock `3.0.35` PID-1 after Install or Restore Factory
/// finishes (Restore requires USB/SD removal; Install auto-restarts in 3 s or on OK).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FbCompleteSpec {
    pub kind: FbProgressKind,
    pub media_removed: bool,
    pub auto_restart_s: Option<u8>,
}

/// Calm driver-facing copy for a PID-1 Install or Restore Factory error screen (zero raw errno or
/// low-level block/partition jargon; full technical detail stays on UART2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FbErrorCopy {
    pub title: &'static str,
    pub reassurance: &'static str,
    pub detail: &'static str,
    pub button_label: &'static str,
}

/// Classify a PID-1 failure into calm, honest recovery copy based on whether any car storage write
/// has already begun (`recovery_in_progress == true` means `MZD_RECOVERY/` journal holds verified
/// backups and will automatically resume on the next restart).
pub fn classify_pid1_error(
    kind: FbProgressKind,
    err_text: &str,
    recovery_in_progress: bool,
) -> FbErrorCopy {
    if recovery_in_progress {
        return match kind {
            FbProgressKind::Installing => FbErrorCopy {
                title: "Install Interrupted",
                reassurance: "Your backup is safe on the USB drive.",
                detail: "Leave the USB drive plugged in and restart to resume automatically.",
                button_label: "Restart",
            },
            FbProgressKind::Upgrading => FbErrorCopy {
                title: "Update Interrupted",
                reassurance: "Your backup is safe on the USB drive.",
                detail: "Leave the USB drive plugged in and restart to resume automatically.",
                button_label: "Restart",
            },
            FbProgressKind::Uninstalling => FbErrorCopy {
                title: "Restore Interrupted",
                reassurance: "Your backup is safe on the USB/SD drive.",
                detail: "Leave the drive plugged in and restart to resume automatically.",
                button_label: "Restart",
            },
        };
    }

    let low = err_text.to_ascii_lowercase();
    let detail = if low.contains("free") || low.contains("space") || low.contains("enospc") {
        "Not enough free space on the drive (3 GB required)."
    } else if low.contains("sha-256")
        || low.contains("mismatch")
        || low.contains("corrupt")
        || low.contains("magic")
        || low.contains("integrity")
    {
        "Install files failed verification. Re-copy them to the USB drive."
    } else if low.contains("scratch")
        || low.contains("removable")
        || low.contains("usb")
        || low.contains("mount")
    {
        "USB/SD drive disconnected or unreadable. Try a FAT32 drive."
    } else {
        "Operation could not be completed. Restart and try again."
    };

    match kind {
        FbProgressKind::Installing => FbErrorCopy {
            title: "Install Canceled",
            reassurance: "Your car was not modified.",
            detail,
            button_label: "Restart",
        },
        FbProgressKind::Upgrading => FbErrorCopy {
            title: "Update Failed",
            reassurance: "Your car was not modified.",
            detail,
            button_label: "Restart",
        },
        FbProgressKind::Uninstalling => FbErrorCopy {
            title: "Restore Canceled",
            reassurance: "Your car was not modified.",
            detail,
            button_label: "Restart",
        },
    }
}

/// Render the calm 800×480 `Install Complete` / `Restore Complete` screen via `mzd-boot-menu`.
pub fn render_complete_frame(spec: &FbCompleteSpec) -> Vec<u32> {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    render_standalone_complete(
        spec.kind.to_complete_kind(),
        spec.media_removed,
        spec.auto_restart_s,
        version,
    )
    .pixels
}

/// Render a calm, explicit 800×480 error screen via `mzd-boot-menu`.
pub fn render_error_frame(copy: &FbErrorCopy) -> Vec<u32> {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    render_standalone_error(&StandaloneErrorFrame {
        title: copy.title,
        reassurance: copy.reassurance,
        detail: copy.detail,
        button_label: copy.button_label,
        version,
    })
    .pixels
}

/// Best-effort Linux `/dev/fb0` progress presenter backed by [`Fb0Display`].
pub struct Fb0ProgressPresenter {
    display: Fb0Display,
}

impl Fb0ProgressPresenter {
    pub fn open_best_effort() -> Self {
        Self {
            display: Fb0Display::open_best_effort(),
        }
    }

    /// Wrap an already-open [`Fb0Display`] (used by Stage 2 interactive menu to transition
    /// directly from Confirm -> Progress -> Complete/Error on the exact same `/dev/fb0` handle
    /// with zero reopen or flicker).
    pub fn from_display(display: Fb0Display) -> Self {
        Self { display }
    }

    /// Release ownership of the underlying [`Fb0Display`] back to the Stage 2 menu loop.
    pub fn into_display(self) -> Fb0Display {
        self.display
    }

    /// Return `true` iff `/dev/fb0` was opened and mapped cleanly on Linux.
    pub fn is_active(&self) -> bool {
        self.display.is_active()
    }

    pub fn present(&mut self, kind: FbProgressKind, os_name: &str, step_idx: usize) {
        if self.display.is_active() {
            let frame = render_progress_frame(kind, os_name, step_idx);
            self.display.present(&frame);
        }
    }

    pub fn present_detailed(&mut self, spec: &FbProgressSpec<'_>) {
        if self.display.is_active() {
            let frame = render_progress_frame_detailed(spec);
            self.display.present(&frame);
        }
    }

    pub fn present_complete(&mut self, spec: &FbCompleteSpec) {
        if self.display.is_active() {
            let frame = render_complete_frame(spec);
            self.display.present(&frame);
        }
    }

    pub fn present_error(&mut self, copy: &FbErrorCopy) {
        if self.display.is_active() {
            let frame = render_error_frame(copy);
            self.display.present(&frame);
        }
    }

    pub fn blank_black(&mut self) {
        self.display.blank_black();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_menu::render::{COL_AMBER, COL_FG};

    #[test]
    fn progress_frames_render_non_blank_and_convert_rgb565() {
        for (kind, name) in [
            (FbProgressKind::Installing, "MyOS"),
            (FbProgressKind::Upgrading, "Greenlight"),
            (FbProgressKind::Uninstalling, "Greenlight"),
        ] {
            for step in 0..=2 {
                let frame = render_progress_frame(kind, name, step);
                assert_eq!(frame.len(), FB_W * FB_H);
                assert!(frame.contains(&COL_FG));
                if step < 2 {
                    assert!(frame.contains(&COL_AMBER));
                }
            }
        }
        assert_eq!(xrgb8888_to_rgb565(0x00ff_ffff), 0xffff);
        assert_eq!(xrgb8888_to_rgb565(0x0000_0000), 0x0000);

        // Step 0 starts cleanly at 0% "Preparing" (distinct from 50% fill!)
        let f0 = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
            tip: Some("Dual-boot anytime: hold Back at boot, or switch in Settings."),
        });
        let f50 = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 50,
            step_label: "Backing up Mazda resources",
            eta_label: Some("About 3 min remaining"),
            multi_minute_p1_copy: true,
            done: false,
            tip: Some("Restore to stock removes everything like it was never there."),
        });
        assert_ne!(f0, f50);

        // Complete screen renders distinct auto-restart Install vs amber-gated Restore frames!
        let ci_3s = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Installing,
            media_removed: false,
            auto_restart_s: Some(3),
        });
        let ci_1s = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Installing,
            media_removed: false,
            auto_restart_s: Some(1),
        });
        let cr_wait = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Uninstalling,
            media_removed: false,
            auto_restart_s: None,
        });
        let cr_done = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Uninstalling,
            media_removed: true,
            auto_restart_s: None,
        });
        assert_eq!(ci_3s.len(), FB_W * FB_H);
        assert!(!ci_3s.contains(&COL_AMBER));
        assert!(cr_wait.contains(&COL_AMBER));
        assert!(!cr_done.contains(&COL_AMBER));
        assert_ne!(ci_3s, ci_1s);
        assert_ne!(ci_3s, cr_wait);
        assert_ne!(cr_wait, cr_done);

        // Error screen classification: pre-write vs mid-write recovery guidance
        let pre = classify_pid1_error(FbProgressKind::Installing, "not enough free space", false);
        assert_eq!(pre.title, "Install Canceled");
        assert!(pre.reassurance.contains("not modified"));
        assert!(pre.detail.contains("3 GB required"));
        let mid = classify_pid1_error(FbProgressKind::Uninstalling, "usb disconnect", true);
        assert_eq!(mid.title, "Restore Interrupted");
        assert!(mid.reassurance.contains("backup is safe"));
        assert!(mid.detail.contains("resume automatically"));
        let f_pre = render_error_frame(&pre);
        let f_mid = render_error_frame(&mid);
        assert!(f_pre.contains(&COL_AMBER));
        assert_ne!(f_pre, f_mid);

        // Upgrading kind maps to ProgressKind::Upgrading, CompleteKind::Update, and Update error copy
        assert_eq!(
            FbProgressKind::Upgrading.to_progress_kind(),
            ProgressKind::Upgrading
        );
        assert_eq!(
            FbProgressKind::Upgrading.to_complete_kind(),
            CompleteKind::Update
        );
        let u_ver = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Upgrading,
            os_name: "Greenlight 2.1.0",
            transition: None,
            pct: 40,
            step_label: "Upgrading",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
        });
        let u_sha = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Upgrading,
            os_name: "Greenlight 2.0.0",
            transition: Some(("fe329cde", "aab38211")),
            pct: 40,
            step_label: "Upgrading",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
        });
        let i_same = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: "Greenlight 2.0.0",
            transition: None,
            pct: 40,
            step_label: "Installing",
            eta_label: Some("Less than 1 min remaining"),
            multi_minute_p1_copy: false,
            done: false,
            tip: None,
        });
        assert_ne!(u_ver, u_sha);
        assert_ne!(u_sha, i_same);
        let upg_err = classify_pid1_error(FbProgressKind::Upgrading, "sha-256 mismatch", false);
        assert_eq!(upg_err.title, "Update Failed");
        assert!(upg_err.reassurance.contains("not modified"));
        let upg_int = classify_pid1_error(FbProgressKind::Upgrading, "usb disconnect", true);
        assert_eq!(upg_int.title, "Update Interrupted");
        assert!(upg_int.reassurance.contains("backup is safe"));
    }
}
