// SPDX-License-Identifier: GPL-3.0-or-later
//! Pixel-exact 800×480 `XRGB8888` minimalist monochrome renderer for `mzd-boot` (Phase 2).
//!
//! Strictly pure-safe Rust (`#![forbid(unsafe_code)]`), zero external dependencies, proportional
//! Inter typography (`>= 22 px`, zero monospace/bitmap fonts), and Commander-only chrome.

#![forbid(unsafe_code)]

use crate::font_inter::{
    glyph_index, FontStrike, ATLAS_ALPHA4, INTER_BOLD_22, INTER_BOLD_24, INTER_BOLD_26,
    INTER_BOLD_28, INTER_REG_22, INTER_REG_24, INTER_REG_26,
};
use crate::state::{MenuState, ProgressKind, Screen, INSTALL_STEPS, UNINSTALL_STEPS};

pub const SCREEN_W: usize = 800;
pub const SCREEN_H: usize = 480;
pub const SCREEN_PIXELS: usize = SCREEN_W * SCREEN_H;

// Exact approved monochrome + semantic palette (`mzd-boot-ui/index.html`)
pub const COL_BG: u32 = 0x0009_090b;
pub const COL_BORDER: u32 = 0x0027_272a;
pub const COL_MODAL_BORDER: u32 = 0x003f_3f46;
pub const COL_FG: u32 = 0x00f4_f4f5;
pub const COL_MUTED: u32 = 0x008e_8e93;
pub const COL_VER: u32 = 0x0071_717a;
pub const COL_DANGER_TEXT: u32 = 0x00f8_7171;
pub const COL_DANGER_BG: u32 = 0x00b9_1c1c;
pub const COL_WHITE: u32 = 0x00ff_ffff;
pub const COL_AMBER: u32 = 0x00f5_9e0b;
pub const COL_AMBER_BAR: u32 = 0x00d9_7706;
pub const COL_PROG_TRACK: u32 = 0x001f_1f24;
const COL_DIM_BAR: u32 = 0x000e_0e11;
const COL_DIM_BOX: u32 = 0x000b_0b0e;
const COL_DIM_BOX_BORDER: u32 = 0x0012_1216;

const HEADER_H: i32 = 56;
const FOOTER_Y: i32 = 424;
const BODY_Y: i32 = 56;
const BODY_H: i32 = 368;
const PAD_X: i32 = 32;
const ROW_W: i32 = SCREEN_W as i32 - 2 * PAD_X; // 736
const ROW_TEXT_PAD: i32 = 22;

const FOOTER_TEXT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  Back";

/// 800×480 `XRGB8888` software framebuffer.
pub struct Canvas {
    pub pixels: Vec<u32>,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new()
    }
}

impl Canvas {
    pub fn new() -> Self {
        Self {
            pixels: vec![COL_BG; SCREEN_PIXELS],
        }
    }

    pub fn clear(&mut self, color: u32) {
        self.pixels.fill(color);
    }

    #[inline]
    fn blend_pixel(&mut self, x: i32, y: i32, fg: u32, alpha: u8) {
        if alpha == 0 || x < 0 || y < 0 || x >= SCREEN_W as i32 || y >= SCREEN_H as i32 {
            return;
        }
        let idx = (y as usize) * SCREEN_W + (x as usize);
        if alpha == 255 {
            self.pixels[idx] = fg;
            return;
        }
        let bg = self.pixels[idx];
        let a = u32::from(alpha);
        let inv = 255 - a;
        let r = (((fg >> 16) & 0xff) * a + ((bg >> 16) & 0xff) * inv + 127) / 255;
        let g = (((fg >> 8) & 0xff) * a + ((bg >> 8) & 0xff) * inv + 127) / 255;
        let b = ((fg & 0xff) * a + (bg & 0xff) * inv + 127) / 255;
        self.pixels[idx] = (r << 16) | (g << 8) | b;
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(0).min(SCREEN_W as i32) as usize;
        let y0 = y.max(0).min(SCREEN_H as i32) as usize;
        let x1 = (x + w).max(0).min(SCREEN_W as i32) as usize;
        let y1 = (y + h).max(0).min(SCREEN_H as i32) as usize;
        for py in y0..y1 {
            let row = &mut self.pixels[py * SCREEN_W + x0..py * SCREEN_W + x1];
            row.fill(color);
        }
    }

