// SPDX-License-Identifier: GPL-3.0-or-later
//! Calm monochrome proportional-Inter `/dev/fb0` progress renderer for Stock `3.0.35` PID-1
//! flash-helper (`option-a2-ffx00`, Screens 8 & 9).
//!
//! Strictly best-effort: if `/dev/fb0` is absent or has an unexpected geometry, every call
//! degrades to a silent no-op so NAND/eMMC flashing NEVER fails due to display I/O.
//! Zero external crate dependencies; supports both 32-bpp (`XRGB8888`/`BGRA8888`) and
//! 16-bpp (`RGB565`) `mxcfb` framebuffer pixel formats.

use crate::fb_progress_font::{
    ATLAS_ALPHA4, FontStrike, INTER_BOLD_22, INTER_BOLD_28, INTER_REG_22, glyph_index,
};

pub const FB_W: usize = 800;
pub const FB_H: usize = 480;

const COL_BG: u32 = 0x0009_090b;
const COL_BORDER: u32 = 0x0027_272a;
const COL_FG: u32 = 0x00f4_f4f5;
const COL_MUTED: u32 = 0x008e_8e93;
const COL_VER: u32 = 0x0071_717a;
const COL_AMBER: u32 = 0x00f5_9e0b;
const COL_TRACK: u32 = 0x001f_1f24;

/// Progress action kind for Screen 8 (`Installing`), Screen 9 (`OS Swap`), or Screen 10 (`Uninstalling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FbProgressKind {
    Installing,
    Uninstalling,
}

/// Real-time progress snapshot for `/dev/fb0` (supports real `%`, dynamic ETA, and
/// multi-minute `p1` shrink/restore engine-running caution — never hardcodes "2-4 min"!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FbProgressSpec<'a> {
    pub kind: FbProgressKind,
    pub os_name: &'a str,
    pub pct: u8,
    pub step_label: &'a str,
    pub eta_label: Option<&'a str>,
    pub multi_minute_p1_copy: bool,
    pub done: bool,
}

/// Pure-safe 800×480 `XRGB8888` renderer for calm progress screens with real `%`, dynamic ETA,
/// and multi-minute Mazda ACC-shutoff caution when copying/restoring `mmcblk0p1`.
pub fn render_progress_frame_detailed(spec: &FbProgressSpec<'_>) -> Vec<u32> {
    let mut pixels = vec![COL_BG; FB_W * FB_H];
    let version = concat!("v", env!("CARGO_PKG_VERSION"));

    // Header (56 px): `mzd-boot` | `v0.4.0` + 1px border
    draw_text_vcenter(&mut pixels, &INTER_REG_22, 32, 0, 55, COL_MUTED, "mzd-boot");
    let vw = measure_text(&INTER_REG_22, version);
    draw_text_vcenter(
        &mut pixels,
        &INTER_REG_22,
        FB_W as i32 - 32 - vw,
        0,
        55,
        COL_VER,
        version,
    );
    fill_rect(&mut pixels, 0, 55, FB_W as i32, 1, COL_BORDER);

    let title = match spec.kind {
        FbProgressKind::Installing => format!("Installing {}...", spec.os_name),
        FbProgressKind::Uninstalling => "Restoring Factory".to_string(),
    };
    let pct = spec.pct.min(100);
    let show_acc_hint = spec.multi_minute_p1_copy && !spec.done;

    let title_h = 36;
    let caution_h = 28;
    let acc_h = if show_acc_hint { 28 } else { 0 };
    let bar_h = 12;
    let step_h = 28;
    let gap = if show_acc_hint { 18 } else { 22 };
    let total_h = title_h
        + gap
        + caution_h
        + if show_acc_hint { 6 + acc_h } else { 0 }
        + gap
        + bar_h
        + gap
        + step_h;
    let mut y = 56 + (368 - total_h) / 2;

    draw_text_center(&mut pixels, &INTER_BOLD_28, y, title_h, COL_FG, &title);
    y += title_h + gap;

    let (caution, c_col) = if spec.done {
        ("Done.", COL_MUTED)
    } else if spec.multi_minute_p1_copy {
        ("Do not turn off the car or remove USB/SD.", COL_AMBER)
    } else {
        ("Do not turn off the car.", COL_AMBER)
    };
    draw_text_center(&mut pixels, &INTER_REG_22, y, caution_h, c_col, caution);
    y += caution_h;

    if show_acc_hint {
        y += 6;
        draw_text_center(
            &mut pixels,
            &INTER_REG_22,
            y,
            acc_h,
            COL_MUTED,
            "Keep engine running, or press brake / open door every 5 min.",
        );
        y += acc_h;
    }
    y += gap;

    let track_w = 500;
    let pct_gap = 14;
    let pct_col_w = 56;
    let bar_row_w = track_w + pct_gap + pct_col_w;
    let track_x = (FB_W as i32 - bar_row_w) / 2;
    fill_rounded_rect(&mut pixels, track_x, y, track_w, bar_h, 6, COL_TRACK);
    if pct > 0 {
        let fill_w = ((track_w * i32::from(pct)) / 100).max(12);
        fill_rounded_rect(&mut pixels, track_x, y, fill_w, bar_h, 6, COL_FG);
    }
    let pct_label = format!("{pct}%");
    let pw = measure_text(&INTER_REG_22, &pct_label);
    let pct_x = track_x + track_w + pct_gap + (pct_col_w - pw).max(0);
    draw_text_vcenter(
        &mut pixels,
        &INTER_REG_22,
        pct_x,
        y - 8,
        bar_h + 16,
        COL_MUTED,
        &pct_label,
    );
    y += bar_h + gap;

    let status_line = if spec.done {
        spec.step_label.to_string()
    } else if let Some(eta) = spec.eta_label {
        format!("{}  \u{00b7}  {eta}", spec.step_label)
    } else {
        spec.step_label.to_string()
    };
    let (s_font, s_col) = if spec.done {
        (&INTER_BOLD_22, COL_FG)
    } else {
        (&INTER_REG_22, COL_MUTED)
    };
    draw_text_center(&mut pixels, s_font, y, step_h, s_col, &status_line);
    pixels
}

