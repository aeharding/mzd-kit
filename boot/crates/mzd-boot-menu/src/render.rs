// SPDX-License-Identifier: GPL-3.0-or-later
//! Pixel-exact 800×480 `XRGB8888` minimalist monochrome renderer for `mzd-boot` (Path A).
//!
//! Strictly pure-safe Rust (`#![forbid(unsafe_code)]`), zero external dependencies, proportional
//! Inter typography (`>= 22 px`, zero monospace/bitmap fonts), 4×4 supersampled vector `★`
//! Favorites default icon, Option 2A live USB/SD scratch gate, real `%` + dynamic ETA progress
//! with Mazda ACC-shutoff guidance, and Commander-only chrome.

#![forbid(unsafe_code)]

use crate::font_inter::{
    glyph_index, FontStrike, ATLAS_ALPHA4, INTER_BOLD_22, INTER_BOLD_24, INTER_BOLD_26,
    INTER_BOLD_28, INTER_REG_22, INTER_REG_24, INTER_REG_26,
};
use crate::state::{
    format_eta_secs, DefaultOsChoice, MenuState, ProgressKind, Screen, FIRST_INSTALL_STEPS,
    INSTALL_STEPS, UNINSTALL_STEPS,
};

pub const SCREEN_W: usize = 800;
pub const SCREEN_H: usize = 480;
pub const SCREEN_PIXELS: usize = SCREEN_W * SCREEN_H;

// Exact approved monochrome + semantic palette (`mzd-boot-ui/index.html`)
pub const COL_BG: u32 = 0x0009_090b;
pub const COL_BORDER: u32 = 0x0027_272a;
pub const COL_MODAL_BORDER: u32 = 0x003f_3f46;
pub const COL_FG: u32 = 0x00f4_f4f5;
pub const COL_MUTED: u32 = 0x008e_8e93;
pub const COL_STAR_IDLE: u32 = 0x00a1_a1aa;
pub const COL_DISABLED: u32 = 0x0052_525b;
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
const FOOTER_FAV_LEFT: &str = "Rotate  \u{00b7}  OK  \u{00b7}  ";
const FOOTER_FAV_RIGHT: &str = " Default  \u{00b7}  Back";