    /// Antialiased rounded rectangle using exact 4×4 supersampling strictly on corner tiles.
    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = r.max(0).min(w / 2).min(h / 2);
        if r == 0 {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        // Solid middle horizontal band
        self.fill_rect(x, y + r, w, h - 2 * r, color);
        // Solid top/bottom center bands
        self.fill_rect(x + r, y, w - 2 * r, r, color);
        self.fill_rect(x + r, y + h - r, w - 2 * r, r, color);

        // Antialiased corners (4x4 subpixel coverage)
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
                let alpha = ((hits * 255 + 8) / 16) as u8;
                // Top-left, Top-right, Bottom-left, Bottom-right
                self.blend_pixel(x + dx, y + dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + dy, color, alpha);
                self.blend_pixel(x + dx, y + h - 1 - dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + h - 1 - dy, color, alpha);
            }
        }
    }

    /// Stroke a 1px rounded rectangle border on top of a filled background.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect_1px(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        fill: u32,
        border: u32,
    ) {
        self.fill_rounded_rect(x, y, w, h, r, border);
        self.fill_rounded_rect(x + 1, y + 1, w - 2, h - 2, (r - 1).max(0), fill);
    }

    /// Measure proportional Inter string width in pixels.
    pub fn measure_text(font: &FontStrike, text: &str) -> i32 {
        let mut w = 0i32;
        for ch in text.chars() {
            let g = &font.glyphs[glyph_index(ch)];
            w += i32::from(g.advance_x);
        }
        w
    }

    /// Truncate text with `"..."` if it exceeds `max_w` pixels.
    fn fit_text(font: &FontStrike, text: &str, max_w: i32) -> String {
        if Self::measure_text(font, text) <= max_w {
            return text.to_string();
        }
        let dots_w = Self::measure_text(font, "...");
        let budget = (max_w - dots_w).max(0);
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

    /// Draw proportional Inter text with baseline at `baseline_y`.
    pub fn draw_text_baseline(
        &mut self,
        font: &FontStrike,
        x: i32,
        baseline_y: i32,
        color: u32,
        text: &str,
    ) {
        let mut pen_x = x;
        for ch in text.chars() {
            let g = &font.glyphs[glyph_index(ch)];
            let gw = usize::from(g.width);
            let gh = usize::from(g.height);
            let gx0 = pen_x + i32::from(g.bearing_x);
            let gy0 = baseline_y - i32::from(g.bearing_y);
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
                        let a8 = a4 * 17; // exact 0..15 -> 0..255 mapping
                        self.blend_pixel(gx0 + px as i32, gy0 + py as i32, color, a8);
                    }
                    p_idx += 1;
                }
            }
            pen_x += i32::from(g.advance_x);
        }
    }

    /// Draw text vertically centered inside `[y0, y0 + h)` using font cap/ascender metrics.
    pub fn draw_text_vcenter(
        &mut self,
        font: &FontStrike,
        x: i32,
        y0: i32,
        h: i32,
        color: u32,
        text: &str,
    ) {
        // Optical vertical centering for Inter uppercase/x-height (cap height ~ 0.73 * px).
        let cap_h = ((i32::from(font.px) * 73) + 50) / 100;
        let baseline = y0 + (h + cap_h) / 2;
        self.draw_text_baseline(font, x, baseline, color, text);
    }

    /// Draw text horizontally & vertically centered inside `[x0, x0 + w) x [y0, y0 + h)`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_center(
        &mut self,
        font: &FontStrike,
        x0: i32,
        w: i32,
        y0: i32,
        h: i32,
        color: u32,
        text: &str,
    ) {
        let fitted = Self::fit_text(font, text, w - 16);
        let tw = Self::measure_text(font, &fitted);
        let tx = x0 + (w - tw) / 2;
        self.draw_text_vcenter(font, tx, y0, h, color, &fitted);
    }
}

#[derive(Clone, Copy)]
enum RowKind {
    Normal,
    Subtle,
    Danger,
}

#[derive(Clone, Copy)]
enum RowDensity {
    Regular, // h=68, 26px
    Compact, // h=58, 24px
    Dense,   // h=52, 24px
}