/// Convenience wrapper for 3-step PID-1 progress screens (`step_idx` in `0..=2`).
pub fn render_progress_frame(kind: FbProgressKind, os_name: &str, step_idx: usize) -> Vec<u32> {
    let (pct, step_label, done) = match (kind, step_idx) {
        (FbProgressKind::Installing, 0) => (0u8, "Preparing", false),
        (FbProgressKind::Installing, 1) => (64u8, "Installing", false),
        (FbProgressKind::Installing, _) => (100u8, "Complete", true),
        (FbProgressKind::Uninstalling, 0) => (0u8, "Preparing", false),
        (FbProgressKind::Uninstalling, 1) => (64u8, "Restoring", false),
        (FbProgressKind::Uninstalling, _) => (100u8, "Complete", true),
    };
    render_progress_frame_detailed(&FbProgressSpec {
        kind,
        os_name,
        pct,
        step_label,
        eta_label: None,
        multi_minute_p1_copy: false,
        done,
    })
}

/// Completion confirm screen shown in Stock `3.0.35` PID-1 after Install or Restore Factory
/// finishes so the driver removes the USB/SD drive BEFORE restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FbCompleteSpec {
    pub kind: FbProgressKind,
    pub media_removed: bool,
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
        FbProgressKind::Uninstalling => FbErrorCopy {
            title: "Restore Canceled",
            reassurance: "Your car was not modified.",
            detail,
            button_label: "Restart",
        },
    }
}

fn draw_chrome_header_footer(pixels: &mut [u32], footer_hint: Option<&str>) {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    draw_text_vcenter(pixels, &INTER_REG_22, 32, 0, 55, COL_MUTED, "mzd-boot");
    let vw = measure_text(&INTER_REG_22, version);
    draw_text_vcenter(
        pixels,
        &INTER_REG_22,
        FB_W as i32 - 32 - vw,
        0,
        55,
        COL_VER,
        version,
    );
    fill_rect(pixels, 0, 55, FB_W as i32, 1, COL_BORDER);

    if let Some(hint) = footer_hint {
        let footer_y = FB_H as i32 - 52;
        fill_rect(pixels, 0, footer_y, FB_W as i32, 1, COL_BORDER);
        draw_text_vcenter(pixels, &INTER_REG_22, 32, footer_y + 1, 51, COL_MUTED, hint);
    }
}