/// Exact 10-vertex vector 5-point star polygon matching `mzd-boot-ui/index.html` `viewBox="0 0 24 24"`.
const STAR_POLY_24: [(f32, f32); 10] = [
    (12.00, 2.40),
    (14.92, 8.32),
    (21.45, 9.27),
    (16.73, 13.87),
    (17.84, 20.37),
    (12.00, 17.30),
    (6.16, 20.37),
    (7.27, 13.87),
    (2.55, 9.27),
    (9.08, 8.32),
];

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
        self.fill_rect(x, y + r, w, h - 2 * r, color);
        self.fill_rect(x + r, y, w - 2 * r, r, color);
        self.fill_rect(x + r, y + h - r, w - 2 * r, r, color);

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
                self.blend_pixel(x + dx, y + dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + dy, color, alpha);
                self.blend_pixel(x + dx, y + h - 1 - dy, color, alpha);
                self.blend_pixel(x + w - 1 - dx, y + h - 1 - dy, color, alpha);
            }
        }
    }

    /// Crisp 4×4 supersampled vector 5-point `★` star (`size` px exact outer span at `(x, y)`).
    pub fn draw_star(&mut self, x: i32, y: i32, size: i32, color: u32) {
        if size <= 0 {
            return;
        }
        // `STAR_POLY_24` spans x in [2.55, 21.45] (width 18.90, center 12.00) and
        // y in [2.40, 20.37] (height 17.97, center 11.385). Map `[0..size)` cleanly onto that
        // outer span so rendered stars match exact 28x28 / 26x26 / 21x21 driver-seat dimensions!
        let span = 18.90f32;
        let inv_size = 1.0f32 / (size as f32);
        for py in 0..size {
            for px in 0..size {
                let mut hits = 0u32;
                for sy in 0..4 {
                    let ny = (py as f32 + (sy as f32 + 0.5) * 0.25) * inv_size - 0.5;
                    let vy = 11.385 + ny * span;
                    for sx in 0..4 {
                        let nx = (px as f32 + (sx as f32 + 0.5) * 0.25) * inv_size - 0.5;
                        let vx = 12.00 + nx * span;
                        if point_in_star_24(vx, vy) {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let alpha = ((hits * 255 + 8) / 16) as u8;
                    self.blend_pixel(x + px, y + py, color, alpha);
                }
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
                        let a8 = a4 * 17;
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

#[inline]
fn point_in_star_24(x: f32, y: f32) -> bool {
    let mut inside = false;
    let mut j = STAR_POLY_24.len() - 1;
    for (i, &(xi, yi)) in STAR_POLY_24.iter().enumerate() {
        let (xj, yj) = STAR_POLY_24[j];
        let intersect = ((yi > y) != (yj > y)) && (x < (xj - xi) * (y - yi) / (yj - yi) + xi);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[derive(Clone, Copy)]
enum RowKind {
    Normal,
    Subtle,
    Danger,
    Disabled,
}

#[derive(Clone, Copy)]
enum RowDensity {
    Regular, // h=68, 26px, star=28
    Compact, // h=58, 24px, star=26
    Dense,   // h=52, 24px, star=26
}

impl RowDensity {
    const fn height(self) -> i32 {
        match self {
            Self::Regular => 68,
            Self::Compact => 58,
            Self::Dense => 52,
        }
    }

    const fn star_size(self) -> i32 {
        match self {
            Self::Regular => 28,
            Self::Compact | Self::Dense => 26,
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

fn draw_footer(c: &mut Canvas, show: bool, show_favorite_hint: bool) {
    if !show {
        return;
    }
    c.fill_rect(0, FOOTER_Y, SCREEN_W as i32, 1, COL_BORDER);
    let fy = FOOTER_Y + 1;
    let fh = SCREEN_H as i32 - fy;
    if !show_favorite_hint {
        c.draw_text_center(
            &INTER_REG_22,
            0,
            SCREEN_W as i32,
            fy,
            fh,
            COL_MUTED,
            FOOTER_TEXT,
        );
        return;
    }
    // Contextual footer: `Rotate  ·  OK  ·  [21px ★] Default  ·  Back`
    let star_px = 21;
    let left_w = Canvas::measure_text(&INTER_REG_22, FOOTER_FAV_LEFT);
    let right_w = Canvas::measure_text(&INTER_REG_22, FOOTER_FAV_RIGHT);
    let total_w = left_w + star_px + right_w;
    let x0 = (SCREEN_W as i32 - total_w) / 2;
    c.draw_text_vcenter(&INTER_REG_22, x0, fy, fh, COL_MUTED, FOOTER_FAV_LEFT);
    let star_y = fy + (fh - star_px) / 2 - 1;
    c.draw_star(x0 + left_w, star_y, star_px, COL_MUTED);
    c.draw_text_vcenter(
        &INTER_REG_22,
        x0 + left_w + star_px,
        fy,
        fh,
        COL_MUTED,
        FOOTER_FAV_RIGHT,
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
    starred: bool,
    label: &str,
) {
    let h = density.height();
    let effective_focus = focused && !matches!(kind, RowKind::Disabled);
    let (bg, fg) = match (kind, effective_focus) {
        (RowKind::Disabled, _) => (None, COL_DISABLED),
        (RowKind::Danger, true) => (Some(COL_DANGER_BG), COL_WHITE),
        (RowKind::Danger, false) => (None, COL_DANGER_TEXT),
        (RowKind::Normal | RowKind::Subtle, true) => (Some(COL_FG), COL_BG),
        (RowKind::Normal, false) => (None, COL_FG),
        (RowKind::Subtle, false) => (None, COL_MUTED),
    };
    if let Some(bg_col) = bg {
        c.fill_rounded_rect(x, y, w, h, 6, bg_col);
    }
    let font = density.font(effective_focus);
    let star_sz = density.star_size();
    let right_reserve = if starred { star_sz + 16 } else { 0 };
    let fitted = Canvas::fit_text(font, label, w - 2 * ROW_TEXT_PAD - right_reserve);
    c.draw_text_vcenter(font, x + ROW_TEXT_PAD, y, h, fg, &fitted);
    if starred {
        let star_col = if effective_focus {
            COL_BG
        } else {
            COL_STAR_IDLE
        };
        let sx = x + w - ROW_TEXT_PAD - star_sz;
        let sy = y + (h - star_sz) / 2;
        c.draw_star(sx, sy, star_sz, star_col);
    }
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

fn draw_left_bar_callout(
    c: &mut Canvas,
    x: i32,
    y: i32,
    max_w: i32,
    bar_col: u32,
    text_col: u32,
    msg: &str,
) -> i32 {
    let text_x = x + 3 + 16;
    let lines = wrap_lines(&INTER_REG_22, msg, (max_w - 19).max(120));
    let line_step = 29;
    let box_h = (lines.len() as i32 * line_step).max(line_step) + 2;
    c.fill_rect(x, y, 3, box_h, bar_col);
    for (idx, ln) in lines.iter().enumerate() {
        c.draw_text_vcenter(
            &INTER_REG_22,
            text_x,
            y + (idx as i32) * line_step,
            line_step,
            text_col,
            ln,
        );
    }
    box_h
}

/// Render the current [`MenuState`] into an 800×480 `XRGB8888` [`Canvas`].
pub fn render_menu(state: &MenuState, c: &mut Canvas) {
    c.clear(COL_BG);
    let fav_footer = state.focus_supports_favorite_default();

    match state.screen {
        Screen::Main { focus } => {
            draw_header(c, &state.version);
            draw_footer(c, true, fav_footer);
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
                state.default_os == DefaultOsChoice::Custom,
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
                state.default_os == DefaultOsChoice::Stock,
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
                    false,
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
            draw_footer(c, true, false);
            let mut y = BODY_Y + 22;
            let warn_msg = if paused {
                format!("{} couldn't start. Countdown paused.", state.installed_name)
            } else {
                format!(
                    "{} couldn't start. Booting Mazda Connect in {} s.",
                    state.installed_name, countdown_s
                )
            };
            let warn_h = draw_left_bar_callout(
                c,
                PAD_X + ROW_TEXT_PAD,
                y,
                ROW_W - 2 * ROW_TEXT_PAD,
                COL_AMBER_BAR,
                COL_AMBER,
                &warn_msg,
            );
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
                false,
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
                false,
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
                    false,
                    &format!("Uninstall {}", state.installed_name),
                );
            }
        }

        Screen::MainWithUsb { focus } => {
            draw_header(c, &state.version);
            draw_footer(c, true, fav_footer);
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
                false,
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
                    false,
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
                state.default_os == DefaultOsChoice::Custom,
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
                state.default_os == DefaultOsChoice::Stock,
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
                    false,
                    &format!("Uninstall {}", state.installed_name),
                );
            }
        }

        Screen::ConfirmUninstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
            render_confirm_uninstall(c, state, focus);
        }

        Screen::ConfirmInstall { focus, .. } => {
            draw_header(c, &state.version);
            draw_footer(c, true, false);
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
                false,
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
                false,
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
                    false,
                    "Install",
                );
            }

            draw_footer(c, true, false);
        }

        Screen::Progress {
            kind,
            step_idx,
            pct_override,
            eta_secs_override,
        } => {
            draw_header(c, &state.version);
            draw_footer(c, false, false);
            let (title, steps, multi_minute) = match kind {
                ProgressKind::FirstTimeInstall => (
                    format!("Installing {}...", state.usb_name()),
                    &FIRST_INSTALL_STEPS,
                    true,
                ),
                ProgressKind::Installing => (
                    format!("Installing {}...", state.usb_name()),
                    &INSTALL_STEPS,
                    false,
                ),
                ProgressKind::Uninstalling => (
                    format!("Uninstalling {}...", state.installed_name),
                    &UNINSTALL_STEPS,
                    true,
                ),
            };
            let st = steps[step_idx.min(steps.len() - 1)];
            let pct = pct_override.unwrap_or(st.pct).min(100);
            let eta = format_eta_secs(eta_secs_override.or(st.eta_secs));
            render_progress_body(
                c,
                &title,
                pct,
                st.label,
                eta.as_deref(),
                multi_minute,
                st.done,
            );
        }
    }
}

fn render_confirm_uninstall(c: &mut Canvas, state: &MenuState, focus: usize) {
    let title = format!("Uninstall {}?", state.installed_name);
    let sub = "Restores stock Mazda Connect.";
    if !state.require_scratch_for_uninstall {
        render_confirm(c, &title, sub, "Uninstall", RowKind::Danger, focus);
        return;
    }
    let h = RowDensity::Compact.height();
    let (bar_col, text_col, gate_msg) = match state.scratch_media {
        Some(media) => (COL_DISABLED, COL_MUTED, media.ready_text()),
        None => (
            COL_AMBER_BAR,
            COL_AMBER,
            "Plug in a USB drive or SD card (3 GB free) to continue.",
        ),
    };
    let gate_lines = wrap_lines(&INTER_REG_22, gate_msg, ROW_W - 2 * ROW_TEXT_PAD - 19);
    let gate_h = (gate_lines.len() as i32 * 29).max(29) + 2;
    let total_h = 34 + 6 + 26 + 16 + gate_h + 20 + h + 4 + h;
    let mut y = BODY_Y + (BODY_H - total_h) / 2;

    let fitted_title = Canvas::fit_text(&INTER_BOLD_28, &title, ROW_W - 2 * ROW_TEXT_PAD);
    c.draw_text_vcenter(
        &INTER_BOLD_28,
        PAD_X + ROW_TEXT_PAD,
        y,
        34,
        COL_FG,
        &fitted_title,
    );
    y += 34 + 6;
    c.draw_text_vcenter(&INTER_REG_22, PAD_X + ROW_TEXT_PAD, y, 26, COL_MUTED, sub);
    y += 26 + 16;

    let drawn_h = draw_left_bar_callout(
        c,
        PAD_X + ROW_TEXT_PAD,
        y,
        ROW_W - 2 * ROW_TEXT_PAD,
        bar_col,
        text_col,
        gate_msg,
    );
    y += drawn_h + 20;

    let ready = state.scratch_media.is_some();
    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Compact,
        RowKind::Normal,
        !ready || focus == 0,
        false,
        "Cancel",
    );
    y += h + 4;
    draw_row(
        c,
        PAD_X,
        y,
        ROW_W,
        RowDensity::Compact,
        if ready {
            RowKind::Danger
        } else {
            RowKind::Disabled
        },
        ready && focus == 1,
        false,
        "Uninstall",
    );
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
        false,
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
        false,
        confirm_label,
    );
}

fn render_progress_body(
    c: &mut Canvas,
    title: &str,
    pct: u8,
    step_label: &str,
    eta_label: Option<&str>,
    multi_minute_p1_copy: bool,
    done: bool,
) {
    let show_acc_hint = multi_minute_p1_copy && !done;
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

    let (caution, c_col) = if done {
        ("Done.", COL_MUTED)
    } else {
        ("Do not turn off the car or remove USB/SD.", COL_AMBER)
    };
    c.draw_text_center(
        &INTER_REG_22,
        0,
        SCREEN_W as i32,
        y,
        caution_h,
        c_col,
        caution,
    );
    y += caution_h;

    if show_acc_hint {
        y += 6;
        c.draw_text_center(
            &INTER_REG_22,
            0,
            SCREEN_W as i32,
            y,
            acc_h,
            COL_MUTED,
            "Keep engine running, or press brake / open door every 5 min.",
        );
        y += acc_h;
    }
    y += gap;

    let track_w = 560;
    let track_x = (SCREEN_W as i32 - track_w) / 2;
    c.fill_rounded_rect(track_x, y, track_w, bar_h, 6, COL_PROG_TRACK);
    let fill_w = ((track_w * i32::from(pct.min(100))) / 100).max(12);
    c.fill_rounded_rect(track_x, y, fill_w, bar_h, 6, COL_FG);
    y += bar_h + gap;

    let status_line = if done {
        step_label.to_string()
    } else if let Some(eta) = eta_label {
        format!("{step_label} ({pct}%)  \u{00b7}  {eta}")
    } else {
        format!("{step_label} ({pct}%)")
    };
    let (s_font, s_col) = if done {
        (&INTER_BOLD_22, COL_FG)
    } else {
        (&INTER_REG_22, COL_MUTED)
    };
    c.draw_text_center(s_font, 0, SCREEN_W as i32, y, step_h, s_col, &status_line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ReturnScreen, ScratchMedia, UsbBundleInfo};
    use std::path::PathBuf;

    #[test]
    fn all_screens_render_distinct_non_blank_800x480_frames() {
        let usb = UsbBundleInfo {
            bundle_dir: PathBuf::from("/mnt/usb"),
            name: "MyOS".to_string(),
            kernel_path: PathBuf::from("/mnt/usb/boot/zImage"),
            kernel_sha256: "00".repeat(32),
            dtb_path: PathBuf::from("/mnt/usb/boot/imx6q-mazda-cmu.dtb"),
            dtb_sha256: "22".repeat(32),
            initramfs_path: None,
            initramfs_sha256: None,
            cmdline: None,
        };
        let screens = [
            (
                Screen::Main { focus: 0 },
                None,
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::Main { focus: 1 },
                None,
                DefaultOsChoice::Stock,
                None,
            ),
            (
                Screen::Recovery {
                    focus: 0,
                    countdown_s: 12,
                    paused: false,
                },
                None,
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::MainWithUsb { focus: 0 },
                Some(usb.clone()),
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::ConfirmUninstall {
                    focus: 0,
                    return_to: ReturnScreen::Main,
                },
                None,
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::ConfirmUninstall {
                    focus: 1,
                    return_to: ReturnScreen::Main,
                },
                None,
                DefaultOsChoice::Custom,
                Some(ScratchMedia::UsbDrive),
            ),
            (
                Screen::ConfirmInstall {
                    focus: 0,
                    return_to: ReturnScreen::MainWithUsb,
                },
                Some(usb.clone()),
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::ParkedPopup { focus: 0 },
                Some(usb.clone()),
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::Progress {
                    kind: ProgressKind::FirstTimeInstall,
                    step_idx: 1,
                    pct_override: None,
                    eta_secs_override: None,
                },
                Some(usb.clone()),
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::Progress {
                    kind: ProgressKind::Installing,
                    step_idx: 1,
                    pct_override: None,
                    eta_secs_override: None,
                },
                Some(usb),
                DefaultOsChoice::Custom,
                None,
            ),
            (
                Screen::Progress {
                    kind: ProgressKind::Uninstalling,
                    step_idx: 1,
                    pct_override: None,
                    eta_secs_override: None,
                },
                None,
                DefaultOsChoice::Custom,
                Some(ScratchMedia::SdCard),
            ),
        ];

        let mut c = Canvas::new();
        for (scr, u, def_os, scratch) in screens {
            let st = MenuState {
                version: "v0.4.0".to_string(),
                installed_name: "Greenlight".to_string(),
                default_os: def_os,
                require_scratch_for_uninstall: true,
                scratch_media: scratch,
                allow_install: true,
                allow_uninstall: true,
                usb: u,
                screen: scr,
            };
            render_menu(&st, &mut c);
            let non_bg = c.pixels.iter().filter(|&&p| p != COL_BG).count();
            assert!(
                non_bg > 5_000,
                "screen {scr:?} rendered too few non-bg pixels ({non_bg})"
            );
        }
    }

    #[test]
    fn confirm_uninstall_unlocked_renders_red_focus_bar_and_locked_renders_amber_gate() {
        let mut c = Canvas::new();
        let st_locked = MenuState {
            version: "v0.4.0".to_string(),
            installed_name: "Greenlight".to_string(),
            default_os: DefaultOsChoice::Custom,
            require_scratch_for_uninstall: true,
            scratch_media: None,
            allow_install: true,
            allow_uninstall: true,
            usb: None,
            screen: Screen::ConfirmUninstall {
                focus: 0,
                return_to: ReturnScreen::Main,
            },
        };
        render_menu(&st_locked, &mut c);
        assert!(c.pixels.contains(&COL_AMBER_BAR));
        assert!(!c.pixels.contains(&COL_DANGER_BG));

        let st_ready = MenuState {
            scratch_media: Some(ScratchMedia::UsbDrive),
            screen: Screen::ConfirmUninstall {
                focus: 1,
                return_to: ReturnScreen::Main,
            },
            ..st_locked.clone()
        };
        render_menu(&st_ready, &mut c);
        assert!(c.pixels.contains(&COL_DANGER_BG));
        assert!(!c.pixels.contains(&COL_AMBER_BAR));

        // Legacy non-p3 Split-TOOB confirm renders red focus bar without amber scratch callout
        let st_legacy = MenuState {
            require_scratch_for_uninstall: false,
            scratch_media: None,
            screen: Screen::ConfirmUninstall {
                focus: 1,
                return_to: ReturnScreen::Main,
            },
            ..st_locked
        };
        render_menu(&st_legacy, &mut c);
        assert!(c.pixels.contains(&COL_DANGER_BG));
        assert!(!c.pixels.contains(&COL_AMBER_BAR));
    }
}