impl RowDensity {
    const fn height(self) -> i32 {
        match self {
            Self::Regular => 68,
            Self::Compact => 58,
            Self::Dense => 52,
        }
    }

    const fn font(self, focused: bool) -> &'static FontStrike {
        match (self, focused) {
            (Self::Regular, false) => &INTER_REG_26,
            (Self::Regular, true) => &INTER_BOLD_26,
            (Self::Compact | Self::Dense, false) => &INTER_REG_24,
            (Self::Compact | Self::Dense, true) => &INTER_BOLD_24,
        }
    }
}

fn draw_header(c: &mut Canvas, version: &str) {
    c.draw_text_vcenter(&INTER_REG_22, PAD_X, 0, HEADER_H - 1, COL_MUTED, "mzd-boot");
    let vw = Canvas::measure_text(&INTER_REG_22, version);
    c.draw_text_vcenter(
        &INTER_REG_22,
        SCREEN_W as i32 - PAD_X - vw,
        0,
        HEADER_H - 1,
        COL_VER,
        version,
    );
    c.fill_rect(0, HEADER_H - 1, SCREEN_W as i32, 1, COL_BORDER);
}

fn draw_footer(c: &mut Canvas, show: bool) {
    if !show {
        return;
    }
    c.fill_rect(0, FOOTER_Y, SCREEN_W as i32, 1, COL_BORDER);
    c.draw_text_center(
        &INTER_REG_22,
        0,
        SCREEN_W as i32,
        FOOTER_Y + 1,
        SCREEN_H as i32 - FOOTER_Y - 1,
        COL_MUTED,
        FOOTER_TEXT,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    c: &mut Canvas,
    x: i32,
    y: i32,
    w: i32,
    density: RowDensity,
    kind: RowKind,
    focused: bool,
    label: &str,
) {
    let h = density.height();
    let (bg, fg) = match (kind, focused) {
        (RowKind::Danger, true) => (Some(COL_DANGER_BG), COL_WHITE),
        (RowKind::Danger, false) => (None, COL_DANGER_TEXT),
        (RowKind::Normal | RowKind::Subtle, true) => (Some(COL_FG), COL_BG),
        (RowKind::Normal, false) => (None, COL_FG),
        (RowKind::Subtle, false) => (None, COL_MUTED),
    };
    if let Some(bg_col) = bg {
        c.fill_rounded_rect(x, y, w, h, 6, bg_col);
    }
    let font = density.font(focused);
    let fitted = Canvas::fit_text(font, label, w - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(font, x + ROW_TEXT_PAD, y, h, fg, &fitted);
}

fn wrap_lines(font: &FontStrike, text: &str, max_w: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if !cur.is_empty() && Canvas::measure_text(font, &candidate) > max_w {
            lines.push(cur);
            cur = word.to_string();
        } else {
            cur = candidate;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Render the current [`MenuState`] into an 800×480 `XRGB8888` [`Canvas`].
pub fn render_menu(state: &MenuState, c: &mut Canvas) {
    c.clear(COL_BG);

    match state.screen {
        Screen::Main { focus } => {
            draw_header(c, &state.version);
            draw_footer(c, true);
            let h = RowDensity::Regular.height();
            let total_h = if state.allow_uninstall {
                h + 4 + h + 21 + h
            } else {
                h + 4 + h
            };
            let mut y = BODY_Y + (BODY_H - total_h) / 2;
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Regular,
                RowKind::Normal,
                focus == 0,
                &format!("Boot {}", state.installed_name),
            );
            y += h + 4;
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Regular,
                RowKind::Normal,
                focus == 1,
                "Boot Mazda Connect",
            );
            if state.allow_uninstall {
                y += h + 10;
                c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
                y += 11;
                draw_row(
                    c,
                    PAD_X,
                    y,
                    ROW_W,
                    RowDensity::Regular,
                    RowKind::Subtle,
                    focus == 2,
                    &format!("Uninstall {}", state.installed_name),
                );
            }
        }

        Screen::Recovery {
            focus,
            countdown_s,
            paused,
        } => {
            draw_header(c, &state.version);
            draw_footer(c, true);
            let mut y = BODY_Y + 22;
            let warn_msg = if paused {
                format!("{} couldn't start. Countdown paused.", state.installed_name)
            } else {
                format!(
                    "{} couldn't start. Booting Mazda Connect in {} s.",
                    state.installed_name, countdown_s
                )
            };
            let warn_x = PAD_X + ROW_TEXT_PAD;
            let text_x = warn_x + 3 + 16;
            let lines = wrap_lines(
                &INTER_REG_22,
                &warn_msg,
                (PAD_X + ROW_W - ROW_TEXT_PAD) - text_x,
            );
            let line_step = 29;
            let warn_h = (lines.len() as i32 * line_step).max(line_step) + 2;
            c.fill_rect(warn_x, y, 3, warn_h, COL_AMBER_BAR);
            for (idx, ln) in lines.iter().enumerate() {
                c.draw_text_vcenter(
                    &INTER_REG_22,
                    text_x,
                    y + (idx as i32) * line_step,
                    line_step,
                    COL_AMBER,
                    ln,
                );
            }
            y += warn_h + 20;

            let h = RowDensity::Compact.height();
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Compact,
                RowKind::Normal,
                focus == 0,
                "Boot Mazda Connect",
            );
            y += h + 4;
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Compact,
                RowKind::Normal,
                focus == 1,
                &format!("Retry {}", state.installed_name),
            );
            if state.allow_uninstall {
                y += h + 10;
                c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
                y += 11;
                draw_row(
                    c,
                    PAD_X,
                    y,
                    ROW_W,
                    RowDensity::Compact,
                    RowKind::Subtle,
                    focus == 2,
                    &format!("Uninstall {}", state.installed_name),
                );
            }
        }

        Screen::MainWithUsb { focus } => {
            draw_header(c, &state.version);
            draw_footer(c, true);
            let h = RowDensity::Dense.height();
            let usb_rows = if state.allow_install { 2 } else { 1 };
            let sec_h = 26;
            let usb_block_h = if state.allow_install { h + 3 + h } else { h };
            let sys_block_h = h + 3 + h;
            let uninst_h = if state.allow_uninstall { 13 + h } else { 0 };
            let total_h = sec_h + 6 + usb_block_h + 13 + sys_block_h + uninst_h;
            let mut y = BODY_Y + (BODY_H - total_h) / 2 + 4;

            c.draw_text_vcenter(
                &INTER_BOLD_22,
                PAD_X + ROW_TEXT_PAD,
                y,
                sec_h,
                COL_MUTED,
                "USB",
            );
            y += sec_h + 6;

            let usb_name = state.usb_name();
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Dense,
                RowKind::Normal,
                focus == 0,
                &format!("Try {usb_name}"),
            );
            y += h;
            if state.allow_install {
                y += 3;
                draw_row(
                    c,
                    PAD_X,
                    y,
                    ROW_W,
                    RowDensity::Dense,
                    RowKind::Normal,
                    focus == 1,
                    &format!("Install {usb_name}"),
                );
                y += h;
            }

            y += 6;
            c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
            y += 7;

            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Dense,
                RowKind::Normal,
                focus == usb_rows,
                &format!("Boot {}", state.installed_name),
            );
            y += h + 3;
            draw_row(
                c,
                PAD_X,
                y,
                ROW_W,
                RowDensity::Dense,
                RowKind::Normal,
                focus == usb_rows + 1,
                "Boot Mazda Connect",
            );
            y += h;

            if state.allow_uninstall {
                y += 6;
                c.fill_rect(PAD_X, y, ROW_W, 1, COL_BORDER);
                y += 7;
                draw_row(
                    c,
                    PAD_X,
                    y,
                    ROW_W,
                    RowDensity::Dense,
                    RowKind::Subtle,
                    focus == usb_rows + 2,
                    &format!("Uninstall {}", state.installed_name),
                );
            }
        }

        Screen::ConfirmUninstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true);
            render_confirm(
                c,
                &format!("Uninstall {}?", state.installed_name),
                "Restores stock Mazda Connect.",
                "Uninstall",
                RowKind::Danger,
                focus,
            );
        }

        Screen::ConfirmInstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true);
            render_confirm(
                c,
                &format!("Install {}?", state.usb_name()),
                &format!("Overwrites {}.", state.installed_name),
                "Install",
                RowKind::Normal,
                focus,
            );
        }

        Screen::ParkedPopup { focus } => {
            // Subtle dimmed OS backdrop matching Screen #6 wireframe silhouette.
            c.fill_rounded_rect(24, 24, SCREEN_W as i32 - 48, 48, 6, COL_DIM_BAR);
            let col_w = (SCREEN_W as i32 - 48 - 16) / 2;
            c.stroke_rounded_rect_1px(24, 88, col_w, 368, 8, COL_DIM_BOX, COL_DIM_BOX_BORDER);
            c.stroke_rounded_rect_1px(
                24 + col_w + 16,
                88,
                col_w,
                368,
                8,
                COL_DIM_BOX,
                COL_DIM_BOX_BORDER,
            );

            // Crisp compact monochrome modal card vertically centered above the 56px footer
            // (22px top/bottom pad, 22px gap between title hairline and Cancel focus bar).
            let h = RowDensity::Compact.height();
            let list_rows = if state.allow_install { 3 } else { 2 };
            let list_h = list_rows * h + (list_rows - 1) * 4;
            let title_h = 34;
            let mx = 56;
            let mw = SCREEN_W as i32 - 2 * mx; // 688
            let mh = 22 + title_h + 14 + 1 + 22 + list_h + 22;
            let my = (FOOTER_Y - mh) / 2;
            c.stroke_rounded_rect_1px(mx, my, mw, mh, 10, COL_BG, COL_MODAL_BORDER);

            let inner_x = mx + 24;
            let inner_w = mw - 48; // 640
            let title_y = my + 22;
            let title = format!("{} on USB", state.usb_name());
            let fitted_title = Canvas::fit_text(&INTER_BOLD_24, &title, inner_w - 2 * ROW_TEXT_PAD);
            c.draw_text_vcenter(
                &INTER_BOLD_24,
                inner_x + ROW_TEXT_PAD,
                title_y,
                title_h,
                COL_FG,
                &fitted_title,
            );
            let sep_y = title_y + title_h + 14;
            c.fill_rect(inner_x, sep_y, inner_w, 1, COL_BORDER);

            let mut ry = sep_y + 1 + 22;
            draw_row(
                c,
                inner_x,
                ry,
                inner_w,
                RowDensity::Compact,
                RowKind::Normal,
                focus == 0,
                "Cancel",
            );
            ry += h + 4;
            draw_row(
                c,
                inner_x,
                ry,
                inner_w,
                RowDensity::Compact,
                RowKind::Normal,
                focus == 1,
                "Try",
            );
            if state.allow_install {
                ry += h + 4;
                draw_row(
                    c,
                    inner_x,
                    ry,
                    inner_w,
                    RowDensity::Compact,
                    RowKind::Normal,
                    focus == 2,
                    "Install",
                );
            }

            draw_footer(c, true);
        }

        Screen::Progress { kind, step_idx } => {
            draw_header(c, &state.version);
            draw_footer(c, false);
            let (title, steps) = match kind {
                ProgressKind::Installing => (
                    format!("Installing {}...", state.usb_name()),
                    &INSTALL_STEPS,
                ),
                ProgressKind::Uninstalling => (
                    format!("Uninstalling {}...", state.installed_name),
                    &UNINSTALL_STEPS,
                ),
            };
            let st = steps[step_idx.min(steps.len() - 1)];
            render_progress_body(c, &title, st.pct, st.label, st.done);
        }
    }
}