fn wrap_text_lines(font: &FontStrike, text: &str, max_w: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && measure_text(font, &cand) > max_w {
            lines.push(cur);
            cur = word.to_string();
        } else {
            cur = cand;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn draw_focused_button_row(pixels: &mut [u32], y: i32, label: &str) {
    let row_x = 32;
    let row_w = FB_W as i32 - 64;
    let row_h = 62;
    fill_rounded_rect(pixels, row_x, y, row_w, row_h, 8, COL_FG);
    draw_text_vcenter(pixels, &INTER_BOLD_22, row_x + 24, y, row_h, COL_BG, label);
}

/// Render the calm 800×480 `Install Complete` / `Restore Complete` screen prompting the driver to
/// remove the USB/SD drive before pressing Commander OK on `[Restart]`.
pub fn render_complete_frame(spec: &FbCompleteSpec) -> Vec<u32> {
    let mut pixels = vec![COL_BG; FB_W * FB_H];
    draw_chrome_header_footer(&mut pixels, Some("OK  Restart"));

    let title = match spec.kind {
        FbProgressKind::Installing => "Install Complete",
        FbProgressKind::Uninstalling => "Restore Complete",
    };
    let subtitle = if spec.media_removed {
        "Drive removed. Press OK to restart."
    } else {
        match spec.kind {
            FbProgressKind::Installing => "Remove the USB drive, then press OK to restart.",
            FbProgressKind::Uninstalling => "Remove the USB/SD drive, then press OK to restart.",
        }
    };

    let pad_x = 56;
    let max_w = FB_W as i32 - 2 * pad_x;
    let sub_lines = wrap_text_lines(&INTER_REG_22, subtitle, max_w);
    let sub_h = (sub_lines.len() as i32 * 29).max(29);
    let total_h = 34 + 12 + sub_h + 28 + 62;
    let mut y = 56 + (372 - total_h) / 2;

    draw_text_vcenter(&mut pixels, &INTER_BOLD_28, pad_x, y, 34, COL_FG, title);
    y += 34 + 12;
    for (idx, ln) in sub_lines.iter().enumerate() {
        draw_text_vcenter(
            &mut pixels,
            &INTER_REG_22,
            pad_x,
            y + (idx as i32) * 29,
            29,
            COL_MUTED,
            ln,
        );
    }
    y += sub_h + 28;
    draw_focused_button_row(&mut pixels, y, "Restart");
    pixels
}

/// Render a calm, explicit 800×480 error screen with clear reassurance and recovery guidance.
pub fn render_error_frame(copy: &FbErrorCopy) -> Vec<u32> {
    let mut pixels = vec![COL_BG; FB_W * FB_H];
    let footer = format!("OK  {}", copy.button_label);
    draw_chrome_header_footer(&mut pixels, Some(&footer));

    let pad_x = 56;
    let max_w = FB_W as i32 - 2 * pad_x;
    let detail_lines = wrap_text_lines(&INTER_REG_22, copy.detail, max_w);
    let detail_h = (detail_lines.len() as i32 * 29).max(29);
    let total_h = 34 + 12 + 29 + 10 + detail_h + 26 + 62;
    let mut y = 56 + (372 - total_h) / 2;

    draw_text_vcenter(
        &mut pixels,
        &INTER_BOLD_28,
        pad_x,
        y,
        34,
        COL_FG,
        copy.title,
    );
    y += 34 + 12;
    draw_text_vcenter(
        &mut pixels,
        &INTER_REG_22,
        pad_x,
        y,
        29,
        COL_AMBER,
        copy.reassurance,
    );
    y += 29 + 10;
    for (idx, ln) in detail_lines.iter().enumerate() {
        draw_text_vcenter(
            &mut pixels,
            &INTER_REG_22,
            pad_x,
            y + (idx as i32) * 29,
            29,
            COL_MUTED,
            ln,
        );
    }
    y += detail_h + 26;
    draw_focused_button_row(&mut pixels, y, copy.button_label);
    pixels
}

fn measure_text(font: &FontStrike, text: &str) -> i32 {
    text.chars()
        .map(|ch| i32::from(font.glyphs[glyph_index(ch)].advance_x))
        .sum()
}

fn fit_text(font: &FontStrike, text: &str, max_w: i32) -> String {
    if measure_text(font, text) <= max_w {
        return text.to_string();
    }
    let dots = measure_text(font, "...");
    let budget = (max_w - dots).max(0);
    let mut out = String::new();
    let mut acc = 0i32;
    for ch in text.chars() {
        let adv = i32::from(font.glyphs[glyph_index(ch)].advance_x);
        if acc + adv > budget {
            break;
        }
        out.push(ch);
        acc += adv;
    }
    out.push_str("...");
    out
}

#[inline]
fn blend_px(pixels: &mut [u32], x: i32, y: i32, fg: u32, alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= FB_W as i32 || y >= FB_H as i32 {
        return;
    }
    let idx = (y as usize) * FB_W + (x as usize);
    if alpha == 255 {
        pixels[idx] = fg;
        return;
    }
    let bg = pixels[idx];
    let a = u32::from(alpha);
    let inv = 255 - a;
    let r = (((fg >> 16) & 0xff) * a + ((bg >> 16) & 0xff) * inv + 127) / 255;
    let g = (((fg >> 8) & 0xff) * a + ((bg >> 8) & 0xff) * inv + 127) / 255;
    let b = ((fg & 0xff) * a + (bg & 0xff) * inv + 127) / 255;
    pixels[idx] = (r << 16) | (g << 8) | b;
}

fn fill_rect(pixels: &mut [u32], x: i32, y: i32, w: i32, h: i32, color: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let x0 = x.max(0).min(FB_W as i32) as usize;
    let y0 = y.max(0).min(FB_H as i32) as usize;
    let x1 = (x + w).max(0).min(FB_W as i32) as usize;
    let y1 = (y + h).max(0).min(FB_H as i32) as usize;
    for py in y0..y1 {
        pixels[py * FB_W + x0..py * FB_W + x1].fill(color);
    }
}

fn fill_rounded_rect(pixels: &mut [u32], x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    let r = r.max(0).min(w / 2).min(h / 2);
    if r == 0 {
        fill_rect(pixels, x, y, w, h, color);
        return;
    }
    fill_rect(pixels, x, y + r, w, h - 2 * r, color);
    fill_rect(pixels, x + r, y, w - 2 * r, r, color);
    fill_rect(pixels, x + r, y + h - r, w - 2 * r, r, color);
    let rf = r as f32;
    let r2 = rf * rf;
    for dy in 0..r {
        for dx in 0..r {
            let mut hits = 0u32;
            for sy in 0..4 {
                let cy = (r - dy) as f32 - (sy as f32 + 0.5) * 0.25;
                for sx in 0..4 {
                    let cx = (r - dx) as f32 - (sx as f32 + 0.5) * 0.25;
                    if cx * cx + cy * cy <= r2 {
                        hits += 1;
                    }
                }
            }
            if hits == 0 {
                continue;
            }
            let a = ((hits * 255 + 8) / 16) as u8;
            blend_px(pixels, x + dx, y + dy, color, a);
            blend_px(pixels, x + w - 1 - dx, y + dy, color, a);
            blend_px(pixels, x + dx, y + h - 1 - dy, color, a);
            blend_px(pixels, x + w - 1 - dx, y + h - 1 - dy, color, a);
        }
    }
}

fn draw_text_vcenter(
    pixels: &mut [u32],
    font: &FontStrike,
    x: i32,
    y0: i32,
    h: i32,
    color: u32,
    text: &str,
) {
    let cap_h = ((i32::from(font.px) * 73) + 50) / 100;
    let baseline = y0 + (h + cap_h) / 2;
    let mut pen_x = x;
    for ch in text.chars() {
        let g = &font.glyphs[glyph_index(ch)];
        let gw = usize::from(g.width);
        let gh = usize::from(g.height);
        let gx0 = pen_x + i32::from(g.bearing_x);
        let gy0 = baseline - i32::from(g.bearing_y);
        let base = g.data_offset as usize;
        let mut p_idx = 0usize;
        for py in 0..gh {
            for px in 0..gw {
                let byte = ATLAS_ALPHA4[base + (p_idx >> 1)];
                let a4 = if (p_idx & 1) == 0 {
                    byte >> 4
                } else {
                    byte & 0x0f
                };
                if a4 > 0 {
                    blend_px(pixels, gx0 + px as i32, gy0 + py as i32, color, a4 * 17);
                }
                p_idx += 1;
            }
        }
        pen_x += i32::from(g.advance_x);
    }
}

fn draw_text_center(
    pixels: &mut [u32],
    font: &FontStrike,
    y0: i32,
    h: i32,
    color: u32,
    text: &str,
) {
    let fitted = fit_text(font, text, FB_W as i32 - 64);
    let tw = measure_text(font, &fitted);
    let tx = (FB_W as i32 - tw) / 2;
    draw_text_vcenter(pixels, font, tx, y0, h, color, &fitted);
}

/// Convert `XRGB8888` pixel to 16-bit `RGB565` (used by Stock `3.0.35` `mxcfb` when bpp == 16).
#[inline]
pub fn xrgb8888_to_rgb565(px: u32) -> u16 {
    let r = ((px >> 16) & 0xff) as u16;
    let g = ((px >> 8) & 0xff) as u16;
    let b = (px & 0xff) as u16;
    ((r & 0xf8) << 8) | ((g & 0xfc) << 3) | (b >> 3)
}

/// Best-effort Linux `/dev/fb0` progress presenter for Stock `3.0.35` PID-1 helper.
pub struct Fb0ProgressPresenter {
    #[cfg(target_os = "linux")]
    inner: Option<linux_fb0::Fb0Handle>,
}

impl Fb0ProgressPresenter {
    pub fn open_best_effort() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                inner: linux_fb0::Fb0Handle::open(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    /// Return `true` iff `/dev/fb0` was opened and mapped cleanly on Linux.
    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub fn present(&mut self, kind: FbProgressKind, os_name: &str, step_idx: usize) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            let frame = render_progress_frame(kind, os_name, step_idx);
            fb.blit_xrgb8888(&frame);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (kind, os_name, step_idx);
    }

    pub fn present_detailed(&mut self, spec: &FbProgressSpec<'_>) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            let frame = render_progress_frame_detailed(spec);
            fb.blit_xrgb8888(&frame);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = spec;
    }

    pub fn present_complete(&mut self, spec: &FbCompleteSpec) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            let frame = render_complete_frame(spec);
            fb.blit_xrgb8888(&frame);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = spec;
    }

    pub fn present_error(&mut self, copy: &FbErrorCopy) {
        #[cfg(target_os = "linux")]
        if let Some(ref mut fb) = self.inner {
            let frame = render_error_frame(copy);
            fb.blit_xrgb8888(&frame);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = copy;
    }
}

#[cfg(target_os = "linux")]
mod linux_fb0 {
    use super::{FB_H, FB_W, xrgb8888_to_rgb565};
    use std::ffi::{c_int, c_ulong, c_void};
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    pub(super) const FBIOGET_VSCREENINFO: usize = 0x4600;
    pub(super) const FBIOPUT_VSCREENINFO: usize = 0x4601;
    pub(super) const FBIOGET_FSCREENINFO: usize = 0x4602;
    pub(super) const FBIOPAN_DISPLAY: usize = 0x4606;
    pub(super) const FBIOBLANK: usize = 0x4611;
    pub(super) const FB_ACTIVATE_NOW: u32 = 0;
    pub(super) const FB_ACTIVATE_FORCE: u32 = 128;
    pub(super) const FB_BLANK_UNBLANK: usize = 0;
    pub(super) const FB_BLANK_POWERDOWN: usize = 4;
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_SHARED: c_int = 1;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FbBitfield {
        offset: u32,
        length: u32,
        msb_right: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FbVarScreeninfo {
        xres: u32,
        yres: u32,
        xres_virtual: u32,
        yres_virtual: u32,
        xoffset: u32,
        yoffset: u32,
        bits_per_pixel: u32,
        grayscale: u32,
        red: FbBitfield,
        green: FbBitfield,
        blue: FbBitfield,
        transp: FbBitfield,
        nonstd: u32,
        activate: u32,
        height: u32,
        width: u32,
        accel_flags: u32,
        pixclock: u32,
        left_margin: u32,
        right_margin: u32,
        upper_margin: u32,
        lower_margin: u32,
        hsync_len: u32,
        vsync_len: u32,
        sync: u32,
        vmode: u32,
        rotate: u32,
        colorspace: u32,
        reserved: [u32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FbFixScreeninfo {
        id: [u8; 16],
        smem_start: c_ulong,
        smem_len: u32,
        type_: u32,
        type_aux: u32,
        visual: u32,
        xpanstep: u16,
        ypanstep: u16,
        ywrapstep: u16,
        _pad: u16,
        line_length: u32,
        mmio_start: c_ulong,
        mmio_len: u32,
        accel: u32,
        capabilities: u16,
        reserved: [u16; 2],
    }

    #[cfg(target_env = "musl")]
    type MmapOff = i64;
    #[cfg(not(target_env = "musl"))]
    type MmapOff = isize;

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: usize, ...) -> c_int;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: MmapOff,
        ) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
    }

    pub(super) struct Fb0Handle {
        file: File,
        ptr: *mut u8,
        smem_len: usize,
        xres: usize,
        yres: usize,
        bpp: u32,
        line_length: usize,
        red_offset: u32,
        var: FbVarScreeninfo,
    }

    impl Fb0Handle {
        pub(super) fn open() -> Option<Self> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open("/dev/fb0")
                .ok()?;
            let fd = file.as_raw_fd();
            let mut var = FbVarScreeninfo::default();
            // SAFETY: Valid `/dev/fb0` fd and `FbVarScreeninfo` matches Linux UAPI layout.
            if unsafe { ioctl(fd, FBIOGET_VSCREENINFO, &mut var) } != 0 {
                return None;
            }
            // Force a real `mxcfb_set_par()` + IPU1/LDB clock bring-up on Stock 3.0.35
            // (`mxc_ipuv3_fb` boots with `late_init=1`, skipping modeset when kexec'd from a
            // headless Linux 7 boot). Cycling `POWERDOWN -> UNBLANK` also forces `cur_blank`
            // transition so `mxcfb_blank()` enables the LDB channel before LVDS wake!
            var.xoffset = 0;
            var.yoffset = 0;
            var.activate = FB_ACTIVATE_NOW | FB_ACTIVATE_FORCE;
            // SAFETY: Valid `/dev/fb0` fd and UAPI-matching `var` + standard fbdev blank ioctls.
            unsafe {
                let _ = ioctl(fd, FBIOPUT_VSCREENINFO, &mut var);
                let _ = ioctl(fd, FBIOBLANK, FB_BLANK_POWERDOWN);
            }
            thread::sleep(Duration::from_millis(10));
            // SAFETY: Valid `/dev/fb0` fd; re-read active `var`/`fix` after forced modeset.
            let mut fix: FbFixScreeninfo = unsafe { std::mem::zeroed() };
            unsafe {
                let _ = ioctl(fd, FBIOBLANK, FB_BLANK_UNBLANK);
            }
            if unsafe { ioctl(fd, FBIOGET_VSCREENINFO, &mut var) } != 0
                || unsafe { ioctl(fd, FBIOGET_FSCREENINFO, &mut fix) } != 0
            {
                return None;
            }
            var.xoffset = 0;
            var.yoffset = 0;
            let xres = var.xres as usize;
            let yres = var.yres as usize;
            let line_length = fix.line_length as usize;
            let smem_len = fix.smem_len as usize;
            if xres < 320
                || yres < 240
                || !matches!(var.bits_per_pixel, 16 | 32)
                || line_length < xres * (var.bits_per_pixel as usize / 8)
                || smem_len < line_length.saturating_mul(yres)
            {
                return None;
            }
            // SAFETY: Valid `/dev/fb0` fd and verified `smem_len`.
            let ptr = unsafe {
                mmap(
                    ptr::null_mut(),
                    smem_len,
                    PROT_READ | PROT_WRITE,
                    MAP_SHARED,
                    fd,
                    0,
                )
            };
            if ptr == MAP_FAILED {
                return None;
            }
            Some(Self {
                file,
                ptr: ptr as *mut u8,
                smem_len,
                xres,
                yres,
                bpp: var.bits_per_pixel,
                line_length,
                red_offset: var.red.offset,
                var,
            })
        }

        pub(super) fn blit_xrgb8888(&mut self, frame: &[u32]) {
            if frame.len() != FB_W * FB_H {
                return;
            }
            let copy_w = self.xres.min(FB_W);
            let copy_h = self.yres.min(FB_H);
            let dst_x0 = (self.xres.saturating_sub(copy_w)) / 2;
            let dst_y0 = (self.yres.saturating_sub(copy_h)) / 2;

            for y in 0..copy_h {
                let src_row = &frame[y * FB_W..y * FB_W + copy_w];
                let row_off = (dst_y0 + y) * self.line_length;
                if self.bpp == 32 {
                    for (x, &px) in src_row.iter().enumerate() {
                        let out = if self.red_offset == 0 {
                            // XBGR8888 (R in low byte)
                            let r = (px >> 16) & 0xff;
                            let g = (px >> 8) & 0xff;
                            let b = px & 0xff;
                            (b << 16) | (g << 8) | r
                        } else {
                            px
                        };
                        let off = row_off + (dst_x0 + x) * 4;
                        if off + 4 <= self.smem_len {
                            // SAFETY: Bounds verified against `self.smem_len`.
                            unsafe {
                                ptr::write_unaligned(self.ptr.add(off) as *mut u32, out);
                            }
                        }
                    }
                } else {
                    for (x, &px) in src_row.iter().enumerate() {
                        let p16 = xrgb8888_to_rgb565(px);
                        let off = row_off + (dst_x0 + x) * 2;
                        if off + 2 <= self.smem_len {
                            // SAFETY: Bounds verified against `self.smem_len`.
                            unsafe {
                                ptr::write_unaligned(self.ptr.add(off) as *mut u16, p16);
                            }
                        }
                    }
                }
            }
            // Ensure active scanout points to page 0 after blitting (`mxc_ipuv3_fb`).
            // SAFETY: Valid `/dev/fb0` fd and UAPI-matching `self.var`.
            unsafe {
                let _ = ioctl(self.file.as_raw_fd(), FBIOPAN_DISPLAY, &mut self.var);
            }
        }
    }

    impl Drop for Fb0Handle {
        fn drop(&mut self) {
            // SAFETY: Valid mapped framebuffer pointer of `self.smem_len` bytes.
            unsafe {
                let _ = munmap(self.ptr as *mut c_void, self.smem_len);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_frames_render_non_blank_and_convert_rgb565() {
        for (kind, name) in [
            (FbProgressKind::Installing, "MyOS"),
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
            os_name: "Greenlight",
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: true,
            done: false,
        });
        let f50 = render_progress_frame_detailed(&FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: "Greenlight",
            pct: 50,
            step_label: "Backing up Mazda resources",
            eta_label: Some("About 3 min remaining"),
            multi_minute_p1_copy: true,
            done: false,
        });
        assert_ne!(f0, f50);

        // Complete screen renders distinct USB-present vs USB-removed frames for Install & Restore
        let ci_wait = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Installing,
            media_removed: false,
        });
        let ci_done = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Installing,
            media_removed: true,
        });
        let cr_wait = render_complete_frame(&FbCompleteSpec {
            kind: FbProgressKind::Uninstalling,
            media_removed: false,
        });
        assert_eq!(ci_wait.len(), FB_W * FB_H);
        assert_ne!(ci_wait, ci_done);
        assert_ne!(ci_wait, cr_wait);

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
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fbdev_uapi_constants_match_kernel_headers() {
        assert_eq!(linux_fb0::FBIOGET_VSCREENINFO, 0x4600);
        assert_eq!(linux_fb0::FBIOPUT_VSCREENINFO, 0x4601);
        assert_eq!(linux_fb0::FBIOGET_FSCREENINFO, 0x4602);
        assert_eq!(linux_fb0::FBIOPAN_DISPLAY, 0x4606);
        assert_eq!(linux_fb0::FBIOBLANK, 0x4611);
        assert_eq!(linux_fb0::FB_ACTIVATE_NOW, 0);
        assert_eq!(linux_fb0::FB_ACTIVATE_FORCE, 128);
        assert_eq!(linux_fb0::FB_BLANK_UNBLANK, 0);
        assert_eq!(linux_fb0::FB_BLANK_POWERDOWN, 4);
    }
}