fn render_confirm(
    c: &mut Canvas,
    title: &str,
    sub: &str,
    confirm_label: &str,
    confirm_kind: RowKind,
    focus: usize,
) {
    let h = RowDensity::Regular.height();
    let head_h = 34 + 6 + 26 + 24;
    let total_h = head_h + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    let fitted_title = Canvas::fit_text(&INTER_BOLD_28, title, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        &fitted_title,
    );
    y += 34 + 6;
    let fitted_sub = Canvas::fit_text(&INTER_REG_22, sub, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_REG_22,
        PAD_X + ROW_TEXT_PAD,
        y,
        26,
        COL_MUTED,
        &fitted_sub,
    );
    y += 26 + 24;

    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Regular,
        RowKind::Normal,
        focus == 0,
        "Cancel",
    );
    y += h + 4;
    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Regular,
        confirm_kind,
        focus == 1,
        confirm_label,
    );
}

fn render_progress_body(c: &mut Canvas, title: &str, pct: u8, step_label: &str, done: bool) {
    let title_h = 36;
    let caution_h = 28;
    let bar_h = 12;
    let step_h = 28;
    let gap = 22;
    let total_h = title_h + gap + caution_h + gap + bar_h + gap + step_h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    c.draw_text_center(
        &INTER_BOLD_28,
        0,
        SCREEN_W as i32,
        y,
        title_h,
        COL_FG,
        title,
    );
    y += title_h + gap;

    let (caution_txt, caution_col) = if done {
        ("Done.", COL_MUTED)
    } else {
        ("Do not turn off the car.", COL_AMBER)
    };
    c.draw_text_center(
        &INTER_REG_22,
        0,
        SCREEN_W as i32,
        y,
        caution_h,
        caution_col,
        caution_txt,
    );
    y += caution_h + gap;

    let track_w = 560;
    let track_x = (SCREEN_W as i32 - track_w) / 2;
    c.fill_rounded_rect(track_x, y, track_w, bar_h, 6, COL_PROG_TRACK);
    let fill_w = ((track_w * i32::from(pct.min(100))) / 100).max(if pct > 0 { 12 } else { 0 });
    if fill_w > 0 {
        c.fill_rounded_rect(track_x, y, fill_w, bar_h, 6, COL_FG);
    }
    y += bar_h + gap;

    let (step_font, step_col) = if done {
        (&INTER_BOLD_22, COL_FG)
    } else {
        (&INTER_REG_22, COL_MUTED)
    };
    c.draw_text_center(
        step_font,
        0,
        SCREEN_W as i32,
        y,
        step_h,
        step_col,
        step_label,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::png::encode_xrgb8888_png;
    use crate::state::{ReturnScreen, UsbBundleInfo};
    use std::path::PathBuf;

    fn sample_usb() -> UsbBundleInfo {
        UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            name: "MyOS".to_string(),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            cmdline: None,
        }
    }

    #[test]
    fn renders_all_8_screens_and_encodes_valid_pngs() {
        let screens = [
            MenuState::new_main("v0.4.0", Some("Greenlight"), None, true, true),
            MenuState::new_recovery("v0.4.0", Some("Greenlight"), 12, true, true),
            MenuState::new_main("v0.4.0", Some("Greenlight"), Some(sample_usb()), true, true),
            MenuState {
                version: "v0.4.0".to_string(),
                installed_name: "Greenlight".to_string(),
                allow_install: true,
                allow_uninstall: true,
                usb: None,
                screen: Screen::ConfirmUninstall {
                    focus: 0,
                    return_to: ReturnScreen::Main,
                },
            },
            MenuState {
                version: "v0.4.0".to_string(),
                installed_name: "Greenlight".to_string(),
                allow_install: true,
                allow_uninstall: true,
                usb: Some(sample_usb()),
                screen: Screen::ConfirmInstall {
                    focus: 0,
                    return_to: ReturnScreen::MainWithUsb,
                },
            },
            MenuState::new_parked_popup("v0.4.0", Some("Greenlight"), sample_usb(), true),
            MenuState {
                version: "v0.4.0".to_string(),
                installed_name: "Greenlight".to_string(),
                allow_install: true,
                allow_uninstall: true,
                usb: Some(sample_usb()),
                screen: Screen::Progress {
                    kind: ProgressKind::Installing,
                    step_idx: 1,
                },
            },
            MenuState {
                version: "v0.4.0".to_string(),
                installed_name: "Greenlight".to_string(),
                allow_install: true,
                allow_uninstall: true,
                usb: None,
                screen: Screen::Progress {
                    kind: ProgressKind::Uninstalling,
                    step_idx: 1,
                },
            },
        ];

        let mut canvas = Canvas::new();
        for st in &screens {
            render_menu(st, &mut canvas);
            // Must draw non-background pixels (text + chrome)
            assert!(canvas.pixels.iter().any(|&p| p != COL_BG));
            let png = encode_xrgb8888_png(&canvas.pixels, SCREEN_W as u32, SCREEN_H as u32)
                .expect("valid PNG");
            assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
        }
    }
}
